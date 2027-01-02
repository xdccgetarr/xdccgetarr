//! What XG asks the bots for and when, and what it makes of their offers. One bot has one request at a
//! time: for the packet that was wanted first.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use tokio::time::Instant;
use uuid::Uuid;

use super::client::{Client, due};
use crate::arr_jobs::is_one_file;
use crate::downloads::offer::{self, Offer};
use crate::downloads::passive::Token;
use crate::downloads::{
    BOT_WAIT, COMMAND_WAIT, Event, ListEnd, MAX_FAILURES, ROLLBACK, Start, TAIL, find_file, record, stopped, take_off,
};
use crate::events::News;
use crate::log::{Level, log};
use crate::model::{BotAt, BotId, BotState, Key, Model, NetDate, Packet};
use crate::parsers::{Ask, Wait, bot_name, packet_name};
use crate::space::{self, Fit};
use crate::store::Download;
use crate::{names, parsers};

/// While XG is paused for want of space it looks again at every tick.
const PAUSED_WAIT: Duration = Duration::from_secs(1);
/// Bots name minutes: how long they ignore XG, or take no new downloads. After this XG asks again anyway.
const LONGEST_WAIT: Duration = Duration::from_secs(6 * 3600);
/// Another bot is not asked for the same file so soon.
const SAME_NAME: Duration = Duration::from_secs(10);

/// An entry of `lists_asked`.
type Question = (Instant, Box<str>, String);

/// The GUIDs of the channel and of the bot.
pub type Place = (Uuid, Uuid);

#[derive(Default)]
pub struct Requests {
    /// the bots to ask, each once
    bots: Vec<(Instant, Place)>,
    /// the names asked for a moment ago
    names: Vec<(Instant, String)>,
    /// the offers whose part XG wants to resume, until the bot accepts, and since when
    resumes: Vec<(Instant, Place, Start)>,
    /// the entries of `lists_asked` for which a file was offered, and what became of it
    lists_got: Vec<(Question, ListEnd)>,
    /// how often in a row a bot offered another file, far too big, for a packet
    others: HashMap<Uuid, u32>,
}

/// The wanted packets before a message, which may remove one, and what the history says then.
pub type Before = Vec<(Uuid, Box<Download>)>;

/// What a channel's user said, taken in: what it asks for, and the wanted packets before that.
pub fn read(model: &mut Model, s: usize, c: usize, nick: &str, text: &str) -> (Vec<Ask>, Before) {
    let before = before(model, s, c, nick);
    (parsers::read(model, s, c, nick, text), before)
}

/// The same for some lines of a list of packets.
pub fn read_list(model: &mut Model, s: usize, c: usize, nick: &str, lines: &[String]) -> (Vec<Ask>, Before) {
    let before = before(model, s, c, nick);
    (parsers::read_list(model, s, c, nick, lines), before)
}

/// The same for a packet that the answer to a search names.
pub fn add_packet(
    model: &mut Model,
    (s, c): (usize, usize),
    nick: &str,
    id: i32,
    name: &str,
    size: Option<i64>,
) -> (Vec<Ask>, Before) {
    let before = before(model, s, c, nick);
    (parsers::add_packet(model, s, c, nick, id, name, size), before)
}

fn before(model: &Model, s: usize, c: usize, nick: &str) -> Before {
    let Some(b) = model.servers[s].channels[c].bot(nick) else {
        return Vec::new();
    };
    wanted_of(model, (s, c, b)).collect()
}

/// The wanted packets of a bot, and what the history says when they are removed.
pub fn wanted_of(model: &Model, bot: BotAt) -> impl Iterator<Item = (Uuid, Box<Download>)> {
    let packets = model.bot(bot).packets.iter();
    let wanted = packets.filter(|packet| packet.common.enabled);
    wanted.map(move |packet| {
        let removed = record(model, bot, packet, "The packet was removed from the bot");
        (packet.common.guid, removed.into())
    })
}

impl Client {
    /// Puts the bot in the list, or gives it another time.
    pub fn ask(&mut self, bot: Place, wait: Duration) {
        self.requests.bots.retain(|(_, other)| *other != bot);
        self.requests.bots.push((Instant::now() + wait, bot));
    }

    /// The same, but a bot that is in the list keeps its time.
    pub fn ask_later(&mut self, bot: Place, wait: Duration) {
        if !self.requests.bots.iter().any(|(_, other)| *other == bot) {
            self.ask(bot, wait);
        }
    }

    pub fn ask_due(&mut self, model: &mut Model) {
        for bot in due(&mut self.requests.bots) {
            self.request(model, bot);
        }
    }

    fn id(&self, (channel, bot): Place) -> BotId {
        (self.guid, channel, bot)
    }

    /// Tells what happened to a packet that its bot has.
    fn tell_packet(&mut self, model: &Model, kind: &'static str, place: Place, packet: Uuid, why: Option<&str>) {
        if let Some((at, _)) = model.packet(self.id(place), packet) {
            self.tell(News::of_packet(kind, model, at, why));
        }
    }

    /// Asks the bot for its next packet, when it has nothing else to do for XG.
    pub fn request(&mut self, model: &mut Model, place: Place) {
        let Some(at) = model.find_bot(self.id(place)) else {
            return;
        };
        while model.bot(at).state == BotState::Idle
            && let Some(packet) = model.next_packet(at)
        {
            if model.space.is_paused() {
                return self.ask_later(place, PAUSED_WAIT);
            }
            if packet.common.connected {
                // the bot says that it closed the connection, but there may be more to read
                return self.ask_later(place, COMMAND_WAIT);
            }
            let (guid, id, title) = (packet.common.guid, packet.id, packet.title().to_string());
            let (size, listed, shown) = (
                packet.best_size(),
                packet.common.name().to_string(),
                packet_name(packet),
            );
            let bot = bot_name(model.bot(at).common.name());
            let say = |level, text: &str| log(level, "IrcConnection", &format!("RequestFromBot({bot}) {text}"));
            let part = find_file(model, &title, size);
            if let Some(file) = part.map(|f| &model.files[f]).filter(|file| file.common.connected) {
                if file.packet.is_none() {
                    // it is complete and being moved: who wants it now gets it again
                    return self.ask_later(place, COMMAND_WAIT);
                }
                say(Level::Warn, &format!("packet {shown} is already in use"));
                self.disable(model, place, guid);
                continue;
            }

            let name = offer::shrunk(&title);
            due(&mut self.requests.names);
            if let Some((until, _)) = self.requests.names.iter().find(|(_, asked)| *asked == name) {
                let wait = *until - Instant::now();
                say(
                    Level::Warn,
                    &format!("packet name {listed} is blocked for {}s", wait.as_secs()),
                );
                self.ask_later(place, Duration::from_secs(wait.as_secs() + 1));
                return;
            }
            say(Level::Info, &format!("requesting packet #{id} ({listed})"));
            self.send(&format!("PRIVMSG {} :XDCC SEND {id}", model.bot(at).common.name()));
            self.requests.names.push((Instant::now() + SAME_NAME, name));
            self.tell_packet(model, "packetRequested", place, guid, None);
            // again, if the bot does not answer
            self.ask_later(place, BOT_WAIT);
            return;
        }
    }

    /// A packet is wanted from now on.
    pub fn enabled(&mut self, model: &mut Model, place: Place, packet: Uuid) {
        self.requests.others.remove(&packet);
        let at = model.find_bot(self.id(place));
        let next = at.and_then(|at| model.next_packet(at));
        if next.is_some_and(|next| next.common.guid == packet) {
            self.request(model, place);
        }
    }

    /// Gives a packet up.
    fn disable(&mut self, model: &mut Model, place: Place, packet: Uuid) {
        if let Some(record) = take_off(model, self.id(place), packet, model.is_sent(packet)) {
            self.events.push(Event::Disabled(packet, record));
            self.disabled(model, place, packet);
        }
    }

    /// A packet is no longer wanted: XG leaves the bot's queue, and goes on with the next one.
    pub fn disabled(&mut self, model: &mut Model, place: Place, packet: Uuid) {
        let Some(at) = model.find_bot(self.id(place)) else {
            return;
        };
        let bot = model.bot(at);
        if (bot.state != BotState::Idle || bot.may_be_queued) && bot.queued_packet == Some(packet) {
            self.leave_queue(model, place, true);
        }
        if model.bot(at).state == BotState::Idle && model.next_packet(at).is_some() {
            self.ask(place, COMMAND_WAIT);
        }
    }

    /// `for_us`: XG gave a packet up. Else the bot says that XG is in its queue.
    fn leave_queue(&mut self, model: &Model, place: Place, for_us: bool) {
        let Some(at) = model.find_bot(self.id(place)) else {
            return;
        };
        let bot = model.bot(at).common.name();
        log(
            Level::Info,
            "IrcConnection",
            &format!("UnRequestFromBot({})", bot_name(bot)),
        );
        self.answer_bot(for_us, &format!("PRIVMSG {bot} :XDCC REMOVE"));
        self.ask_later(place, COMMAND_WAIT);
        match model.bot(at).queued_packet {
            Some(packet) => self.tell_packet(model, "packetRemoved", place, packet, None),
            None => self.tell(News::new("packetRemoved", None)),
        }
    }

    /// Has the bot drop its offer, so that the next one is new.
    pub fn cancel(&mut self, model: &Model, place: Place) {
        let Some(at) = model.find_bot(self.id(place)) else {
            return;
        };
        let bot = model.bot(at).common.name();
        log(Level::Info, "IrcConnection", &format!("CancelOffer({})", bot_name(bot)));
        self.answer(&format!("PRIVMSG {bot} :XDCC CANCEL"));
    }

    /// Does what a message asks for.
    pub fn all_asked(
        &mut self,
        model: &mut Model,
        c: usize,
        nick: &str,
        asks: Vec<Ask>,
        before: &[(Uuid, Box<Download>)],
    ) {
        let channel = &model.servers[self.server].channels[c];
        let bot = channel.bot(nick);
        let bot = bot.map(|b| (channel.common.guid, channel.bots[b].common.guid));
        for ask in asks {
            if matches!(ask, Ask::List(_)) {
                self.forget_lists_left_out();
            }
            match (ask, bot) {
                (Ask::Request(wait), Some(place)) => {
                    let wait = match wait {
                        Wait::Command => COMMAND_WAIT,
                        Wait::Bot => BOT_WAIT,
                        Wait::Seconds(seconds) => Duration::from_secs(seconds.max(0) as u64).min(LONGEST_WAIT),
                    };
                    self.ask_later(place, wait);
                }
                (Ask::LeaveQueue, Some(place)) => self.leave_queue(model, place, false),
                // the transfer reads what is still on its way, and ends by itself
                (Ask::EndDownload, _) => {}
                (Ask::Disabled(packet), Some(place)) => {
                    let was = before.iter().find(|(before, _)| *before == packet);
                    let mut record = was.map(|(_, was)| was.clone());
                    let goes_on = model.is_sent(packet);
                    if let Some(((at, p), _)) = model.packet(self.id(place), packet) {
                        // it may have the name of another file now
                        let failed = stopped(model, at, p, goes_on);
                        record = record.zip(failed).map(|(mut was, failed)| {
                            was.message = failed.message;
                            was
                        });
                    } else {
                        record = record.filter(|was| goes_on || !model.job_lost(packet, was));
                    }
                    // from another bot, or complete: nothing failed
                    record = record.filter(|was| {
                        let was = (was.name.as_deref().unwrap_or_default(), was.size);
                        let mut coming = model.files.iter().filter(|file| file.common.connected);
                        goes_on || !coming.any(|file| is_one_file((file.common.name(), file.size), was))
                    });
                    self.events.push(Event::Disabled(packet, record));
                    // a transfer goes on: some bots would end it with the place in the queue
                    let at = model.find_bot(self.id(place));
                    if at.is_some_and(|at| model.bot(at).state != BotState::Active) {
                        self.disabled(model, place, packet);
                    }
                }
                (Ask::Request(_) | Ask::LeaveQueue | Ask::Disabled(_), None) => {}
                (ask, _) => self.asked(model, c, nick, ask),
            }
        }
    }

    /// XG may ask again at once for a list that it had no time for.
    fn forget_lists_left_out(&mut self) {
        let (asked, got) = (&mut self.lists_asked, &mut self.requests.lists_got);
        got.retain(|(question, end)| {
            let is_left_out = end.get() == Some(&false);
            if is_left_out {
                asked.retain(|other| other != question);
            }
            !is_left_out
        });
    }

    /// Whether XG asked for a list in the last hour. Else a stranger could have XG connect anywhere.
    fn asked_for_list(&self, nick: &str) -> bool {
        let (now, nick) = (Instant::now(), nick.to_lowercase());
        let mut lists = self.lists_asked.iter();
        lists.any(|(until, user, _)| *until >= now && user.to_lowercase() == nick)
    }

    /// A DCC line: somebody wants to send a file.
    pub fn offered(&mut self, model: &mut Model, c: usize, nick: &str, text: &str) {
        let text = names::without_irc_codes(text);
        let Some(offer) = Offer::read(&text) else { return };
        let bot = model.servers[self.server].channels[c].bot(nick);
        let name = offer.name.as_deref().map(offer::shrunk).unwrap_or_default();
        let is_named = |packet: &&Packet| is_offer_for(packet, &name);
        let packets = bot.map_or(&[][..], |b| &model.bot((self.server, c, b)).packets);
        let named = packets
            .iter()
            .filter(|packet| packet.common.enabled && is_named(packet));
        let named = named.min_by_key(|packet| packet.common.enabled_time.ticks());
        // a list of packets, unless it is a file that XG wants
        let is_list = offer.command() == "SEND" && offer.field(1).to_ascii_lowercase().ends_with(".txt");
        if is_list && named.is_none() && (bot.is_none() || self.asked_for_list(nick)) {
            let channel = model.servers[self.server].channels[c].common.guid;
            return self.list_offered(channel, nick, &offer);
        }
        let Some(b) = bot else { return };
        let shown = bot_name(nick);
        let say = |level, text: &str| log(level, "AParser", &format!("Parse() {text}"));
        if named.is_none() && packets.iter().any(|packet| !packet.common.enabled && is_named(&packet)) {
            // a bot makes an old offer again when it is asked for something else
            say(Level::Warn, &format!("cancelling stale DCC offer from {shown}: {text}"));
            let is_wanted = model.bot((self.server, c, b)).is_wanted();
            return self.answer_bot(is_wanted, &format!("PRIVMSG {nick} :XDCC CANCEL"));
        }
        // some bots offer a file under another name than they list
        let Some(packet) = named.or(model.bot((self.server, c, b)).oldest_active_packet()) else {
            return say(Level::Error, &format!("DCC not activated from {shown}"));
        };
        if packet.common.connected {
            let packet = packet_name(packet);
            return say(
                Level::Error,
                &format!("ignoring dcc from {shown} because {packet} is already connected"),
            );
        }
        let size = offer.number(4).unwrap_or(0);
        let guid = packet.common.guid;
        let is_other = offer.command() == "SEND" && named.is_none() && is_far_more(size, packet);
        let others = self.requests.others.remove(&guid).unwrap_or(0) + u32::from(is_other);
        // the last one gives the packet up
        if is_other && others < MAX_FAILURES {
            self.requests.others.insert(guid, others);
            let packet = packet_name(packet);
            say(
                Level::Warn,
                &format!("cancelling the offer of {shown}, which is not {packet}: {text}"),
            );
            return self.answer(&format!("PRIVMSG {nick} :XDCC CANCEL"));
        }
        let (_, channel, bot) = model.bot_id((self.server, c, b));
        let place = (channel, bot);
        let result = match offer.command() {
            "SEND" => self.send_offered(model, place, guid, &offer),
            "ACCEPT" => self.resume_accepted(place, guid, &offer),
            _ => Ok(()),
        };
        // XG would ask for it again and again
        if let Err(why) = result {
            say(
                Level::Error,
                &format!("{shown} submitted wrong {why}, disabling packet: {text}"),
            );
            self.disable(model, place, guid);
            let mut why = format!("submitted wrong {why}");
            if why.starts_with("submitted wrong data") {
                why += &format!(": {text}");
            }
            self.tell_packet(model, "botSubmittedWrongData", place, guid, Some(&why));
        }
    }

    /// A bot is on the internet, or else on the network of the server.
    fn may_connect(&self, ip: IpAddr) -> bool {
        offer::is_allowed(ip, self.is_local) && (self.is_local || !offer::is_own(ip))
    }

    fn send_offered(&mut self, model: &mut Model, place: Place, packet: Uuid, offer: &Offer) -> Result<(), String> {
        let bot = self.id(place);
        let Some((at, _)) = model.packet(bot, packet) else {
            return Ok(());
        };
        self.requests.resumes.retain(|(_, other, _)| *other != place);
        let ip = offer::address(offer.field(2)).ok_or("data (no valid ip)")?;
        let port = offer.number(3).ok_or("data (no valid port)")?;
        // the bot wants to connect to XG
        let mut passive = None;
        if port == 0 {
            model.bot_mut(at.0).passive_dcc_time = NetDate::now();
            let (s, c, b) = at.0;
            model.touch(Key::Bot(s, c, b));
            if !model.passive_dcc || offer.field(5).is_empty() {
                return Err("port: 0 (passive DCC is not configured, see Settings › Downloads)".into());
            }
            let name = offer.name.as_deref().unwrap_or_default();
            passive = Some(Token {
                token: offer.field(5).into(),
                name: if name.contains(' ') {
                    format!("\"{name}\"")
                } else {
                    name.into()
                },
            });
        }
        let port = u16::try_from(port).map_err(|_| format!("port: {port}"))?;
        if !self.may_connect(ip) {
            return Err(format!("address: {ip} is not on the internet"));
        }
        let size = offer.number(4).ok_or("data (no valid size)")?;
        if size <= 0 {
            return Err(format!("file size: {size}"));
        }
        let name = offer.field(1);
        let found = model.packet_mut(at);
        if is_far_more(size, found) {
            return Err(format!("file size: {size}, but announced {}", found.size));
        }
        (found.real_name, found.real_size) = (Some(name.into()), size);
        let shown = packet_name(found);
        model.renamed(at);
        if is_other_name(model.packet_mut(at).common.name(), name) {
            self.tell_packet(model, "packetNameDifferent", place, packet, None);
        }

        let part = find_file(model, name, size);
        let say = |text: String| log(Level::Info, "AParser", &format!("Parse() {text}"));
        let has = part.map_or(0, |f| model.files[f].current_size);
        if part.is_some_and(|f| model.files[f].common.connected) {
            say(format!("file for {shown} is already in use, disabling packet"));
            self.disable(model, place, packet);
            self.leave_queue(model, place, true);
            return Ok(());
        }
        let position = (has - ROLLBACK).max(0) as u64;
        match space::weigh(model, bot, packet, (size as u64).saturating_sub(position), size as u64) {
            Fit::Yes => {}
            Fit::Later(why, is_new) => {
                if is_new {
                    let bot = bot_name(model.bot(at.0).common.name());
                    let message = format!(
                        "Parse() refusing the offer of {bot} for {shown}: {why}; asking again when there is space"
                    );
                    log(Level::Warn, "AParser", &message);
                }
                self.cancel(model, place);
                model.bot_mut(at.0).set_state(BotState::Idle);
                self.ask_later(place, COMMAND_WAIT);
                return Ok(());
            }
            Fit::Never(why) => {
                let bot = bot_name(model.bot(at.0).common.name());
                let message = format!("Parse() {bot} offers {shown} but {why}, disabling packet");
                log(Level::Error, "AParser", &message);
                let reason = format!("The file does not fit on XG's disk: {why}");
                model.reasons.insert(packet, reason);
                self.cancel(model, place);
                self.disable(model, place, packet);
                self.tell_packet(model, "packetTooBig", place, packet, Some(&why));
                return Ok(());
            }
        }
        let start = Start {
            bot,
            packet,
            name: name.into(),
            size: size as u64,
            address: SocketAddr::new(ip, port),
            position,
            resume: position > 0,
            passive,
        };
        if has == 0 {
            say(format!("downloading {shown} - Starting: 0 - Size: {size}"));
            self.events.push(Event::Start(start));
            return Ok(());
        }
        say(format!("try resume for {shown} @ {position}"));
        let bot = model.bot(at.0).common.name();
        let resume = match &start.passive {
            Some(Token { token, name }) => format!("{name} 0 {position} {token}"),
            None => format!("{name} {port} {position}"),
        };
        // only the last offer of the bot counts
        let command = format!("PRIVMSG {bot} :\x01DCC RESUME ");
        self.waiting.retain(|line| !line.starts_with(&command));
        self.send(&format!("{command}{resume}\x01"));
        self.requests.resumes.push((Instant::now(), place, start));
        Ok(())
    }

    fn resume_accepted(&mut self, place: Place, packet: Uuid, offer: &Offer) -> Result<(), String> {
        let port = offer.number(2).ok_or("data (no valid port in the resume)")?;
        const POSITION: &str = "data (no valid position in the resume)";
        let position = offer.number(3).ok_or(POSITION)?;
        // XG asks the bot again by then, and the space that was free for it is no longer reserved soon after
        self.requests.resumes.retain(|(since, ..)| since.elapsed() < BOT_WAIT);
        let mut asked = self.requests.resumes.iter();
        let Some(at) = asked.position(|(_, bot, start)| *bot == place && start.packet == packet) else {
            log(
                Level::Error,
                "AParser",
                "Parse() DCC resume accepted that XG did not ask for",
            );
            return Ok(());
        };
        let (.., mut start) = self.requests.resumes.remove(at);
        let is_passive = start.passive.is_some();
        let port = u16::try_from(port).ok().filter(|port| (*port == 0) == is_passive);
        start.address.set_port(port.ok_or("port in the resume")?);
        // another one only means that more or less is compared, but never next to nothing
        let last = start.position + ROLLBACK as u64 - TAIL;
        let position = u64::try_from(position).ok().filter(|position| *position <= last);
        start.position = position.ok_or(POSITION)?;
        let message = format!(
            "Parse() DCC resume accepted - Starting: {} - Size: {}",
            start.position, start.size
        );
        log(Level::Info, "AParser", &message);
        self.events.push(Event::Start(start));
        Ok(())
    }

    fn list_offered(&mut self, channel: Uuid, nick: &str, offer: &Offer) {
        let address = offer::address(offer.field(2)).filter(|ip| self.may_connect(*ip));
        let port = offer
            .number(3)
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port > 0);
        let size = offer.number(4).and_then(|size| u64::try_from(size).ok());
        // one list for each time XG asked; one that brought nothing can come again
        let (now, got) = (Instant::now(), &mut self.requests.lists_got);
        got.retain(|((until, ..), _)| *until >= now);
        let is_open = |asked: &&Question| {
            asked.0 >= now
                && asked.1.to_lowercase() == nick.to_lowercase()
                && !got.iter().any(|(got, end)| got == *asked && end.get() == Some(&true))
        };
        let open = self.lists_asked.iter().find(is_open).cloned();
        let is_asked = open.is_some();
        if let (Some(ip), Some(port), Some(size), Some(open)) = (address, port, size, open) {
            let at = got.iter().position(|(got, _)| *got == open);
            let before = at.map(|at| got.swap_remove(at).1);
            let end = before.filter(|end| end.get().is_none()).unwrap_or_default();
            got.push((open, end.clone()));
            self.events.push(Event::List {
                server: self.guid,
                channel,
                nick: nick.into(),
                address: SocketAddr::new(ip, port),
                size,
                end,
            });
        } else {
            let why = if is_asked {
                "with wrong data"
            } else {
                "XG did not ask for"
            };
            log(
                Level::Warn,
                "Plugin",
                &format!("DownloadXdccList({nick}) ignoring a pack list {why}"),
            );
        }
    }
}

/// Whether more than seven of ten letters would have to change to make one name of the other.
fn is_other_name(a: &str, b: &str) -> bool {
    let [a, b] = [a, b].map(|name| name.encode_utf16().take(1000).collect::<Vec<_>>());
    // how many it takes for the start of `a` and each start of `b`
    let mut changes: Vec<usize> = (0..=b.len()).collect();
    for (i, letter) in a.iter().enumerate() {
        let mut before = std::mem::replace(&mut changes[0], i + 1);
        for (j, other) in b.iter().enumerate() {
            let change = before + usize::from(letter != other);
            before = changes[j + 1];
            changes[j + 1] = change.min(before + 1).min(changes[j] + 1);
        }
    }
    let share = changes[b.len()] as f64 / a.len().max(b.len()).max(1) as f64;
    (share * 100.0).round_ties_even() > 70.0
}

/// What bots announce is rounded and can be out of date: only far more is another file.
fn is_far_more(size: i64, packet: &Packet) -> bool {
    packet.size > 0 && size > packet.size.saturating_mul(2).saturating_add(100 * space::MB as i64)
}

/// `name` is `offer::shrunk()`.
fn is_offer_for(packet: &Packet, name: &str) -> bool {
    let real = packet.real_name.as_deref().unwrap_or_default();
    offer::is_named(real, name) || offer::is_named(packet.common.name(), name)
}

#[cfg(test)]
mod tests {
    use super::super::client::tests::client;
    use super::*;
    use crate::search::tests::{app_of, typed};

    use crate::model::{Bot, Common, File};

    const SEND: &str = "PRIVMSG bot :XDCC SEND";
    fn place(model: &Model) -> Place {
        let (_, channel, bot) = model.bot_id((0, 0, 0));
        (channel, bot)
    }

    /// A client on channel #one with a bot that has these packets; the wanted ones in their order.
    fn bot_with(packets: &[(&str, i64, bool)]) -> (Client, Model) {
        let (mut client, mut model) = client();
        let mut bot = Bot::new(Common::new("bot"));
        for (at, (name, size, wanted)) in packets.iter().enumerate() {
            let mut packet = Packet {
                common: Common::new(name),
                id: at as i32 + 1,
                size: *size,
                real_size: 0,
                real_name: None,
                last_updated: NetDate::NEVER,
                last_mentioned: NetDate::NEVER,
                indexed: Default::default(),
            };
            packet.common.enable(*wanted);
            packet.common.enabled_time = NetDate::ago(1000 - at as i64);
            bot.packets.push(packet);
        }
        model.servers[0].channels[0].bots.push(bot);
        client.line(&mut model, ":me!me@lab JOIN #one");
        (client, model)
    }

    fn with_bot(packets: &[(&str, i64, bool)]) -> (Client, Model) {
        let (mut client, mut model) = bot_with(packets);
        client.line(&mut model, ":s.lab 353 me = #one :+bot");
        (client, model)
    }

    /// What was sent since, without what the join of a channel sends.
    fn sent(client: &mut Client) -> Vec<String> {
        let lines = client
            .urgent
            .drain(..)
            .chain(client.waiting.drain(..))
            .chain(client.others.drain(..));
        let lines: Vec<String> = lines.map(|line| line.to_string()).collect();
        lines
            .into_iter()
            .filter(|line| line.contains("XDCC") || line.contains("DCC"))
            .collect()
    }

    fn says(client: &mut Client, model: &mut Model, text: &str) {
        client.line(model, &format!(":bot!b@lab PRIVMSG me :{text}"));
    }

    fn part(model: &mut Model, name: &str, size: i64, has: i64) {
        let mut file = File::new(name, "part", size);
        file.current_size = has;
        model.files.push(file);
    }

    fn wanted(model: &Model) -> Vec<bool> {
        model
            .bot((0, 0, 0))
            .packets
            .iter()
            .map(|packet| packet.common.enabled)
            .collect()
    }

    fn only_start(client: &mut Client) -> Start {
        let Some(Event::Start(start)) = client.events.pop() else {
            panic!("no transfer")
        };
        assert!(client.events.is_empty());
        start
    }

    #[tokio::test(start_paused = true)]
    async fn one_request_at_a_time() {
        let (mut client, mut model) = with_bot(&[("no", 1, false), ("b.mkv", 1, true), ("c.mkv", 1, true)]);
        assert_eq!(sent(&mut client), [format!("{SEND} 2")]);
        // no answer
        for (seconds, requests) in [(239, 0), (2, 1), (241, 1)] {
            tokio::time::advance(Duration::from_secs(seconds)).await;
            client.tick(&mut model);
            assert_eq!(sent(&mut client).len(), requests, "{seconds}");
        }
        // XG leaves the queue of what is not wanted, and goes on
        let bot = model.bot_mut((0, 0, 0));
        bot.set_state(BotState::Waiting);
        let second = bot.packets[1].common.guid;
        bot.packets[1].common.enable(false);
        let bot = place(&model);
        client.disabled(&mut model, bot, second);
        assert_eq!(sent(&mut client), ["PRIVMSG bot :XDCC REMOVE"]);
        model.bot_mut((0, 0, 0)).set_state(BotState::Idle);
        client.ask(bot, COMMAND_WAIT);
        tokio::time::advance(Duration::from_secs(16)).await;
        client.tick(&mut model);
        assert_eq!(sent(&mut client), [format!("{SEND} 3")]);
        // one that waits, or sends, is not asked
        for state in [BotState::Waiting, BotState::Active] {
            model.bot_mut((0, 0, 0)).set_state(state);
            client.request(&mut model, bot);
            assert!(sent(&mut client).is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_same_name_waits() {
        let (mut client, mut model) = with_bot(&[("b.mkv", 1, true)]);
        assert_eq!(sent(&mut client).len(), 1);
        let bot = place(&model);
        client.request(&mut model, bot);
        assert!(sent(&mut client).is_empty());
        tokio::time::advance(Duration::from_secs(11)).await;
        client.request(&mut model, bot);
        assert_eq!(sent(&mut client).len(), 1);
    }

    /// The bot joins again after the connection dropped, or the bot did.
    #[tokio::test(start_paused = true)]
    async fn a_bot_that_comes_back_is_asked_again() {
        let (mut client, mut model) = with_bot(&[("b.mkv", 1, true)]);
        model.bot_mut((0, 0, 0)).set_state(BotState::Waiting);
        sent(&mut client);
        client.line(&mut model, ":bot!b@lab QUIT :gone");
        tokio::time::advance(Duration::from_secs(20)).await;
        client.line(&mut model, ":bot!b@lab JOIN #one");
        assert_eq!(sent(&mut client), [format!("{SEND} 1")]);
    }

    /// The scheduler removes bots that are away for long.
    #[test]
    fn a_bot_that_is_gone_is_not_asked() {
        let (mut client, mut model) = with_bot(&[("a.mkv", 1, true)]);
        let (gone, packet) = (place(&model), model.bot((0, 0, 0)).packets[0].common.guid);
        let mut next = Bot::new(Common::new("next"));
        next.packets.extend(model.servers[0].channels[0].bots.remove(0).packets);
        next.packets[0].id = 7;
        next.packets[0].common.name = Some("b.mkv".into());
        model.servers[0].channels[0].bots.push(next);
        sent(&mut client);
        client.request(&mut model, gone);
        client.enabled(&mut model, gone, packet);
        client.disabled(&mut model, gone, packet);
        client.cancel(&model, gone);
        assert!(sent(&mut client).is_empty());
        let next = place(&model);
        client.request(&mut model, next);
        assert_eq!(sent(&mut client), ["PRIVMSG next :XDCC SEND 7"]);
    }

    #[test]
    fn an_offer() {
        let (mut client, mut model) = with_bot(&[("Other.mkv", 0, true), ("Some Show S01E01.mkv", 0, true)]);
        client.events.clear();
        says(
            &mut client,
            &mut model,
            "\x01DCC SEND \"Some Show's S01E01.mkv\" 1203194610 45000 5000000000\x01",
        );
        // the letter s makes it another name: the oldest packet
        let first = model.bot((0, 0, 0)).packets[0].common.guid;
        assert_eq!(only_start(&mut client).packet, first);
        says(
            &mut client,
            &mut model,
            "\x01DCC SEND \"Some Show S01E01.mkv\" 1203194610 45000 5000000000\x01",
        );
        let packet = &model.bot((0, 0, 0)).packets[1];
        assert_eq!(packet.real_name.as_deref(), Some("Some_Show_S01E01.mkv"));
        assert_eq!(packet.real_size, 5_000_000_000);
        let start = Start {
            bot: model.bot_id((0, 0, 0)),
            packet: packet.common.guid,
            name: "Some_Show_S01E01.mkv".into(),
            size: 5_000_000_000,
            address: "71.183.74.242:45000".parse().unwrap(),
            position: 0,
            resume: false,
            passive: None,
        };
        assert_eq!(only_start(&mut client), start);
    }

    /// Up to twice what the bot announced and 100 MB more: bots round, and some are wrong.
    #[test]
    fn an_offer_of_far_more_than_announced() {
        let mb = space::MB as i64;
        for (announced, offered, is_taken) in [
            (0, 5000 * mb, true),
            (1, 100 * mb + 2, true),
            (1, 100 * mb + 3, false),
            (700 * mb, 1500 * mb, true),
            (700 * mb, 1500 * mb + 1, false),
            (700 * mb, 1, true),
            (i64::MAX, i64::MAX, true),
        ] {
            let (mut client, mut model) = with_bot(&[("a.mkv", announced, true)]);
            let offer = format!("\x01DCC SEND a.mkv 1203194610 45000 {offered}\x01");
            says(&mut client, &mut model, &offer);
            assert_eq!(wanted(&model), [is_taken], "{announced} {offered}");
            if is_taken {
                assert_eq!(only_start(&mut client).size, offered as u64);
                continue;
            }
            assert_eq!(model.bot((0, 0, 0)).packets[0].real_size, 0);
            assert!(matches!(client.events[..], [Event::Disabled(_, Some(_))]));
        }
    }

    /// It is no answer to what XG asked for.
    #[tokio::test(start_paused = true)]
    async fn an_offer_of_another_file_of_far_more() {
        let (mut client, mut model) = with_bot(&[("a.mkv", 1000, true)]);
        sent(&mut client);
        let offer = "\x01DCC SEND other.avi 1203194610 45000 5000000000\x01";
        says(&mut client, &mut model, offer);
        assert_eq!(sent(&mut client), ["PRIVMSG bot :XDCC CANCEL"]);
        assert!(client.events.is_empty() && wanted(&model) == [true]);
        // the right one can still come, or XG asks again
        says(&mut client, &mut model, "\x01DCC SEND a.mkv 1203194610 45000 1000\x01");
        assert_eq!(only_start(&mut client).size, 1000);
        tokio::time::advance(BOT_WAIT + Duration::from_secs(1)).await;
        client.tick(&mut model);
        assert_eq!(sent(&mut client), [format!("{SEND} 1")]);
        // three in a row are enough, since the user wants it
        says(&mut client, &mut model, offer);
        let (bot, packet) = (place(&model), model.bot((0, 0, 0)).packets[0].common.guid);
        client.enabled(&mut model, bot, packet);
        for is_wanted in [true, true, false] {
            says(&mut client, &mut model, offer);
            assert_eq!(wanted(&model), [is_wanted]);
        }
        assert!(matches!(client.events[..], [Event::Disabled(_, Some(_))]));
    }

    /// The bot is asked again after four minutes, so an older resume is over.
    #[tokio::test(start_paused = true)]
    async fn a_resume_accepted_too_late() {
        for (seconds, starts) in [(239, 1), (241, 0)] {
            let (mut client, mut model) = with_bot(&[("a.mkv", 5_000_000, true)]);
            part(&mut model, "a.mkv", 5_000_000, 2_000_000);
            let offer = "\x01DCC SEND a.mkv 1203194610 45004 5000000\x01";
            says(&mut client, &mut model, offer);
            tokio::time::advance(Duration::from_secs(seconds)).await;
            says(&mut client, &mut model, "\x01DCC ACCEPT a.mkv 45004 1488000\x01");
            assert_eq!(client.events.len(), starts, "{seconds}");
            assert_eq!(wanted(&model), [true]);
        }
    }

    #[test]
    fn an_old_offer_is_cancelled() {
        let (mut client, mut model) = with_bot(&[("Old.Show.mkv", 1, false), ("New.Show.mkv", 1, true)]);
        sent(&mut client);
        says(
            &mut client,
            &mut model,
            "\x01DCC SEND Old.Show.mkv 1203194610 45000 1000\x01",
        );
        assert_eq!(sent(&mut client), ["PRIVMSG bot :XDCC CANCEL"]);
        assert!(client.events.is_empty());
        assert_eq!(wanted(&model), [false, true]);
    }

    #[test]
    fn a_part_of_another_bot_is_resumed() {
        let (mut client, mut model) = with_bot(&[("Listed", 1, true)]);
        part(&mut model, "Other.File.S01E02.mkv", 5_000_000, 2_000_000);
        sent(&mut client);
        let offer = "\x01DCC SEND Other.File.S01E02.mkv 1203194610 45004 5000000\x01";
        says(&mut client, &mut model, offer);
        let resume = "PRIVMSG bot :\x01DCC RESUME Other.File.S01E02.mkv 45004 1488000\x01";
        assert_eq!(sent(&mut client), [resume]);
        assert!(client.events.is_empty());
        says(
            &mut client,
            &mut model,
            "\x01DCC ACCEPT Other.File.S01E02.mkv 45005 1488000\x01",
        );
        let start = only_start(&mut client);
        assert_eq!(
            (start.position, start.resume, start.address.port()),
            (1_488_000, true, 45005)
        );
        // said once more
        says(
            &mut client,
            &mut model,
            "\x01DCC ACCEPT Other.File.S01E02.mkv 45005 1488000\x01",
        );
        assert!(client.events.is_empty());
        // more or less to compare
        for position in [0, 1_897_600] {
            says(&mut client, &mut model, offer);
            let accept = format!("\x01DCC ACCEPT Other.File.S01E02.mkv 45005 {position}\x01");
            says(&mut client, &mut model, &accept);
            assert_eq!(only_start(&mut client).position, position);
        }
        // next to nothing, or a gap in the file
        for position in ["1897601", "-1", "x"] {
            says(&mut client, &mut model, offer);
            says(
                &mut client,
                &mut model,
                &format!("\x01DCC ACCEPT Other.File.S01E02.mkv 45005 {position}\x01"),
            );
            assert_eq!(wanted(&model), [false], "{position}");
            client.events.clear();
            model.bot_mut((0, 0, 0)).packets[0].common.enable(true);
        }
        // another bot sends it now
        model.files[0].common.connected = true;
        says(&mut client, &mut model, offer);
        assert_eq!(wanted(&model), [false]);
        assert!(matches!(client.events[..], [Event::Disabled(_, None)]));
    }

    #[test]
    fn a_file_that_is_being_moved_is_asked_for_after_that() {
        for sender in [None, Some(Uuid::new_v4())] {
            let (mut client, mut model) = with_bot(&[("Some.File.S01E01.mkv", 2000, true)]);
            sent(&mut client);
            (client.requests.bots, client.requests.names) = Default::default();
            part(&mut model, "Some.File.S01E01.mkv", 2000, 2000);
            (model.files[0].common.connected, model.files[0].packet) = (true, sender);
            let (_, channel, bot) = model.bot_id((0, 0, 0));
            let place = (channel, bot);
            client.request(&mut model, place);
            // one that another bot sends is given up
            assert_eq!(wanted(&model), [sender.is_none()]);
            assert_eq!(client.requests.bots.len(), usize::from(sender.is_none()));
            assert_eq!(sent(&mut client).len(), 0);
        }
    }

    #[test]
    fn broken_offers_give_the_packet_up() {
        for offer in [
            "SEND",
            "SEND a.mkv notanip 45000 1000",
            "SEND a.mkv 1203194610 port 1000",
            "SEND a.mkv 1203194610 0 1000",
            "SEND a.mkv 1203194610 99999999 1000",
            "SEND a.mkv 1203194610 -1 1000",
            "SEND a.mkv 1203194610 45000 99999999999999999999",
            "SEND a.mkv 1203194610 45000 0",
            "SEND a.mkv 1203194610 45000 -5",
            "SEND a.mkv 1203194610 45000",
            "SEND \"a b.mkv 1203194610 45000 1000",
            "ACCEPT",
            "ACCEPT a.mkv 45000 notanumber",
            // the user's network
            "SEND a.mkv 2130706433 6379 1000",
            "SEND a.mkv 192.168.1.1 80 1000",
            "SEND a.mkv ::ffff:10.0.0.1 80 1000",
            "SEND a.mkv 0 80 1000",
        ] {
            let (mut client, mut model) = with_bot(&[("a.mkv", 1, true)]);
            says(&mut client, &mut model, &format!("\x01DCC {offer}\x01"));
            assert_eq!(wanted(&model), [false], "{offer}");
            assert!(matches!(client.events[..], [Event::Disabled(_, Some(_))]), "{offer}");
        }
    }

    #[test]
    fn offers_that_change_nothing() {
        let (mut client, mut model) = with_bot(&[("a.mkv", 1, true)]);
        sent(&mut client);
        for line in [
            ":bot!b@lab PRIVMSG me :\x01DCC TSEND a.mkv 1203194610 45000 1000\x01",
            ":bot!b@lab PRIVMSG me :\x01DCC SSEND a.mkv 1203194610 45000 1000\x01",
            ":bot!b@lab PRIVMSG me :\x01DCC CHAT chat 1203194610 45000\x01",
            // somebody else
            ":eve!e@lab PRIVMSG me :\x01DCC SEND a.mkv 1203194610 45000 1000\x01",
            ":eve!e@lab PRIVMSG me :\x01DCC SEND list.txt 1203194610 45000 1000\x01",
        ] {
            client.line(&mut model, line);
            assert!(client.events.is_empty(), "{line}");
        }
        model.bot_mut((0, 0, 0)).packets[0].common.enable(false);
        says(
            &mut client,
            &mut model,
            "\x01DCC SEND other.mkv 1203194610 45000 1000\x01",
        );
        assert!(client.events.is_empty() && sent(&mut client).is_empty());
    }

    #[test]
    #[ignore = "measures"]
    fn how_fast_an_offer_is_read() {
        for (what, name, offered) in [
            ("releases", "Some.Show.S01E01.iTALiAN.1080p.WEB.H264-", "Other.File.mkv"),
            ("the same end", "", "Other.Show.iTALiAN.1080p.WEB.H264-LAB.mkv"),
        ] {
            let (mut client, mut model) = with_bot(&[("a.mkv", 1, false)]);
            let bot = model.bot_mut((0, 0, 0));
            for id in 2..=100_000 {
                let name = match name {
                    "" => format!("{id}.Show.iTALiAN.1080p.WEB.H264-LAB.mkv"),
                    _ => format!("{name}LAB{id}.mkv"),
                };
                bot.packets.push(crate::downloads::tests::a_packet(&name));
            }
            let started = std::time::Instant::now();
            for _ in 0..20 {
                let offer = format!("\x01DCC SEND {offered} 1203194610 45000 1000\x01");
                says(&mut client, &mut model, &offer);
            }
            println!("{what}: {:.2} ms", started.elapsed().as_secs_f64() * 1000.0 / 20.0);
        }
    }

    #[test]
    fn commands_for_a_download_are_never_left_out() {
        let (mut client, mut model) = with_bot(&[("a.mkv", 2_000_000, true), ("old.mkv", 1, false)]);
        part(&mut model, "a.mkv", 2_000_000, 1_500_000);
        client.waiting.clear();
        for n in 0..crate::irc::client::MAX_WAITING {
            client.send_last(&format!("WHO {n}"));
        }
        let old = "\x01DCC SEND old.mkv 1203194610 45000 1\x01";
        for port in 45000..45010 {
            let offer = format!("\x01DCC SEND a.mkv 1203194610 {port} 2000000\x01");
            says(&mut client, &mut model, &offer);
        }
        says(&mut client, &mut model, old);
        let bot = model.bot_mut((0, 0, 0));
        bot.set_state(BotState::Waiting);
        let packet = bot.packets[0].common.guid;
        bot.packets[0].common.enable(false);
        let bot = place(&model);
        client.disabled(&mut model, bot, packet);
        let sent: Vec<_> = client.waiting.drain(..).collect();
        assert!(sent[0].contains("DCC RESUME a.mkv 45009"), "{sent:?}");
        assert_eq!(sent[1..], ["PRIVMSG bot :XDCC CANCEL", "PRIVMSG bot :XDCC REMOVE"]);
        // XG wants nothing from it any more
        client.others.clear();
        for _ in 0..10 {
            says(&mut client, &mut model, old);
            client.line(
                &mut model,
                ":bot!b@lab NOTICE me :** All Slots Full, Denied, You already have that item queued.",
            );
        }
        assert_eq!((client.waiting.len(), client.others.len()), (0, 2));
    }

    #[tokio::test(start_paused = true)]
    async fn a_bot_names_no_wait_without_end() {
        let (mut client, mut model) = with_bot(&[("a.mkv", 1, true)]);
        client.requests.bots.clear();
        sent(&mut client);
        let line = ":bot!b@lab NOTICE me :** The Owner Has Requested That No New Connections Are Made In The Next 35791394 Minutes";
        client.line(&mut model, line);
        for (seconds, requests) in [(6 * 3600, 0), (1, 1)] {
            tokio::time::advance(Duration::from_secs(seconds)).await;
            client.tick(&mut model);
            assert_eq!(sent(&mut client).len(), requests, "{seconds}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn lists_only_when_asked() {
        let (mut client, mut model) = with_bot(&[]);
        let offer = "\x01DCC SEND LIST.TXT 1203194610 45000 1000\x01";
        client.all_asked(&mut model, 0, "bot", vec![Ask::List("XDCC SEND LIST".into())], &[]);
        client.all_asked(&mut model, 0, "bot", vec![Ask::List("XDCC SEND LIST".into())], &[]);
        says(&mut client, &mut model, offer);
        assert!(client.events.is_empty());
        tokio::time::advance(Duration::from_secs(16)).await;
        client.tick(&mut model);
        assert_eq!(sent(&mut client), ["PRIVMSG bot :XDCC SEND LIST"]);
        client.line(&mut model, &format!(":BOT!b@lab PRIVMSG me :{offer}"));
        let end = |client: &mut Client| {
            let Some(Event::List { size: 1000, end, .. }) = client.events.pop() else {
                panic!("no list")
            };
            assert!(client.events.is_empty());
            end
        };
        // nothing came of it: it can come again
        end(&mut client);
        says(&mut client, &mut model, offer);
        // XG had no time for it: also XG asks again
        end(&mut client).set(false).unwrap();
        client.all_asked(&mut model, 0, "bot", vec![Ask::List("XDCC SEND LIST".into())], &[]);
        tokio::time::advance(Duration::from_secs(16)).await;
        client.tick(&mut model);
        assert_eq!(sent(&mut client), ["PRIVMSG bot :XDCC SEND LIST"]);
        says(&mut client, &mut model, offer);
        end(&mut client).set(true).unwrap();
        // XG asked once
        says(&mut client, &mut model, offer);
        assert!(client.events.is_empty());
        // not again so soon, and not for ever
        client.all_asked(&mut model, 0, "bot", vec![Ask::List("XDCC SEND LIST".into())], &[]);
        tokio::time::advance(Duration::from_secs(3601)).await;
        says(&mut client, &mut model, offer);
        assert!(client.events.is_empty());
    }

    /// A list is taken once for each question.
    #[tokio::test(start_paused = true)]
    async fn a_list_offered_twice() {
        let (mut client, mut model) = with_bot(&[]);
        client.all_asked(&mut model, 0, "bot", vec![Ask::List("XDCC SEND LIST".into())], &[]);
        tokio::time::advance(Duration::from_secs(16)).await;
        client.tick(&mut model);
        let offer = "\x01DCC SEND LIST.TXT 1203194610 45000 1000\x01";
        says(&mut client, &mut model, offer);
        says(&mut client, &mut model, offer);
        let [Event::List { end, .. }, Event::List { .. }] = &client.events[..] else {
            panic!("{:?}", client.events)
        };
        end.set(true).unwrap();
        client.events.clear();
        says(&mut client, &mut model, offer);
        assert!(client.events.is_empty());
    }

    #[test]
    fn the_search_knows_the_name_of_an_offer() {
        let (mut client, mut model) = with_bot(&[("Old.Name.mkv", 1000, true)]);
        says(
            &mut client,
            &mut model,
            "\x01DCC SEND Fresh.Title.mkv 1203194610 45000 1000\x01",
        );
        let app = app_of(model);
        assert_eq!(typed(&app, "fresh", (0, 9)).0, 1);
        assert_eq!(typed(&app, "old", (0, 9)).0, 0);
    }

    #[test]
    fn a_packet_that_the_bot_gave_another_name() {
        let (mut client, mut model) = with_bot(&[("Old.Name.mkv", 1 << 20, true)]);
        client.line(&mut model, ":bot!b@lab PRIVMSG #one :#1   5x [ 1M] New.Name.mkv");
        assert_eq!(model.bot((0, 0, 0)).packets[0].common.name(), "New.Name.mkv");
        let [Event::Disabled(_, Some(record))] = &client.events[..] else {
            panic!("{:?}", client.events)
        };
        assert_eq!(record.name.as_deref(), Some("Old.Name.mkv"));
        assert!(!record.completed);
    }

    #[test]
    fn a_packet_that_gets_another_name_while_another_bot_sends_its_file() {
        for (name, connected, failed) in [
            ("Old_Name_S01.mkv", true, false),
            ("Old_Name_S01.mkv", false, true),
            ("Old_Name_S02.mkv", true, true),
        ] {
            let (mut client, mut model) = with_bot(&[("Old.Name.S01.mkv", 1 << 20, true)]);
            part(&mut model, name, (1 << 20) + 1000, 1000);
            (model.files[0].common.connected, model.files[0].packet) = (connected, Some(Uuid::new_v4()));
            client.line(&mut model, ":bot!b@lab PRIVMSG #one :#1   5x [ 1M] New.Name.S01.mkv");
            let [Event::Disabled(_, record)] = &client.events[..] else {
                panic!("{:?}", client.events)
            };
            assert_eq!(record.is_some(), failed, "{name} {connected}");
        }
    }

    const OFFER: &str = "\x01DCC SEND a.mkv 1203194610 45000 975304559\x01";

    /// The disk has so many MB free, of so many.
    fn disk(model: &mut Model, free: u64, total: u64) {
        model.space.minimum = 100 * space::MB;
        space::check(model, space::tests::disks(&[(free, total)]), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_asked_while_paused() {
        let (mut client, mut model) = bot_with(&[("a.mkv", 0, true)]);
        disk(&mut model, 50, 9999);
        client.line(&mut model, ":s.lab 353 me = #one :+bot");
        client.tick(&mut model);
        assert!(sent(&mut client).is_empty());
        // an offer that fits is taken nevertheless
        says(&mut client, &mut model, OFFER);
        assert_eq!(sent(&mut client), ["PRIVMSG bot :XDCC CANCEL"]);
        assert!(client.events.is_empty() && wanted(&model) == [true]);
        disk(&mut model, 1100, 9999);
        says(&mut client, &mut model, OFFER);
        assert_eq!(only_start(&mut client).size, 975304559);
        assert!(sent(&mut client).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_offer_without_space_waits() {
        let (mut client, mut model) = with_bot(&[("a.mkv", 0, true), ("b.mkv", 1, true)]);
        sent(&mut client);
        disk(&mut model, 500, 9999);
        says(&mut client, &mut model, OFFER);
        assert_eq!(sent(&mut client), ["PRIVMSG bot :XDCC CANCEL"]);
        assert_eq!(model.bot((0, 0, 0)).state, BotState::Idle);
        // the bot sends the other packet meanwhile
        tokio::time::advance(BOT_WAIT + Duration::from_secs(1)).await;
        client.tick(&mut model);
        assert_eq!(sent(&mut client), [format!("{SEND} 2")]);
        assert_eq!(wanted(&model), [true, true]);

        // more than the disk
        disk(&mut model, 500, 500);
        says(&mut client, &mut model, OFFER);
        assert_eq!(sent(&mut client)[0], "PRIVMSG bot :XDCC CANCEL");
        assert_eq!(wanted(&model), [false, true]);
        let Some(Event::Disabled(_, Some(record))) = client.events.pop() else {
            panic!("no record")
        };
        let why = "The file does not fit on XG's disk: the file needs 930 MB, more than the whole disk of /tmp/ \
                   (500 MB) with 100 MB kept free (Minimum Free Space)";
        assert_eq!(record.message.as_deref(), Some(why));
        assert!(model.reasons.is_empty());
    }

    #[tokio::test]
    async fn passive_offers() {
        let (mut client, mut model) = with_bot(&[("Other File.mkv", 1, true)]);
        model.passive_dcc = true;
        sent(&mut client);
        let passive = |name: &str| {
            Some(Token {
                token: "77".into(),
                name: name.into(),
            })
        };
        says(
            &mut client,
            &mut model,
            "\x01DCC SEND \"Other File.mkv\" 1203194610 0 100 77\x01",
        );
        let start = only_start(&mut client);
        assert_eq!(start.passive, passive("\"Other File.mkv\""));
        assert_eq!(start.address, "71.183.74.242:0".parse().unwrap());
        assert!(sent(&mut client).is_empty() && !start.resume);

        let (mut client, mut model) = with_bot(&[("a.mkv", 975304559, true)]);
        model.passive_dcc = true;
        part(&mut model, "a.mkv", 975304559, 2_000_000);
        sent(&mut client);
        let position = 2_000_000 - ROLLBACK;
        says(
            &mut client,
            &mut model,
            "\x01DCC SEND a.mkv 1203194610 0 975304559 77\x01",
        );
        assert!(client.events.is_empty());
        let resume = format!("PRIVMSG bot :\x01DCC RESUME a.mkv 0 {position} 77\x01");
        assert_eq!(sent(&mut client), [resume]);
        says(
            &mut client,
            &mut model,
            &format!("\x01DCC ACCEPT a.mkv 0 {position} 77\x01"),
        );
        let start = only_start(&mut client);
        assert_eq!((start.position, start.resume), (position as u64, true));
        assert_eq!(start.passive, passive("a.mkv"));
    }

    #[tokio::test]
    async fn passive_offers_that_are_wrong() {
        for (enabled, offer) in [
            (false, "1203194610 0 100 77"),
            (true, "1203194610 0 100"),
            (true, "3232235777 0 100 77"),
            (true, "x 0 100 77"),
        ] {
            let (mut client, mut model) = with_bot(&[("a.mkv", 1, true)]);
            model.passive_dcc = enabled;
            says(&mut client, &mut model, &format!("\x01DCC SEND a.mkv {offer}\x01"));
            assert!(
                !client.events.iter().any(|event| matches!(event, Event::Start(_))),
                "{offer}"
            );
            assert_eq!(wanted(&model), [false], "{offer}");
        }
    }
}
