//! What XG makes of the server's lines and what it answers, without the network.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;
use uuid::Uuid;

use super::requests::{self, Requests};
use super::{Identity, MAX_LINE, WAIT};
use crate::downloads::Event;
use crate::events::{News, is_format, shortened};
use crate::log::{Level, log};
use crate::model::{Bot, BotState, Channel, Key, Model, NetDate, lower_name};
use crate::names;
use crate::networks::Network;
use crate::parsers::{self, Ask};

/// How long XG waits before it joins again a channel that refused it.
const JOIN_SHORT: Duration = Duration::from_secs(300);
const JOIN_MEDIUM: Duration = Duration::from_secs(1800);
const JOIN_LONG: Duration = Duration::from_secs(3600);
const LIST_AGAIN: Duration = Duration::from_secs(3600);
const IDENTIFY_AGAIN: Duration = Duration::from_secs(5);
/// What others can make XG send waits in a queue of this length at most, the rest is left out. Half of it
/// is only for the questions about the channels that XG joins.
pub const MAX_WAITING: usize = 2000;
/// How many channels XG joins in an hour because others ask for it: for one of them, and for all. It is also
/// in no more than so many. The bots that XG wants a packet from have as many of their own:
/// a channel that they name counts once, and XG tries it as often as one of them may name others.
const JOINS_OF_ONE: usize = 5;
const JOINS_OF_ALL: usize = 20;
const JOINS_TIME: Duration = Duration::from_secs(3600);
/// After a kick XG waits a second, then four times as long after each one that follows within the hour.
const KICK_LONGEST: Duration = Duration::from_secs(600);
const KICKS_TIME: Duration = Duration::from_secs(3600);
/// How many lines for NickServ wait at most.
const NICKSERV_LINES: usize = 5;
/// How often XG comes back to a channel that the user did not add.
const KICKS_OF_OTHERS: u32 = 3;
/// What XG remembers of a connection: the nicks of all channels, the channels, and how long the names may be.
const MAX_USERS: usize = 200_000;
const MAX_NICK: usize = 100;
const MAX_CHANNELS: usize = 1000;
const MAX_CHANNEL: usize = 200;
/// How much XG keeps of why the server closes the connection.
const MAX_REASON: usize = 200;

/// The marks before a nick, and the mode of each, for a server that does not name its own.
const PREFIXES: [(char, char); 5] = [('q', '~'), ('a', '&'), ('o', '@'), ('h', '%'), ('v', '+')];

/// Somebody in a channel.
pub struct User {
    /// one bit for each of its prefixes
    pub marks: u32,
    /// the nick, unless it is in lower case
    nick: Option<Box<str>>,
}

/// A channel XG is in, with its users by their nicks in lower case.
pub struct Joined {
    pub name: String,
    lower: String,
    key: String,
    pub users: HashMap<Box<str>, User>,
}

pub struct Client {
    /// where the server is while the model stays locked, see `find()`
    pub server: usize,
    pub guid: Uuid,
    pub identity: Arc<Identity>,
    network: Option<Arc<Network>>,
    /// our nick as the server has it
    nick: String,
    /// how many of the three nicks were in use
    collisions: usize,
    pub registered: bool,
    /// why the server closes the connection, as it says
    pub error: Option<Box<str>>,
    /// the user ended the connection
    pub is_ended: bool,
    pub last_pong: Instant,
    /// mode and mark
    prefixes: Vec<(char, char)>,
    /// the modes of the two lists of exceptions, when the server has them
    exceptions: [Option<char>; 2],
    pub channels: Vec<Joined>,
    /// in lower case; XG still knows them when it is out of the channel itself
    irc_operators: HashSet<Box<str>>,
    /// goes out at once
    pub urgent: Vec<String>,
    /// goes out one by one, after the login: what XG itself, its user or a download needs
    pub waiting: VecDeque<String>,
    /// goes out when nothing else waits: what others cause
    pub others: VecDeque<String>,
    /// by the GUID of the channel
    joins: Vec<(Instant, Uuid)>,
    /// the channels to join again after a kick
    rejoins: Vec<(Instant, Joined)>,
    kicks: Vec<Kicks>,
    asked_joins: Vec<AskedJoin>,
    /// the last channels that each bot named when XG wanted a packet from it, by its GUID and in lower case
    named: Vec<(Uuid, String)>,
    messages: Vec<(Instant, Uuid)>,
    lists: Vec<List>,
    /// until when a user is not asked for the same list again
    pub lists_asked: Vec<(Instant, Box<str>, String)>,
    versions: VecDeque<String>,
    last_version: Instant,
    last_identify: Option<Instant>,
    pub requests: Requests,
    /// the server is in the user's own network
    pub is_local: bool,
    /// what the downloads have to do
    pub events: Vec<Event>,
    pub news: Vec<News>,
}

/// Why XG joins a channel that somebody asked for.
#[derive(Clone, Copy, PartialEq)]
enum Joins {
    /// it is one of the user's
    Ours,
    /// a bot names it that XG wants a packet from
    Wanted,
    Other,
}

struct AskedJoin {
    at: Instant,
    /// the nick in lower case, or the GUID of a bot that XG wants a packet from
    who: String,
    /// the channel
    lower: String,
    kind: Joins,
    /// false when it was counted before
    counts: bool,
}

/// How often XG was kicked from a channel, by its name in lower case.
struct Kicks {
    lower: String,
    /// the server may not have said it again yet when the next kick comes
    key: String,
    count: u32,
    last: Instant,
}

/// The lists that XG is going to ask a bot for.
struct List {
    user: Box<str>,
    commands: VecDeque<String>,
    wait_until: Instant,
}

/// A line of the server. The first word is the command, what follows the first ` :` is also the text.
struct Line<'a> {
    source: &'a str,
    words: Vec<&'a str>,
    text: Option<&'a str>,
}

impl<'a> Line<'a> {
    fn parse(line: &'a str) -> Line<'a> {
        let (source, rest) = match line.strip_prefix(':') {
            Some(line) => line.split_once(' ').unwrap_or((line, "")),
            None => ("", line),
        };
        Line {
            source,
            words: rest.split(' ').collect(),
            text: rest.split_once(" :").map(|(_, text)| text),
        }
    }

    /// Without the colon that a last word may have.
    fn word(&self, at: usize) -> &'a str {
        let word = self.words.get(at).copied().unwrap_or("");
        word.strip_prefix(':').unwrap_or(word)
    }

    fn after(&self, at: usize) -> &[&'a str] {
        self.words.get(at..).unwrap_or_default()
    }

    /// Empty for a server.
    fn nick(&self) -> &'a str {
        match self.source.split_once(['!', '@']) {
            Some((nick, _)) => nick,
            None if self.source.contains('.') => "",
            None => self.source,
        }
    }
}

impl Client {
    pub(super) fn new(server: Uuid, identity: Arc<Identity>, network: Option<Arc<Network>>) -> Client {
        Client {
            server: 0,
            guid: server,
            nick: identity.nick.replace(' ', ""),
            identity,
            network,
            collisions: 0,
            registered: false,
            error: None,
            is_ended: false,
            last_pong: Instant::now(),
            prefixes: PREFIXES.into(),
            exceptions: [None; 2],
            channels: Vec::new(),
            irc_operators: HashSet::new(),
            urgent: Vec::new(),
            waiting: VecDeque::new(),
            others: VecDeque::new(),
            joins: Vec::new(),
            rejoins: Vec::new(),
            kicks: Vec::new(),
            asked_joins: Vec::new(),
            named: Vec::new(),
            messages: Vec::new(),
            lists: Vec::new(),
            lists_asked: Vec::new(),
            versions: VecDeque::new(),
            last_version: Instant::now(),
            last_identify: None,
            requests: Requests::default(),
            is_local: false,
            events: Vec::new(),
            news: Vec::new(),
        }
    }

    /// Looks where the server is now: before anything else once the model is locked. False when it is removed.
    pub fn find(&mut self, model: &Model) -> bool {
        let found = model.find_server(self.guid);
        self.server = found.unwrap_or_default();
        found.is_some()
    }

    pub fn tell(&mut self, news: News) {
        self.news.push(news);
    }

    /// Tells what happened to a channel.
    fn tell_of(&mut self, model: &Model, kind: &'static str, c: usize, why: Option<&str>) {
        let server = &model.servers[self.server];
        self.tell(News::of(kind, &server.channels[c].common, Some(&server.common), why));
    }

    /// Puts a line of XG's own into the queue.
    pub fn send(&mut self, line: &str) {
        self.waiting.push_back(one_line(line));
    }

    /// The same after a message of somebody else, unless it waits already.
    pub fn answer(&mut self, line: &str) {
        if line.len() <= MAX_LINE && !self.waiting.iter().any(|waiting| waiting == line) {
            self.send(line);
        }
    }

    /// Puts a line that only others need behind all of XG's own, unless it waits already.
    pub fn send_last(&mut self, line: &str) {
        self.send_last_of(line, MAX_WAITING / 2);
    }

    fn send_last_of(&mut self, line: &str, most: usize) {
        if self.others.len() < most && line.len() <= MAX_LINE && !self.others.iter().any(|waiting| waiting == line) {
            self.others.push_back(one_line(line));
        }
    }

    /// `answer()` for a bot that XG wants something from, `send_last()` for another.
    pub fn answer_bot(&mut self, is_wanted: bool, line: &str) {
        if is_wanted {
            self.answer(line);
        } else {
            self.send_last(line);
        }
    }

    pub fn has_lines(&self) -> bool {
        !self.waiting.is_empty() || !self.others.is_empty()
    }

    /// The next line to send.
    pub fn next_line(&mut self) -> Option<String> {
        self.waiting.pop_front().or_else(|| self.others.pop_front())
    }

    /// Whether the user added the channel, and has it switched on.
    fn is_ours(&self, model: &Model, name: &str) -> bool {
        let c = self.channel(model, name);
        c.is_some_and(|c| model.servers[self.server].channels[c].common.enabled)
    }

    /// Joins the channels of a list with commas that somebody asks XG to join, and returns them. The
    /// limits are not for those of the user.
    fn join_asked(&mut self, model: &Model, nick: &str, list: &str) -> String {
        let now = Instant::now();
        self.asked_joins.retain(|asked| asked.at.elapsed() < JOINS_TIME);
        let channels = model.servers[self.server].channels.iter();
        let mut bots = channels.filter_map(|c| c.bot(nick).map(|b| &c.bots[b]));
        // it is the same bot with another nick
        let wanted = bots.find(|bot| bot.is_wanted()).map(|bot| bot.common.guid);
        let kind = if wanted.is_some() { Joins::Wanted } else { Joins::Other };
        let who = wanted.map_or_else(|| nick.to_lowercase(), |bot| bot.to_string());
        let mut others = self.channels.iter().filter(|c| !self.is_ours(model, &c.name)).count();
        let (mut first, mut last) = (Vec::new(), Vec::new());
        for name in list.split(',').filter(|name| is_channel(name)).take(JOINS_OF_ALL) {
            let lower = name.to_lowercase();
            let kind = if self.is_ours(model, name) { Joins::Ours } else { kind };
            if let (Some(bot), Joins::Wanted) = (wanted, kind) {
                self.named_by(bot, &lower);
            }
            let mut before = self.asked_joins.iter();
            // one that waits behind the questions is asked for again when a download needs it
            let is_asked = before.any(|asked| {
                asked.lower == lower
                    && asked.at.elapsed() < WAIT
                    && (asked.kind != Joins::Other || kind == Joins::Other)
            });
            if is_asked || self.joined_at(name).is_some() {
                continue;
            }
            let mut counts = false;
            if kind != Joins::Ours {
                let count = |is: &dyn Fn(&AskedJoin) -> bool| self.asked_joins.iter().filter(|asked| is(asked)).count();
                let tries = count(&|asked| asked.kind == Joins::Wanted && asked.lower == lower);
                counts = kind == Joins::Other
                    || count(&|asked| asked.kind == Joins::Wanted && asked.lower == lower && asked.counts) == 0;
                let of_one = count(&|asked| asked.counts && asked.who == who);
                let of_kind = count(&|asked| asked.counts && asked.kind == kind);
                if counts && (of_one >= JOINS_OF_ONE || of_kind >= JOINS_OF_ALL) || tries >= JOINS_OF_ONE {
                    continue;
                }
                // some are left for the bots that XG wants a packet from
                let most = if kind == Joins::Wanted { 2 } else { 1 } * JOINS_OF_ALL;
                while others >= most && kind == Joins::Wanted && self.leave_oldest(model) {
                    others -= 1;
                }
                if others >= most {
                    continue;
                }
                others += 1;
            }
            self.asked_joins.push(AskedJoin {
                at: now,
                who: who.clone(),
                lower,
                kind,
                counts,
            });
            if kind == Joins::Other {
                last.push(name);
            } else {
                first.push(name);
            }
        }
        if !first.is_empty() {
            self.answer(&format!("JOIN {}", first.join(",")));
        }
        if !last.is_empty() {
            self.send_last(&format!("JOIN {}", last.join(",")));
        }
        first.extend(last);
        first.join(",")
    }

    fn named_by(&mut self, bot: Uuid, channel: &str) {
        self.named.retain(|(other, name)| *other != bot || name != channel);
        self.named.push((bot, channel.into()));
        if self.named.iter().filter(|(other, _)| *other == bot).count() > JOINS_OF_ONE {
            let oldest = self.named.iter().position(|(other, _)| *other == bot);
            oldest.map(|at| self.named.remove(at));
        }
    }

    /// The channels that the bots need that XG wants a packet from, by their names in lower case: for each bot
    /// the last ones it named, then those it is in, `JOINS_OF_ONE` in all. The user's do not count.
    fn needed(&self, model: &Model) -> HashSet<&str> {
        let bots = || model.servers[self.server].channels.iter().flat_map(|c| &c.bots);
        // a bot is there once for each of the user's channels
        let mut wanted: HashMap<String, Vec<Uuid>> = HashMap::new();
        for bot in bots().filter(|bot| bot.is_wanted()) {
            wanted.entry(bot.common.name().to_lowercase()).or_default();
        }
        for bot in bots() {
            if let Some(guids) = wanted.get_mut(&bot.common.name().to_lowercase()) {
                guids.push(bot.common.guid);
            }
        }
        let others = self
            .channels
            .iter()
            .filter(|channel| !self.is_ours(model, &channel.name));
        let others: Vec<_> = others.collect();
        let mut needed = HashSet::new();
        for (nick, guids) in &wanted {
            let is_named = |channel: &&&Joined| {
                let mut named = self.named.iter();
                named.any(|(bot, name)| guids.contains(bot) && *name == channel.lower)
            };
            let is_there = |channel: &&&Joined| channel.users.contains_key(nick.as_str()) && !is_named(channel);
            let channels = others.iter().rev().filter(is_named);
            let channels = channels.chain(others.iter().rev().filter(is_there));
            needed.extend(channels.take(JOINS_OF_ONE).map(|channel| channel.lower.as_str()));
        }
        needed
    }

    /// Leaves the channel that XG is in for the longest time, of those that neither the user nor a bot needs that
    /// XG wants a packet from. False when there is none.
    fn leave_oldest(&mut self, model: &Model) -> bool {
        let needed = self.needed(model);
        let is_needed =
            |channel: &Joined| needed.contains(channel.lower.as_str()) || self.is_ours(model, &channel.name);
        let Some(oldest) = self.channels.iter().find(|channel| !is_needed(channel)) else {
            return false;
        };
        let name = oldest.name.clone();
        log(Level::Info, "IrcConnection", &format!("PartChannel({name})"));
        self.part(&name);
        true
    }

    fn send_now(&mut self, line: &str) {
        self.urgent.push(one_line(line));
    }

    pub fn ping(&mut self, host: &str) {
        self.send_now(&format!("PING {host}"));
    }

    /// The connection is there: who we are, and the channels to join after the login.
    pub fn connected(&mut self, model: &mut Model) {
        let server = &model.servers[self.server];
        log(Level::Info, "XdccClient", &format!("connected {server}"));
        self.send_now(&format!("NICK {}", self.nick));
        self.send_now(&format!("USER {} 0 * :{}", self.nick, self.identity.nick));
        let channels: Vec<_> = server.channels.iter().filter(|c| c.common.enabled).collect();
        if !channels.is_empty() {
            let names: Vec<_> = channels.iter().map(|c| c.common.name()).collect();
            self.send(&format!("JOIN {}", names.join(",")));
        }
    }

    /// The server let XG in: only now it counts as connected.
    fn welcomed(&mut self, model: &mut Model) {
        (self.registered, self.error) = (true, None);
        let server = &mut model.servers[self.server];
        server.error = None;
        server.common.connect();
        let news = News::of("serverConnected", &server.common, None, None);
        self.news.push(news);
        model.touch(Key::Server(self.server));
    }

    pub fn line(&mut self, model: &mut Model, line: &str) {
        let line = Line::parse(line);
        let nick = line.nick();
        match line.words[0] {
            // the first character goes, colon or not
            "PING" if line.source.is_empty() => {
                let token: String = line.words.get(1).unwrap_or(&"").chars().skip(1).collect();
                self.send_now(&format!("PONG {token}"));
            }
            "PONG" => self.last_pong = Instant::now(),
            // the last one counts
            "ERROR" | "465" => {
                let words = line.words[1..].join(" ");
                self.error = reason(line.text.unwrap_or(&words)).or(self.error.take());
            }
            _ if line.source.is_empty() || nick.len() > MAX_NICK => {}
            "001" => {
                if !self.registered {
                    self.welcomed(model);
                }
                self.nick = line.word(1).into();
                if self.collisions > 0 {
                    let (own, server) = (&self.identity.nick, &model.servers[self.server]);
                    let nick: String = self.nick.chars().take(MAX_NICK).collect();
                    let message = format!("nick {own} is in use on {server}, XG is {nick} there");
                    log(Level::Warn, "XdccClient", &message);
                }
            }
            "005" => self.supported(line.after(2)),
            "324" => self.mode(model, nick, line.word(2), line.word(3), line.after(4)),
            "331" => self.topic(model, line.word(2), ""),
            "332" => self.topic(model, line.word(2), line.text.unwrap_or("")),
            "352" => self.who(line.word(6), line.word(7)),
            "353" => self.names(model, line.word(3), line.text.unwrap_or(line.word(4))),
            "433" => self.nick_in_use(),
            "JOIN" => self.joined(model, nick, line.word(1)),
            "PART" => self.parted(model, nick, line.word(1)),
            "KICK" => self.kicked(model, line.word(1), line.word(2), line.text.unwrap_or("")),
            "QUIT" => self.quit(model, nick),
            "NICK" => self.renamed(model, nick, line.word(1)),
            "MODE" if !self.is_me(line.word(1)) => {
                self.mode(model, nick, line.word(1), line.word(2), line.after(3));
            }
            "TOPIC" => {
                if let Some(text) = line.text {
                    self.topic(model, line.word(1), text);
                }
            }
            "INVITE" => drop(self.join_asked(model, nick, line.word(2))),
            "PRIVMSG" | "NOTICE" => self.message(model, &line),
            code => self.refused(model, code, line.word(2)),
        }
    }

    /// Every few seconds: what has waited long enough.
    pub fn tick(&mut self, model: &mut Model) {
        let is = |guid| move |channel: &&Channel| channel.common.guid == guid;
        for guid in due(&mut self.messages) {
            let Some(channel) = model.servers[self.server].channels.iter().find(is(guid)) else {
                continue;
            };
            let (name, message) = (channel.common.name(), channel.message_after_connect.as_deref());
            match message.filter(|message| !message.trim().is_empty()) {
                None => {}
                // a line break would start a command of its own
                Some(message) if message.contains(char::is_control) => {
                    let message =
                        format!("TriggerChannelMessageRun({name}) not sent: the message has control characters");
                    log(Level::Warn, "IrcConnection", &message);
                }
                Some(message) => self.send(&format!("PRIVMSG {name} :{message}")),
            }
        }
        for guid in due(&mut self.joins) {
            if let Some(channel) = model.servers[self.server].channels.iter().find(is(guid)) {
                self.send(&format!("JOIN {}", channel.common.name()));
            }
        }
        self.ask_due(model);
        self.ask_for_lists();
        let asked = self
            .network
            .as_ref()
            .and_then(|network| network.tick(|channel| self.users(channel)));
        if let Some((bot, text)) = asked {
            self.send(&format!("PRIVMSG {bot} :{text}"));
        }
        if self.last_version.elapsed() > WAIT
            && let Some(nick) = self.versions.pop_front()
        {
            self.last_version = Instant::now();
            log(Level::Info, "IrcConnection", &format!("AskForVersion({nick})"));
            self.send_last(&format!("PRIVMSG {nick} :\x01VERSION\x01"));
        }
    }

    fn is_me(&self, nick: &str) -> bool {
        self.nick.eq_ignore_ascii_case(nick)
    }

    fn joined_at(&self, channel: &str) -> Option<usize> {
        let channel = channel.to_lowercase();
        self.channels.iter().position(|c| c.lower == channel)
    }

    fn channel(&self, model: &Model, name: &str) -> Option<usize> {
        model.servers[self.server].channel(name)
    }

    /// The bits of the marks before a nick, and the nick.
    fn marks<'a>(&self, marked: &'a str) -> (u32, &'a str) {
        let (mut bits, mut nick) = (0, marked);
        while let Some(first) = nick.chars().next()
            && let Some(bit) = self.prefixes.iter().position(|(_, mark)| *mark == first)
        {
            bits |= 1 << bit;
            nick = &nick[first.len_utf8()..];
        }
        (bits, nick)
    }

    fn bit(&self, mode: char) -> u32 {
        let bit = self.prefixes.iter().position(|(letter, _)| *letter == mode);
        bit.map_or(0, |bit| 1 << bit)
    }

    /// Adds a nick to a channel XG is in, or gives it other marks.
    fn remember(&mut self, at: usize, nick: &str, marks: u32) {
        let count: usize = self.channels.iter().map(|c| c.users.len()).sum();
        let lower: Box<str> = nick.to_lowercase().into();
        if nick.len() <= MAX_NICK && count < MAX_USERS || self.channels[at].users.contains_key(&lower) {
            let nick = (*nick != *lower).then(|| nick.into());
            self.channels[at].users.insert(lower, User { marks, nick });
        }
    }

    /// Whether a nick is in a channel.
    pub fn sees(&self, channel: &str, nick: &str) -> bool {
        let at = self.joined_at(channel);
        at.is_some_and(|at| self.channels[at].users.contains_key(nick.to_lowercase().as_str()))
    }

    /// The nicks in a channel.
    pub fn users(&self, channel: &str) -> Vec<String> {
        let users = self.joined_at(channel).map(|at| &self.channels[at].users);
        let nicks = users
            .into_iter()
            .flatten()
            .map(|(lower, user)| user.nick.as_ref().unwrap_or(lower));
        nicks.map(|nick| nick.to_string()).collect()
    }

    /// 005: what the server can do.
    fn supported(&mut self, words: &[&str]) {
        for word in words.iter().take_while(|word| !word.starts_with(':')) {
            let (name, value) = word.split_once('=').unwrap_or((word, ""));
            // the letter of a list, the usual one when the server names none
            let one = |usual| {
                if word.contains('=') {
                    value.parse().ok()
                } else {
                    Some(usual)
                }
            };
            match name {
                "EXCEPTS" => self.exceptions[0] = one('e'),
                "INVEX" => self.exceptions[1] = one('I'),
                "PREFIX" => {
                    if value.is_empty() {
                        self.prefixes.clear();
                    } else if let Some((modes, marks)) = value.strip_prefix('(').and_then(|v| v.split_once(')'))
                        && modes.chars().count() == marks.chars().count()
                    {
                        // one bit for each
                        self.prefixes = modes.chars().zip(marks.chars()).take(32).collect();
                    }
                }
                _ => {}
            }
        }
    }

    fn nick_in_use(&mut self) {
        self.collisions += 1;
        let nick = if self.collisions < 3 {
            format!("{}{}", self.identity.nick, "_".repeat(self.collisions))
        } else {
            let length = self.nick.chars().count();
            let start: String = self.nick.chars().take(length.saturating_sub(1).min(5)).collect();
            format!("{start}{}", Uuid::new_v4().as_u128() % 999)
        };
        self.send_now(&format!("NICK {nick}"));
    }

    fn joined(&mut self, model: &mut Model, nick: &str, name: &str) {
        let (_, nick) = self.marks(nick);
        if nick.is_empty() || !is_channel(name) {
            return;
        }
        if self.is_me(nick) {
            if self.joined_at(name).is_none() && self.channels.len() < MAX_CHANNELS {
                let lower = name.to_lowercase();
                let kicks = self.kicks.iter().find(|kicks| kicks.lower == lower);
                self.channels.push(Joined {
                    name: name.into(),
                    key: kicks.map(|kicks| kicks.key.clone()).unwrap_or_default(),
                    lower,
                    users: HashMap::new(),
                });
            }
            self.send_last_of(&format!("MODE {name}"), MAX_WAITING);
            self.send_last_of(&format!("WHO {name}"), MAX_WAITING);
            for list in self.exceptions.into_iter().flatten() {
                self.send_last_of(&format!("MODE {name} +{list}"), MAX_WAITING);
            }
            self.send_last_of(&format!("MODE {name} +b"), MAX_WAITING);
        } else {
            self.send_last(&format!("WHO {nick}"));
        }
        if let Some(at) = self.joined_at(name) {
            self.remember(at, nick, 0);
        }
        let Some(c) = self.channel(model, name) else { return };
        let channel = &mut model.servers[self.server].channels[c];
        if self.is_me(nick) {
            channel.error_code = 0;
            channel.common.connect();
            let message = channel.message_after_connect.as_deref().unwrap_or("");
            let guid = channel.common.guid;
            if !message.trim().is_empty() && !self.messages.iter().any(|(_, waiting)| *waiting == guid) {
                self.messages.push((Instant::now() + WAIT, guid));
            }
            let message = format!("joined Channel|{}", channel.common.name());
            log(Level::Info, "XdccClient", &message);
            self.tell_of(model, "channelJoined", c, None);
            if let Some(network) = &self.network {
                network.joined(self.guid);
            }
        } else {
            let bot = channel.bot(nick);
            self.seen(model, c, nick, bot);
        }
        self.count_users(model, c);
    }

    /// Somebody is in a channel: a bot of it, or perhaps one that XG does not know yet.
    fn seen(&mut self, model: &mut Model, c: usize, nick: &str, bot: Option<usize>) {
        let channel = &mut model.servers[self.server].channels[c];
        if let Some(b) = bot {
            let text = format!("joined channel {}", channel.common.name());
            channel.bots[b].common.connect();
            says(&mut channel.bots[b], &text);
            if channel.bots[b].state != BotState::Active {
                channel.bots[b].set_state(BotState::Idle);
            }
            model.touch(Key::Bot(self.server, c, b));
            if model.next_packet((self.server, c, b)).is_some() {
                let (_, channel, bot) = model.bot_id((self.server, c, b));
                self.request(model, (channel, bot));
            }
        } else if channel.ask_for_version && self.versions.len() < MAX_WAITING {
            let operators = self.bit('q') | self.bit('o') | self.bit('h');
            let user = self.joined_at(channel.common.name());
            let lower = nick.to_lowercase();
            let user = user.and_then(|at| self.channels[at].users.get(lower.as_str()));
            let maybe_bot = match user {
                Some(User { marks, .. }) => {
                    marks & operators == 0 && marks & self.bit('v') != 0 && !self.irc_operators.contains(lower.as_str())
                }
                None => lower.contains("xdcc"),
            };
            if maybe_bot {
                self.versions.push_back(nick.into());
            }
        }
    }

    fn count_users(&self, model: &mut Model, c: usize) {
        let channel = &mut model.servers[self.server].channels[c];
        if let Some(at) = self.joined_at(channel.common.name()) {
            channel.user_count = self.channels[at].users.len() as i32;
        }
        model.touch(Key::Channel(self.server, c));
    }

    fn parted(&mut self, model: &mut Model, nick: &str, name: &str) {
        self.left(name, nick);
        let Some(c) = self.channel(model, name) else { return };
        if self.is_me(nick) {
            let channel = &mut model.servers[self.server].channels[c];
            channel.error_code = 0;
            let message = format!("parted Channel|{}", channel.common.name());
            log(Level::Info, "XdccClient", &message);
            model.disconnect_channel(self.server, c);
            self.tell_of(model, "channelParted", c, None);
        } else {
            self.gone(model, c, nick, &format!("parted channel {name}"));
        }
        self.count_users(model, c);
    }

    fn kicked(&mut self, model: &mut Model, name: &str, nick: &str, reason: &str) {
        if let Some(joined) = self.left(name, nick) {
            self.join_after_kick(model, joined);
        }
        let Some(c) = self.channel(model, name) else { return };
        if self.is_me(nick) {
            let channel = model.servers[self.server].channels[c].common.name();
            let message = format!("kicked from {channel} ({reason})");
            log(Level::Warn, "XdccClient", &message);
            model.disconnect_channel(self.server, c);
            self.tell_of(model, "channelKicked", c, Some(&message));
        } else {
            self.gone(model, c, nick, &format!("kicked from {name}"));
        }
        self.count_users(model, c);
    }

    fn join_after_kick(&mut self, model: &Model, mut joined: Joined) {
        let lower = joined.lower.clone();
        self.kicks.retain(|kicks| kicks.last.elapsed() < KICKS_TIME);
        let is_ours = self.is_ours(model, &joined.name);
        let found = self.kicks.iter().position(|kicks| kicks.lower == lower);
        if found.is_none() && !is_ours && self.kicks.len() >= MAX_CHANNELS {
            return;
        }
        let mut kicks = found.map_or(0, |at| self.kicks.swap_remove(at).count);
        let key = joined.key.clone();
        if kicks < KICKS_OF_OTHERS || is_ours {
            let wait = Duration::from_secs(4u64.pow(kicks.min(5))).min(KICK_LONGEST);
            self.rejoins.retain(|(_, other)| other.lower != lower);
            joined.users.clear();
            self.rejoins.push((Instant::now() + wait, joined));
            kicks += 1;
        }
        self.kicks.push(Kicks {
            lower,
            key,
            count: kicks,
            last: Instant::now(),
        });
    }

    /// When the next channel is due that XG was kicked from.
    pub fn next_rejoin(&self) -> Option<Instant> {
        let next = self.rejoins.iter().map(|(at, _)| *at).min();
        next.map(|at| at + Duration::from_millis(1))
    }

    /// Joins the channels that are due after a kick.
    pub fn rejoin(&mut self, model: &mut Model) {
        for Joined { name, key, .. } in due(&mut self.rejoins) {
            let line = format!("JOIN {name} {key}");
            if self.joined_at(&name).is_some() {
                continue;
            }
            if self.is_ours(model, &name) {
                self.send(&line);
            } else {
                self.send_last(&line);
            }
        }
    }

    /// Leaves a channel for good: a kick before the server has the line does not bring XG back.
    pub fn part(&mut self, name: &str) {
        let lower = name.to_lowercase();
        self.rejoins.retain(|(_, joined)| joined.lower != lower);
        self.channels.retain(|channel| channel.lower != lower);
        self.send(&format!("PART {name}"));
    }

    /// Takes a nick out of a channel; the channel itself when it is ours.
    fn left(&mut self, name: &str, nick: &str) -> Option<Joined> {
        let at = self.joined_at(name)?;
        if self.is_me(nick) {
            return Some(self.channels.remove(at));
        }
        let lower = nick.to_lowercase();
        self.channels[at].users.remove(lower.as_str());
        if !self.is_somewhere(&lower) {
            self.irc_operators.remove(lower.as_str());
        }
        None
    }

    fn is_somewhere(&self, lower: &str) -> bool {
        self.channels.iter().any(|c| c.users.contains_key(lower))
    }

    fn quit(&mut self, model: &mut Model, nick: &str) {
        let lower = nick.to_lowercase();
        for channel in &mut self.channels {
            channel.users.remove(lower.as_str());
        }
        self.irc_operators.remove(lower.as_str());
        // only in the first channel the bot is in
        let channels = &model.servers[self.server].channels;
        if let Some(c) = channels.iter().position(|c| c.bot(nick).is_some()) {
            self.gone(model, c, nick, "quited");
            self.count_users(model, c);
        }
    }

    /// A bot that is no longer in the channel.
    fn gone(&self, model: &mut Model, c: usize, nick: &str, text: &str) {
        let channel = &mut model.servers[self.server].channels[c];
        if let Some(b) = channel.bot(nick) {
            channel.bots[b].common.connected = false;
            says(&mut channel.bots[b], text);
            model.touch(Key::Bot(self.server, c, b));
        }
    }

    fn renamed(&mut self, model: &mut Model, old: &str, new: &str) {
        let (_, new) = self.marks(new);
        if old.is_empty() || new.is_empty() {
            return;
        }
        if new.len() > MAX_NICK {
            return self.quit(model, old);
        }
        let me = self.is_me(old);
        if me {
            self.nick = new.into();
        }
        let lower = old.to_lowercase();
        for channel in &mut self.channels {
            if let Some(User { marks, .. }) = channel.users.remove(lower.as_str()) {
                let lower = new.to_lowercase();
                let nick = (new != lower).then(|| new.into());
                channel.users.insert(lower.into(), User { marks, nick });
            }
        }
        if self.irc_operators.remove(lower.as_str()) {
            self.irc_operators.insert(new.to_lowercase().into());
        }
        if me {
            return;
        }
        // only in the first channel the bot is in
        let channels = &mut model.servers[self.server].channels;
        let found = channels
            .iter()
            .enumerate()
            .find_map(|(c, channel)| Some((c, channel.bot(old)?)));
        if let Some((c, b)) = found {
            let bot = &mut channels[c].bots[b];
            bot.common.name = Some(new.into());
            contacted(bot);
            model.touch(Key::Bot(self.server, c, b));
            let (old, new) = (format!("PRIVMSG {old} :"), format!("PRIVMSG {new} :"));
            for line in &mut self.waiting {
                if let Some(text) = line.strip_prefix(&old) {
                    *line = format!("{new}{text}");
                }
            }
        }
    }

    /// 353: who is in a channel.
    fn names(&mut self, model: &mut Model, name: &str, users: &str) {
        let (at, c) = (self.joined_at(name), self.channel(model, name));
        // of two with the same name the first one
        let bots = c.map_or(&[][..], |c| &model.servers[self.server].channels[c].bots);
        let bots = bots.iter().enumerate().rev();
        let bots: HashMap<String, usize> = bots.map(|(b, bot)| (lower_name(bot.common.name().trim()), b)).collect();
        let mut seen = HashSet::new();
        for user in users.split(' ') {
            let (marks, nick) = self.marks(user);
            if nick.is_empty() {
                continue;
            }
            if let Some(at) = at {
                self.remember(at, nick, marks);
            }
            let lower = lower_name(nick.trim());
            let bot = bots.get(&lower).copied();
            if let Some(c) = c
                && seen.insert(lower)
            {
                self.seen(model, c, nick, bot);
            }
        }
        if let Some(c) = c {
            self.count_users(model, c);
        }
    }

    /// 352: only who is an IRC operator is of use.
    fn who(&mut self, nick: &str, flags: &str) {
        let nick = nick.to_lowercase();
        if !flags.contains('*') {
            self.irc_operators.remove(nick.as_str());
        } else if self.irc_operators.len() < MAX_USERS && self.is_somewhere(&nick) {
            self.irc_operators.insert(nick.into());
        }
    }

    /// The modes of a channel, by `nick` or none when XG asked for them.
    fn mode(&mut self, model: &mut Model, nick: &str, name: &str, modes: &str, words: &[&str]) {
        let mut words = words.iter();
        let (mut add, at) = (None, self.joined_at(name));
        // set and taken back, once for each line
        let mut bans = Vec::new();
        for mode in modes.chars() {
            let bit = self.bit(mode);
            if let '+' | '-' = mode {
                add = Some(mode == '+');
            } else if bit != 0 || "oqahvbeIlk".contains(mode) {
                let word = words.next().copied().unwrap_or("");
                let Some(add) = add else { continue };
                match (mode, at) {
                    ('b', _) if bans.contains(&add) => {}
                    ('b', _) => {
                        bans.push(add);
                        self.ban(model, nick, name, add);
                    }
                    ('k', Some(at)) => self.channels[at].key = if add { word.into() } else { String::new() },
                    (_, Some(at)) if bit != 0 => {
                        let user = self.marks(word).1.to_lowercase();
                        if let Some(User { marks, .. }) = self.channels[at].users.get_mut(user.as_str()) {
                            *marks = if add { *marks | bit } else { *marks & !bit };
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// A ban is taken for one of who sets it.
    fn ban(&mut self, model: &mut Model, nick: &str, name: &str, add: bool) {
        let Some(c) = self.channel(model, name) else { return };
        let me = self.is_me(nick);
        match (add, me) {
            (true, true) => {
                let channel = model.servers[self.server].channels[c].common.name();
                log(Level::Warn, "XdccClient", &format!("banned from {channel}"));
                model.disconnect_channel(self.server, c);
                self.tell_of(model, "channelBanned", c, None);
            }
            (true, false) => self.gone(model, c, nick, &format!("banned from {name}")),
            (false, true) => {
                let channel = &mut model.servers[self.server].channels[c];
                channel.error_code = 0;
                self.join_later(channel.common.guid, WAIT);
            }
            (false, false) => return,
        }
        self.count_users(model, c);
    }

    fn topic(&self, model: &mut Model, name: &str, topic: &str) {
        if let Some(c) = self.channel(model, name) {
            model.servers[self.server].channels[c].topic = Some(names::without_irc_codes(topic).into());
            model.touch(Key::Channel(self.server, c));
        }
    }

    /// An error about a channel: XG tries again later.
    fn refused(&mut self, model: &mut Model, code: &str, name: &str) {
        let (reason, wait) = match code {
            "405" => ("ErrorTooManyChannels", JOIN_SHORT),
            "451" => ("ErrorNotRegistered", JOIN_SHORT),
            "471" => ("ErrorChannelIsFull", JOIN_SHORT),
            "477" => ("ErrorNoChannelModes", JOIN_SHORT),
            "473" => ("ErrorInviteOnlyChannel", JOIN_MEDIUM),
            "485" => ("ErrorUniqueOpPrivilegesNeeded", JOIN_MEDIUM),
            "474" => ("ErrorBannedFromChannel", JOIN_LONG),
            _ => return,
        };
        let Some(c) = self.channel(model, name) else { return };
        let channel = &mut model.servers[self.server].channels[c];
        channel.error_code = code.parse().unwrap_or_default();
        let message = format!("could not join {}: {reason}", channel.common.name());
        log(Level::Warn, "XdccClient", &message);
        self.join_later(channel.common.guid, wait);
        model.disconnect_channel(self.server, c);
        self.tell_of(model, "channelJoinFailed", c, Some(&message));
    }

    fn join_later(&mut self, channel: Uuid, wait: Duration) {
        if !self.joins.iter().any(|(_, waiting)| *waiting == channel) {
            self.joins.push((Instant::now() + wait, channel));
        }
    }

    /// PRIVMSG and NOTICE: finds the channel of the sender and hands the text on.
    fn message(&mut self, model: &mut Model, line: &Line) {
        let Some(text) = line.text else { return };
        let (nick, target) = (line.nick(), line.word(1));
        let to_channel = target.starts_with(['#', '!', '&', '+']);
        let privmsg = line.words[0] == "PRIVMSG";
        let ctcp = text.len() > 1 && text.starts_with('\x01') && text.ends_with('\x01');
        if ctcp && privmsg && text.starts_with("\x01ACTION ") {
            return;
        }
        let private = ctcp || !to_channel;
        let services = nick.eq_ignore_ascii_case("nickserv");
        let channels = &model.servers[self.server].channels;
        let c = if !private {
            // a notice to a channel means nothing
            privmsg.then(|| self.channel(model, target)).flatten()
        } else if services {
            let enabled = channels.iter().position(|c| c.common.enabled);
            enabled.or((!channels.is_empty()).then_some(0))
        } else if ctcp || !privmsg {
            let nick = nick.to_lowercase();
            let mut shared = self.channels.iter().filter(|c| c.users.contains_key(nick.as_str()));
            shared.find_map(|c| self.channel(model, &c.name))
        } else {
            None
        };
        let Some(c) = c else { return };
        if services {
            self.nickserv(model, nick, &names::without_irc_codes(text));
            return;
        }
        // who speaks is not interrupted
        if let Some(list) = self.lists.iter_mut().find(|list| *list.user == *nick) {
            list.wait_until = Instant::now() + WAIT;
        }
        if let Some(network) = &self.network {
            let text = names::without_irc_codes(text);
            if let Some((asks, before)) = network.reads(model, (self.server, c), private, nick, &text) {
                return self.all_asked(model, c, nick, asks, &before);
            }
        }
        let (asks, before) = requests::read(model, self.server, c, nick, text);
        self.all_asked(model, c, nick, asks, &before);
        self.offered(model, c, nick, text);
    }

    /// What a message asks for: to join channels, and the list of a bot. The rest is in requests.rs.
    pub fn asked(&mut self, model: &Model, c: usize, nick: &str, ask: Ask) {
        let say = |message: String| log(Level::Info, "IrcConnection", &message);
        match ask {
            Ask::Join(name) => {
                let names = self.join_asked(model, nick, &name);
                if !names.is_empty() {
                    say(format!("JoinChannel({names})"));
                }
            }
            Ask::JoinItsChannels => {
                let lower = nick.to_lowercase();
                let shared = self.channels.iter().filter(|c| c.users.contains_key(lower.as_str()));
                let names: Vec<_> = shared.map(|c| c.name.as_str()).collect();
                if !names.is_empty() {
                    let channel = &model.servers[self.server].channels[c];
                    let bot = channel.bot(nick).map(|b| &channel.bots[b]);
                    let shown = parsers::bot_name(bot.map_or(nick, |bot| bot.common.name()));
                    log(Level::Info, "XdccClient", &format!("JoinChannelsFromBot({shown})"));
                    let is_wanted = bot.is_some_and(Bot::is_wanted);
                    self.answer_bot(is_wanted, &format!("JOIN {}", names.join(",")));
                }
            }
            Ask::List(command) => {
                let now = Instant::now();
                self.lists_asked.retain(|(until, ..)| *until >= now);
                let mut before = self.lists_asked.iter();
                if let Some((until, ..)) = before.find(|(_, user, asked)| **user == *nick && *asked == command) {
                    let seconds = (*until - now).as_secs_f64();
                    return say(format!("XdccList({nick}, {command}) blocked for {seconds} seconds"));
                }
                let waiting: usize = self.lists.iter().map(|list| list.commands.len()).sum();
                if waiting + self.lists_asked.len() >= MAX_WAITING || command.len() > MAX_NICK {
                    return;
                }
                let list = self.lists.iter_mut().find(|list| *list.user == *nick);
                let what = match list {
                    None => {
                        self.lists.push(List {
                            user: nick.into(),
                            commands: [command.clone()].into(),
                            wait_until: now + WAIT,
                        });
                        "adding"
                    }
                    Some(list) if list.commands.contains(&command) => "skipping",
                    Some(list) => {
                        list.commands.push_back(command.clone());
                        "enqueuing"
                    }
                };
                say(format!("XdccList({nick}, {command}) {what}"));
            }
            _ => {}
        }
    }

    /// Asks each bot that has been quiet for a while for its next list.
    fn ask_for_lists(&mut self) {
        let now = Instant::now();
        let mut lists = std::mem::take(&mut self.lists);
        lists.retain_mut(|list| {
            if list.wait_until >= now || self.others.len() >= MAX_WAITING / 2 {
                return true;
            }
            let Some(command) = list.commands.pop_front() else {
                return false;
            };
            let user = &list.user;
            let message = format!("TriggerXdccListRun({user}, {command})");
            log(Level::Info, "IrcConnection", &message);
            self.send_last(&format!("PRIVMSG {user} :{command}"));
            self.lists_asked.push((now + LIST_AGAIN, user.clone(), command));
            list.wait_until = now + WAIT;
            if list.commands.is_empty() {
                let message = format!("TriggerXdccListRun({user}) removing entry");
                log(Level::Info, "IrcConnection", &message);
            }
            !list.commands.is_empty()
        });
        self.lists = lists;
    }

    /// Sends a line of the talk with NickServ.
    fn write_line(&mut self, line: &str) {
        let password = &self.identity.password;
        let is_command = |line: &str| line.to_lowercase().starts_with("nickserv ");
        if self.waiting.iter().filter(|line| is_command(line)).count() >= NICKSERV_LINES {
            return;
        }
        let secret = is_command(line) || !password.is_empty() && line.contains(password.as_str());
        let shown = if secret {
            "NickServ [credentials redacted]"
        } else {
            line
        };
        log(Level::Info, "IrcConnection", &format!("WriteLine({shown})"));
        self.answer(line);
    }

    fn nickserv(&mut self, model: &Model, nick: &str, text: &str) {
        let say = |level, message| log(level, "AParser", message);
        let original = text;
        // as long as the original
        let text = text.to_ascii_lowercase();
        let has = |part| text.contains(part);
        let between = |start, end| text.split_once(start).is_some_and(|(_, rest)| rest.contains(end));
        let identity = self.identity.clone();
        let Identity {
            nick: own,
            password,
            email,
            register,
        } = &*identity;
        let can_register = *register && !password.is_empty() && !email.is_empty();
        const HELD: &str = "this nick is being held for a registered user";

        if has("password incorrect") {
            say(Level::Error, "password wrong");
        } else if has("the given email address has reached it's usage limit of 1 user") || has(HELD) {
            say(Level::Error, "nick or email already used");
        }

        if has("your nick isn't registered") {
            say(Level::Info, "registering nick");
            if can_register {
                self.write_line(&format!("{nick} register {password} {email}"));
            }
        } else if between("nickname is ", "in use") {
            self.write_line(&format!("{nick} ghost {own} {password}"));
            self.write_line(&format!("{nick} recover {own} {password}"));
            self.write_line(&format!("NICK {own}"));
        } else if has("services enforcer") {
            self.write_line(&format!("{nick} recover {own} {password}"));
            self.write_line(&format!("{nick} release {own} {password}"));
            self.write_line(&format!("NICK {own}"));
        } else if has("this nickname is registered and protected") || has(HELD) || has("msg nickserv identify") {
            if password.is_empty() {
                say(Level::Error, "nick is already registered and i got no password");
            } else if self.last_identify.is_none_or(|last| last.elapsed() >= IDENTIFY_AGAIN) {
                self.last_identify = Some(Instant::now());
                // as a command, which the server hands to its services
                self.write_line(&format!("{nick} IDENTIFY {password}"));
            }
        } else if has("you must have been using this nick for at least 30 seconds to register") {
            if can_register {
                self.write_line(&format!("{nick} register {password} {email}"));
            }
        } else if has("please try again with a more obscure password") {
            say(Level::Error, "password is unsecure");
        } else if has("a passcode has been sent to") || has("this nick is awaiting an e-mail verification code") {
            say(Level::Error, "confirm email");
        } else if between("nickname ", "registered under your account") {
            say(Level::Info, "nick registered succesfully");
        } else if has("password accepted") || has("you are now identified") || has("you are now logged in") {
            say(Level::Info, "password accepted");
            for channel in &model.servers[self.server].channels {
                if channel.common.enabled {
                    let name = channel.common.name();
                    log(Level::Info, "IrcConnection", &format!("JoinChannel({name})"));
                    self.answer(&format!("JOIN {name}"));
                }
            }
        } else if between("please type ", "to complete registration") {
            let code = text.rfind(" nickserv confirm ").and_then(|at| {
                let (code, _) = original[at + " nickserv confirm ".len()..].split_once(' ')?;
                (!code.is_empty()).then_some(code)
            });
            match code {
                Some(code) => {
                    self.write_line(&format!("{nick} confirm {code}"));
                    say(Level::Info, "confirming nickserv");
                }
                None => say(Level::Error, "cant find nickserv code"),
            }
        } else if has("your password is") {
            say(Level::Info, "password accepted");
        }
    }
}

/// Up to a line break: nothing may start a second command.
fn one_line(line: &str) -> String {
    line.split(['\r', '\n', '\0']).next().unwrap_or("").into()
}

pub fn due<T>(list: &mut Vec<(Instant, T)>) -> Vec<T> {
    let now = Instant::now();
    list.extract_if(.., |(at, _)| *at < now).map(|(_, what)| what).collect()
}

/// What the bot said or did last.
fn says(bot: &mut Bot, text: &str) {
    let now = NetDate::now();
    bot.last_message = Some(text.into());
    bot.last_message_time = now;
    bot.last_contact = now;
}

/// Once a minute is enough.
fn contacted(bot: &mut Bot) {
    let now = NetDate::now();
    if now.ticks() - bot.last_contact.ticks() > 60 * 10_000_000 {
        bot.last_contact = now;
    }
}

/// Why a server closes the connection, for the log and the page. Its text is often
/// `Closing Link: nick[user@address] (why)`: the address is the user's own.
fn reason(text: &str) -> Option<Box<str>> {
    const BRACKETS: [char; 4] = ['(', ')', '[', ']'];
    let text = names::without_irc_codes(text).replace(|c: char| c.is_control() || is_format(c), "");
    let link = text.split_at_checked("Closing Link:".len());
    let link = link.filter(|(start, _)| start.eq_ignore_ascii_case("Closing Link:"));
    let why = match link.map(|(_, rest)| rest.trim()) {
        Some(rest) => match rest.split_once(' ') {
            Some((user, why)) if user.contains(['@', '.']) => why.trim(),
            None if rest.contains(['@', '.']) => "Closing Link",
            _ => rest,
        },
        None => text.trim(),
    };
    let bare = why.trim_matches(BRACKETS);
    let why = if bare.contains(BRACKETS) { why } else { bare };

    let is_part = |c: char| c.is_ascii_hexdigit() || ".:".contains(c);
    let mut shown = String::new();
    for part in why.split_inclusive(|c| !is_part(c)) {
        let word = part.trim_end_matches(|c| !is_part(c));
        let inner = word.trim_matches(['.', ':']);
        let is_address = [word, inner]
            .iter()
            .any(|word| word.parse::<IpAddr>().is_ok() || word.parse::<SocketAddr>().is_ok());
        if is_address && word.contains(|c: char| c.is_ascii_digit()) {
            shown += "(address)";
            shown += &part[word.len()..];
        } else {
            shown += part;
        }
    }
    (!shown.is_empty()).then(|| shortened(shown, MAX_REASON).into())
}

fn is_channel(name: &str) -> bool {
    name.starts_with(['#', '!', '&', '+']) && name.len() <= MAX_CHANNEL && !name.contains([' ', ','])
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::model::{Common, Server};

    pub fn client() -> (Client, Model) {
        let identity = Identity {
            nick: "me".into(),
            password: "secret".into(),
            email: String::new(),
            register: false,
        };
        let mut model = Model::default();
        model.servers.push(Server {
            common: Common::new("irc.lab.test"),
            port: 6667,
            choice: None,
            error: None,
            channels: ["#one", "#two", "#three"].map(Channel::new).into(),
        });
        for channel in &mut model.servers[0].channels {
            channel.common.enable(true);
        }
        (
            Client::new(model.servers[0].common.guid, Arc::new(identity), None),
            model,
        )
    }

    /// The lab waits for the first of these only.
    #[tokio::test(start_paused = true)]
    async fn joins_again_after_the_wait_of_the_error() {
        for (code, wait) in [(471, 300), (473, 1800), (485, 1800), (474, 3600)] {
            let (mut client, mut model) = client();
            client.line(&mut model, &format!(":irc.lab.test {code} me #two :no"));
            // a second one does not move it
            tokio::time::advance(Duration::from_secs(wait)).await;
            client.line(&mut model, &format!(":irc.lab.test {code} me #two :no"));
            client.tick(&mut model);
            assert!(client.waiting.is_empty(), "{code}");
            tokio::time::advance(Duration::from_secs(1)).await;
            client.tick(&mut model);
            assert_eq!(client.waiting, ["JOIN #two"], "{code}");
            assert_eq!(model.servers[0].channels[1].error_code, code);
        }
    }

    #[test]
    fn keeps_why_the_server_closes_the_connection() {
        let (mut client, mut model) = client();
        let long = "x".repeat(MAX_REASON);
        for (line, why) in [
            (":irc.lab.test 465 me :You are banned", "You are banned"),
            (
                "ERROR :Closing Link: me[~me@host-1.isp.test] (Too many connections)",
                "Too many connections",
            ),
            (
                "ERROR :Closing link: (me@192.0.2.7) [K-Lined: 192.0.2.7, 2001:db8::1]",
                "K-Lined: (address), (address)",
            ),
            (
                "ERROR :\x02\x0304,01Closing Link: 192.0.2.7 (Bad\x07 \u{202e}client (v1.2))",
                "(Bad client (v1.2))",
            ),
            (
                "ERROR :Your host 192.0.2.7: too fast, wait.",
                "Your host (address) too fast, wait.",
            ),
            ("ERROR :Closing Link: me by irc.lab.test", "me by irc.lab.test"),
            ("ERROR Later", "Later"),
            // says nothing: the one before stays
            ("ERROR :", "Later"),
            ("ERROR :Closing Link: 192.0.2.7", "Closing Link"),
            (&format!("ERROR :{long}y"), &format!("{}…", &long[1..])),
        ] {
            client.line(&mut model, line);
            assert_eq!(client.error.as_deref(), Some(why), "{line}");
        }
        assert!(!model.servers[0].common.connected);
        client.line(&mut model, ":irc.lab.test 001 me :Welcome");
        assert!(model.servers[0].common.connected && client.error.is_none());
    }

    /// After a restart the server may still have the old connection with our nick.
    #[test]
    fn joins_with_another_nick_when_its_own_is_in_use() {
        let (mut client, mut model) = client();
        client.line(&mut model, ":irc.lab.test 433 * me :Nickname is already in use.");
        assert_eq!(client.urgent, ["NICK me_"]);
        client.line(&mut model, ":irc.lab.test 001 me_ :Welcome");
        let connected = |model: &Model| model.servers[0].channels[0].common.connected;
        // the last one with its own nick again
        for (line, is_in) in [
            (":me_!u@h JOIN #one", true),
            (":op!o@h KICK #one me_ :out", false),
            (":me_!u@h JOIN #one", true),
            (":me_!u@h PART #one", false),
            (":me_!u@h NICK me", false),
            (":me!u@h JOIN #one", true),
        ] {
            client.line(&mut model, line);
            assert_eq!(connected(&model), is_in, "{line}");
        }
    }

    #[test]
    fn an_irc_operator_is_not_asked_after_a_kick() {
        let (mut client, mut model) = client();
        model.servers[0].channels[0].ask_for_version = true;
        for line in [
            ":me!me@lab JOIN #one",
            ":s.lab 353 me = #one :+oper",
            ":s.lab 352 me #one u h s oper H* :0 real",
        ] {
            client.line(&mut model, line);
        }
        client.versions.clear();
        client.line(&mut model, ":op!o@lab KICK #one me :out");
        client.line(&mut model, ":me!me@lab JOIN #one");
        client.line(&mut model, ":s.lab 353 me = #one :+oper +bot");
        assert_eq!(client.versions, ["bot"]);
    }

    #[tokio::test(start_paused = true)]
    async fn asks_a_bot_for_its_list_once_it_is_quiet() {
        let (mut client, mut model) = client();
        client.line(&mut model, ":me!me@lab JOIN #one");
        client.waiting.clear();
        let hint = ":bot!b@lab PRIVMSG #one :type /msg bot XDCC LIST";
        for (seconds, sent) in [(10, 0), (15, 0), (1, 1), (3599, 0), (2, 0), (16, 1)] {
            // it speaks at the start, while XG waits, right after the list, and an hour later
            if [10, 15, 3599, 16].contains(&seconds) {
                client.line(&mut model, hint);
            }
            tokio::time::advance(Duration::from_secs(seconds)).await;
            client.tick(&mut model);
            let lists = client.others.drain(..).filter(|line| line == "PRIVMSG bot :XDCC LIST");
            assert_eq!(lists.count(), sent, "after {seconds}");
        }
        for n in 0..MAX_WAITING * 2 {
            let line = format!(":u{n}!u@lab PRIVMSG #one :type /msg bot XDCC LIST");
            client.line(&mut model, &line);
        }
        assert!(client.lists.len() <= MAX_WAITING);
    }

    #[test]
    fn a_flood_of_users_does_not_keep_xg_out() {
        let (mut client, mut model) = client();
        client.line(&mut model, ":me!me@lab JOIN #one");
        for n in 0..MAX_WAITING {
            client.line(&mut model, &format!(":u{n}!u@lab JOIN #one"));
        }
        assert_eq!((client.waiting.len(), client.others.len()), (0, MAX_WAITING / 2));
        // the channels that XG joins have a place, and what waits is not asked twice
        client.line(&mut model, ":me!me@lab JOIN #two");
        client.line(&mut model, ":me!me@lab JOIN #two");
        let asked: Vec<_> = client.others.iter().skip(MAX_WAITING / 2).collect();
        assert_eq!(asked, ["MODE #two", "WHO #two", "MODE #two +b"]);
        client.send("PRIVMSG bot :XDCC SEND 1");
        for text in ["XDCC CANCEL", "XDCC REMOVE", "XDCC CANCEL"] {
            client.answer(&format!("PRIVMSG bot :{text}"));
        }
        let sent: Vec<_> = (0..4).filter_map(|_| client.next_line()).collect();
        let to_bot = ["XDCC SEND 1", "XDCC CANCEL", "XDCC REMOVE"];
        assert_eq!(sent[..3], to_bot.map(|text| format!("PRIVMSG bot :{text}")));
        assert_eq!(sent[3], "MODE #one");
    }

    #[tokio::test(start_paused = true)]
    async fn joins_a_few_channels_that_others_ask_for() {
        let (mut client, mut model) = client();
        client.line(&mut model, ":me!me@lab JOIN #one");
        client.others.clear();
        let joins = |lines: &VecDeque<String>| -> usize { lines.iter().map(|line| line.split(',').count()).sum() };
        let many = |from: usize| {
            (from..from + 50)
                .map(|n| format!("#x{n}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        client.line(&mut model, &format!(":a!a@lab INVITE me :#chat,{}", many(0)));
        client.line(&mut model, &format!(":A!a@lab INVITE me :{}", many(50)));
        assert_eq!((client.waiting.len(), joins(&client.others)), (0, JOINS_OF_ONE));
        for n in 0..20 {
            client.line(&mut model, &format!(":n{n}!a@lab INVITE me :{}", many(100 + 50 * n)));
        }
        assert_eq!((client.waiting.len(), joins(&client.others)), (0, JOINS_OF_ALL));

        // a bot that has something for XG, and the user's own channel
        client.line(&mut model, ":bot!b@lab JOIN #one");
        client.line(&mut model, ":bot!b@lab PRIVMSG #one :#1  3x [1M] A.mkv");
        model.servers[0].channels[0].bots[0].packets[0].common.enable(true);
        for _ in 0..2 {
            client.line(&mut model, ":bot!b@lab NOTICE me :please JOIN #chat first");
        }
        client.line(&mut model, ":b!b@lab INVITE me #two");
        assert_eq!(client.waiting, ["JOIN #chat", "JOIN #two"]);
        client.waiting.clear();
        client.line(&mut model, &format!(":bot!b@lab NOTICE me :please JOIN {}", many(2000)));
        assert_eq!(joins(&client.waiting), JOINS_OF_ONE - 1);

        // another nick is no other bot, and what waits for it goes to the new one
        client.waiting = ["PRIVMSG bot :XDCC CANCEL".into()].into();
        client.line(&mut model, ":bot!b@lab NICK bot2");
        client.line(
            &mut model,
            &format!(":bot2!b@lab NOTICE me :please JOIN {}", many(3000)),
        );
        assert_eq!(client.waiting, ["PRIVMSG bot2 :XDCC CANCEL"]);
        // hints for one of the user's channels that XG can't join
        client.waiting.clear();
        for name in ["#three", "#THREE", "#Three,#three", "#three"] {
            client.line(&mut model, &format!(":x!x@lab INVITE me {name}"));
        }
        assert_eq!(client.waiting, ["JOIN #three"]);
        model.servers[0].channels[0].bots[0].packets[0].common.enable(false);

        // XG is in many of them, then only in the user's
        for n in 0..JOINS_OF_ALL {
            client.line(&mut model, &format!(":me!me@lab JOIN #x{n}"));
        }
        tokio::time::advance(JOINS_TIME).await;
        for (asked, sent) in [("#new", 0), ("#x1", 0), ("#new", 1)] {
            client.others.clear();
            client.line(&mut model, &format!(":a!a@lab INVITE me {asked}"));
            assert_eq!(client.others.len(), sent, "{asked}");
            client.channels.truncate(if asked == "#x1" { 1 } else { usize::MAX });
        }
    }

    /// Puts bots with a packet that XG wants into #one.
    fn wanted_bots(client: &mut Client, model: &mut Model, count: usize) {
        client.line(model, ":me!me@lab JOIN #one");
        for n in 0..count {
            client.line(model, &format!(":bot{n}!b@lab JOIN #one"));
            client.line(model, &format!(":bot{n}!b@lab PRIVMSG #one :#1  3x [1M] A.mkv"));
            model.servers[0].channels[0].bots[n].packets[0].common.enable(true);
        }
        client.others.clear();
    }

    #[tokio::test(start_paused = true)]
    async fn leaves_the_oldest_channel_for_one_that_a_download_needs() {
        let (mut client, mut model) = client();
        wanted_bots(&mut client, &mut model, 60);
        // one of the user's, and one where the bot is itself
        client.line(&mut model, ":me!me@lab JOIN #two");
        client.line(&mut model, ":me!me@lab JOIN #x0");
        client.line(&mut model, ":Bot0!b@lab JOIN #x0");
        for n in 1..60_usize {
            client.waiting.clear();
            // the packet of the oldest one came
            if let Some(oldest) = (n + 1).checked_sub(2 * JOINS_OF_ALL) {
                model.servers[0].channels[0].bots[oldest].packets[0]
                    .common
                    .enable(oldest == 0);
            }
            client.line(&mut model, &format!(":bot{n}!b@lab NOTICE me :please JOIN #x{n}"));
            let join = format!("JOIN #x{n}");
            if n < 2 * JOINS_OF_ALL {
                assert_eq!(client.waiting, [join]);
            } else {
                let part = format!("PART #x{}", n - 2 * JOINS_OF_ALL + 1);
                assert_eq!(client.waiting, [part, join]);
            }
            client.line(&mut model, &format!(":me!me@lab JOIN #x{n}"));
            assert!(client.channels.len() <= 2 + 2 * JOINS_OF_ALL);
            tokio::time::advance(Duration::from_secs(1200)).await;
        }
        // not for a channel that only others ask for
        client.waiting.clear();
        client.others.clear();
        client.line(&mut model, ":a!a@lab INVITE me #new");
        assert!(!client.has_lines());
        // nor one that a bot named as long as XG wants a packet from it
        tokio::time::advance(JOINS_TIME).await;
        client.line(&mut model, ":bot59!b@lab NOTICE me :please JOIN #new");
        assert!(!client.has_lines());
        model.servers[0].channels[0].bots[40].packets[0].common.enable(false);
        client.line(&mut model, ":bot59!b@lab NOTICE me :please JOIN #new");
        assert_eq!(client.waiting, ["PART #x40", "JOIN #new"]);
    }

    /// Also when it is in all of them.
    #[tokio::test(start_paused = true)]
    async fn a_bot_needs_five_channels_at_most() {
        let (mut client, mut model) = client();
        wanted_bots(&mut client, &mut model, 2);
        for n in 0..2 * JOINS_OF_ALL {
            if n % JOINS_OF_ONE == 0 {
                tokio::time::advance(JOINS_TIME).await;
            }
            client.line(&mut model, &format!(":bot0!b@lab NOTICE me :please JOIN #x{n}"));
            client.line(&mut model, &format!(":me!me@lab JOIN #x{n}"));
            client.line(&mut model, &format!(":bot0!b@lab JOIN #x{n}"));
        }
        for n in 0..2 * JOINS_OF_ALL - JOINS_OF_ONE {
            assert!(client.leave_oldest(&model));
            assert_eq!(client.waiting.back().unwrap(), &format!("PART #x{n}"));
            client.line(&mut model, &format!(":me!me@lab PART #x{n}"));
        }
        assert!(!client.leave_oldest(&model));
        // those that it is in are as many
        client.named.clear();
        assert!(!client.leave_oldest(&model));
        client.line(&mut model, ":me!me@lab JOIN #last");
        client.line(&mut model, ":bot0!b@lab JOIN #last");
        assert!(client.leave_oldest(&model));
        assert_eq!(client.waiting.back().unwrap(), "PART #x35");
    }

    #[tokio::test(start_paused = true)]
    async fn a_channel_that_xg_cannot_join_counts_once() {
        let (mut client, mut model) = client();
        wanted_bots(&mut client, &mut model, 6);
        let mut joins = async |bot: usize, channel: &str| {
            client.waiting.clear();
            client.line(&mut model, &format!(":bot{bot}!b@lab NOTICE me :please JOIN {channel}"));
            tokio::time::advance(WAIT).await;
            client.waiting == [format!("JOIN {channel}")]
        };
        for bot in 0..4 {
            for _ in 0..JOINS_OF_ONE {
                assert!(joins(bot, &format!("#closed{bot}")).await);
            }
            assert!(!joins(bot, &format!("#closed{bot}")).await);
        }
        // the tries are for all bots together
        assert!(!joins(5, "#closed0").await);
        assert!(joins(4, "#good").await);
        for n in 1..JOINS_OF_ONE {
            assert!(joins(0, &format!("#good{n}")).await);
        }
        assert!(!joins(0, "#more").await);
        for n in 0..JOINS_OF_ALL - 9 {
            assert!(joins(1 + n / 4, &format!("#a{n}")).await);
        }
        assert!(!joins(5, "#more").await);
        // for others each try counts, also when such a bot named the channel
        for n in 0..=JOINS_OF_ALL {
            client.others.clear();
            client.line(&mut model, &format!(":n{n}!a@lab INVITE me #good"));
            assert_eq!(client.others.len(), usize::from(n < JOINS_OF_ALL));
            tokio::time::advance(WAIT).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn waits_longer_after_each_kick() {
        let (mut client, mut model) = client();
        // the server says the key only once
        for channel in ["#one", "#chat"] {
            client.line(&mut model, &format!(":me!me@lab JOIN {channel}"));
            client.line(&mut model, &format!(":op!o@lab MODE {channel} +k word"));
        }
        let mut kicked = async |channel: &str, model: &mut Model| {
            client.waiting.clear();
            client.line(model, &format!(":me!me@lab JOIN {channel}"));
            client.others.clear();
            client.line(model, &format!(":op!o@lab KICK {channel} me :out"));
            assert!(!client.has_lines());
            let wait = client.next_rejoin()? - Instant::now();
            tokio::time::advance(wait).await;
            client.rejoin(model);
            assert_eq!(client.next_rejoin(), None);
            let is_first = !client.waiting.is_empty();
            let line = client.next_line()?;
            assert_eq!(line, format!("JOIN {channel} word"));
            Some((wait.as_secs(), is_first))
        };
        for wait in [1, 4, 16, 64, 256, 600, 600] {
            assert_eq!(kicked("#one", &mut model).await, Some((wait, true)));
        }
        for wait in [1, 4, 16] {
            assert_eq!(kicked("#chat", &mut model).await, Some((wait, false)));
        }
        assert_eq!(kicked("#chat", &mut model).await, None);
        tokio::time::advance(KICKS_TIME).await;
        assert_eq!(kicked("#one", &mut model).await, Some((1, true)));
        // the user removes it meanwhile
        client.line(&mut model, ":me!me@lab JOIN #two");
        client.line(&mut model, ":op!o@lab KICK #two me :out");
        assert!(client.next_rejoin().is_some());
        client.part("#Two");
        assert_eq!(client.next_rejoin(), None);
        // and before the server has the line
        client.line(&mut model, ":me!me@lab JOIN #two");
        client.part("#Two");
        client.line(&mut model, ":op!o@lab KICK #two me :out");
        assert_eq!(client.next_rejoin(), None);
        for n in 0..MAX_CHANNELS * 2 {
            client.line(&mut model, &format!(":me!me@lab JOIN #n{n}"));
            client.line(&mut model, &format!(":op!o@lab KICK #n{n} me :out"));
        }
        assert_eq!(client.kicks.len(), MAX_CHANNELS);
        assert!(client.rejoins.len() <= MAX_CHANNELS);
        client.line(&mut model, ":me!me@lab JOIN #three");
        client.line(&mut model, ":op!o@lab KICK #three me :out");
        assert!(client.rejoins.iter().any(|(_, joined)| joined.name == "#three"));
    }

    #[test]
    fn few_lines_wait_for_nickserv() {
        let (mut client, mut model) = client();
        for n in 0..100 {
            let text = format!("Please type /msg NickServ confirm code{n} to complete registration.");
            client.line(&mut model, &format!(":NickServ!s@lab NOTICE me :{text}"));
        }
        assert_eq!(client.waiting.len(), NICKSERV_LINES);
    }

    #[test]
    fn long_lines_about_many_bots() {
        let (mut client, mut model) = client();
        client.line(&mut model, ":me!me@lab JOIN #one");
        let bots = (0..2000).map(|n| Bot::new(Common::new(&format!("LAB|Bot{n}"))));
        model.servers[0].channels[0].bots.extend(bots);
        client.news.clear();
        client.line(&mut model, &format!(":me!me@lab MODE #one +{}-bb", "b".repeat(16_000)));
        assert_eq!(client.news.len(), 1);
        assert_eq!(client.joins.len(), 1);

        let began = std::time::Instant::now();
        client.line(
            &mut model,
            &format!(":LAB|Bot7!b@lab MODE #one +{}", "b".repeat(16_000)),
        );
        let nicks: Vec<_> = (600..2000).map(|n| format!("+lab|BOT{n}")).collect();
        client.line(
            &mut model,
            &format!(":s.lab 353 me = #one :{} someone", nicks.join(" ")),
        );
        // two seconds and more for each, when every ban or nick looks through all bots
        assert!(began.elapsed() < Duration::from_secs(1), "{:?}", began.elapsed());
        let there = model.servers[0].channels[0]
            .bots
            .iter()
            .filter(|bot| bot.common.connected);
        assert_eq!(there.count(), 1400);
    }

    #[test]
    fn registers_only_when_it_may() {
        for (register, password, email, sent) in [
            (true, "secret", "a@lab", 1),
            (false, "secret", "a@lab", 0),
            (true, "", "a@lab", 0),
            (true, "secret", "", 0),
        ] {
            for text in [
                "Your nick isn't registered.",
                "You must have been using this nick for at least 30 seconds to register.",
            ] {
                let (mut client, mut model) = client();
                client.identity = Arc::new(Identity {
                    nick: "me".into(),
                    password: password.into(),
                    email: email.into(),
                    register,
                });
                client.line(&mut model, &format!(":NickServ!s@lab NOTICE me :{text}"));
                assert_eq!(client.waiting.len(), sent, "{register} {password} {email} {text}");
            }
        }
    }

    #[test]
    fn a_line_ends_where_another_would_start() {
        let (mut client, _) = client();
        client.send("JOIN #a\r\nQUIT");
        client.send("PRIVMSG x :y\0z");
        assert_eq!(client.waiting, ["JOIN #a", "PRIVMSG x :y"]);
    }

    #[test]
    fn nickserv_gets_the_password_with_a_command() {
        for host in ["services.lab.test", "irc.lab.test", "example.org"] {
            let (mut client, mut model) = client();
            client.line(&mut model, ":irc.lab.test 001 me :hello");
            let notice = format!(":NickServ!s@{host} NOTICE me :This nickname is registered and protected.");
            client.line(&mut model, &notice);
            assert_eq!(client.waiting, ["NickServ IDENTIFY secret"], "{host}");
        }
    }

    #[test]
    fn joins_what_is_the_name_of_a_channel() {
        let long = format!("#{}", "x".repeat(MAX_CHANNEL));
        let invite = |list: &str| format!(":op!o@lab INVITE me :{list}");
        let hint = |list: &str| format!(":bot!b@lab NOTICE me :For more files you can JOIN {list}");
        for (line, joined) in [
            (invite("#a,#b"), "JOIN #a,#b"),
            (invite("0,&b,c,"), "JOIN &b"),
            (invite(&format!("{long},#b")), "JOIN #b"),
            (invite("0"), ""),
            (invite(&long), ""),
            (hint("#a,#b"), "JOIN #a,#b"),
            (hint("#a,0"), "JOIN #a"),
        ] {
            let (mut client, mut model) = client();
            client.line(&mut model, ":me!me@lab JOIN #one");
            client.line(&mut model, ":s.lab 353 me = #one :bot");
            let bot = Bot::new(Common::new("bot"));
            model.servers[0].channels[0].bots.push(bot);
            client.others.clear();
            client.line(&mut model, &line);
            let sent = client.next_line().unwrap_or_default();
            assert_eq!((sent.as_str(), client.has_lines()), (joined, false), "{line}");
        }
    }

    #[test]
    fn long_names_are_not_remembered() {
        let (mut client, mut model) = client();
        let (nick, channel) = ("n".repeat(MAX_NICK + 1), format!("#{}", "c".repeat(MAX_CHANNEL)));
        client.line(&mut model, ":me!me@lab JOIN #one");
        client.line(&mut model, ":user!u@lab JOIN #one");
        client.others.clear();
        client.line(&mut model, &format!(":user!u@lab NICK {nick}"));
        client.line(&mut model, &format!(":{nick}!u@lab JOIN #one"));
        client.line(&mut model, &format!(":me!me@lab JOIN {channel}"));
        assert_eq!(client.channels.len(), 1);
        assert_eq!(
            client.channels[0].users.keys().map(|user| &**user).collect::<Vec<_>>(),
            ["me"]
        );
        assert!(!client.has_lines());
    }

    #[test]
    fn the_letters_of_the_exceptions() {
        for (words, letters) in [
            ("EXCEPTS INVEX", [Some('e'), Some('I')]),
            ("EXCEPTS=x INVEX=y", [Some('x'), Some('y')]),
            ("EXCEPTS= INVEX=ab", [None, None]),
        ] {
            let (mut client, mut model) = client();
            client.line(&mut model, &format!(":s.lab 005 me {words} :are supported"));
            assert_eq!(client.exceptions, letters, "{words}");
        }
    }

    /// The user removes a server and a channel before it: what waits is still for the right ones.
    #[tokio::test(start_paused = true)]
    async fn servers_and_channels_that_go() {
        let (mut client, mut model) = client();
        let other = Server {
            common: Common::new("first.lab.test"),
            port: 6667,
            choice: None,
            error: None,
            channels: vec![Channel::new("#other")],
        };
        model.servers.insert(0, other);
        assert!(client.find(&model));
        for channel in ["#two", "#three"] {
            client.line(&mut model, &format!(":irc.lab.test 471 me {channel} :no"));
        }
        model.remove(Key::Server(0));
        model.remove(Key::Channel(0, 1));
        tokio::time::advance(Duration::from_secs(301)).await;
        assert!(client.find(&model));
        client.tick(&mut model);
        assert_eq!(client.waiting, ["JOIN #three"]);
        // what the server still says of the one that is gone
        client.line(&mut model, ":me!u@h JOIN :#two");
        client.line(&mut model, ":me!u@h PART #two");
        assert_eq!(model.servers[0].channels.len(), 2);
        model.remove(Key::Server(0));
        assert!(!client.find(&model));
    }
}
