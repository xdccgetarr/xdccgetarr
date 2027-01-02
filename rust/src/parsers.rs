//! What XG understands of what a bot says: the packets it announces, its slots and queue, and why it
//! does not send.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::{LazyLock, OnceLock};

use aho_corasick::{AhoCorasick, AhoCorasickKind};
use regex::{Captures, Regex, RegexBuilder};
use uuid::Uuid;

use crate::log::{Level, log};
use crate::model::{Bot, BotAt, BotState, Common, Key, Model, NetDate, Packet};
use crate::names;
use crate::search::Indexed;

/// What a message asks XG to do next, about the bot that sent it.
#[derive(Clone, PartialEq, Debug)]
pub enum Ask {
    /// request the bot's next packet after a while
    Request(Wait),
    /// leave the bot's queue
    LeaveQueue,
    /// end the download from the bot
    EndDownload,
    /// join a channel
    Join(String),
    /// join the channels the bot is in
    JoinItsChannels,
    /// ask the sender for its packets with this command
    List(String),
    /// this packet is no longer wanted; it may have been removed
    Disabled(Uuid),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Wait {
    /// the setting CommandWaitTime
    Command,
    /// the setting BotWaitTime
    Bot,
    Seconds(i32),
}

/// How many packets of a bot XG keeps.
const MAX_PACKETS: usize = 100_000;
/// In bytes: a longer name of a packet is cut. No file has one.
const MAX_NAME: usize = 512;

#[derive(Clone, Copy, PartialEq)]
enum Parser {
    XdccList,
    Version,
    Bandwidth,
    Join,
    Packet,
    Status,
    AllSlotsFull,
    AlreadyReceiving,
    AutoIgnore,
    ClosingConnection,
    DccPending,
    InvalidPacketNumber,
    NotInQueue,
    OwnerRequest,
    PacketAlreadyQueued,
    PacketAlreadyRequested,
    Queued,
    QueueFull,
    RemoveFromQueue,
    TransferLimit,
    XdccDenied,
    XdccDown,
    XdccSending,
}

/// In this order: every parser reads every message, with the first of its expressions that matches.
/// Before the expression comes a text that is in every message it matches, one of those between `|`:
/// in lower case and without `k`, which is also the Kelvin sign.
const EXPRESSIONS: &[(Parser, &str, &str)] = &[
    (Parser::XdccList, " xdcc list all", " XDCC LIST (ALL)"),
    (Parser::XdccList, " xdcc list", " XDCC (LIST)"),
    (Parser::XdccList, " xdcc send list", " XDCC (SEND LIST)"),
    (
        Parser::XdccList,
        "group: ",
        r"^group: ((?-i:[-A-Za-z0-9_,.{}\[\]()\x{212A}]+)) ",
    ),
    (Parser::Version, "\x01version ", "^\x01VERSION (.*)"),
    (
        Parser::Bandwidth,
        "current: |derzeit: ",
        r" (?:(?:Bandwidth Usage|Bandbreite) MARK|)\s*(?:Current|Derzeit): ([0-9.]*)(K?)i?B(?:/s|s),?(?:.*Record: ([0-9.]*)(K?)i?B(?:/s|s)|)",
    ),
    (Parser::Join, "join ", r".*\sJOIN (\S+)"),
    (
        Parser::Packet,
        "[",
        r"#(DIGIT+)\x{240}?\s+DIGIT*x\s+\[\s*([<>.[DIGIT]]+)((?-i:[BbGgIiKk\x{212A}MmSs]+))\]\s+(.*)",
    ),
    (
        Parser::Status,
        " slot| pl",
        r" [0-9]* (?:packs?|Pac?kete?|File+s) MARK\s*([0-9]*) (?:of|von) ([0-9]*) (?:slots?|Pl.tze?) (?:open|opened|free|frei|in use|offen)(?:, (?:Queue|Warteschlange): ([0-9]*)(?:/| of )([0-9]*),|)",
    ),
    (
        Parser::AllSlotsFull,
        "added you to the main queue ",
        r"Added you to the main queue .*in positi[oO0]n ([0-9]+)\. To Remove your?self at a later time ",
    ),
    (
        Parser::AllSlotsFull,
        "queueing you for pac",
        r"Queueing you for pack [0-9]+ \(.*\) in slot ([0-9]+)/([0-9]+)\. To remove your?self from the queue, type: .*\. To check your position in the queue, type: .*\. Estimated time remaining in queue: ([0-9]+) days, ([0-9]+) hours, ([0-9]+) minutes",
    ),
    (
        Parser::AllSlotsFull,
        "bist jetzt in der warteschlange",
        r"Es laufen bereits genug .bertragungen, Du bist jetzt in der Warteschlange f.r Datei [0-9]+ \(.*\) in Position ([0-9]+)\. Wenn Du sp.ter Abbrechen willst schreibe ",
    ),
    (
        Parser::AlreadyReceiving,
        "denied, you already have |are already receiving or |bist jetzt in der warteschlange|du hast diese datei bereits",
        r"Denied, You already have [0-9]+ items? queued, Try Again Later| All Slots Full, Denied, You already have that item queued\.|You are already receiving or are queued for the maximum number of packs |Du hast max\. [0-9]+ transfer auf einmal, Du bist jetzt in der Warteschlange f.r Datei |Es laufen bereits genug .bertragungen, abgewiesen, Du hast diese Datei bereits in der Warteschlange\.",
    ),
    (
        Parser::AutoIgnore,
        "punish-ignore activated for ",
        r"Punish-ignore activated for .* \(.*\) ([0-9]*) minutes",
    ),
    (
        Parser::AutoIgnore,
        "auto-ignore activated for ",
        r"Auto-ignore activated for .* lasting ([0-9]*)m([0-9]*)s\. Further messages will increase duration\.",
    ),
    (
        Parser::AutoIgnore,
        "zur strafe wirst du ",
        r"Zur Strafe wirst du .* \(.*\) f.r ([0-9]*) Minuten ignoriert",
    ),
    (
        Parser::AutoIgnore,
        "auto-ignore activated for ",
        r"Auto-ignore activated for .* \(.*\)()",
    ),
    (
        Parser::ClosingConnection,
        " closing connection| transfer completed|e verbindung",
        " Closing Connection| Transfer Completed| Schlie.e Verbindung",
    ),
    (
        Parser::DccPending,
        " you have a dcc pending",
        r" You have a DCC pending, Set your client to receive the transfer\. (?:(?:Type .*|Send XDCC CANCEL) to abort the transfer\. |)\(([0-9]+) seconds remaining until timeout\)",
    ),
    (
        Parser::DccPending,
        " du hast eine ",
        r" Du hast eine .bertragung schwebend, Du mu.t den Download jetzt annehmen\. (?:(?:Schreibe .*|Sende XDCC CANCEL) an den Bot um die .bertragung abzubrechen\. |)\(([0-9]+) Sekunden bis zum Abbruch\)",
    ),
    (
        Parser::InvalidPacketNumber,
        " die nummer der datei ist | invalid pac",
        " Die Nummer der Datei ist ung.ltig| Invalid Pack Number, Try Again",
    ),
    (
        Parser::NotInQueue,
        "appear to be in a queue|removed you from the queue for",
        "You Don't Appear To Be In A Queue|Removed you from the queue for",
    ),
    (
        Parser::OwnerRequest,
        " the owner has requested ",
        " The Owner Has Requested That No New Connections Are Made In The Next ([0-9]+) Minute",
    ),
    (
        Parser::PacketAlreadyQueued,
        " you already have that item queued",
        " You already have that item queued",
    ),
    (
        Parser::PacketAlreadyRequested,
        " you already requested that pac| you already have that item queued| du hast diese datei bereits angefordert",
        " You already requested that pack| You already have that item queued| Du hast diese Datei bereits angefordert",
    ),
    (
        Parser::Queued,
        ", in position ",
        r"Queued [0-9]+h[0-9]+m for .*, in position ([0-9]+) of ([0-9]+). ([0-9]+)h([0-9]+)m or .* remaining\.",
    ),
    (
        Parser::Queued,
        "in der warteschlange seit ",
        r"In der Warteschlange seit  [0-9]+h[0-9]+m f.r .*, in Position ([0-9]+) von ([0-9]+). Ungef.hr ([0-9]+)h([0-9]+)m oder ",
    ),
    (
        Parser::QueueFull,
        " main queue of size ",
        " All Slots Full, Main queue of size ([0-9]+) is Full, Try Again Later",
    ),
    (
        Parser::QueueFull,
        " die warteschlange ist voll",
        r" Es laufen bereits genug .bertragungen, abgewiesen, die Warteschlange ist voll, max\. ([0-9]+) Dateien, Versuche es sp.ter nochmal",
    ),
    (
        Parser::RemoveFromQueue,
        " removed from queue: ",
        " Removed From Queue: ",
    ),
    (
        Parser::TransferLimit,
        " you can only have ",
        " You can only have [0-9]+ transfers? at a time,",
    ),
    (Parser::XdccDenied, " xdcc send denied, ", " XDCC SEND denied, (.*)"),
    (
        Parser::XdccDown,
        "the xdcc is down, try again later",
        "The XDCC is down, try again later",
    ),
    (
        Parser::XdccSending,
        " sending you | sende dir jetzt die datei ",
        " Sending You (?:Your Queued |)Pack | Sende dir jetzt die Datei ",
    ),
];

/// Finds the texts that come before the expressions, and which expression each one is of.
static TEXTS: LazyLock<(AhoCorasick, Vec<usize>)> = LazyLock::new(|| {
    let texts = EXPRESSIONS.iter().enumerate();
    let (owners, texts): (Vec<usize>, Vec<&str>) = texts
        .flat_map(|(i, (_, texts, _))| texts.split('|').map(move |text| (i, text)))
        .unzip();
    // 25 KB, not the 380 KB of the usual kind
    let finder = AhoCorasick::builder()
        .kind(Some(AhoCorasickKind::ContiguousNFA))
        .ascii_case_insensitive(true)
        .build(texts);
    (finder.unwrap(), owners)
});

/// Compiled when their text turns up for the first time.
static COMPILED: [OnceLock<Regex>; EXPRESSIONS.len()] = [const { OnceLock::new() }; EXPRESSIONS.len()];

fn compiled(i: usize) -> &'static Regex {
    COMPILED[i].get_or_init(|| compile(EXPRESSIONS[i].2))
}

/// An expression that looks at UTF-16 units. For it a character above U+FFFF is two, neither of them a digit,
/// so a single `.` is none of these; and `s` without case is not `ſ`.
fn compile(expression: &str) -> Regex {
    let expression = expression
        .replace("MARK", r"(?:[*:]{2,3}|->|<-|)")
        .replace("DIGIT", r"[\d&&[\x{0}-\x{FFFF}]]");
    let mut pattern = String::new();
    let mut chars = expression.chars().peekable();
    let mut in_class = 0;
    while let Some(c) = chars.next() {
        match c {
            '\\' => pattern.extend([c, chars.next().unwrap()]),
            's' | 'S' if in_class == 0 => pattern.push_str("(?-i:[sS])"),
            '.' if in_class == 0 && chars.peek() != Some(&'*') => pattern.push_str(r"[^\n\x{10000}-\x{10FFFF}]"),
            _ => {
                in_class += i32::from(c == '[') - i32::from(c == ']');
                pattern.push(c);
            }
        }
    }
    // a bot can not make XG keep more than this for each: beyond it the search is slower, never long
    RegexBuilder::new(&pattern)
        .case_insensitive(true)
        .dfa_size_limit(64 << 10)
        .build()
        .unwrap()
}

/// Reads what `nick` said in a channel, or to XG alone while it is in that channel: changes the bot and
/// its packets, and returns what to do next. A showcase or the answer to a search is not for here.
pub fn read(model: &mut Model, s: usize, c: usize, nick: &str, text: &str) -> Vec<Ask> {
    let mut asks = Vec::new();
    read_line(model, (s, c), nick, text, None, &mut asks);
    asks
}

/// The same for some lines of the list of packets that `nick` sent as a file. It is no answer to a request:
/// what it says about a queue, or a channel to join, does not count.
pub fn read_list(model: &mut Model, s: usize, c: usize, nick: &str, lines: &[String]) -> Vec<Ask> {
    let mut places = Places::of(model, nick);
    let mut asks = Vec::new();
    for line in lines {
        read_line(model, (s, c), nick, line, Some(&mut places), &mut asks);
    }
    asks
}

/// Where the packets of a nick are, by channel and number: a long list has to find each one. It holds while
/// none is removed.
struct Places(BTreeMap<(usize, usize), HashMap<i32, usize>>);

impl Places {
    fn of(model: &Model, nick: &str) -> Places {
        let mut places = BTreeMap::new();
        for (s, server) in model.servers.iter().enumerate() {
            for (c, channel) in server.channels.iter().enumerate() {
                if let Some(b) = channel.bot(nick) {
                    // of two with the same number the first one
                    let packets = channel.bots[b].packets.iter().enumerate().rev();
                    places.insert((s, c), packets.map(|(p, packet)| (packet.id, p)).collect());
                }
            }
        }
        Places(places)
    }
}

fn read_line(
    model: &mut Model,
    (s, c): (usize, usize),
    nick: &str,
    text: &str,
    places: Option<&mut Places>,
    asks: &mut Vec<Ask>,
) {
    let text: Cow<str> = if text.contains(['\x02', '\x03', '\x0F', '\x16', '\x1F']) {
        names::without_irc_codes(text).into()
    } else {
        text.trim().into()
    };
    let (finder, owners) = &*TEXTS;
    let mut found = 0u64;
    for text in finder.find_overlapping_iter(&*text) {
        found |= 1 << owners[text.pattern()];
    }

    let mut reader = Reader {
        model,
        s,
        c,
        nick,
        text: &text,
        places,
        bot: None,
        asks,
    };
    reader.bot = reader.channel().bot(nick);
    let before = reader.bot.map(|b| Figures::of(&reader.channel().bots[b]));
    let mut done = None;
    for (i, (parser, ..)) in EXPRESSIONS.iter().enumerate() {
        let is_for_all = matches!(parser, Parser::XdccList | Parser::Version | Parser::Packet);
        let is_for_lists = is_for_all || matches!(parser, Parser::Bandwidth | Parser::Status);
        if reader.places.is_some() && !is_for_lists {
            continue;
        }
        if found & 1 << i == 0 || done == Some(*parser) || (reader.bot.is_none() && !is_for_all) {
            continue;
        }
        if let Some(parts) = compiled(i).captures(&text) {
            done = Some(*parser);
            reader.act(*parser, &parts);
        }
    }

    // a bot that speaks is there
    if let Some(b) = reader.bot {
        let key = Key::Bot(s, c, b);
        let bot = &mut reader.model.servers[s].channels[c].bots[b];
        bot.common.connect();
        if before.is_some_and(|before| before == Figures::of(bot)) {
            // only the time, which is stored but not shown
            reader.model.unsaved.entry(key).or_insert(false);
        } else {
            reader.model.touch(key);
        }
    }
}

/// What the interface shows of a bot and a message can change.
#[derive(PartialEq)]
struct Figures {
    connected: bool,
    state: BotState,
    message_time: NetDate,
    speeds: [i64; 2],
    counts: [i32; 6],
}

impl Figures {
    fn of(bot: &Bot) -> Figures {
        Figures {
            connected: bot.common.connected,
            state: bot.state,
            message_time: bot.last_message_time,
            speeds: [bot.info_speed_current, bot.info_speed_max],
            counts: [
                bot.info_slot_current,
                bot.info_slot_total,
                bot.info_queue_current,
                bot.info_queue_total,
                bot.queue_position,
                bot.queue_time,
            ],
        }
    }
}

/// A number of a message, none when it is missing or too big.
fn number(parts: &Captures, group: usize) -> Option<i32> {
    parts.get(group)?.as_str().parse().ok()
}

/// Seconds, over the limit wrapped.
fn seconds(days: i32, hours: i32, minutes: i32) -> i32 {
    minutes
        .wrapping_mul(60)
        .wrapping_add(hours.wrapping_mul(3600))
        .wrapping_add(days.wrapping_mul(86_400))
}

/// Adds or updates a packet that a bot named in its answer to a search, or a search engine.
pub fn add_packet(
    model: &mut Model,
    s: usize,
    c: usize,
    nick: &str,
    id: i32,
    name: &str,
    size: Option<i64>,
) -> Vec<Ask> {
    let bot = model.servers[s].channels[c].bot(nick);
    let mut asks = Vec::new();
    let mut reader = Reader {
        model,
        s,
        c,
        nick,
        text: "",
        bot,
        places: None,
        asks: &mut asks,
    };
    reader.add_packet(id, name, size);
    if let (None, Some(b)) = (bot, reader.bot) {
        reader.model.servers[s].channels[c].bots[b].common.connect();
        reader.model.touch(Key::Bot(s, c, b));
    }
    asks
}

struct Reader<'a> {
    model: &'a mut Model,
    s: usize,
    c: usize,
    nick: &'a str,
    text: &'a str,
    /// only for a list
    places: Option<&'a mut Places>,
    bot: Option<usize>,
    asks: &'a mut Vec<Ask>,
}

impl Reader<'_> {
    fn channel(&self) -> &crate::model::Channel {
        &self.model.servers[self.s].channels[self.c]
    }

    /// Does what a parser does when one of its expressions matches.
    fn act(&mut self, parser: Parser, parts: &Captures) {
        let part = |group: usize| parts.get(group).map_or("", |part| part.as_str());
        match parser {
            Parser::XdccList => {
                let list = part(1);
                self.asks.push(Ask::List(match list.to_ascii_uppercase().as_str() {
                    _ if parts.get(0).unwrap().as_str().starts_with(['g', 'G']) => format!("XDCC LIST {list}"),
                    "ALL" => "XDCC LIST ALL".into(),
                    list => format!("XDCC {list}"),
                }));
            }
            // in capitals only
            Parser::Version if self.text.starts_with("\x01VERSION ") => {
                let message = format!("Parse() received version reply from {}: {}", self.nick, part(1));
                log(Level::Info, "AParser", &message);
                if part(1).to_ascii_lowercase().contains("iroffer") {
                    self.asks.push(Ask::List("XDCC HELP".into()));
                }
            }
            Parser::Version => {}
            Parser::Packet => self.packet(part(1), part(2), part(3), part(4)),
            _ => self.about_bot(parser, parts),
        }
    }

    /// The parsers that need the bot to be known.
    fn about_bot(&mut self, parser: Parser, parts: &Captures) {
        use BotState::*;
        let Some(b) = self.bot else { return };
        let (s, c) = (self.s, self.c);
        let bot = &mut self.model.servers[s].channels[c].bots[b];
        let log_name = bot_name(bot.common.name());
        let part = |group: usize| parts.get(group).map_or("", |part| part.as_str());
        let asks = &mut *self.asks;
        match parser {
            Parser::XdccList | Parser::Version | Parser::Packet => {}
            Parser::Bandwidth => {
                let speed = |group| {
                    let speed: f64 = part(group).parse().ok()?;
                    Some(
                        (if part(group + 1).is_empty() {
                            speed
                        } else {
                            speed * 1024.0
                        }) as i64,
                    )
                };
                bot.info_speed_current = speed(1).unwrap_or(bot.info_speed_current);
                bot.info_speed_max = speed(3).unwrap_or(bot.info_speed_max);
            }
            Parser::Join => asks.push(join(part(1))),
            Parser::Status => {
                bot.info_slot_current = number(parts, 1).unwrap_or(bot.info_slot_current);
                bot.info_slot_total = number(parts, 2).unwrap_or(bot.info_slot_total);
                bot.info_queue_current = number(parts, 3).unwrap_or(bot.info_queue_current);
                bot.info_queue_total = number(parts, 4).unwrap_or(bot.info_queue_total);
                bot.info_slot_total = bot.info_slot_total.max(bot.info_slot_current);
                bot.info_queue_total = bot.info_queue_total.max(bot.info_queue_current);
                // a free slot, and XG still waits
                if bot.info_slot_current > 0 && bot.state == Waiting {
                    bot.set_state(Idle);
                    bot.may_be_queued = true;
                    asks.push(Ask::Request(Wait::Seconds(0)));
                }
            }
            Parser::AllSlotsFull => {
                bot.change_state(Idle, Waiting);
                bot.info_slot_current = 0;
                if let Some(position) = number(parts, 1) {
                    bot.queue_position = position;
                    bot.info_queue_current = position;
                }
                bot.info_queue_total = number(parts, 2).unwrap_or(bot.info_queue_total.max(bot.info_queue_current));
                let time = |group| number(parts, group).unwrap_or(0);
                bot.queue_time = seconds(time(3), time(4), time(5));
            }
            Parser::AlreadyReceiving => {
                if bot.state == Waiting && bot.oldest_active_packet().is_none() {
                    asks.push(Ask::LeaveQueue);
                }
                bot.change_state(Idle, Waiting);
            }
            Parser::AutoIgnore => {
                bot.change_state(Waiting, Idle);
                if let Some(minutes) = number(parts, 1) {
                    let time = seconds(0, 0, minutes).wrapping_add(1);
                    let time = time.wrapping_add(number(parts, 2).unwrap_or(0));
                    asks.push(Ask::Request(Wait::Seconds(time)));
                }
            }
            Parser::ClosingConnection => {
                if bot.state == Active {
                    asks.push(Ask::EndDownload);
                } else {
                    bot.set_state(Idle);
                }
                asks.push(Ask::Request(Wait::Command));
                // the channel to be in, also when Join asked for it. Without one the message
                // is one that XG does not know, and it is not noted
                let i = EXPRESSIONS.iter().position(|(parser, ..)| *parser == Parser::Join);
                let Some(parts) = compiled(i.unwrap()).captures(self.text) else {
                    return;
                };
                asks.push(join(&parts[1]));
            }
            Parser::DccPending => {
                if let Some(time) = number(parts, 1) {
                    if time == 30 && bot.state != Active {
                        bot.set_state(Idle);
                    }
                    asks.push(Ask::Request(Wait::Seconds(time.wrapping_add(2))));
                }
            }
            Parser::InvalidPacketNumber => {
                // the packets after it are gone too
                if let Some(first) = bot.oldest_active_packet().map(|packet| packet.id) {
                    let gone = bot.packets.iter().filter(|p| p.id >= first && p.common.enabled);
                    asks.extend(gone.map(|p| Ask::Disabled(p.common.guid)));
                    self.model.remove_packets(s, c, b, first);
                }
                log(
                    Level::Error,
                    "AParser",
                    &format!("Parse() invalid packetnumber from {log_name}"),
                );
            }
            Parser::NotInQueue => {
                bot.change_state(Waiting, Idle);
                bot.queue_position = 0;
                asks.push(Ask::Request(Wait::Command));
            }
            Parser::OwnerRequest => {
                bot.change_state(Waiting, Idle);
                if let Some(minutes) = number(parts, 1) {
                    asks.push(Ask::Request(Wait::Seconds(seconds(0, 0, minutes).wrapping_add(1))));
                }
            }
            Parser::PacketAlreadyQueued | Parser::TransferLimit => bot.change_state(Idle, Waiting),
            Parser::PacketAlreadyRequested => {
                bot.change_state(Idle, Waiting);
                asks.push(Ask::Request(Wait::Bot));
            }
            Parser::Queued => {
                bot.change_state(Idle, Waiting);
                bot.info_slot_current = 0;
                bot.queue_position = number(parts, 1).unwrap_or(bot.queue_position);
                bot.info_queue_total = number(parts, 2).unwrap_or(bot.info_queue_total.max(bot.queue_position));
                let time = |group| number(parts, group).unwrap_or(0);
                bot.queue_time = seconds(0, time(3), time(4));
            }
            Parser::QueueFull => {
                bot.change_state(Waiting, Idle);
                bot.info_slot_current = 0;
                bot.info_queue_current = 0;
                bot.info_queue_total = number(parts, 1).unwrap_or(bot.info_queue_total);
                asks.push(Ask::Request(Wait::Bot));
            }
            Parser::RemoveFromQueue => {
                bot.change_state(Waiting, Idle);
                asks.push(Ask::Request(Wait::Command));
            }
            Parser::XdccDenied => {
                let why: String = part(1).chars().map(names::lower).collect();
                if why.starts_with("you must be on a known channel to request a pack") {
                    asks.extend([Ask::JoinItsChannels, Ask::Request(Wait::Command)]);
                } else if why.starts_with("i don't send transfers to") {
                    for p in 0..bot.packets.len() {
                        let packet = &mut self.model.servers[s].channels[c].bots[b].packets[p];
                        if std::mem::take(&mut packet.common.enabled) {
                            asks.push(Ask::Disabled(packet.common.guid));
                            self.model.touch(Key::Packet(s, c, b, p));
                        }
                    }
                } else {
                    bot.change_state(Waiting, Idle);
                    asks.push(Ask::Request(Wait::Command));
                    log(
                        Level::Error,
                        "AParser",
                        &format!("Parse() XDCC denied from {log_name}: {why}"),
                    );
                }
            }
            Parser::XdccDown => {
                bot.change_state(Waiting, Idle);
                asks.push(Ask::Request(Wait::Bot));
            }
            Parser::XdccSending => bot.change_state(Waiting, Idle),
        }

        log(
            Level::Info,
            "AParser",
            &format!("Parse() message from {log_name}: {}", self.text),
        );
        if !matches!(parser, Parser::Bandwidth | Parser::Join | Parser::Status) {
            let bot = &mut self.model.servers[s].channels[c].bots[b];
            if bot.last_message.as_deref() != Some(self.text) {
                let before = bot.last_message.replace(self.text.into());
                self.model.unasked += self.text.len();
                let before = before.map_or(0, |text| text.len());
                self.model.unasked = self.model.unasked.saturating_sub(before);
            }
            bot.last_contact = NetDate::now();
            bot.last_message_time = bot.last_contact;
        }
    }

    /// Adds or updates a packet that a bot announces. The size is none for a unit XG does not know: a
    /// known packet keeps the one it has.
    fn packet(&mut self, id: &str, size: &str, unit: &str, name: &str) {
        let Ok(id) = id.parse::<i32>() else {
            let message = format!(
                "Parse() {} - can not parse packet id from string: XG.Plugin.Irc.Parser.Message",
                self.nick
            );
            return log(Level::Fatal, "AParser", &message);
        };
        self.add_packet(id, name, names::packet_size(size, unit));
    }

    /// Without a size, that of the packet stays.
    fn add_packet(&mut self, id: i32, name: &str, size: Option<i64>) {
        let mut name = names::packet_name(name);
        while name.len() > MAX_NAME {
            name.pop();
        }
        name.shrink_to_fit();
        let (s, c, now) = (self.s, self.c, NetDate::now());
        let known = self.bot.and_then(|b| self.place((s, c, b), id));
        if known.is_none() && self.model.is_over(self.bot.is_none()) {
            return;
        }
        let is_full = |b: usize| self.channel().bots[b].packets.len() >= MAX_PACKETS;
        if known.is_none() && self.bot.is_some_and(is_full) {
            return;
        }
        // a bot in several of our channels announces each packet in all of them, one copy is enough
        if known.is_none() && self.is_elsewhere(id, &name, size.unwrap_or(0)) {
            return;
        }
        let is_new_bot = self.bot.is_none();
        let bots = &mut self.model.servers[s].channels[c].bots;
        let b = *self.bot.get_or_insert_with(|| {
            bots.push(Bot {
                last_message: Some("initial creation".into()),
                last_message_time: now,
                last_contact: now,
                ..Bot::new(Common::new(self.nick))
            });
            bots.len() - 1
        });
        let bot = &mut bots[b];
        let bot_name = bot_name(bot.common.name());

        let Some(p) = known else {
            let packet = Packet {
                common: Common::new(&name),
                id,
                size: size.unwrap_or(0),
                real_size: 0,
                real_name: Some("".into()),
                last_updated: now,
                last_mentioned: now,
                indexed: Indexed::default(),
            };
            if is_new_bot {
                log(Level::Info, "AParser", &format!("Parse() inserted {bot_name}"));
                self.model.unasked += self.model.bot((s, c, b)).weight();
                self.model.unasked_bots += 1;
                self.model.added(Key::Bot(s, c, b));
                // its number of bots
                self.model.touch(Key::Channel(s, c));
            }
            log(
                Level::Info,
                "AParser",
                &format!("Parse() inserted {} into {bot_name}", packet_name(&packet)),
            );
            self.model.unasked += packet.weight();
            let packets = &mut self.model.servers[s].channels[c].bots[b].packets;
            packets.push(packet);
            let p = packets.len() - 1;
            if let Some(places) = &mut self.places {
                places.0.entry((s, c)).or_default().insert(id, p);
            }
            self.model.added(Key::Packet(s, c, b, p));
            // its number of packets
            self.model.touch(Key::Bot(s, c, b));
            return;
        };

        let packet = &mut bot.packets[p];
        packet.last_mentioned = now;
        packet.size = size.unwrap_or(packet.size);
        if packet.common.name.as_deref() != Some(&*name) {
            // older versions dropped what is not ASCII: such a name is still the same file
            if packet.common.name.as_deref() != Some(&*names::legacy_packet_name(&name)) {
                packet.last_updated = now;
                if packet.common.name.as_deref() != Some("") {
                    if packet.common.enabled {
                        packet.common.enabled = false;
                        self.asks.push(Ask::Disabled(packet.common.guid));
                    }
                    if !packet.common.connected {
                        packet.real_name = Some("".into());
                        packet.real_size = 0;
                    }
                }
            }
            self.model.unasked += name.len();
            self.model.unasked = self.model.unasked.saturating_sub(packet.common.name().len());
            packet.common.name = Some(name.into());
        }
        log(
            Level::Info,
            "AParser",
            &format!("Parse() updated {} from {bot_name}", packet_name(packet)),
        );
        self.model.touch(Key::Packet(s, c, b, p));
    }

    fn place(&self, (s, c, b): BotAt, id: i32) -> Option<usize> {
        match &self.places {
            Some(places) => places.0.get(&(s, c))?.get(&id).copied(),
            None => {
                let packets = &self.model.bot((s, c, b)).packets;
                packets.iter().position(|packet| packet.id == id)
            }
        }
    }

    /// The bot is also in another of our channels, on any network, and offers the same packet there.
    fn is_elsewhere(&self, id: i32, name: &str, size: i64) -> bool {
        let is_there = |s: usize, c: usize| {
            let channel = &self.model.servers[s].channels[c];
            let bot = channel.bot(self.nick).filter(|b| channel.bots[*b].common.connected);
            (s, c) != (self.s, self.c)
                && bot.is_some_and(|b| {
                    let packet = self.place((s, c, b), id).map(|p| &channel.bots[b].packets[p]);
                    packet.is_some_and(|packet| packet.common.name() == name && packet.size == size)
                })
        };
        if let Some(places) = &self.places {
            return places.0.keys().any(|&(s, c)| is_there(s, c));
        }
        let servers = self.model.servers.iter().enumerate();
        let mut channels = servers.flat_map(|(s, server)| (0..server.channels.len()).map(move |c| (s, c)));
        channels.any(|(s, c)| is_there(s, c))
    }
}

fn join(channel: &str) -> Ask {
    Ask::Join(if channel.starts_with('#') {
        channel.into()
    } else {
        format!("#{channel}")
    })
}

/// As the log shows a bot whose address is not known.
pub fn bot_name(nick: &str) -> String {
    format!("Bot|{nick}|255.255.255.255")
}

pub fn packet_name(packet: &Packet) -> String {
    format!("Packet|{}|#{}|{}", packet.common.name(), packet.id, packet.best_size())
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use aws_lc_rs::digest;
    use serde_json::{Value, json};

    use super::*;
    use crate::model::{Channel, MAX_UNASKED, Server};

    const BEFORE: NetDate = NetDate(i64::MIN | 637_134_336_000_000_000);
    const MESSAGES: &str = include_str!("../tests/messages.jsonl");

    /// Only packets that are there already go on.
    #[test]
    fn nothing_new_when_there_is_too_much() {
        let mut bot = Bot::new(Common::new("wanted"));
        add(&mut bot, 1, "One.mkv", 0);
        bot.packets[0].common.enabled = true;
        let mut model = Model {
            servers: vec![server("#one", vec![bot])],
            ..Model::default()
        };
        let count = |model: &Model| -> Vec<usize> {
            let bots = model.servers[0].channels[0].bots.iter();
            bots.map(|bot| bot.packets.len()).collect()
        };
        read(&mut model, 0, 0, "new", "#1 1x [1M] New.mkv");
        assert_eq!(count(&model), [1, 1]);
        let bots = &model.servers[0].channels[0].bots;
        assert_eq!(model.unasked, bots[1].weight() + bots[1].packets[0].weight());

        assert_eq!(model.unasked_bots, 1);

        // what a bot says or names anew takes the place of what was there
        for text in [
            "Denied, You already have 1 item queued, Try Again Later",
            "Denied, You already have 22 items queued, Try Again Later",
            "#1 1x [1M] A.Longer.Name.mkv",
            "#1 1x [1M] N.mkv",
        ] {
            read(&mut model, 0, 0, "new", text);
            let bot = &model.servers[0].channels[0].bots[1];
            assert_eq!(model.unasked, bot.weight() + bot.packets[0].weight(), "{text}");
        }

        model.unasked = MAX_UNASKED / 10 * 11;
        for nick in ["new", "newer", "wanted"] {
            read(&mut model, 0, 0, nick, "#2 1x [1M] Two.mkv");
        }
        read(&mut model, 0, 0, "wanted", "#1 1x [2M] One.mkv");
        assert_eq!(model.servers[0].channels[0].bots[0].packets[0].size, 2 << 20);
        assert_eq!(count(&model), [1, 1]);
        // only new bots are too many
        (model.unasked, model.unasked_bots) = (0, crate::model::MAX_BOTS / 10 * 11);
        for nick in ["new", "newer"] {
            read(&mut model, 0, 0, nick, "#2 1x [1M] Two.mkv");
        }
        assert_eq!(count(&model), [1, 2]);
    }

    #[test]
    fn a_long_name_is_cut() {
        let mut model = Model {
            servers: vec![server("#one", vec![])],
            ..Model::default()
        };
        for _ in 0..2 {
            read(
                &mut model,
                0,
                0,
                "bot",
                &format!("#1 1x [1M] x{}", "é".repeat(MAX_NAME)),
            );
            let packets = &model.servers[0].channels[0].bots[0].packets;
            assert_eq!(packets.len(), 1);
            assert_eq!(packets[0].common.name(), format!("x{}", "é".repeat(255)));
        }
    }

    /// The map of the packets changes nothing.
    #[test]
    fn a_list_is_read_as_its_lines() {
        let there = || {
            let mut bot = Bot::new(Common::new("LAB|Bot"));
            for (id, name) in [(1, "One.mkv"), (2, "Two.mkv"), (2, "Again.mkv"), (3, "Three.mkv")] {
                add(&mut bot, id, name, i64::from(id == 3));
            }
            let mut other = Bot::new(Common {
                connected: true,
                ..Common::new("LAB|Bot")
            });
            add(&mut other, 7, "Elsewhere.mkv", 0);
            Model {
                servers: vec![server("#one", vec![bot]), server("#two", vec![other])],
                ..Model::default()
            }
        };
        let lines = [
            "** 5 packs **  2 of 3 slots open, Queue: 1/10, Record: 5.0KB/s",
            "#1  3x [4K] One.mkv",
            "#2  3x [8K] Two.New.mkv",
            "#3  3x [8K] Three.New.mkv",
            "#7  3x [4K] Elsewhere.mkv",
            "#7  3x [8K] Elsewhere.mkv",
            "#8  3x [8K] New.mkv",
            "#8  3x [8K] New.Again.mkv",
            "Join #three for more",
        ]
        .map(String::from);
        let (mut one, mut two) = (there(), there());
        let asks: Vec<Ask> = lines
            .iter()
            .flat_map(|line| read(&mut one, 0, 0, "LAB|Bot", line))
            .collect();
        let list_asks = read_list(&mut two, 0, 0, "LAB|Bot", &lines);
        // the packet with number 3, and each model has its own
        let own = |model: &Model| Ask::Disabled(model.bot((0, 0, 0)).packets[3].common.guid);
        assert_eq!((asks, list_asks), (vec![own(&one)], vec![own(&two)]));
        let packets = |model: &Model| -> Vec<_> {
            let packets = model.bot((0, 0, 0)).packets.iter();
            packets
                .map(|packet| (packet.id, packet.common.name().to_string(), packet.size))
                .collect()
        };
        assert_eq!(packets(&one), packets(&two));
        assert_eq!(packets(&two).len(), 6);
        // no answer to a request, and no channel to join
        let lines = ["** Invalid Pack Number, Try Again".into(), "please JOIN #more".into()];
        assert_eq!(read_list(&mut two, 0, 0, "LAB|Bot", &lines), []);
        assert_eq!(packets(&two).len(), 6);
    }

    fn add(bot: &mut Bot, id: i32, name: &str, enabled: i64) {
        bot.packets.push(Packet {
            common: Common {
                enabled: enabled > 0,
                enabled_time: NetDate(BEFORE.0 + enabled),
                ..Common::new(name)
            },
            id,
            size: 4096,
            real_size: 5000,
            real_name: Some("real".into()),
            last_updated: BEFORE,
            last_mentioned: BEFORE,
            indexed: Indexed::default(),
        });
    }

    fn server(channel: &str, bots: Vec<Bot>) -> Server {
        let mut channel = Channel::new(channel);
        channel.bots = bots;
        Server {
            common: Common::new(""),
            port: 6667,
            choice: None,
            error: None,
            channels: vec![channel],
        }
    }

    fn model(situation: &str) -> Model {
        let elsewhere = |connected, id, name| {
            ["LAB|Bot", "LAB|New"].map(|nick| {
                let mut bot = Bot::new(Common {
                    connected,
                    ..Common::new(nick)
                });
                add(&mut bot, id, name, 0);
                bot.packets[0].size = 1 << 20;
                bot
            })
        };
        let mut bot = Bot {
            info_speed_current: 10,
            info_speed_max: 20,
            info_slot_current: 1,
            info_slot_total: 3,
            info_queue_current: 2,
            info_queue_total: 4,
            queue_position: 7,
            queue_time: 70,
            ..Bot::new(Common::new("LAB|Bot"))
        };
        let asked = i64::from(situation != "unasked");
        add(&mut bot, 5, "Third.mkv", 0);
        add(&mut bot, 2, "Second.Film.2020.mkv", 2 * asked);
        add(&mut bot, 1, "First.Show.S01E01.mkv", 3 * asked);
        add(&mut bot, 3, "Caf.Dj.Vu.mkv", 4 * asked);
        add(&mut bot, 6, "Busy.mkv", 5 * asked);
        bot.packets[4].common.connected = true;
        add(&mut bot, 4, "", 0);
        bot.set_state(match situation {
            "waiting" | "unasked" => BotState::Waiting,
            "active" => BotState::Active,
            _ => BotState::Idle,
        });
        Model {
            servers: vec![
                server("#lab", vec![bot]),
                server("#other", elsewhere(true, 70, "Elsewhere.2020.mkv").into()),
                server("#third", elsewhere(false, 71, "Offline.2020.mkv").into()),
            ],
            ..Model::default()
        }
    }

    fn when(date: NetDate) -> &'static str {
        match date {
            BEFORE => "before",
            NetDate::NEVER => "never",
            _ => "now",
        }
    }

    fn describe(bot: Option<&Bot>, ids: &BTreeMap<Uuid, i32>) -> BTreeMap<String, String> {
        let Some(bot) = bot else { return BTreeMap::new() };
        let state = format!("{:?}", bot.state).to_lowercase();
        let waits_for = bot
            .queued_packet
            .map_or("nothing".into(), |guid| format!("#{}", ids[&guid]));
        let mut all = BTreeMap::from([
            (
                "connected".into(),
                if bot.common.connected { "yes" } else { "no" }.into(),
            ),
            (
                "state".into(),
                state + if bot.may_be_queued { ", may be queued" } else { "" },
            ),
            ("waits for".into(), waits_for),
            ("position".into(), bot.queue_position.to_string()),
            ("time".into(), bot.queue_time.to_string()),
            (
                "speed".into(),
                format!("{} of {}", bot.info_speed_current, bot.info_speed_max),
            ),
            (
                "slots".into(),
                format!("{} of {}", bot.info_slot_current, bot.info_slot_total),
            ),
            (
                "queue".into(),
                format!("{} of {}", bot.info_queue_current, bot.info_queue_total),
            ),
            ("message".into(), bot.last_message.as_deref().unwrap().into()),
            (
                "heard".into(),
                format!("{}, {}", when(bot.last_message_time), when(bot.last_contact)),
            ),
        ]);
        for packet in &bot.packets {
            let described = format!(
                "{}|{}|{}|{}|{}|{}|{}",
                packet.common.name(),
                packet.size,
                packet.real_name.as_deref().unwrap(),
                packet.real_size,
                if packet.common.enabled { "enabled" } else { "disabled" },
                when(packet.last_updated),
                when(packet.last_mentioned)
            );
            all.insert(format!("#{}", packet.id), described);
        }
        all
    }

    /// What a message changes, in one of the situations of a bot.
    fn changes(situation: &str, text: &str) -> BTreeMap<String, String> {
        let mut model = model(situation);
        let is_new = situation == "new";
        let packets = model.servers[0].channels[0].bots[0].packets.iter();
        let ids = packets.map(|packet| (packet.common.guid, packet.id)).collect();
        let bot = |model: &Model| describe(model.servers[0].channels[0].bots.get(usize::from(is_new)), &ids);
        let start = bot(&model);
        let asks = read(&mut model, 0, 0, if is_new { "LAB|New" } else { "lab|BOT" }, text);
        let end = bot(&model);

        let mut changes = BTreeMap::new();
        for key in start.keys().chain(end.keys()) {
            let now = end.get(key);
            if start.get(key) != now {
                let is_text = key == "message" && now.unwrap() == &names::without_irc_codes(text);
                let now = if is_text {
                    "this one"
                } else {
                    now.map_or("gone", String::as_str)
                };
                changes.insert(key.clone(), now.into());
            }
        }
        if !asks.is_empty() {
            let asks = asks.iter().map(|ask| match ask {
                Ask::Request(Wait::Command) => "request in 15".into(),
                Ask::Request(Wait::Bot) => "request in 240".into(),
                Ask::Request(Wait::Seconds(seconds)) => format!("request in {seconds}"),
                Ask::LeaveQueue => "leave the queue".into(),
                Ask::EndDownload => "end the download".into(),
                Ask::Join(channel) => format!("join {channel}"),
                Ask::JoinItsChannels => "join its channels".into(),
                Ask::List(command) => format!("list {command}"),
                Ask::Disabled(guid) => format!("disabled #{}", ids[guid]),
            });
            changes.insert("asks".into(), asks.collect::<Vec<String>>().join(", "));
        }
        if !is_new {
            assert_eq!(changes.remove("connected").as_deref(), Some("yes"));
        }
        changes
    }

    const ODD: &str = "\u{17F}|\u{212A}|\u{130}|\u{A0}|\u{663}|\u{1D7D3}|\u{1F600}|*|\x0304";

    fn mutations(text: &str) -> Vec<String> {
        let mut all = Vec::new();
        for (i, c) in text.char_indices() {
            let (before, after) = (&text[..i], &text[i + c.len_utf8()..]);
            let other = if c.is_lowercase() {
                c.to_uppercase().next()
            } else {
                c.to_lowercase().next()
            };
            let other = if c == 'ß' { c } else { other.unwrap() };
            all.push(before.into());
            all.push(format!("{before}{after}"));
            all.push(format!("{before}{c}{c}{after}"));
            all.push(format!("{before}{other}{after}"));
            for odd in ODD.split('|') {
                all.push(format!("{before}{odd}{after}"));
                all.push(format!("{before}{odd}{c}{after}"));
            }
        }
        all
    }

    fn check(line: &str) -> Option<(Value, Value)> {
        let recorded: Value = serde_json::from_str(line).unwrap();
        let text = recorded["text"].as_str().unwrap();
        let text = text.repeat(recorded["times"].as_u64().unwrap_or(1) as usize);
        let mut here = json!({ "text": recorded["text"] });
        for input in ["times", "mutations"] {
            if let Some(value) = recorded.get(input) {
                here[input] = value.clone();
            }
        }
        if recorded.get("mutations").is_some() {
            let results = mutations(&text).into_iter().map(|text| {
                let changes = changes("waiting", &text).into_iter();
                changes
                    .map(|(key, now)| format!("{key}={now}"))
                    .collect::<Vec<_>>()
                    .join("|")
            });
            let hash = digest::digest(&digest::SHA256, results.collect::<Vec<_>>().join("\n").as_bytes());
            here["sha256"] = hash
                .as_ref()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
                .into();
        } else {
            let idle = changes("idle", &text);
            for situation in ["idle", "waiting", "active", "unasked", "new"] {
                let result = changes(situation, &text);
                let usual = if situation == "new" { &BTreeMap::new() } else { &idle };
                if situation == "idle" || &result != usual {
                    here[situation] = json!(result);
                }
            }
        }
        (here != recorded).then_some((recorded, here))
    }

    #[test]
    fn messages_give_what_was_recorded() {
        names::tests::compare_with_recorded("messages.jsonl", MESSAGES, check);
    }

    #[test]
    fn no_line_takes_long() {
        for line in MESSAGES.lines() {
            let recorded: Value = serde_json::from_str(line).unwrap();
            let text = recorded["text"].as_str().unwrap();
            // the longest line XG takes
            let text = text.repeat((16 << 10) / text.len().max(1));
            let mut model = model("idle");
            let started = Instant::now();
            read(&mut model, 0, 0, "LAB|Bot", &text);
            assert!(started.elapsed().as_secs() < 2, "{line}");
        }
    }

    /// cargo test --release how_fast -- --ignored --nocapture
    #[test]
    #[ignore = "measures"]
    fn how_fast() {
        const ROUNDS: usize = 200_000;
        for (what, text) in [
            (
                "talk",
                "ciao a tutti, qualcuno ha visto l'ultimo episodio di ieri sera?",
            ),
            (
                "an unknown notice",
                "** Ti sto inviando il pacchetto #2 (\"Secondo.Film.2020.iTALiAN.mkv\"), di 700MB.",
            ),
            (
                "a known packet",
                "#4  12x [1.4G] A.Show.S01E02.iTALiAN.1080p.WEB.H264-LAB.mkv",
            ),
            (
                "the slots",
                "** 8 packs **  1 of 2 slots open, Queue: 0/20, Min: 5.0kB/s, Record: 59.3kB/s",
            ),
        ] {
            let mut model = model("idle");
            read(&mut model, 0, 0, "LAB|Bot", text);
            let started = Instant::now();
            for _ in 0..ROUNDS {
                read(&mut model, 0, 0, "LAB|Bot", text);
            }
            println!(
                "{what}: {:.0} a second",
                ROUNDS as f64 / started.elapsed().as_secs_f64()
            );
        }
        let private = || {
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let line = status.lines().find(|line| line.starts_with("RssAnon")).unwrap();
            line.split_whitespace().nth(1).unwrap().parse::<i64>().unwrap()
        };
        let before = private();
        let compiled = COMPILED.iter().filter(|expression| expression.get().is_some()).count();
        for (i, (_, _, expression)) in EXPRESSIONS.iter().enumerate() {
            COMPILED[i].get_or_init(|| compile(expression));
        }
        println!("the finder of texts: {} KB", TEXTS.0.memory_usage() >> 10);
        println!(
            "the other {} expressions: {} KB",
            EXPRESSIONS.len() - compiled,
            private() - before
        );
    }
}
