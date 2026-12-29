//! XG's objects in memory, with every column of the store, and what changed since the last tick.
//! An index path names an object only while the model stays locked: who comes back later has its GUID.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::Hash;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use uuid::Uuid;

use crate::arr_jobs::Jobs;
use crate::log::local;
use crate::names::lower;
use crate::search::Indexed;
use crate::space::Space;
use crate::store::Download;
use crate::words::Splitter;

/// A time as the store has it, that of .NET's `DateTime.ToBinary()`: two bits of kind, then 100 ns ticks since
/// year 1. A local time is stored as its UTC ticks. A time of no kind (written by XG 3.3) is a local
/// time stored as it is.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct NetDate(pub i64);

const UNIX_EPOCH_TICKS: i64 = 621_355_968_000_000_000;
pub const YEAR_2000_TICKS: i64 = 630_822_816_000_000_000;
const MAX_TICKS: i64 = 3_155_378_975_999_999_999;
const UTC: i64 = 1 << 62;

/// What XG keeps that nobody asked for, in bytes: 130,000 packets with names of 50 letters, more than the big
/// store of 100,000 that `check-image.py` starts on. While these are counted and removed XG takes about three
/// times as much, and has to stay far below 384 MB.
pub const MAX_UNASKED: usize = 24 << 20;
/// How many of these bots: a line from a user looks through all of the channel, and a big network has hundreds.
pub const MAX_BOTS: usize = 5000;

impl NetDate {
    /// `DateTime.MinValue.ToUniversalTime()`: it never happened
    pub const NEVER: NetDate = NetDate(UTC);

    pub const PER_SECOND: i64 = 10_000_000;
    pub const PER_DAY: i64 = 86_400 * NetDate::PER_SECOND;

    /// `DateTime.FromBinary()`; none for what is no date. A local time may be out of range by the
    /// time zone, below zero it wraps.
    pub fn from_binary(binary: i64) -> Option<NetDate> {
        let date = NetDate(binary);
        let wrapped = binary < 0 && binary & (UTC - 1) > UTC - NetDate::PER_DAY;
        (binary & (UTC - 1) <= MAX_TICKS || wrapped).then_some(date)
    }

    /// `new DateTime(ticks, DateTimeKind.Utc)`
    pub fn utc(ticks: i64) -> NetDate {
        NetDate(ticks | UTC)
    }

    /// Without the kind: in UTC, but for a time of no kind. One below zero is on the first day.
    pub fn ticks(self) -> i64 {
        match self.0 & (UTC - 1) {
            ticks @ ..=MAX_TICKS => ticks,
            wrapped => wrapped - UTC + NetDate::PER_DAY,
        }
    }

    /// Whole seconds since 1970, a half to the even one, as the search has them.
    pub fn seconds(self) -> i64 {
        ((self.utc_ticks() - UNIX_EPOCH_TICKS) as f64 / NetDate::PER_SECOND as f64).round_ties_even() as i64
    }

    /// `ToUniversalTime().Ticks`
    pub fn utc_ticks(self) -> i64 {
        let ticks = self.ticks();
        if self.0 >> 62 != 0 {
            return ticks;
        }
        let seconds = (ticks - UNIX_EPOCH_TICKS) / NetDate::PER_SECOND;
        in_range(ticks - utc_offset(seconds, |utc| local(utc).tm_gmtoff) * NetDate::PER_SECOND)
    }

    /// The same without the fraction.
    pub fn unix_seconds(self) -> i64 {
        (self.utc_ticks() - UNIX_EPOCH_TICKS).div_euclid(NetDate::PER_SECOND)
    }

    /// The time; none for one that never was, or before 2000.
    pub fn time(self) -> Option<SystemTime> {
        let ticks = self.utc_ticks();
        // the last ones are too many nanoseconds
        let since = u64::try_from(ticks - UNIX_EPOCH_TICKS).ok()?;
        (ticks >= YEAR_2000_TICKS).then(|| UNIX_EPOCH + Duration::from_micros(since / 10))
    }

    /// `DateTime.Now`
    pub fn now() -> NetDate {
        let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let ticks = UNIX_EPOCH_TICKS + (since.as_nanos() / 100) as i64;
        NetDate(ticks | i64::MIN)
    }

    /// `DateTime.ToUniversalTime().ToString("O")`; not for a date of no kind.
    pub fn utc_text(self) -> String {
        date_text(self.ticks()) + "Z"
    }

    /// In UTC, so many seconds ago
    pub fn ago(seconds: i64) -> NetDate {
        NetDate::utc(NetDate::now().ticks() - seconds * NetDate::PER_SECOND)
    }

    /// As /api/v1 writes it: ISO 8601 in UTC without trailing zeros, nothing for a year before 2000.
    pub fn iso(self) -> Option<String> {
        let is_shown = (YEAR_2000_TICKS..=MAX_TICKS).contains(&self.ticks());
        is_shown.then(|| self.json())
    }

    /// In UTC.
    pub fn json(self) -> String {
        trimmed(self.utc_ticks())
    }

    /// One in UTC, or without a zone, which is taken for UTC.
    pub fn from_json(text: &str) -> Option<NetDate> {
        let (date, time) = text.trim_end_matches('Z').split_once('T')?;
        let numbers = |text: &str, separator| -> Option<Vec<i64>> {
            let is_number = |part: &str| part.len() <= 7 && part.bytes().all(|c| c.is_ascii_digit());
            let digits = |part: &str| is_number(part).then(|| part.parse().ok())?;
            text.split(separator).map(digits).collect()
        };
        let (time, fraction) = time.split_once('.').unwrap_or((time, "0"));
        let ([year, month, day], [hour, minute, second]) = (&numbers(date, '-')?[..], &numbers(time, ':')?[..]) else {
            return None;
        };
        let right = (1..=9999).contains(year)
            && (1..=12).contains(month)
            && (1..=31).contains(day)
            && *hour < 24
            && *minute < 60
            && *second < 60;
        // days from a civil date, in years that start in March
        let y = year - i64::from(*month <= 2);
        let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * ((month + 9) % 12) + 2) / 5 + day - 1 - 719_468;
        let seconds = days * 86_400 + hour * 3600 + minute * 60 + second;
        let fraction = numbers(format!("{fraction:0<7}").get(..7)?, ' ')?[0];
        right.then_some(NetDate::utc(
            UNIX_EPOCH_TICKS + seconds * NetDate::PER_SECOND + fraction,
        ))
    }
}

/// The first or the last time there is, for one that the time zone takes beyond it.
fn in_range(ticks: i64) -> i64 {
    ticks.clamp(0, MAX_TICKS)
}

/// `yyyy-MM-ddTHH:mm:ss.fffffff`
fn date_text(ticks: i64) -> String {
    let ticks = ticks - UNIX_EPOCH_TICKS;
    let (seconds, fraction) = (
        ticks.div_euclid(NetDate::PER_SECOND),
        ticks.rem_euclid(NetDate::PER_SECOND),
    );
    let (days, time) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // days to a civil date, eras of 400 years from 0000-03-01
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{fraction:07}",
        time / 3600,
        time / 60 % 60,
        time % 60
    )
}

/// The first second of a day since 1970; none for a day that no month has.
pub fn seconds_of(year: i64, month: i64, day: i64) -> Option<i64> {
    // the days before a month, with March as the first
    let (y, m) = if month < 3 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + day - 1 - 719_468;
    let seconds = days * 86_400;
    let text = date_text(UNIX_EPOCH_TICKS + seconds * NetDate::PER_SECOND);
    text.starts_with(&format!("{year:04}-{month:02}-{day:02}T"))
        .then_some(seconds)
}

/// A file's time as XG 3.4 notes it in the store.
pub fn file_time(time: SystemTime) -> String {
    date_text(ticks_of(time)) + "Z"
}

fn ticks_of(time: SystemTime) -> i64 {
    let nanos = match time.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    };
    UNIX_EPOCH_TICKS + nanos.div_euclid(100) as i64
}

/// A time as /api/v1 writes it: ISO 8601 in UTC without trailing zeros.
pub fn iso(time: SystemTime) -> String {
    trimmed(ticks_of(time))
}

fn trimmed(ticks: i64) -> String {
    let text = date_text(ticks);
    text.trim_end_matches('0').trim_end_matches('.').to_string() + "Z"
}

/// Seconds to take from a local time for UTC; `at` gives them for a time in UTC. An hour that the clock
/// shows twice, or skips, is standard time.
fn utc_offset(local_seconds: i64, at: impl Fn(i64) -> i64) -> i64 {
    let around = [at(local_seconds - 86_400), at(local_seconds + 86_400)];
    let right = around
        .into_iter()
        .filter(|offset| at(local_seconds - offset) == *offset);
    right.min().unwrap_or(around[0].min(around[1]))
}

/// Two names that differ only in upper and lower case are the same after it.
pub fn lower_name(name: &str) -> String {
    name.chars().map(lower).collect()
}

/// The columns every table has.
pub struct Common {
    pub guid: Uuid,
    /// see `name()`
    pub name: Option<Box<str>>,
    pub enabled: bool,
    pub enabled_time: NetDate,
    pub connected_time: NetDate,
    /// not stored
    pub connected: bool,
}

impl Common {
    pub fn new(name: &str) -> Common {
        Common {
            guid: Uuid::new_v4(),
            name: Some(name.into()),
            enabled: false,
            enabled_time: NetDate::NEVER,
            connected_time: NetDate::NEVER,
            connected: false,
        }
    }

    /// The store may have none.
    pub fn name(&self) -> &str {
        self.name.as_deref().unwrap_or_default()
    }

    pub fn connect(&mut self) {
        self.connected = true;
        self.connected_time = NetDate::now();
    }

    /// False when it is so already.
    pub fn enable(&mut self, enabled: bool) -> bool {
        if self.enabled == enabled {
            return false;
        }
        self.enabled = enabled;
        if enabled {
            self.enabled_time = NetDate::now();
        }
        true
    }
}

/// Names of servers, channels and bots are the same in any case.
pub fn same_name(a: &str, b: &str) -> bool {
    a.trim().chars().map(lower).eq(b.trim().chars().map(lower))
}

/// How a server is searched: by the definition with this ID, or as the user set it by hand.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Choice {
    pub definition: Option<Box<str>>,
    /// the key of a search engine in a definition, `xdccEu`
    pub engine: Option<Box<str>>,
    pub season: Option<Box<str>>,
}

pub struct Server {
    pub common: Common,
    pub port: i32,
    /// none for one that is older than the choice
    pub choice: Option<Choice>,
    pub channels: Vec<Channel>,
}

impl Server {
    /// Where the channel is; its name may come without the `#`.
    pub fn channel(&self, name: &str) -> Option<usize> {
        let with_hash;
        let name = if name.starts_with('#') {
            name
        } else {
            with_hash = format!("#{name}");
            &with_hash
        };
        self.channels.iter().position(|c| same_name(c.common.name(), name))
    }
}

impl std::fmt::Display for Server {
    fn fmt(&self, to: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(to, "Server|{}|{}", self.common.name(), self.port)
    }
}

pub struct Channel {
    pub common: Common,
    pub topic: Option<Box<str>>,
    pub user_count: i32,
    pub ask_for_version: bool,
    pub message_after_connect: Option<Box<str>>,
    /// why XG could not join, 0 when it did; not stored
    pub error_code: i32,
    pub bots: Vec<Bot>,
}

impl Channel {
    pub fn new(name: &str) -> Channel {
        Channel {
            common: Common::new(name),
            topic: None,
            user_count: 0,
            ask_for_version: false,
            message_after_connect: None,
            error_code: 0,
            bots: Vec::new(),
        }
    }

    pub fn bot(&self, name: &str) -> Option<usize> {
        self.bots.iter().position(|b| same_name(b.common.name(), name))
    }
}

pub struct Bot {
    pub common: Common,
    pub last_message: Option<Box<str>>,
    pub last_message_time: NetDate,
    pub last_contact: NetDate,
    pub info_speed_max: i64,
    pub info_speed_current: i64,
    pub info_slot_total: i32,
    pub info_slot_current: i32,
    pub info_queue_total: i32,
    pub info_queue_current: i32,
    pub passive_dcc_time: NetDate,
    pub packets: Vec<Packet>,
    // what follows is not stored
    /// changed with `set_state()`
    pub state: BotState,
    /// the bot told of a free slot while XG was in its queue: XG asks again, but is still in the queue
    /// with `queued_packet`; until the next state
    pub may_be_queued: bool,
    /// the packet XG waits for, or waited for last
    pub queued_packet: Option<Uuid>,
    pub queue_position: i32,
    /// in seconds
    pub queue_time: i32,
    /// the last transfer could not be opened, or brought nothing
    pub has_network_problems: bool,
    /// of its transfers, in bytes a second
    pub speed: i64,
    /// `connected` and `passive_dcc_time` when its packets were indexed
    pub indexed: (bool, NetDate),
    /// which of all bots it is, in the order in which they came or were loaded
    pub arrival: i64,
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum BotState {
    #[default]
    Idle,
    Active,
    Waiting,
}

impl Bot {
    pub fn new(common: Common) -> Bot {
        static ARRIVALS: AtomicI64 = AtomicI64::new(0);
        Bot {
            arrival: ARRIVALS.fetch_add(1, Ordering::Relaxed),
            common,
            last_message: Some("".into()),
            last_message_time: NetDate::NEVER,
            last_contact: NetDate::NEVER,
            info_speed_max: 0,
            info_speed_current: 0,
            info_slot_total: 0,
            info_slot_current: 0,
            info_queue_total: 0,
            info_queue_current: 0,
            passive_dcc_time: NetDate::NEVER,
            packets: Vec::new(),
            state: BotState::Idle,
            may_be_queued: false,
            queued_packet: None,
            queue_position: 0,
            queue_time: 0,
            has_network_problems: false,
            speed: 0,
            indexed: (false, NetDate::NEVER),
        }
    }

    pub fn set_state(&mut self, state: BotState) {
        self.state = state;
        self.may_be_queued = false;
        if state == BotState::Waiting {
            self.queued_packet = self.oldest_active_packet().map(|packet| packet.common.guid);
        }
    }

    /// Only when the bot is in the state `from`.
    pub fn change_state(&mut self, from: BotState, to: BotState) {
        if self.state == from {
            self.set_state(to);
        }
    }

    /// How much memory it takes without its packets.
    pub fn weight(&self) -> usize {
        size_of::<Bot>() + self.common.name().len() + self.last_message.as_deref().map_or(0, str::len)
    }

    /// Whether XG wants a packet from it.
    pub fn is_wanted(&self) -> bool {
        self.packets.iter().any(|packet| packet.common.enabled)
    }

    /// The packet that was asked for first.
    pub fn oldest_active_packet(&self) -> Option<&Packet> {
        let active = self.packets.iter().filter(|packet| packet.common.enabled);
        active.min_by_key(|packet| packet.common.enabled_time.ticks())
    }
}

pub struct Packet {
    pub common: Common,
    pub id: i32,
    pub size: i64,
    pub real_size: i64,
    pub real_name: Option<Box<str>>,
    pub last_updated: NetDate,
    pub last_mentioned: NetDate,
    pub indexed: Indexed,
}

impl Bot {
    /// Whether it asked for a passive DCC in the last seven days: XG may not be able to download from it.
    pub fn offers_passive_dcc_only(&self) -> bool {
        self.passive_dcc_time.utc_ticks() > NetDate::now().ticks() - 7 * NetDate::PER_DAY
    }
}

impl Packet {
    /// The same for every copy of a packet that a bot offers in several channels.
    fn offer(&self) -> (i32, i64, &str) {
        (self.id, self.size, self.common.name())
    }

    /// How much memory it takes.
    pub fn weight(&self) -> usize {
        size_of::<Packet>() + self.common.name().len() + self.real_name.as_deref().map_or(0, str::len)
    }

    pub fn title(&self) -> &str {
        match &self.real_name {
            Some(name) if !name.trim().is_empty() => name,
            _ => self.common.name(),
        }
    }

    pub fn best_size(&self) -> i64 {
        if self.real_size > 0 { self.real_size } else { self.size }
    }
}

pub struct File {
    pub common: Common,
    pub tmp_name: Option<Box<str>>,
    pub size: i64,
    pub current_size: i64,
    // what follows is not stored
    pub speed: i64,
    /// the packet that sends it now
    pub packet: Option<Uuid>,
    /// that packet's bot
    pub bot: BotId,
    /// the packet whose part it is, as the one that sent the last of it, and since when that was wanted; none
    /// when it is of an earlier run of XG
    pub origin: Option<(Uuid, i64)>,
}

impl File {
    pub fn new(name: &str, tmp_name: &str, size: i64) -> File {
        File {
            common: Common::new(name),
            tmp_name: Some(tmp_name.into()),
            size,
            current_size: 0,
            speed: 0,
            packet: None,
            bot: BotId::default(),
            origin: None,
        }
    }

    pub fn is_complete(&self) -> bool {
        self.current_size >= self.size
    }
}

impl std::fmt::Display for File {
    fn fmt(&self, to: &mut std::fmt::Formatter) -> std::fmt::Result {
        let tmp_name = self.tmp_name.as_deref().unwrap_or_default();
        write!(to, "File|{}|{}|{tmp_name}", self.common.name(), self.size)
    }
}

pub struct Search {
    pub common: Common,
    pub size: i64,
}

pub struct ApiKey {
    pub common: Common,
    pub error_count: i32,
    pub success_count: i32,
}

/// Where a bot is while the model stays locked: its server, its channel and its own index.
pub type BotAt = (usize, usize, usize);
/// The same bot later on, by GUID: its server, its channel and itself.
pub type BotId = (Uuid, Uuid, Uuid);

/// Where an object is: the indexes of its server, channel, bot and packet, or the one in its list.
/// In this order a parent comes before its children.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Key {
    Server(usize),
    Channel(usize, usize),
    Bot(usize, usize, usize),
    Packet(usize, usize, usize, usize),
    File(usize),
    Search(usize),
    ApiKey(usize),
}

impl Key {
    /// Where the object is once another one is gone: none when it went too.
    pub fn without(self, gone: Key) -> Option<Key> {
        use Key::*;
        let moved = |at: usize, gone: usize| (at != gone).then(|| at - usize::from(at > gone));
        Some(match (self, gone) {
            (Server(s), Server(gone)) => Server(moved(s, gone)?),
            (Channel(s, c), Server(gone)) => Channel(moved(s, gone)?, c),
            (Bot(s, c, b), Server(gone)) => Bot(moved(s, gone)?, c, b),
            (Packet(s, c, b, p), Server(gone)) => Packet(moved(s, gone)?, c, b, p),
            (Channel(s, c), Channel(of, gone)) if s == of => Channel(s, moved(c, gone)?),
            (Bot(s, c, b), Channel(of, gone)) if s == of => Bot(s, moved(c, gone)?, b),
            (Packet(s, c, b, p), Channel(of, gone)) if s == of => Packet(s, moved(c, gone)?, b, p),
            (Bot(s, c, b), Bot(of, at, gone)) if (s, c) == (of, at) => Bot(s, c, moved(b, gone)?),
            (Packet(s, c, b, p), Bot(of, at, gone)) if (s, c) == (of, at) => Packet(s, c, moved(b, gone)?, p),
            (File(f), File(gone)) => File(moved(f, gone)?),
            (Search(s), Search(gone)) => Search(moved(s, gone)?),
            (ApiKey(k), ApiKey(gone)) => ApiKey(moved(k, gone)?),
            _ => self,
        })
    }
}

/// A file of a bot, as the bot announces it: so it is the same when the bot comes back. Without its size,
/// which a search of a network does not tell.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Grab {
    pub network: String,
    pub bot: String,
    pub name: String,
}

impl Grab {
    pub fn of(server: &Server, bot: &Bot, packet: &Packet) -> Grab {
        Grab {
            network: server.common.name().into(),
            bot: bot.common.name().into(),
            name: packet.common.name().into(),
        }
    }

    /// What a showcase lists, of any bot.
    pub fn listed(key: &str) -> Grab {
        Grab {
            network: String::new(),
            bot: String::new(),
            name: key.into(),
        }
    }
}

#[derive(Default)]
pub struct Model {
    pub servers: Vec<Server>,
    pub files: Vec<File>,
    pub searches: Vec<Search>,
    pub api_keys: Vec<ApiKey>,
    /// of the *arr apps, in a file of their own
    pub jobs: Jobs,
    /// what happened since the hub last looked, in this order; true for a new object
    pub changed: Vec<(Key, bool)>,
    /// what the store does not have yet; true for a new object
    pub unsaved: BTreeMap<Key, bool>,
    /// the table and the GUID of what the store still has
    pub removed: Vec<(&'static str, Uuid)>,
    /// what of `unsaved` the store is writing now
    pub saving: BTreeMap<Key, bool>,
    /// something went while it writes: what it still has to write is at another place
    pub moved: bool,
    /// the downloads that ended and that the history does not have yet
    pub ended: Vec<Download>,
    /// those among them, or in the history, that came in the end
    pub not_failed: Vec<Download>,
    /// what the *arr apps grabbed, with the date XG had sent: they know a blocklisted release by it
    pub grabs: HashMap<Grab, NetDate>,
    /// those among them that the store does not have yet
    pub new_grabs: Vec<Grab>,
    /// how many times a packet was indexed
    pub indexings: u64,
    /// what went since the hub last looked, in this order and without packets
    pub gone: Vec<(Key, Uuid)>,
    // what follows is not stored
    pub space: Space,
    /// the memory of the packets that nobody asked for and of the bots without another one. Only what comes is added: `make_room()`
    /// counts again
    pub unasked: usize,
    pub unasked_bots: usize,
    /// XG has ports for passive DCC
    pub passive_dcc: bool,
    /// why a packet is given up, when that is known better than its bot tells
    pub reasons: HashMap<Uuid, String>,
}

impl Model {
    /// The first date stays: it is sent from then on.
    pub fn remember(&mut self, grab: Grab, sent: NetDate) {
        if !self.grabs.contains_key(&grab) {
            self.new_grabs.push(grab.clone());
            self.grabs.insert(grab, sent);
        }
    }

    pub fn touch(&mut self, key: Key) {
        self.changed.push((key, false));
        self.unsaved.entry(key).or_insert(false);
        self.index(key, false);
    }

    pub fn added(&mut self, key: Key) {
        self.changed.push((key, true));
        self.unsaved.insert(key, true);
        self.index(key, true);
    }

    /// Follows a change for the search. The packets of a bot only change with what `Bot::indexed` holds.
    fn index(&mut self, key: Key, added: bool) {
        let (Key::Bot(s, c, b) | Key::Packet(s, c, b, _)) = key else {
            return;
        };
        let bot = &mut self.servers[s].channels[c].bots[b];
        if let Key::Bot(..) = key {
            let now = (bot.common.connected, bot.passive_dcc_time);
            if std::mem::replace(&mut bot.indexed, now) == now && !added {
                return;
            }
        }
        let passive = bot.offers_passive_dcc_only();
        let packets = match key {
            Key::Packet(.., p) => &mut bot.packets[p..=p],
            _ => &mut bot.packets[..],
        };
        let mut splitter = Splitter::default();
        for packet in packets {
            self.indexings += 1;
            packet.index(self.indexings, passive, &mut splitter);
        }
    }

    /// Only at the start: all that the store has.
    pub fn index_all(&mut self) {
        let mut splitter = Splitter::default();
        for bot in self
            .servers
            .iter_mut()
            .flat_map(|s| &mut s.channels)
            .flat_map(|c| &mut c.bots)
        {
            bot.indexed = (bot.common.connected, bot.passive_dcc_time);
            let passive = bot.offers_passive_dcc_only();
            for packet in &mut bot.packets {
                self.indexings += 1;
                packet.index(self.indexings, passive, &mut splitter);
            }
        }
    }

    /// Counts a request with an API key: whether the key is there and enabled.
    pub fn uses(&mut self, guid: Uuid) -> bool {
        let Some(index) = self.api_keys.iter().position(|key| key.common.guid == guid) else {
            return false;
        };
        let key = &mut self.api_keys[index];
        let enabled = key.common.enabled;
        let count = if enabled {
            &mut key.success_count
        } else {
            &mut key.error_count
        };
        *count = count.wrapping_add(1);
        self.touch(Key::ApiKey(index));
        enabled
    }

    /// The server with that name, whatever its port.
    pub fn server(&self, name: &str) -> Option<usize> {
        self.servers.iter().position(|s| same_name(s.common.name(), name))
    }

    /// XG is no longer in the channel: it does not see the bots there.
    pub fn disconnect_channel(&mut self, s: usize, c: usize) {
        self.touch(Key::Channel(s, c));
        self.servers[s].channels[c].common.connected = false;
        for b in 0..self.servers[s].channels[c].bots.len() {
            let connected = &mut self.servers[s].channels[c].bots[b].common.connected;
            if std::mem::take(connected) {
                self.touch(Key::Bot(s, c, b));
            }
        }
    }

    pub fn disconnect_server(&mut self, s: usize) {
        self.touch(Key::Server(s));
        self.servers[s].common.connected = false;
        for c in 0..self.servers[s].channels.len() {
            self.disconnect_channel(s, c);
        }
    }

    /// Takes out an object with all that is below it. Those after it move up.
    pub fn remove(&mut self, key: Key) {
        let (table, guid) = match key {
            Key::Server(s) => ("server", self.servers.remove(s).common.guid),
            Key::Channel(s, c) => ("channel", self.servers[s].channels.remove(c).common.guid),
            Key::File(f) => ("file", self.files.remove(f).common.guid),
            Key::Search(s) => ("search", self.searches.remove(s).common.guid),
            Key::ApiKey(k) => ("api_key", self.api_keys.remove(k).common.guid),
            Key::Bot(..) | Key::Packet(..) => unreachable!("they go with their channel"),
        };
        let left = |(of, added): (Key, bool)| Some((of.without(key)?, added));
        self.changed = std::mem::take(&mut self.changed).into_iter().filter_map(left).collect();
        for keys in [&mut self.unsaved, &mut self.saving] {
            *keys = std::mem::take(keys).into_iter().filter_map(left).collect();
        }
        self.removed.push((table, guid));
        self.gone.push((key, guid));
        self.moved = true;
        if let Key::Channel(s, _) = key {
            self.touch(Key::Server(s));
        }
    }

    /// Removes the packets of a bot from the number `first` on. Those that take their places are written
    /// again as if they were new: the store may be in the middle of a batch that has the old places.
    pub fn remove_packets(&mut self, s: usize, c: usize, b: usize, first: i32) {
        let packets = &mut self.servers[s].channels[c].bots[b].packets;
        let Some(place) = packets.iter().position(|packet| packet.id >= first) else {
            return;
        };
        let gone = packets.extract_if(place.., |packet| packet.id >= first);
        self.removed.extend(gone.map(|packet| ("packet", packet.common.guid)));
        let left = packets.len();
        let is_there =
            |key: &Key| !matches!(*key, Key::Packet(ks, kc, kb, p) if (ks, kc, kb) == (s, c, b) && p >= left);
        self.changed.retain(|(key, _)| is_there(key));
        self.unsaved.retain(|key, _| is_there(key));
        self.saving.retain(|key, _| is_there(key));
        for p in place..left {
            self.unsaved.insert(Key::Packet(s, c, b, p), true);
        }
    }

    pub fn file(&self, guid: Uuid) -> Option<usize> {
        self.files.iter().position(|file| file.common.guid == guid)
    }

    pub fn find_server(&self, guid: Uuid) -> Option<usize> {
        self.servers.iter().position(|server| server.common.guid == guid)
    }

    /// The indexes of its server and of the channel.
    pub fn find_channel(&self, guid: Uuid) -> Option<(usize, usize)> {
        let at = |server: &Server| server.channels.iter().position(|channel| channel.common.guid == guid);
        let mut servers = self.servers.iter().enumerate();
        servers.find_map(|(s, server)| Some((s, at(server)?)))
    }

    /// None for a bot that is gone.
    pub fn find_bot(&self, (server, channel, bot): BotId) -> Option<BotAt> {
        let s = self.find_server(server)?;
        let c = self.servers[s].channels.iter().position(|c| c.common.guid == channel)?;
        let bots = &self.servers[s].channels[c].bots;
        Some((s, c, bots.iter().position(|b| b.common.guid == bot)?))
    }

    pub fn bot_id(&self, (s, c, b): BotAt) -> BotId {
        let server = &self.servers[s];
        let channel = &server.channels[c];
        (server.common.guid, channel.common.guid, channel.bots[b].common.guid)
    }

    /// Where the packet is, and the packet: its bot may no longer have it.
    pub fn packet(&self, bot: BotId, guid: Uuid) -> Option<((BotAt, usize), &Packet)> {
        let at = self.find_bot(bot)?;
        let packets = &self.bot(at).packets;
        let p = packets.iter().position(|packet| packet.common.guid == guid)?;
        Some(((at, p), &packets[p]))
    }

    /// Call `renamed()` after a change of its name.
    pub fn packet_mut(&mut self, ((s, c, b), p): (BotAt, usize)) -> &mut Packet {
        self.touch(Key::Packet(s, c, b, p));
        &mut self.servers[s].channels[c].bots[b].packets[p]
    }

    /// The search finds a packet by the name it had here.
    pub fn renamed(&mut self, ((s, c, b), p): (BotAt, usize)) {
        self.touch(Key::Packet(s, c, b, p));
    }

    /// The packet to ask the bot for: the one that was wanted first and does not wait for free space.
    pub fn next_packet(&self, bot: BotAt) -> Option<&Packet> {
        let packets = self.bot(bot).packets.iter();
        let wanted = packets.filter(|packet| packet.common.enabled && !self.space.is_held(packet.common.guid));
        wanted.min_by_key(|packet| packet.common.enabled_time.ticks())
    }

    pub fn bot(&self, (s, c, b): BotAt) -> &Bot {
        &self.servers[s].channels[c].bots[b]
    }

    /// `touch()` it again after a change of what `Bot::indexed` holds.
    pub fn bot_mut(&mut self, (s, c, b): BotAt) -> &mut Bot {
        self.touch(Key::Bot(s, c, b));
        &mut self.servers[s].channels[c].bots[b]
    }

    pub fn keys(&self) -> Vec<Key> {
        let mut keys = Vec::new();
        for (s, server) in self.servers.iter().enumerate() {
            keys.push(Key::Server(s));
            for (c, channel) in server.channels.iter().enumerate() {
                keys.push(Key::Channel(s, c));
                for (b, bot) in channel.bots.iter().enumerate() {
                    keys.push(Key::Bot(s, c, b));
                    keys.extend((0..bot.packets.len()).map(|p| Key::Packet(s, c, b, p)));
                }
            }
        }
        keys.extend((0..self.files.len()).map(Key::File));
        keys.extend((0..self.searches.len()).map(Key::Search));
        keys.extend((0..self.api_keys.len()).map(Key::ApiKey));
        keys
    }

    /// Only at the start, before anything has a key. Keeps the first of the servers, channels, bots and
    /// packets that are there twice, and one copy of a packet that a bot offers in several channels:
    /// how many of these went.
    pub fn remove_duplicates(&mut self) -> usize {
        let removed = &mut self.removed;
        keep_first(&mut self.servers, "server", removed, |s| {
            (&s.common, s.common.name.clone())
        });
        for server in &mut self.servers {
            keep_first(&mut server.channels, "channel", removed, |c| {
                (&c.common, c.common.name.clone())
            });
            for channel in &mut server.channels {
                keep_first(&mut channel.bots, "bot", removed, |b| {
                    (&b.common, b.common.name.clone())
                });
                for bot in &mut channel.bots {
                    keep_first(&mut bot.packets, "packet", removed, |p| (&p.common, p.id));
                }
            }
        }

        self.remove_packet_copies()
    }

    /// Keeps one copy of a packet that a bot offers in several channels, first that of a bot that is
    /// online: how many went. One that is asked for or comes stays.
    pub fn remove_packet_copies(&mut self) -> usize {
        let mut bots: HashMap<String, Vec<&Bot>> = HashMap::new();
        for bot in self.servers.iter().flat_map(|s| &s.channels).flat_map(|c| &c.bots) {
            bots.entry(lower_name(bot.common.name().trim())).or_default().push(bot);
        }
        let mut copies = HashSet::new();
        for mut same in bots.into_values().filter(|same| same.len() > 1) {
            same.sort_by_key(|bot| !bot.common.connected);
            let busy = |p: &&Packet| p.common.enabled || p.common.connected;
            let packets = || same.iter().flat_map(|bot| &bot.packets);
            let mut kept: HashSet<_> = packets().filter(busy).map(Packet::offer).collect();
            let others = packets().filter(|p| !busy(p));
            copies.extend(others.filter(|p| !kept.insert(p.offer())).map(|p| p.common.guid));
        }
        self.remove_all("packet", &copies);
        copies.len()
    }

    /// Removes the bots of the channels XG is in that left before `since` and have no packet that is
    /// asked for: how many went.
    pub fn remove_offline_bots(&mut self, since: NetDate) -> usize {
        let channels = self.servers.iter().filter(|s| s.common.connected);
        let channels = channels.flat_map(|s| &s.channels).filter(|c| c.common.connected);
        let offline = |bot: &&Bot| {
            !bot.common.connected
                && bot.last_contact.ticks() < since.ticks()
                && !bot.packets.iter().any(|p| p.common.enabled)
        };
        let bots = channels.flat_map(|c| &c.bots).filter(offline);
        let bots = bots.map(|bot| bot.common.guid).collect();
        self.remove_all("bot", &bots);
        bots.len()
    }

    /// Whether nothing more is kept that nobody asked for, until `make_room()`.
    pub fn is_full(&self) -> bool {
        self.unasked >= MAX_UNASKED || self.unasked_bots >= MAX_BOTS
    }

    /// Whether a packet that nobody asked for is left out until `make_room()`: a little above, so that this
    /// happens only when more comes than that can keep up with.
    pub fn is_over(&self, is_new_bot: bool) -> bool {
        self.unasked >= MAX_UNASKED / 10 * 11 || is_new_bot && self.unasked_bots >= MAX_BOTS / 10 * 11
    }

    /// When there is too much that nobody asked for, a tenth of it goes, bot by bot: first those that left, then
    /// those not heard since `since`, each the longest silent one first, then the newest ones. One with a packet
    /// that is wanted, sent or of a job stays with these packets, only its others go. How many bots and packets
    /// went.
    pub fn make_room(&mut self, since: NetDate) -> (usize, usize) {
        if !self.is_full() {
            return (0, 0);
        }
        let of_jobs = self.jobs.packets();
        let is_busy = |p: &Packet| p.common.enabled || p.common.connected || of_jobs.contains(&p.common.guid);
        let mut bots = Vec::new();
        for channel in self.servers.iter().flat_map(|server| &server.channels) {
            for bot in &channel.bots {
                let heard = bot.last_contact.utc_ticks().max(bot.common.connected_time.utc_ticks());
                let turn = if channel.common.connected && !bot.common.connected {
                    (0, heard)
                } else if heard < since.utc_ticks() {
                    (1, heard)
                } else {
                    (2, -bot.arrival)
                };
                let others = bot.packets.iter().filter(|packet| !is_busy(packet));
                let (count, weight) = others.fold((0, 0), |(count, sum), packet| (count + 1, sum + packet.weight()));
                let goes = count == bot.packets.len();
                let weight = weight + if goes { bot.weight() } else { 0 };
                bots.push((turn, bot.common.guid, weight, goes));
            }
        }
        self.unasked = bots.iter().map(|(_, _, weight, _)| weight).sum();
        self.unasked_bots = bots.iter().filter(|(.., goes)| *goes).count();
        // nearly is enough, else it would be full again at once
        if self.unasked < MAX_UNASKED / 20 * 19 && self.unasked_bots < MAX_BOTS / 20 * 19 {
            return (0, 0);
        }
        bots.sort_unstable();
        let (mut gone, mut emptied) = (HashSet::new(), HashSet::new());
        for (_, bot, weight, goes) in bots {
            let is_light = self.unasked <= MAX_UNASKED / 10 * 9;
            if is_light && self.unasked_bots <= MAX_BOTS / 10 * 9 {
                break;
            }
            if goes {
                self.unasked_bots -= 1;
                gone.insert(bot);
            } else if is_light {
                continue;
            } else {
                emptied.insert(bot);
            }
            self.unasked -= weight;
        }
        let (mut count, mut packets) = (0, HashSet::new());
        let channels = self.servers.iter().flat_map(|server| &server.channels);
        for bot in channels.flat_map(|channel| &channel.bots) {
            if gone.contains(&bot.common.guid) {
                count += bot.packets.len();
            } else if emptied.contains(&bot.common.guid) {
                let others = bot.packets.iter().filter(|packet| !is_busy(packet));
                packets.extend(others.map(|packet| packet.common.guid));
            }
        }
        self.remove_all("bot", &gone);
        self.remove_all("packet", &packets);
        (gone.len(), count + packets.len())
    }

    /// Removes bots or packets, while no batch of the store is written. What is left of them gets its new
    /// place in what changed.
    fn remove_all(&mut self, table: &'static str, guids: &HashSet<Uuid>) {
        if guids.is_empty() {
            return;
        }
        let noted = |key: Key, added: bool| {
            let moves = matches!(key, Key::Bot(..) | Key::Packet(..));
            (key, added, moves.then(|| self.guid(key)))
        };
        let changed: Vec<_> = self.changed.iter().map(|&(key, added)| noted(key, added)).collect();
        let unsaved: Vec<_> = self.unsaved.iter().map(|(&key, &added)| noted(key, added)).collect();
        let mut others = Vec::new();
        for (s, server) in self.servers.iter_mut().enumerate() {
            for (c, channel) in server.channels.iter_mut().enumerate() {
                let count = channel.bots.len();
                // the last one first: the places of the others stay right
                let gone = channel.bots.iter().enumerate().rev();
                let gone = gone.map(|(b, bot)| (Key::Bot(s, c, b), bot.common.guid));
                self.gone.extend(gone.filter(|(_, guid)| guids.contains(guid)));
                channel.bots.retain(|bot| !guids.contains(&bot.common.guid));
                if channel.bots.len() < count {
                    others.push((Key::Channel(s, c), false));
                }
                for (b, bot) in channel.bots.iter_mut().enumerate() {
                    let count = bot.packets.len();
                    bot.packets.retain(|p| !guids.contains(&p.common.guid));
                    if bot.packets.len() < count {
                        others.push((Key::Bot(s, c, b), false));
                    }
                }
            }
        }
        let wanted: HashSet<Uuid> = changed.iter().chain(&unsaved).filter_map(|noted| noted.2).collect();
        let places = self.keys().into_iter().map(|key| (self.guid(key), key));
        let places: HashMap<Uuid, Key> = places.filter(|(guid, _)| wanted.contains(guid)).collect();
        let now = |(key, added, guid): (Key, bool, Option<Uuid>)| match guid {
            Some(guid) => places.get(&guid).map(|&key| (key, added)),
            None => Some((key, added)),
        };
        self.changed = changed.into_iter().filter_map(now).chain(others).collect();
        self.unsaved = unsaved.into_iter().filter_map(now).collect();
        self.removed.extend(guids.iter().map(|guid| (table, *guid)));
    }

    fn guid(&self, key: Key) -> Uuid {
        let common = match key {
            Key::Server(s) => &self.servers[s].common,
            Key::Channel(s, c) => &self.servers[s].channels[c].common,
            Key::Bot(s, c, b) => &self.servers[s].channels[c].bots[b].common,
            Key::Packet(s, c, b, p) => &self.servers[s].channels[c].bots[b].packets[p].common,
            Key::File(f) => &self.files[f].common,
            Key::Search(s) => &self.searches[s].common,
            Key::ApiKey(k) => &self.api_keys[k].common,
        };
        common.guid
    }
}

fn keep_first<T, K: Eq + Hash>(
    list: &mut Vec<T>,
    table: &'static str,
    removed: &mut Vec<(&'static str, Uuid)>,
    key: impl Fn(&T) -> (&Common, K),
) {
    let mut kept = HashSet::new();
    list.retain(|item| {
        let (common, key) = key(item);
        let first = kept.insert(key);
        if !first {
            removed.push((table, common.guid));
        }
        first
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn dates_are_read() {
        // new DateTime(2026, 12, 22, 10, 15, 0, Utc).AddTicks(1234500).ToBinary()
        let ticks = UNIX_EPOCH_TICKS + 1_797_934_500 * NetDate::PER_SECOND + 1_234_500;
        assert_eq!(NetDate(ticks | 1 << 62).iso().unwrap(), "2026-12-22T10:15:00.12345Z");
        assert_eq!(NetDate(ticks | i64::MIN).iso().unwrap(), "2026-12-22T10:15:00.12345Z");
        assert_eq!(
            NetDate((YEAR_2000_TICKS + 59 * 86_400 * NetDate::PER_SECOND) | 1 << 62)
                .iso()
                .unwrap(),
            "2000-02-29T00:00:00Z"
        );
        assert_eq!(NetDate::NEVER.iso(), None);
        assert_eq!(NetDate(0).iso(), None);
        // MinValue in a zone east of Greenwich: below zero, wrapped
        assert_eq!(NetDate(i64::MIN | ((1 << 62) - 36_000_000_000)).iso(), None);
        assert!(NetDate::now().0 < 0 && NetDate::now().iso().is_some());
    }

    #[test]
    fn dates_that_are_none() {
        for (binary, good) in [
            (0, true),
            (MAX_TICKS, true),
            (MAX_TICKS + 1, false),
            (MAX_TICKS | UTC, true),
            ((MAX_TICKS + 1) | UTC, false),
            (i64::MIN, true),
            (i64::MIN | (UTC - NetDate::PER_DAY / 24), true),
            (i64::MIN | (UTC - NetDate::PER_DAY), false),
        ] {
            assert_eq!(NetDate::from_binary(binary).is_some(), good, "{binary}");
        }
    }

    #[test]
    fn dates_at_the_limits_have_a_time_that_can_be_written() {
        let last = || NetDate::utc(MAX_TICKS).time().map(httpdate::fmt_http_date);
        assert_eq!(last().unwrap(), "Fri, 31 Dec 9999 23:59:59 GMT");
        // what is outside in UTC, by the time zone
        assert_eq!(in_range(MAX_TICKS + 1), MAX_TICKS);
        assert_eq!(in_range(-1), 0);
        assert_eq!(NetDate(i64::MIN | (UTC - NetDate::PER_DAY / 24)).time(), None);
    }

    #[test]
    fn the_time_of_a_file() {
        let time = UNIX_EPOCH + std::time::Duration::from_nanos(1_577_836_800_123_456_789);
        assert_eq!(file_time(time), "2020-01-01T00:00:00.1234567Z");
        let before = UNIX_EPOCH - std::time::Duration::from_nanos(100);
        assert_eq!(file_time(before), "1969-12-31T23:59:59.9999999Z");
    }

    /// Times of Rome.
    #[test]
    fn local_times_become_utc() {
        // summer time from 1711846800 to 1729990800
        let rome = |utc| {
            if (1_711_846_800..1_729_990_800).contains(&utc) {
                7200
            } else {
                3600
            }
        };
        for (local, hours) in [
            (1_704_110_400, 1), // 2024-01-01 12:00
            (1_719_835_200, 2), // 2024-07-01 12:00
            (1_711_852_200, 1), // 2024-03-31 02:30, skipped
            (1_729_996_200, 1), // 2024-10-27 02:30, twice
        ] {
            assert_eq!(utc_offset(local, rome), hours * 3600, "{local}");
        }
    }

    #[test]
    fn a_date_for_other_programs() {
        // new DateTime(2026, 12, 22, 10, 15, 0, Utc).AddTicks(1234500)
        let ticks = UNIX_EPOCH_TICKS + 1_797_934_500 * NetDate::PER_SECOND + 1_234_500;
        assert_eq!(NetDate::utc(ticks).utc_text(), "2026-12-22T10:15:00.1234500Z");
    }

    #[test]
    fn where_an_object_is_once_another_is_gone() {
        use Key::*;
        for (key, gone, left) in [
            (Server(2), Server(1), Some(Server(1))),
            (Server(0), Server(1), Some(Server(0))),
            (Server(1), Server(1), None),
            (Packet(1, 2, 3, 4), Server(1), None),
            (Packet(2, 2, 3, 4), Server(1), Some(Packet(1, 2, 3, 4))),
            (Bot(1, 2, 3), Channel(1, 2), None),
            (Bot(1, 3, 3), Channel(1, 2), Some(Bot(1, 2, 3))),
            (Channel(0, 3), Channel(1, 2), Some(Channel(0, 3))),
            (Server(1), Channel(1, 2), Some(Server(1))),
            (Bot(1, 2, 3), Bot(1, 2, 0), Some(Bot(1, 2, 2))),
            (Bot(1, 1, 3), Bot(1, 2, 0), Some(Bot(1, 1, 3))),
            (Packet(1, 2, 3, 4), Bot(1, 2, 0), Some(Packet(1, 2, 2, 4))),
            (Packet(1, 2, 3, 4), Bot(1, 2, 3), None),
            (File(1), Search(0), Some(File(1))),
            (File(1), File(0), Some(File(0))),
            (ApiKey(1), ApiKey(1), None),
        ] {
            assert_eq!(key.without(gone), left, "{key:?} without {gone:?}");
        }
    }

    fn common(name: &str, connected: bool) -> Common {
        Common {
            connected,
            ..Common::new(name)
        }
    }

    #[test]
    fn a_date_without_a_zone_sorts_as_a_local_one() {
        // the zone is that of the whole program: once more, two hours east of Greenwich
        if std::env::var("TZ").as_deref() != Ok("XXX-2") {
            let name = "model::tests::a_date_without_a_zone_sorts_as_a_local_one";
            let mut again = std::process::Command::new(std::env::current_exe().unwrap());
            let again = again.env("TZ", "XXX-2").args(["--exact", name]).output().unwrap();
            let output = String::from_utf8_lossy(&again.stdout);
            return assert!(again.status.success() && output.contains("1 passed"), "{output}");
        }
        let noon = YEAR_2000_TICKS + NetDate::PER_DAY / 2;
        assert_eq!(NetDate(noon).seconds(), NetDate::utc(noon).seconds() - 7200);
        assert_eq!(NetDate(noon).iso().unwrap(), "2000-01-01T10:00:00Z");
        // the others are in UTC already
        assert_eq!(NetDate(noon | i64::MIN).seconds(), NetDate::utc(noon).seconds());
    }

    /// A server whose channels have these bots: their name, whether they are online, and the numbers of
    /// their packets.
    pub fn server(name: &str, connected: bool, channels: &[&[(&str, bool, &[i32])]]) -> Server {
        let packet = |&id: &i32| Packet {
            common: Common::new(&format!("packet {id}")),
            id,
            size: 1,
            real_size: 0,
            real_name: None,
            last_updated: NetDate::NEVER,
            last_mentioned: NetDate::NEVER,
            indexed: Default::default(),
        };
        let bot = |&(name, online, packets): &(&str, bool, &[i32])| Bot {
            packets: packets.iter().map(packet).collect(),
            ..Bot::new(common(name, online))
        };
        let channel = |bots: &&[(&str, bool, &[i32])]| Channel {
            common: common("#channel", connected),
            bots: bots.iter().map(bot).collect(),
            ..Channel::new("#channel")
        };
        Server {
            common: Common {
                enabled: true,
                ..common(name, connected)
            },
            port: 6667,
            choice: None,
            channels: channels.iter().map(channel).collect(),
        }
    }

    fn model(channels: &[&[(&str, bool, &[i32])]]) -> Model {
        Model {
            servers: vec![server("irc.test", true, channels)],
            ..Model::default()
        }
    }

    fn left(model: &Model) -> Vec<(&str, Vec<i32>)> {
        let bots = model.servers[0].channels.iter().flat_map(|channel| &channel.bots);
        bots.map(|bot| (bot.common.name(), bot.packets.iter().map(|packet| packet.id).collect()))
            .collect()
    }

    #[test]
    fn bots_that_left_go() {
        let mut model = model(&[
            &[
                ("gone", false, &[1, 2]),
                ("online", true, &[3]),
                ("busy", false, &[4]),
                ("just left", false, &[5]),
            ],
            &[("gone too", false, &[]), ("elsewhere", false, &[6])],
        ]);
        let bots = &mut model.servers[0].channels[0].bots;
        bots[2].packets[0].common.enabled = true;
        bots[3].last_contact = NetDate::now();
        model.added(Key::Packet(0, 0, 3, 0));
        model.touch(Key::Bot(0, 0, 3));
        model.touch(Key::Bot(0, 0, 0));
        model.touch(Key::Server(0));
        let gone = model.servers[0].channels[0].bots[0].common.guid;

        let since = NetDate::utc(NetDate::now().ticks() - 60 * NetDate::PER_SECOND);
        assert_eq!(model.remove_offline_bots(since), 3);
        assert_eq!(
            left(&model),
            [("online", vec![3]), ("busy", vec![4]), ("just left", vec![5])]
        );
        // what changed has its new place, and nothing is said of what is gone
        let packet = (Key::Packet(0, 0, 2, 0), true);
        let bot = |b| (Key::Bot(0, 0, b), false);
        let unsaved: Vec<_> = model.unsaved.iter().map(|(key, added)| (*key, *added)).collect();
        assert_eq!(unsaved, [(Key::Server(0), false), bot(2), packet]);
        let channel = |c| (Key::Channel(0, c), false);
        assert_eq!(
            model.changed,
            [packet, bot(2), (Key::Server(0), false), channel(0), channel(1)]
        );
        assert!(model.gone.len() == 3 && model.gone.contains(&(Key::Bot(0, 0, 0), gone)));
        assert!(model.removed.len() == 3 && model.removed.contains(&("bot", gone)));

        // XG is in no channel: it can not know who is there
        model.servers[0].channels[0].common.connected = false;
        assert_eq!(model.remove_offline_bots(NetDate::now()), 0);
    }

    #[test]
    fn what_nobody_asked_for_goes_when_it_is_too_much() {
        let names = ["wanted", "of a job", "few", "many", "silent", "left first", "left last"];
        let bots = names.map(|name| (name, !name.starts_with("left"), &[1, 2][..]));
        let mut model = model(&[&bots]);
        let now = NetDate::now();
        for (bot, name) in model.servers[0].channels[0].bots.iter_mut().zip(names) {
            let ago = match name {
                "silent" | "left first" => 9000,
                "left last" => 10,
                _ => 0,
            };
            bot.last_contact = NetDate::utc(now.ticks() - ago * NetDate::PER_SECOND);
            // a little over a seventh for each
            bot.last_message = Some("x".repeat(MAX_UNASKED / 6).into());
        }
        let bots = &mut model.servers[0].channels[0].bots;
        bots[0].packets[1].common.enabled = true;
        bots[2].packets.pop();
        let job = bots[1].packets[1].common.guid;
        model.add_job(job, "", "tv", 0, None).unwrap_err();
        model.index_all();
        model.add_job(job, "", "tv", 0, None).unwrap();

        let since = NetDate::ago(7200);
        let names = |model: &Model| -> Vec<String> { left(model).iter().map(|(name, _)| name.to_string()).collect() };
        // too little to look
        assert_eq!(model.make_room(since), (0, 0));
        for gone in ["", "left first", "left last", "silent", "many", "few", ""] {
            // the bots that stay grow
            let before = names(&model);
            model.unasked = MAX_UNASKED;
            let count = model.servers[0].channels[0].bots.len() - 2;
            for bot in &mut model.servers[0].channels[0].bots {
                let share = if gone.is_empty() { 2 } else { 1 };
                bot.last_message = Some("x".repeat(MAX_UNASKED / count.max(1) / share).into());
            }
            let removed = model.make_room(since);
            let after = names(&model);
            let expected: Vec<_> = before.into_iter().filter(|name| name != gone).collect();
            assert_eq!(after, expected);
            assert_eq!(removed.0, usize::from(!gone.is_empty()), "{gone}");
            assert!(!model.is_full());
        }
        assert_eq!(names(&model), ["wanted", "of a job"]);

        // a little less than was counted; also the other packet of the bot of a job
        model.servers[0].channels[0].bots[0].packets[1].common.enabled = false;
        model.servers[0].channels[0].bots[0].last_message = Some("x".repeat(MAX_UNASKED - 10_000).into());
        model.unasked = MAX_UNASKED;
        assert_eq!(model.make_room(since), (1, 3));
    }

    /// A place in a small channel is no sign of age.
    #[test]
    fn the_newest_bots_of_all_channels_go_first() {
        let old: Vec<_> = (0..20).map(|_| ("old", true, &[1][..])).collect();
        let new = [("new", true, &[1, 2][..]), ("new", true, &[1])];
        let mut model = model(&[&old, &new]);
        for channel in &mut model.servers[0].channels {
            for bot in &mut channel.bots {
                bot.last_contact = NetDate::now();
                bot.last_message = Some("x".repeat(MAX_UNASKED / 20).into());
            }
        }
        model.unasked = MAX_UNASKED;
        // from 110% to 90%
        assert_eq!(model.make_room(NetDate::ago(7200)), (5, 6));
        let left: Vec<_> = model.servers[0].channels.iter().map(|c| c.bots.len()).collect();
        assert_eq!(left, [17, 0]);
    }

    #[test]
    fn a_wanted_bot_keeps_only_what_is_wanted() {
        let mut model = model(&[&[("wanted", true, &[1, 2, 3, 4]), ("other", true, &[1])]]);
        let bots = &mut model.servers[0].channels[0].bots;
        bots.iter_mut().for_each(|bot| bot.last_contact = NetDate::now());
        // the other one is older
        bots[1].arrival = -1;
        let packets = &mut bots[0].packets;
        packets[1].common.enabled = true;
        packets[2].common.connected = true;
        packets[0].common.name = Some("x".repeat(MAX_UNASKED).into());
        let kept = [packets[1].common.guid, packets[2].common.guid];
        model.unasked = MAX_UNASKED;
        assert_eq!(model.make_room(NetDate::ago(7200)), (0, 2));
        assert!(model.unasked < 1000 && !model.is_full());
        let bots = &model.servers[0].channels[0].bots;
        let left: Vec<_> = bots[0].packets.iter().map(|packet| packet.common.guid).collect();
        assert_eq!((left, bots.len()), (kept.into(), 2));
    }

    #[test]
    fn bots_that_nobody_asked_for_go_when_they_are_too_many() {
        let mut bots = vec![
            ("big", true, &[1, 2][..]),
            ("wanted", true, &[1]),
            ("left", false, &[1, 2]),
        ];
        bots.resize(MAX_BOTS + 1, ("small", true, &[1]));
        let mut model = model(&[&bots]);
        model.servers[0].channels[0].bots[1].packets[0].common.enabled = true;
        model.unasked_bots = MAX_BOTS;
        let bots = &mut model.servers[0].channels[0].bots;
        bots.iter_mut().for_each(|bot| bot.last_contact = NetDate::now());
        // the newest ones go, also when they have more
        bots.last_mut().unwrap().common.name = Some("newest".into());
        let [first, last] = [3, MAX_BOTS].map(|b| bots[b].common.guid);
        let gone = MAX_BOTS / 10;
        assert_eq!(model.make_room(NetDate::ago(7200)), (gone, gone + 1));
        let bots = &model.servers[0].channels[0].bots;
        let names: Vec<_> = bots[..3].iter().map(|bot| bot.common.name()).collect();
        assert_eq!(names, ["big", "wanted", "small"]);
        assert_eq!(bots[2].common.guid, first);
        assert!(bots.iter().all(|bot| bot.common.guid != last));
        assert!(!model.is_full());
    }

    #[test]
    fn copies_of_packets_go() {
        let mut model = model(&[
            &[("Bot", false, &[1, 2, 3]), ("other", true, &[1])],
            &[("bot ", true, &[1, 2, 3, 4])],
        ]);
        // asked for from the one that is offline, and from both
        model.servers[0].channels[0].bots[0].packets[1].common.enabled = true;
        for bot in model.servers[0]
            .channels
            .iter_mut()
            .flat_map(|channel| &mut channel.bots)
        {
            if let Some(packet) = bot.packets.get_mut(2) {
                packet.common.enabled = true;
            }
        }
        model.touch(Key::Packet(0, 1, 0, 3));
        assert_eq!(model.remove_packet_copies(), 2);
        assert_eq!(
            left(&model),
            [("Bot", vec![2, 3]), ("other", vec![1]), ("bot ", vec![1, 3, 4])]
        );
        assert!(model.unsaved.contains_key(&Key::Packet(0, 1, 0, 2)) && model.unsaved.len() == 1);
        assert_eq!(model.remove_packet_copies(), 0);
    }

    #[test]
    fn days_as_seconds() {
        for (day, seconds) in [
            ((1970, 1, 1), Some(0)),
            ((2024, 2, 29), Some(1_709_164_800)),
            ((2026, 12, 20), Some(1_797_724_800)),
            ((2026, 2, 29), None),
            ((2026, 13, 40), None),
            ((2026, 0, 1), None),
        ] {
            assert_eq!(seconds_of(day.0, day.1, day.2), seconds, "{day:?}");
        }
    }
}
