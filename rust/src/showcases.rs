//! What the showcase bots listed: releases with a name, but no packet yet. The RSS feed offers them, and
//! the packet of one is looked for when it is grabbed. Kept in showcase.json, so that a start neither
//! changes the order of the feed nor offers again what no bot has.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, watch};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::log::{Level, local, log};
use crate::model::NetDate;
use crate::names::{Day, Kind, Label, days_of, is_other_release, key_of, kind_of, label_of, showcase_id};
use crate::networks::definition::same;
use crate::networks::showcase::Release;
use crate::search::{Filter, Place, by_key_start, by_keys, found};
use crate::{App, networks};

const DAYS_VARIABLE: &str = "XG_SHOWCASE_DAYS";
const DEFAULT_DAYS: i64 = 7;
/// Anyone can take the nick of a bot and post lines.
const MAX_ITEMS: usize = 20_000;
/// The new items of one showcase: more than a bot lists of its last days after a join.
const MAX_NEW_PER_HOUR: usize = 500;
/// a full store is a few MB, with the longest names about 60
const MAX_FILE: u64 = 100 << 20;

const SECOND: i64 = 10_000_000;
const HOUR: i64 = 3600 * SECOND;
const DAY: i64 = 24 * HOUR;
/// What a bot does not list for this long is no longer there.
const UNHEARD: i64 = 3 * DAY;
const HIDDEN_AFTER_ANSWER: i64 = DAY;
/// the bots and the search engines are not asked the same again for as long
const HIDDEN_AFTER_ATTEMPTS: i64 = 6 * HOUR;
const MAX_ATTEMPTS: i32 = 3;
const SAVE_INTERVAL: i64 = 300 * SECOND;

/// How long a grab waits: Prowlarr and the *arr apps give up after 100 seconds.
const WAIT: Duration = Duration::from_secs(45);
/// The grabs that look for their packet at the same time.
const MAX_WAITING: usize = 20;
/// More than one release is no answer, so a few candidates tell.
const MAX_CANDIDATES: usize = 200;

/// A showcase of a network.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Shop {
    /// the ID of the network
    pub network: String,
    pub host: String,
    pub channel: String,
    /// the nick of the definition, an expression
    pub pattern: String,
}

impl Shop {
    fn is(&self, other: &Shop) -> bool {
        (&self.network, &self.channel, &self.pattern) == (&other.network, &other.channel, &other.pattern)
    }
}

/// Who listed a release.
#[derive(Clone)]
pub struct Source {
    pub shop: Arc<Shop>,
    /// who spoke last
    pub nick: String,
    /// what the network is asked, in the spelling of the last line
    pub query: String,
}

/// Times are ticks in UTC.
#[derive(Clone)]
pub struct Item {
    pub title: String,
    pub label: Label,
    /// the newest day a bot wrote before the name
    pub posted: Day,
    first_heard: i64,
    last_heard: i64,
    pub sources: Vec<Source>,
    /// no packet was found: not offered until then
    hidden_until: i64,
    /// grabs in a row without a packet, and without an answer of every network
    attempts: i32,
    /// the words of the title: one item for each
    pub key: String,
}

impl Item {
    pub fn id(&self) -> Uuid {
        showcase_id(&self.key)
    }

    /// Since when it is in the feed.
    pub fn since(&self) -> i64 {
        self.first_heard.max(self.hidden_until)
    }

    pub fn no_pack(&self) -> String {
        let mut hosts: Vec<&str> = Vec::new();
        for source in &self.sources {
            if !hosts.contains(&&*source.shop.host) {
                hosts.push(&source.shop.host);
            }
        }
        format!("No pack found for '{}' on {}", self.title, hosts.join(", "))
    }
}

/// An item in the file.
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct Stored {
    title: String,
    label: String,
    posted: String,
    first_heard: String,
    last_heard: String,
    sources: Vec<Whole<StoredSource>>,
    hidden_until: String,
    attempts: i32,
}

/// One that is not whole costs only itself.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Whole<T> {
    Yes(T),
    No(serde_json::Value),
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StoredSource {
    #[serde(flatten)]
    shop: Shop,
    nick: String,
    query: String,
}

const NEVER: &str = "0001-01-01T00:00:00";

/// A day, and a time with or without a fraction, in UTC.
fn ticks(text: &str) -> Option<i64> {
    let (day, time) = text.trim_end_matches('Z').split_once('T')?;
    let (time, fraction) = time.split_once('.').unwrap_or((time, ""));
    let [hours, minutes, seconds] = time.split(':').map(|n| n.parse::<i64>().ok()).collect::<Vec<_>>()[..] else {
        return None;
    };
    let fraction: i64 = format!("{fraction:0<7}").get(..7)?.parse().ok()?;
    let seconds = hours? * 3600 + minutes? * 60 + seconds?;
    Some(day_ticks(self::day(day)?) + seconds * SECOND + fraction)
}

fn day(text: &str) -> Option<Day> {
    let mut parts = text.get(..10)?.split('-');
    let day = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    );
    ((1..=9999).contains(&day.0) && (1..=12).contains(&day.1) && (1..=31).contains(&day.2)).then_some(day)
}

fn day_ticks(day: Day) -> i64 {
    (days_of(day) + 719_162) * DAY
}

fn now() -> i64 {
    NetDate::now().ticks()
}

/// The day at a time, on the clock of the machine.
fn day_at(now: i64) -> Day {
    let date = local(NetDate::utc(now).seconds());
    (date.tm_year + 1900, date.tm_mon as u32 + 1, date.tm_mday as u32)
}

pub fn today() -> Day {
    day_at(now())
}

pub struct Showcases {
    path: String,
    days: i64,
    items: HashMap<Uuid, Arc<Item>>,
    /// each once, however many items have it
    shops: Vec<Arc<Shop>>,
    /// when an hour of a showcase began, and its new items since
    hours: Vec<(Arc<Shop>, i64, usize)>,
    changed: bool,
    saved: i64,
}

impl Showcases {
    pub fn open(folder: &str, days: Option<String>) -> Showcases {
        Showcases::open_at(format!("{folder}showcase.json"), days_from(days.as_deref()), now())
    }

    fn open_at(path: String, days: i64, now: i64) -> Showcases {
        let mut showcases = Showcases {
            path,
            days,
            items: HashMap::new(),
            shops: Vec::new(),
            hours: Vec::new(),
            changed: false,
            saved: now,
        };
        let say = |level, message: String| log(level, "Showcases", &format!("Load() {message}"));
        let path = &showcases.path;
        match std::fs::metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return showcases,
            Ok(file) if file.len() > MAX_FILE => {
                let megabytes = MAX_FILE >> 20;
                let message = format!("{path} is larger than {megabytes} MB, starting without showcase items");
                say(Level::Warn, message);
                return showcases;
            }
            _ => {}
        }
        let read = || -> Result<Vec<Whole<Stored>>, Box<dyn std::error::Error>> {
            Ok(serde_json::from_slice(&std::fs::read(path)?)?)
        };
        match read() {
            Ok(stored) => {
                for stored in stored.into_iter().take(MAX_ITEMS) {
                    if let Whole::Yes(stored) = stored
                        && let Some(item) = showcases.read(stored, now)
                    {
                        showcases.items.insert(item.id(), Arc::new(item));
                    }
                }
                showcases.remove_unheard(now);
                say(Level::Info, format!("{} showcase items", showcases.items.len()));
            }
            // the bots list everything again
            Err(error) => {
                let message = format!("can not read {path}, starting without showcase items: {error}");
                say(Level::Warn, message);
            }
        }
        showcases
    }

    /// None for an item that is not whole.
    fn read(&mut self, stored: Stored, now: i64) -> Option<Item> {
        let labels = [Label::Tv, Label::Movies, Label::Music];
        let sources = stored.sources.into_iter().filter_map(|source| match source {
            Whole::Yes(source) => Some(source),
            Whole::No(_) => None,
        });
        let item = Item {
            label: labels.into_iter().find(|label| label.name() == stored.label)?,
            posted: day(&stored.posted)?,
            first_heard: ticks(&stored.first_heard)?,
            last_heard: ticks(&stored.last_heard)?,
            sources: sources
                .map(|source| Source {
                    shop: self.shop(source.shop),
                    nick: source.nick,
                    query: source.query,
                })
                .collect(),
            hidden_until: ticks(&stored.hidden_until)?,
            attempts: stored.attempts,
            key: key_of(&stored.title),
            title: stored.title,
        };
        let latest = item.first_heard.max(item.last_heard).max(item.hidden_until);
        let is_whole = !item.title.is_empty()
            && !item.sources.is_empty()
            && days_of(item.posted) <= days_of(day_at(now)) + 1
            && latest <= now + DAY;
        is_whole.then_some(item)
    }

    fn shop(&mut self, shop: Shop) -> Arc<Shop> {
        if let Some(known) = self.shops.iter().find(|known| ***known == shop) {
            return known.clone();
        }
        self.shops.push(Arc::new(shop));
        self.shops[self.shops.len() - 1].clone()
    }

    fn is_old(&self, posted: Day, now: i64) -> bool {
        days_of(posted) < days_of(day_at(now)) - self.days
    }

    /// A bot listed a release; the same one of another channel or network is one item. True for a new one.
    pub fn heard(&mut self, release: Release, shop: Shop, nick: &str) -> bool {
        self.heard_at(release, shop, nick, now())
    }

    fn heard_at(&mut self, release: Release, shop: Shop, nick: &str, now: i64) -> bool {
        if release.posted.is_some_and(|posted| self.is_old(posted, now)) {
            return false;
        }
        let key = key_of(&release.title);
        let id = showcase_id(&key);
        let shop = self.shop(shop);
        let source = Source {
            shop,
            nick: nick.into(),
            query: release.query,
        };
        let is_new = !self.items.contains_key(&id);
        if is_new {
            if !self.may_add(&source.shop, now) {
                return false;
            }
            self.make_room(now);
            let item = Item {
                title: release.title,
                label: release.label,
                posted: release.posted.unwrap_or(day_at(now)),
                first_heard: now,
                last_heard: now,
                sources: vec![source.clone()],
                hidden_until: 0,
                attempts: 0,
                key,
            };
            self.items.insert(id, Arc::new(item));
        }
        self.changed = true;
        let was_old = self.is_old(self.items[&id].posted, now);
        let item = Arc::make_mut(self.items.get_mut(&id).unwrap());
        if let Some(posted) = release.posted.filter(|posted| *posted > item.posted) {
            if was_old {
                // posted again after it had left the feed: new there
                item.first_heard = now;
            }
            item.posted = posted;
        }
        item.last_heard = now;
        // The last spelling and not the first: one posted with the bot's nick must not decide for good what
        // the bots are asked. One for each showcase, or an expression for many nicks would make it grow.
        match item.sources.iter_mut().find(|known| known.shop.is(&source.shop)) {
            Some(known) => *known = source,
            None => item.sources.push(source),
        }
        is_new
    }

    /// Whatever is posted with the nick of a bot must not push everything else out of the feed.
    fn may_add(&mut self, shop: &Arc<Shop>, now: i64) -> bool {
        let at = match self.hours.iter().position(|(known, ..)| known.is(shop)) {
            Some(at) => at,
            None => {
                self.hours.push((shop.clone(), now, 0));
                self.hours.len() - 1
            }
        };
        let (_, start, items) = &mut self.hours[at];
        if now - *start >= HOUR {
            (*start, *items) = (now, 0);
        }
        *items += 1;
        if *items == MAX_NEW_PER_HOUR + 1 {
            let Shop {
                network,
                channel,
                pattern,
                ..
            } = &**shop;
            let end = local(NetDate::utc(*start + HOUR).seconds());
            let message = format!(
                "Showcase: more than {MAX_NEW_PER_HOUR} new releases in an hour from {network} {channel} {pattern}, the others are left out until {:02}:{:02}",
                end.tm_hour, end.tm_min
            );
            log(Level::Warn, "Showcases", &message);
        }
        *items <= MAX_NEW_PER_HOUR
    }

    fn make_room(&mut self, now: i64) {
        if self.items.len() < MAX_ITEMS {
            return;
        }
        self.remove_unheard(now);
        if self.items.len() < MAX_ITEMS {
            return;
        }
        // of the showcase with the most, so that a flood of one only replaces its own
        let count = |shop: &Shop| self.items.values().filter(|i| i.sources[0].shop.is(shop)).count();
        let Some(most) = self.shops.iter().max_by_key(|shop| count(shop)) else {
            return;
        };
        let theirs = self.items.iter().filter(|(_, item)| item.sources[0].shop.is(most));
        if let Some(oldest) = theirs.min_by_key(|(_, item)| item.first_heard).map(|(id, _)| *id) {
            self.items.remove(&oldest);
        }
    }

    fn remove_unheard(&mut self, now: i64) {
        self.items.retain(|_, item| now - item.last_heard <= UNHEARD);
    }

    fn is_current(&self, item: &Item, now: i64) -> bool {
        !self.is_old(item.posted, now) && now - item.last_heard <= UNHEARD
    }

    /// The items to offer now, the newest first.
    pub fn offered(&self) -> Vec<Arc<Item>> {
        self.offered_at(now())
    }

    fn offered_at(&self, now: i64) -> Vec<Arc<Item>> {
        let is_offered = |item: &&Arc<Item>| self.is_current(item, now) && item.hidden_until <= now;
        let mut items: Vec<Arc<Item>> = self.items.values().filter(is_offered).cloned().collect();
        items.sort_by(|a, b| b.since().cmp(&a.since()).then_with(|| a.key.cmp(&b.key)));
        items
    }

    /// An item that is in the feed, or only hidden from it.
    pub fn find(&self, id: Uuid) -> Option<Arc<Item>> {
        self.items.get(&id).filter(|item| self.is_current(item, now())).cloned()
    }

    /// A grab found no packet: hidden for a day when every network answered, else after the third time in a
    /// row for some hours.
    fn not_found(&mut self, id: Uuid, answered: bool, now: i64) {
        self.changed = true;
        let Some(item) = self.items.get_mut(&id).map(Arc::make_mut) else {
            return;
        };
        item.attempts = item.attempts.saturating_add(1);
        if answered || item.attempts >= MAX_ATTEMPTS {
            let hidden = if answered {
                HIDDEN_AFTER_ANSWER
            } else {
                HIDDEN_AFTER_ATTEMPTS
            };
            (item.hidden_until, item.attempts) = (now + hidden, 0);
        }
    }

    fn found(&mut self, id: Uuid) {
        if let Some(item) = self.items.get_mut(&id) {
            let item = Arc::make_mut(item);
            (item.hidden_until, item.attempts) = (0, 0);
            self.changed = true;
        }
    }

    fn is_hidden(&self, id: Uuid, now: i64) -> bool {
        self.items.get(&id).is_some_and(|item| item.hidden_until > now)
    }
}

fn days_from(value: Option<&str>) -> i64 {
    let value = value.unwrap_or_default().trim();
    match value.parse() {
        Ok(days @ 1..=90) => return days,
        _ if value.is_empty() => {}
        _ => {
            let message = format!("{DAYS_VARIABLE} must be a number from 1 to 90, using {DEFAULT_DAYS}");
            log(Level::Warn, "Showcases", &message);
        }
    }
    DEFAULT_DAYS
}

/// Writes the items when they changed, `at_once` or when the last time is a while ago. A broken write
/// leaves the old file.
pub fn save(showcases: &Mutex<Showcases>, at_once: bool) {
    save_at(showcases, at_once, now());
}

fn save_at(showcases: &Mutex<Showcases>, at_once: bool, now: i64) {
    let (path, items) = {
        let mut showcases = showcases.lock().unwrap();
        if !showcases.changed || !at_once && now - showcases.saved < SAVE_INTERVAL {
            return;
        }
        (showcases.changed, showcases.saved) = (false, now);
        showcases.remove_unheard(now);
        (
            showcases.path.clone(),
            showcases.items.values().cloned().collect::<Vec<_>>(),
        )
    };
    let iso = |ticks| NetDate::utc(ticks).iso().unwrap_or_else(|| NEVER.into());
    let stored: Vec<Stored> = items
        .iter()
        .map(|item| Stored {
            title: item.title.clone(),
            label: item.label.name().into(),
            posted: format!(
                "{:04}-{:02}-{:02}T00:00:00",
                item.posted.0, item.posted.1, item.posted.2
            ),
            first_heard: iso(item.first_heard),
            last_heard: iso(item.last_heard),
            sources: item
                .sources
                .iter()
                .map(|source| {
                    Whole::Yes(StoredSource {
                        shop: (*source.shop).clone(),
                        nick: source.nick.clone(),
                        query: source.query.clone(),
                    })
                })
                .collect(),
            hidden_until: iso(item.hidden_until),
            attempts: item.attempts,
        })
        .collect();
    let write = || {
        let temporary = format!("{path}.tmp");
        std::fs::write(&temporary, serde_json::to_vec(&stored)?)?;
        std::fs::rename(&temporary, &path)
    };
    if let Err(error) = write() {
        log(
            Level::Warn,
            "Showcases",
            &format!("Save() can not write {path}: {error}"),
        );
    }
}

/// The grabs that look for a packet now.
pub struct Grabs {
    places: Semaphore,
    /// by item; closed when its grab is over
    running: Mutex<HashMap<Uuid, watch::Receiver<()>>>,
}

impl Default for Grabs {
    fn default() -> Grabs {
        Grabs {
            places: Semaphore::new(MAX_WAITING),
            running: Mutex::default(),
        }
    }
}

/// The item of a download link, none when there is none any more. `v` is what the link says of it.
pub fn item_of(app: &App, id: Uuid, v: &str) -> Option<Arc<Item>> {
    let item = app.networks.showcases.as_ref()?.lock().unwrap().find(id)?;
    (v.is_empty() || v == crate::newznab::hash(&item.key)).then_some(item)
}

/// The packet of an item: one that XG knows, else the networks that listed the item are asked, with all
/// their limits. None when no bot that is there has it.
pub async fn resolve(app: &Arc<App>, item: Arc<Item>) -> Option<Uuid> {
    let (app, item) = (app.clone(), item.clone());
    // a client that leaves does not stop it: the bots were asked
    let looking = tokio::spawn(async move {
        let mut packet = exact(&app, &item).await;
        if packet.is_none()
            && let Ok(_place) = app.networks.grabs.places.try_acquire()
        {
            packet = look(&app, &item).await;
        }
        if let (Some(_), Some(showcases)) = (packet, &app.networks.showcases) {
            showcases.lock().unwrap().found(item.id());
        }
        // one line for each grab, to count how many find a pack
        let mut networks: Vec<&str> = Vec::new();
        for source in &item.sources {
            if !networks.contains(&&*source.shop.network) {
                networks.push(&source.shop.network);
            }
        }
        let (level, how) = match packet {
            Some(_) => (Level::Info, "resolved"),
            None => (Level::Warn, "not found"),
        };
        let message = format!("Showcase: {how} {} {}", networks.join(","), item.title);
        log(level, "ShowcaseResolver", &message);
        packet
    });
    looking.await.ok().flatten()
}

async fn look(app: &Arc<App>, item: &Item) -> Option<Uuid> {
    let (id, began) = (item.id(), Instant::now());
    let (own, other) = {
        let mut running = app.networks.grabs.running.lock().unwrap();
        running.retain(|_, grab| grab.has_changed().is_ok());
        match running.get(&id) {
            Some(other) => (None, Some(other.clone())),
            None => {
                let (own, end) = watch::channel(());
                running.insert(id, end);
                (Some(own), None)
            }
        }
    };
    // a second grab at the same time takes what the first one finds
    if let Some(mut other) = other {
        timeout_at(began + WAIT, other.changed()).await.ok();
    }
    let showcases = app.networks.showcases.as_ref()?;
    let ask = own.is_some() && !showcases.lock().unwrap().is_hidden(id, now());
    let mut answered = ask;
    if ask {
        // each network in its own spelling, 1x04 finds no S01E04, and with its share of the time: a silent
        // one must not take it all
        let mut questions: Vec<(&str, Vec<&str>)> = Vec::new();
        for Source { shop, query, .. } in &item.sources {
            let at = questions.iter().position(|(known, _)| known == query);
            let at = at.unwrap_or_else(|| {
                questions.push((query, Vec::new()));
                questions.len() - 1
            });
            if !questions[at].1.contains(&&*shop.network) {
                questions[at].1.push(&shop.network);
            }
        }
        let mut open = questions.len() as u32;
        for (query, networks) in questions {
            let left = WAIT.saturating_sub(began.elapsed()) / open;
            open -= 1;
            answered &=
                !left.is_zero() && networks::search(app, query, None, &[item.label], left, Some(&networks)).await;
            let packet = exact(app, item).await;
            if packet.is_some() {
                return packet;
            }
        }
    }
    // a longer name only now: a bot may have had the very one
    let packet = match exact(app, item).await {
        None => longer(app, item).await,
        packet => packet,
    };
    if packet.is_none() && ask {
        showcases.lock().unwrap().not_found(id, answered, now());
    }
    packet
}

/// The packets that XG can download now.
fn on_offer(app: &App) -> Filter {
    Filter {
        hide_passive: !app.downloads.passive.is_enabled(),
        hide_side_files: true,
        ..Filter::default()
    }
}

async fn exact(app: &App, item: &Item) -> Option<Uuid> {
    let packets = by_keys(app, &[&item.key], &on_offer(app)).await;
    id_of(app, best(app, item, &packets[0]))
}

fn id_of(app: &App, best: Option<(Place, i64)>) -> Option<Uuid> {
    let model = app.model.lock().unwrap();
    let packet = found(&model, &[best?.0]).pop()?.3;
    Some(packet.common.guid)
}

/// A packet with the name of the item and more words at its end: the group, which the bot left out or cut.
/// None when there are several such releases.
async fn longer(app: &App, item: &Item) -> Option<Uuid> {
    // a name without a known extension was cut: its last word may be the start of one
    let cut = kind_of(&item.title) == Kind::Other;
    let (start, end) = item.key.split_at(item.key.rfind('.')?);
    // cut inside the word of its episode (1x04v), the rest would be any episode
    if !start.starts_with(&key_of(&item.sources[0].query)) {
        return None;
    }
    let wanted = if cut { item.key.clone() } else { format!("{start}.") };
    let (count, places) = by_key_start(app, &wanted, &on_offer(app), MAX_CANDIDATES).await;
    if count > MAX_CANDIDATES {
        return None;
    }
    let mut releases: Vec<(String, Vec<Place>)> = Vec::new();
    {
        let model = app.model.lock().unwrap();
        for place in places {
            let Some((.., packet)) = found(&model, &[place]).pop() else {
                continue;
            };
            let key = key_of(packet.title());
            match releases.iter_mut().find(|(known, _)| *known == key) {
                Some((_, places)) => places.push(place),
                None => {
                    let is_it = if cut {
                        label_of(packet.title(), Some(&[item.label])).0 == item.label
                    } else {
                        let more = key.get(start.len() + 1..).unwrap_or_default();
                        key.ends_with(end) && !more.split('.').any(is_other_release)
                    };
                    if is_it {
                        releases.push((key, vec![place]));
                    }
                }
            }
        }
    }
    match &releases[..] {
        [(_, places)] => id_of(app, best(app, item, places)),
        _ => None,
    }
}

/// Of several copies one of a channel that listed the item, then of its network, then the newest.
/// When it started to offer its file comes with it.
pub fn best(app: &App, item: &Item, places: &[Place]) -> Option<(Place, i64)> {
    let model = app.model.lock().unwrap();
    let mut best = None;
    for place in places {
        let Some((server, channel, _, packet)) = found(&model, &[*place]).pop() else {
            continue;
        };
        let near = |source: &Source| match same(&source.shop.host, server.common.name()) {
            true => 1 + u8::from(same(&source.shop.channel, channel.common.name())),
            false => 0,
        };
        let rank = (item.sources.iter().map(near).max(), packet.last_updated.utc_ticks());
        if best.is_none_or(|(first, _)| rank > first) {
            best = Some((rank, *place));
        }
    }
    best.map(|((_, updated), place)| (place, updated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Model, Packet};
    use crate::names::kind_of;
    use crate::networks::tests::load;
    use crate::parsers;

    const TITLE: &str = "Some.Show.1x04.ITA.mkv";
    const MINUTE: i64 = 60 * SECOND;

    fn path() -> String {
        format!("{}/xg-showcase-{}.json", std::env::temp_dir().display(), Uuid::new_v4())
    }

    /// A store and the time in it.
    struct Store {
        showcases: Showcases,
        now: i64,
    }

    impl Store {
        fn new() -> Store {
            // noon, so that a few hours are the same day
            let now = day_ticks((2026, 12, 22)) + 12 * HOUR;
            Store {
                showcases: Showcases::open_at(path(), 7, now),
                now,
            }
        }

        fn posted(&mut self, title: &str, days_ago: Option<i64>, (network, channel, nick, query): Said) -> bool {
            let release = Release {
                title: title.into(),
                label: Label::Tv,
                query: query.into(),
                posted: days_ago.map(|days| day_at(self.now - days * DAY)),
            };
            let shop = Shop {
                network: network.into(),
                host: format!("irc.{network}"),
                channel: channel.into(),
                pattern: "Vetrina|Bot".into(),
            };
            self.showcases.heard_at(release, shop, nick, self.now)
        }

        fn heard(&mut self, title: &str, days_ago: i64) -> bool {
            self.posted(title, Some(days_ago), LAB)
        }

        fn offered(&self) -> Vec<Arc<Item>> {
            self.showcases.offered_at(self.now)
        }

        fn titles(&self) -> Vec<String> {
            self.offered().iter().map(|item| item.title.clone()).collect()
        }

        /// Saves it and reads it again.
        fn restart(self) -> Store {
            let (path, now) = (self.showcases.path.clone(), self.now);
            let showcases = Mutex::new(self.showcases);
            save_at(&showcases, true, now);
            // which keeps the file
            showcases.lock().unwrap().path.clear();
            assert!(!std::fs::exists(format!("{path}.tmp")).unwrap());
            Store {
                showcases: Showcases::open_at(path, 7, now),
                now,
            }
        }
    }

    impl Drop for Showcases {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    type Said = (&'static str, &'static str, &'static str, &'static str);
    const LAB: Said = ("lab", "#lab", "Vetrina", "Some.Show.1x04");

    #[test]
    fn times() {
        assert_eq!(day_ticks((1, 1, 1)), 0);
        let noon = 639_029_520_000_000_000;
        assert_eq!(ticks("2026-01-02T12:00:00Z"), Some(noon));
        assert_eq!(ticks("2026-01-02T12:00:00.0000001Z"), Some(noon + 1));
        assert_eq!(NetDate::utc(noon + 1).iso().unwrap(), "2026-01-02T12:00:00.0000001Z");
        assert_eq!(ticks(NEVER), Some(0));
        for (year, month, day) in [(2024, 2, 29), (2026, 12, 31), (2100, 3, 1), (1999, 1, 1)] {
            assert_eq!(day_at(day_ticks((year, month, day)) + 12 * HOUR), (year, month, day));
        }
        for wrong in [
            "",
            "2026",
            "2026-13-01T00:00:00",
            "2026-01-01T00:00",
            "a-b-cT1:2:3",
            "ààààààà",
        ] {
            assert_eq!(ticks(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn a_release_is_one_item() {
        let mut store = Store::new();
        assert!(store.heard(TITLE, 1));
        store.now += HOUR;
        assert!(!store.posted("Some Show S1 E4 iTA.MKV", Some(3), ("other", "#tv", "Bot", "x")));
        assert!(!store.posted(TITLE, Some(0), ("other", "#tv", "Bot2", "x")));
        assert!(!store.posted(TITLE, Some(2), ("other", "#tv", "Bot2", "Some.Show.S01E04")));
        let [item] = &store.offered()[..] else { panic!() };
        assert_eq!((&*item.title, item.posted), (TITLE, (2026, 12, 22)));
        assert_eq!((item.first_heard, item.last_heard), (store.now - HOUR, store.now));
        let sources = item.sources.iter().map(|s| [&*s.shop.network, &*s.nick, &*s.query]);
        let expected = [
            ["lab", "Vetrina", "Some.Show.1x04"],
            ["other", "Bot2", "Some.Show.S01E04"],
        ];
        assert_eq!(sources.collect::<Vec<_>>(), expected);
        assert_eq!(item.id().get_version_num(), 5);
    }

    #[test]
    fn how_long_an_item_is_offered() {
        let mut store = Store::new();
        assert!(!store.heard(TITLE, 8));
        store.heard(TITLE, 7);
        assert_eq!(store.titles(), [TITLE]);
        store.now += DAY;
        assert!(store.offered().is_empty());
        // without a date it is not new again, with one it is
        store.posted(TITLE, None, LAB);
        assert!(store.offered().is_empty());
        store.heard(TITLE, 0);
        assert_eq!(store.offered()[0].since(), store.now);
        // an old date does not remove it
        store.heard(TITLE, 7);
        store.now += DAY;
        assert_eq!(store.titles(), [TITLE]);

        let mut store = Store::new();
        store.posted(TITLE, None, LAB);
        for day in 1..=8 {
            store.now += DAY;
            store.posted(TITLE, None, LAB);
            assert_eq!(store.offered().len(), usize::from(day < 8), "day {day}");
        }

        // the bot does not list it any more
        let mut store = Store::new();
        store.heard(TITLE, 0);
        store.now += 2 * DAY;
        store.heard("Other.Show.1x01.mkv", 0);
        store.now += DAY + MINUTE;
        assert_eq!(store.titles(), ["Other.Show.1x01.mkv"]);
        assert_eq!(store.restart().showcases.items.len(), 1);
    }

    #[test]
    fn a_flood_is_limited() {
        let mut store = Store::new();
        store.posted(TITLE, Some(0), ("lab", "#small", "Bot", "x"));
        for n in 0..MAX_ITEMS + 4 {
            if n % MAX_NEW_PER_HOUR == 0 {
                assert!(n == 0 || !store.heard("Show.1x04.more.mkv", 0));
                store.now += HOUR;
            }
            assert!(store.heard(&format!("Show.1x04.{n}.mkv"), 0));
            store.now += 1;
            if n == 600 {
                assert!(store.posted("Other.Show.1x04.mkv", Some(0), ("lab", "#other", "Bot", "x")));
            }
        }
        let titles = store.titles();
        assert_eq!(titles.len(), MAX_ITEMS);
        // the oldest of the flood went, not the one of a small showcase
        assert_eq!(titles[MAX_ITEMS - 2..], ["Show.1x04.6.mkv", TITLE]);
    }

    #[test]
    fn what_is_not_found_is_hidden() {
        let mut store = Store::new();
        store.heard(TITLE, 0);
        let id = store.offered()[0].id();
        store.showcases.not_found(id, true, store.now);
        assert!(store.offered().is_empty() && store.showcases.is_hidden(id, store.now));
        store.now += DAY;
        assert_eq!(store.offered()[0].since(), store.now);
        for attempt in 1..=3 {
            assert_eq!(store.offered().len(), 1);
            store.showcases.not_found(id, false, store.now);
            if attempt == 1 {
                store = store.restart();
            }
        }
        assert!(store.offered().is_empty());
        store.now += 6 * HOUR;
        assert_eq!(store.offered().len(), 1);
        store.showcases.not_found(id, true, store.now);
        store.showcases.found(id);
        assert_eq!(store.offered().len(), 1);
    }

    #[test]
    fn a_restart_changes_nothing() {
        let mut store = Store::new();
        store.now += 1_234_567;
        store.heard(TITLE, 1);
        let before = store.offered().remove(0);
        store.showcases.not_found(before.id(), false, store.now);
        let store = store.restart();
        let after = store.offered().remove(0);
        assert_eq!(
            (after.id(), after.first_heard, after.posted),
            (before.id(), before.first_heard, before.posted)
        );
        assert_eq!((after.attempts, &*after.sources[0].query), (1, "Some.Show.1x04"));
        assert_eq!(*after.sources[0].shop, *before.sources[0].shop);
        assert!(!store.showcases.changed);
    }

    #[test]
    fn it_is_saved_now_and_then() {
        let mut store = Store::new();
        let (path, now) = (store.showcases.path.clone(), store.now);
        store.heard(TITLE, 0);
        let showcases = Mutex::new(store.showcases);
        save_at(&showcases, false, now + SAVE_INTERVAL - 1);
        assert!(!std::fs::exists(&path).unwrap());
        save_at(&showcases, false, now + SAVE_INTERVAL);
        assert!(std::fs::read_to_string(&path).unwrap().contains(TITLE));
        std::fs::remove_file(&path).unwrap();
        save_at(&showcases, false, now + 2 * SAVE_INTERVAL);
        assert!(!std::fs::exists(&path).unwrap(), "nothing changed");
    }

    #[test]
    fn a_broken_item_costs_only_itself() {
        let mut store = Store::new();
        for n in 0..10 {
            store.heard(&format!("Show.1x04.{n}.mkv"), 0);
        }
        let (path, now) = (store.showcases.path.clone(), store.now);
        let store = store.restart();
        let mut items: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let later = NetDate::utc(now + 2 * DAY).iso().unwrap();
        items[0]["Sources"] = serde_json::json!([null]);
        items[1]["Sources"][0]["Host"] = serde_json::Value::Null;
        items[2]["Posted"] = later.clone().into();
        items[3]["FirstHeard"] = later.clone().into();
        items[4]["LastHeard"] = later.clone().into();
        items[5]["HiddenUntil"] = later.into();
        items[6]["Attempts"] = "many".into();
        items[7]["Label"] = "books".into();
        items[8]["Sources"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::Value::Null);
        items[9]["Sources"][0]["Query"] = serde_json::Value::Null;
        let good = items[8]["Title"].as_str().unwrap().to_string();
        let write = |text: String| std::fs::write(&path, text).unwrap();
        let open = || {
            let mut showcases = Showcases::open_at(path.clone(), 7, now);
            // the file stays for the next one
            showcases.path = String::new();
            let items: Vec<_> = showcases.items.values().cloned().collect();
            items
        };
        write(items.to_string());
        let [item] = &open()[..] else { panic!() };
        assert_eq!((&item.title, item.sources.len()), (&good, 1));
        // with a time of another zone
        write(format!(
            r##"[{{"Title":"{TITLE}","Label":"tv","Posted":"2026-12-22T00:00:00+01:00","FirstHeard":"2026-12-22T10:00:00.5Z",
            "LastHeard":"2026-12-22T11:00:00Z","Sources":[{{"Network":"lab","Host":"irc.lab","Channel":"#lab","Pattern":"x",
            "Nick":"n","Query":"q"}}],"HiddenUntil":"{NEVER}","Attempts":2}}]"##
        ));
        assert_eq!((open()[0].attempts, open()[0].posted), (2, (2026, 12, 22)));
        for broken in [
            "[ {",
            "",
            "{}",
            r#"[null, {"Title": "a.1x04.mkv"}, {"Title": "a", "Label": "tv", "Sources": []}]"#,
        ] {
            write(broken.into());
            assert!(open().is_empty());
        }
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_FILE + 1).unwrap();
        assert!(open().is_empty());
        drop(store);
    }

    #[test]
    fn the_days_of_the_variable() {
        for (value, days) in [
            (None, 7),
            (Some("14"), 14),
            (Some("0"), 7),
            (Some("91"), 7),
            (Some("a week"), 7),
        ] {
            assert_eq!(days_from(value), days);
        }
    }

    /// XG with networks whose bots answer that they have nothing, unless `finds` says what they have.
    struct Lab {
        app: Arc<App>,
        /// the network and what its bot was asked
        asked: Arc<Mutex<Vec<String>>>,
        finds: Arc<Mutex<Option<&'static str>>>,
        /// the bots do not answer
        silent: Arc<Mutex<bool>>,
        /// no bots are there
        gone: Arc<Mutex<bool>>,
    }

    impl Lab {
        /// With packets that came a minute after each other; the last 10 minutes ago.
        fn new(networks: &[&str]) -> Lab {
            let definition = |id: &&str| {
                format!(
                    r##"{{"id": "{id}", "server": {{"host": "irc.{id}"}}, "channels": ["#test", "#more"],
                    "search": {{"noResult": "nothing", "jitterSeconds": 0, "minIntervalSeconds": 1, "queueLimit": 99,
                        "maxPerDay": 999, "replySeconds": 900, "maxSeconds": 900}},
                    "botGroups": [{{"name": "all", "nick": "^Search$", "categories": ["tv", "movies"]}}]}}"##
                )
            };
            let definitions: Vec<String> = networks.iter().map(definition).collect();
            let definitions: Vec<&str> = definitions.iter().map(|text| &**text).collect();
            let (model, mut networks) = load(&definitions);
            let showcases = Showcases::open_at(path(), 7, now());
            networks.showcases = Some(Arc::new(Mutex::new(showcases)));
            let lab = Lab {
                app: Arc::new(App::for_test(model, networks)),
                asked: Arc::default(),
                finds: Arc::default(),
                silent: Arc::default(),
                gone: Arc::default(),
            };
            for (n, name) in PACKETS.iter().enumerate() {
                lab.add_at((0, 0, "Online"), name, now() - (15 - n as i64) * MINUTE);
            }
            tokio::spawn(lab.bots());
            lab
        }

        fn bots(&self) -> impl Future<Output = ()> + use<> {
            let (app, asked, finds) = (self.app.clone(), self.asked.clone(), self.finds.clone());
            let (silent, gone) = (self.silent.clone(), self.gone.clone());
            async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    for (s, network) in app.networks.all().iter().enumerate() {
                        let users = if *gone.lock().unwrap() {
                            vec![]
                        } else {
                            vec!["Search".into()]
                        };
                        let Some((nick, text)) = network.tick(|_| users.clone()) else {
                            continue;
                        };
                        let title = text.replace("xdcc search ", &format!("{}: ", network.definition.id));
                        asked.lock().unwrap().push(title);
                        if *silent.lock().unwrap() {
                            continue;
                        }
                        let model = &mut app.model.lock().unwrap();
                        if let Some(name) = *finds.lock().unwrap() {
                            let pack = format!(" - Pack #99 matches, \"{name}\"");
                            assert!(network.reads(model, (s, 0), true, &nick, &pack).is_some());
                        }
                        assert!(network.reads(model, (s, 0), true, &nick, "nothing").is_some());
                    }
                }
            }
        }

        fn model(&self) -> std::sync::MutexGuard<'_, Model> {
            self.app.model.lock().unwrap()
        }

        fn add_at(&self, (s, c, nick): (usize, usize, &str), name: &str, updated: i64) -> Uuid {
            let mut model = self.model();
            let known = model.servers[s].channels[c].bot(nick);
            let id = known.map_or(0, |b| model.servers[s].channels[c].bots[b].packets.len()) as i32 + 1;
            parsers::add_packet(&mut model, s, c, nick, id, name, Some(1000 + i64::from(id)));
            let b = model.servers[s].channels[c].bot(nick).unwrap();
            let packets = &mut model.servers[s].channels[c].bots[b].packets;
            let packet: &mut Packet = packets.last_mut().unwrap();
            packet.last_updated = NetDate::utc(updated);
            packet.common.guid
        }

        fn add(&self, name: &str) -> Uuid {
            self.add_at((0, 0, "Online"), name, now())
        }

        /// The bot takes its packets with it.
        fn leave(&self, nick: &str) {
            let mut model = self.model();
            let channel = &mut model.servers[0].channels[0];
            let b = channel.bot(nick).unwrap();
            channel.bots[b].packets.clear();
        }

        fn heard(&self, network: &str, title: &str, minutes_ago: i64) {
            let (label, query) = label_of(title, Some(&[]));
            let label = if label == Label::Other { Label::Tv } else { label };
            let release = Release {
                title: crate::names::join_episode(title),
                label,
                query,
                posted: None,
            };
            let shop = Shop {
                network: network.into(),
                host: format!("irc.{network}"),
                channel: "#test".into(),
                pattern: "x".into(),
            };
            let mut showcases = self.app.networks.showcases.as_ref().unwrap().lock().unwrap();
            showcases.heard_at(release, shop, "Vetrina", now() - minutes_ago * MINUTE);
        }

        async fn api(&self, query: &str) -> (u16, String) {
            let query = format!("{query}&apikey=key");
            let parameter = |name: &str| {
                let mut all = query.split('&').filter_map(|pair| pair.split_once('='));
                all.find(|(known, _)| *known == name)
                    .map_or("".into(), |(_, value)| value.replace('+', " "))
            };
            let answer = crate::newznab::answer(&self.app, parameter, "http://xg/api", |_| true).await;
            let status = answer.status().as_u16();
            let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await.unwrap();
            (status, String::from_utf8(body.into()).unwrap())
        }

        /// The titles of a feed, and how many there are.
        async fn titles(&self, query: &str) -> (Vec<String>, String) {
            let (status, xml) = self.api(query).await;
            assert_eq!(status, 200, "{xml}");
            let mut titles: Vec<String> = xml
                .split("<title>")
                .map(|part| part[..part.find("</title>").unwrap_or(0)].into())
                .collect();
            // before the first, and that of the channel
            titles.drain(..2);
            (titles, attribute(&xml, " total="))
        }

        async fn grab(&self, title: &str) -> Option<Uuid> {
            let id = showcase_id(&key_of(title));
            let (status, body) = self.api(&format!("t=get&id={id}")).await;
            if status == 404 {
                assert!(body.contains("code=\"300\""), "{body}");
                return None;
            }
            assert_eq!(status, 200, "{body}");
            let ids = self
                .model()
                .servers
                .iter()
                .flat_map(|s| &s.channels)
                .flat_map(|c| &c.bots)
                .flat_map(|b| &b.packets)
                .map(|p| p.common.guid)
                .collect::<Vec<_>>();
            ids.into_iter().find(|id| body.contains(&id.to_string()))
        }

        fn asked(&self) -> Vec<String> {
            std::mem::take(&mut self.asked.lock().unwrap())
        }
    }

    fn attribute(xml: &str, start: &str) -> String {
        let rest = &xml[xml.find(start).unwrap() + start.len()..];
        rest.split(['"', '<']).find(|part| !part.is_empty()).unwrap().into()
    }

    const PACKETS: [&str; 6] = [
        "Some.Movie.2024.1080p.BluRay.x264-GRP.mkv",
        "Some.Show.S02E05.720p.HDTV.x264-GRP.mkv",
        "Some.Show.S02E06.720p.HDTV.x264-GRP.mkv",
        "Some.Show.S03E01.720p.HDTV.x264-GRP.mkv",
        "Daily.Show.2024.05.12.720p.WEB.mkv",
        "Tom.and.Jerry.mkv",
    ];
    const SHOW: &str = "New.Show.1x04.Titolo.ITA.WEB.DLRip.x264.UBi.mkv";
    const FILM: &str = "New.Film.2025.ITA.BDRip.x264.UBi.mkv";

    #[tokio::test(start_paused = true)]
    async fn the_feed_has_the_items() {
        let lab = Lab::new(&["test"]);
        // between the third and the fourth packet, and after all
        lab.heard("test", SHOW, 12);
        lab.heard("test", FILM, 1);
        lab.model().servers[0].channels[0].bots[0].packets[3].last_updated = NetDate::utc(now() - 11 * MINUTE - SECOND);
        let (titles, total) = lab.titles("t=tvsearch&cat=5000").await;
        assert_eq!(titles, [PACKETS[4], PACKETS[3], SHOW, PACKETS[2], PACKETS[1]]);
        assert_eq!(total, "5");
        assert_eq!(lab.titles("t=movie&cat=2000").await.0, [FILM, PACKETS[0]]);
        assert_eq!(lab.titles("t=search").await.0.len(), 8);
        assert_eq!(lab.titles("t=search&cat=2000,5000").await.0.len(), 7);
        assert!(lab.titles("t=music&cat=3000").await.0.is_empty());

        let (_, xml) = lab.api("t=tvsearch&limit=1&offset=2").await;
        let item = &xml[xml.find("<item>").unwrap()..];
        let id = showcase_id(&key_of(SHOW)).to_string();
        assert_eq!(attribute(item, "isPermaLink=\"false\">"), id);
        assert!(item.contains("name=\"category\" value=\"5000\""));
        // Prowlarr drops an item without a size
        assert!(item.contains("name=\"size\" value=\"0\"") && item.contains("length=\"0\""));
        // when it was heard, which just after midnight is yesterday
        let (_, month, day) = day_at(now() - 12 * MINUTE);
        let from = format!("Showcase Vetrina in #test on irc.test, posted {day:02}/{month:02}");
        assert_eq!(attribute(item, "<description>"), from);
        let link = attribute(item, "<link>").replace("&amp;", "&");
        let v = crate::newznab::hash(&key_of(SHOW));
        let date = attribute(&link, "&date=").replace("&apikey=key", "");
        assert_eq!(
            link,
            format!("http://xg/api?t=get&id={id}&v={v}&date={date}&apikey=key")
        );
        assert_eq!(lab.api(&format!("t=get&id={id}&v=000000000000")).await.0, 404);

        // the pages are the parts of the whole
        let all = lab.titles("t=search").await.0;
        let mut pages = Vec::new();
        for offset in (0..12).step_by(3) {
            pages.extend(lab.titles(&format!("t=search&limit=3&offset={offset}")).await.0);
        }
        assert_eq!(pages, all);
        assert!(lab.asked().is_empty(), "a feed asks nobody");
    }

    #[tokio::test(start_paused = true)]
    async fn when_the_feed_has_no_item() {
        let lab = Lab::new(&["test", "away"]);
        lab.model().servers[1].common.connected = false;
        lab.heard("away", SHOW, 0);
        let has = async |query: &str| lab.titles(query).await.0.contains(&SHOW.to_string());
        assert!(!has("t=tvsearch").await);
        assert!(has("t=tvsearch&offline=1").await);
        lab.heard("test", SHOW, 0);
        assert!(has("t=tvsearch").await, "one of its networks is there");
        for search in [
            "t=tvsearch&q=New+Show&season=1&ep=4",
            "t=tvsearch&season=1&ep=4",
            "t=search&q=New+Show",
            "t=tvsearch&q=-hdtv",
        ] {
            assert!(!has(search).await, "{search}");
        }
        lab.model().servers[0].common.connected = false;
        assert!(!has("t=tvsearch").await);
    }

    #[tokio::test(start_paused = true)]
    async fn an_item_with_packets_is_one() {
        let lab = Lab::new(&["test"]);
        lab.add_at((0, 0, "Second"), PACKETS[1], now() - 14 * MINUTE);
        lab.heard("test", "Some.Show.S02.E05.720p.HDTV.x264.GRP.mkv", 13);
        let (titles, total) = lab.titles("t=tvsearch").await;
        assert_eq!((titles.len(), &*total), (4, "4"));
        assert_eq!(titles.iter().filter(|title| *title == PACKETS[1]).count(), 1);
        let (_, xml) = lab.api("t=tvsearch&limit=1&offset=2").await;
        let id = showcase_id(&key_of(PACKETS[1])).to_string();
        assert!(xml.contains(&id), "{xml}");
        assert!(xml.contains("name=\"size\" value=\"1001\""));
        // a packet that came later makes it new
        lab.heard("test", SHOW, 2 * 24 * 60);
        lab.heard("test", "Other.Show.1x01.mkv", 24 * 60);
        lab.add(SHOW);
        assert_eq!(lab.titles("t=tvsearch").await.0[0], SHOW);
    }

    #[tokio::test(start_paused = true)]
    async fn a_deep_page() {
        let lab = Lab::new(&["test"]);
        for n in 0..10_010 {
            lab.heard("test", &format!("New.Show.1x04.{n}.mkv"), 30 * 60 - n / 499 * 61);
        }
        assert_eq!(lab.titles("t=tvsearch&offset=10000").await.0.len(), 14);
        let (titles, total) = lab.titles("t=tvsearch&offset=10001").await;
        assert_eq!((titles.len(), &*total), (0, "10014"));
        assert!(lab.titles("t=tvsearch&offset=2147483647").await.0.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_grab_of_a_known_packet_asks_nobody() {
        let lab = Lab::new(&["test"]);
        lab.heard("test", "Some.Show.S02.E05.720p.HDTV.x264.GRP.mkv", 0);
        let known = lab.model().servers[0].channels[0].bots[0].packets[1].common.guid;
        assert_eq!(lab.grab(PACKETS[1]).await, Some(known));
        assert!(lab.asked().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_grab_asks_the_networks_of_the_item() {
        let lab = Lab::new(&["test", "other", "third", "not"]);
        lab.heard("test", "New.Show.1x04.ITA.mkv", 0);
        lab.heard("other", "New.Show.S01.E04.ITA.mkv", 0);
        lab.heard("third", "New.Show.1x04.ITA.mkv", 0);
        // a silent one leaves time for the others
        *lab.silent.lock().unwrap() = true;
        let began = Instant::now();
        assert_eq!(lab.grab("New.Show.1x04.ITA.mkv").await, None);
        assert_eq!(began.elapsed().as_secs(), 45);
        assert_eq!(
            lab.asked(),
            ["test: new show 1x04", "third: new show 1x04", "other: new show s01 e04"]
        );
        assert_eq!(
            lab.titles("t=tvsearch&limit=1").await.0,
            ["New.Show.1x04.ITA.mkv"],
            "no answer"
        );

        let lab = Lab::new(&["test", "other"]);
        lab.heard("test", "New.Show.1x04.ITA.mkv", 0);
        lab.heard("other", "New.Show.S01E04.ITA.mkv", 0);
        *lab.finds.lock().unwrap() = Some("New.Show.1x04.iTA.mkv");
        let packet = lab.grab("New.Show.1x04.ITA.mkv").await;
        assert!(packet.is_some());
        assert_eq!(lab.asked(), ["test: new show 1x04"], "the first has it");
        assert_eq!(lab.grab("New.Show.1x04.ITA.mkv").await, packet);
        assert!(lab.asked().is_empty());
    }

    /// The link and the date of the first item with this text.
    async fn offer(lab: &Lab, query: &str, text: &str) -> (String, String) {
        let (_, xml) = lab.api(&format!("{query}&offline=1")).await;
        let item = xml.split("<item>").skip(1).find(|item| item.contains(text));
        let item = item.unwrap_or_else(|| panic!("no {text} in {xml}"));
        let link = attribute(item, "<link>http://xg/api?").replace("&amp;", "&");
        (link, attribute(item, "<pubDate>"))
    }

    #[tokio::test(start_paused = true)]
    async fn a_grabbed_file_keeps_its_date() {
        let lab = Lab::new(&["test"]);
        let (grabbed, other) = ("Old.Show.S01E01.mkv", "Old.Show.S01E02.mkv");
        let come = |nick, days: i64| {
            for name in [grabbed, other] {
                lab.add_at((0, 0, nick), name, now() - days * DAY);
            }
        };
        come("Back", 9);
        let (link, before) = offer(&lab, "t=search", grabbed).await;
        let (_, other_before) = offer(&lab, "t=search", other).await;
        assert_eq!(lab.api(&link).await.0, 200);

        // the bot leaves and comes back
        lab.leave("Back");
        come("Back", 2);
        let query = "t=search&q=old+show";
        assert_eq!(offer(&lab, query, grabbed).await.1, before);
        assert_ne!(offer(&lab, query, other).await.1, other_before, "never grabbed");
        // the same file of another bot is another release: its bot may be better
        come("Second", 1);
        let (_, xml) = lab.api("t=search&offline=1").await;
        let of_second = xml
            .split("<item>")
            .find(|item| item.contains(grabbed) && item.contains("from Second"));
        assert_ne!(attribute(of_second.unwrap(), "<pubDate>"), before);
    }

    #[tokio::test(start_paused = true)]
    async fn a_file_grabbed_without_a_size_keeps_its_date() {
        let lab = Lab::new(&["test"]);
        let (name, query) = ("Old.Show.S01E01.mkv", "t=search&q=old+show");
        lab.add_at((0, 0, "Back"), name, now() - 9 * DAY);
        {
            // as a search of the network adds it
            let mut model = lab.model();
            let channel = &mut model.servers[0].channels[0];
            let b = channel.bot("Back").unwrap();
            channel.bots[b].packets[0].size = 0;
        }
        let (link, before) = offer(&lab, query, name).await;
        assert_eq!(lab.api(&link).await.0, 200);
        lab.leave("Back");
        lab.add_at((0, 0, "Back"), name, now());
        assert_eq!(offer(&lab, query, name).await.1, before);
    }

    /// An app reads no further than the first date before its last visit.
    #[tokio::test(start_paused = true)]
    async fn an_old_date_hides_nothing_in_the_feed() {
        let lab = Lab::new(&["test"]);
        let name = "Old.Show.S01E01.mkv";
        lab.add_at((0, 0, "Back"), name, now() - 9 * DAY);
        let (link, _) = offer(&lab, "t=search", name).await;
        assert_eq!(lab.api(&link).await.0, 200);
        assert_eq!(lab.titles("t=search").await.0.len(), 7, "it is where its date is");
        lab.leave("Back");
        lab.add_at((0, 0, "Back"), name, now());
        let (titles, total) = lab.titles("t=search&limit=1").await;
        assert_eq!((&*titles, &*total), (&[PACKETS[5].to_string()][..], "6"));
        assert_eq!(lab.titles("t=search&q=old+show").await.0, [name]);

        // what a showcase lists goes where its date is
        lab.heard("test", SHOW, 60);
        lab.add_at((0, 0, "Online"), SHOW, now() - 30 * MINUTE);
        let (link, _) = offer(&lab, "t=search", SHOW).await;
        assert_eq!(lab.api(&link).await.0, 200);
        lab.add_at((0, 0, "Second"), SHOW, now());
        let (titles, total) = lab.titles("t=search").await;
        assert_eq!((&**titles.last().unwrap(), &*total), (SHOW, "7"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_grabbed_item_keeps_its_date() {
        let lab = Lab::new(&["test"]);
        lab.heard("test", SHOW, 60);
        lab.add_at((0, 0, "Online"), SHOW, now() - 30 * MINUTE);
        let (link, before) = offer(&lab, "t=tvsearch", SHOW).await;
        // a newer packet came since the app read the feed
        lab.add_at((0, 0, "Second"), SHOW, now() - 5 * MINUTE);
        assert_ne!(offer(&lab, "t=tvsearch", SHOW).await.1, before);
        assert_eq!(lab.api(&link).await.0, 200);
        assert_eq!(offer(&lab, "t=tvsearch", SHOW).await.1, before);
    }

    /// Prowlarr sends the link to the SABnzbd API.
    #[tokio::test(start_paused = true)]
    async fn a_link_to_an_item() {
        let lab = Lab::new(&["test"]);
        lab.heard("test", SHOW, 0);
        let link = format!(
            "http://xg/api?t=get&id={}&v={}",
            showcase_id(&key_of(SHOW)),
            crate::newznab::hash(&key_of(SHOW))
        );
        let add = async || {
            let parameter = |name: &str| match name {
                "mode" => "addurl".to_string(),
                "apikey" => "key".into(),
                "name" => link.clone(),
                _ => String::new(),
            };
            let request = crate::sabnzbd::Request {
                parameter,
                upload: None,
                client: None,
            };
            let answer = crate::sabnzbd::respond(&lab.app, request, |_| true).await;
            let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await.unwrap();
            String::from_utf8(body.into()).unwrap()
        };
        let error = add().await;
        let why = format!("No pack found for '{SHOW}' on irc.test");
        assert!(error.contains("\"status\":false") && error.contains(&why), "{error}");
        assert_eq!(lab.asked().len(), 1);
        let packet = lab.add(SHOW);
        let added = add().await;
        assert!(added.contains("\"status\":true"), "{added}");
        assert!(lab.asked().is_empty() && lab.model().job_of(packet).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_grab_without_a_packet() {
        let lab = Lab::new(&["test"]);
        lab.heard("test", SHOW, 0);
        let id = showcase_id(&key_of(SHOW));
        let (status, body) = lab.api(&format!("t=get&id={id}")).await;
        assert_eq!(status, 404);
        assert!(
            body.contains(&format!("No pack found for '{SHOW}' on irc.test")),
            "{body}"
        );
        let is_offered = async || lab.titles("t=tvsearch").await.0.contains(&SHOW.to_string());
        assert!(!is_offered().await, "hidden");
        // the earlier link asks nobody, and finds what came since
        assert_eq!(lab.grab(SHOW).await, None);
        assert_eq!(lab.asked().len(), 1);
        let packet = lab.add(SHOW);
        assert_eq!(lab.grab(SHOW).await, Some(packet));
        assert!(is_offered().await);

        // nobody answers: hidden the third time
        let lab = Lab::new(&["test"]);
        lab.heard("test", SHOW, 0);
        *lab.gone.lock().unwrap() = true;
        for _ in 0..3 {
            assert!(lab.titles("t=tvsearch").await.0.contains(&SHOW.to_string()));
            assert_eq!(lab.grab(SHOW).await, None);
        }
        assert!(!lab.titles("t=tvsearch").await.0.contains(&SHOW.to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn only_what_can_be_downloaded() {
        let lab = Lab::new(&["test"]);
        lab.heard("test", SHOW, 0);
        lab.add_at((0, 0, "Offline"), SHOW, now());
        lab.model().servers[0].channels[0].bots[1].common.connected = false;
        assert_eq!(lab.grab(SHOW).await, None);
        lab.add(SHOW);
        {
            let mut model = lab.model();
            model.servers[0].channels[0].bots[0].passive_dcc_time = NetDate::now();
            model.touch(crate::model::Key::Bot(0, 0, 0));
        }
        assert_eq!(lab.grab(SHOW).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn the_best_copy() {
        let lab = Lab::new(&["test", "other"]);
        lab.heard("test", SHOW, 0);
        for (minutes, place) in [
            (1, (1, 0, "Far")),
            (2, (0, 1, "Near")),
            (3, (0, 0, "Here")),
            (0, (0, 0, "Online")),
        ] {
            let packet = lab.add_at(place, SHOW, now() - minutes * MINUTE);
            assert_eq!(lab.grab(SHOW).await, Some(packet), "{place:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_longer_name() {
        // the showcase leaves out the group
        let title = "New.Show.1x04.ITA.x264.mkv";
        let lab = Lab::new(&["test"]);
        lab.heard("test", title, 0);
        lab.add("The.New.Show.1x04.ITA.x264-UBi.mkv");
        lab.add("New.Show.1x05.ITA.x264-UBi.mkv");
        lab.add("New.Show.1x04.ITA.x264-UBi.avi");
        assert_eq!(lab.grab(title).await, None);
        let packet = lab.add("New.Show.1x04.ITA.x264-UBi.mkv");
        assert_eq!(lab.grab(title).await, Some(packet));
        lab.add("New.Show.1x04.ITA.x264-Other.mkv");
        assert_eq!(lab.grab(title).await, None, "which one?");

        // the bot cut the group and the extension
        let cut = "New.Film.S01.E04.ITA.WEB.DLRip.x264.U";
        lab.heard("test", cut, 0);
        lab.add("New.Film.S01.E04.ITA.WEB-DLRip.x264-NovaRip.1080p.mkv");
        let packet = lab.add("New.Film.S01.E04.ITA.WEB-DLRip.x264-UBi.mkv");
        assert_eq!(lab.grab(cut).await, Some(packet));
        lab.add("New.Film.S01.E04.ITA.WEB-DLRip.x264-UGo.mkv");
        assert_eq!(lab.grab(cut).await, None);

        // a bot has the very one
        let lab = Lab::new(&["test"]);
        lab.heard("test", title, 0);
        let longer = lab.add("New.Show.1x04.ITA.x264-UBi.mkv");
        *lab.finds.lock().unwrap() = Some(title);
        let packet = lab.grab(title).await;
        assert!(packet.is_some_and(|packet| packet != longer));
    }

    #[tokio::test(start_paused = true)]
    async fn another_release() {
        for (title, packet) in [
            (
                "Some.Serial.1x04.ITA.WEB.x264.mkv",
                "Some.Serial.1x04.ITA.2160p.WEB.x264.mkv",
            ),
            (
                "Some.Serial.1x04.ITA.WEB.x264.mkv",
                "Some.Serial.1x04.ITA.WEB.x264.2160p.mkv",
            ),
            ("Some.Serial.1x04.ITA.mkv", "Some.Serial.1x04.SUB.ITA.mkv"),
            ("Some.Serial.Stagione.2.mkv", "Some.Serial.Stagione.2.Episodio.5.mkv"),
            (
                "Some.Serial.Stagione.2.ITA.mkv",
                "Some.Serial.Stagione.2.Episodio.5.ITA.mkv",
            ),
            ("Alien.ITA.1080p.BluRay.mkv", "Alien.Romulus.2024.ITA.1080p.BluRay.mkv"),
            ("Big.Show.S05E03.1080p.mkv", "Big.Show.S05E03.S05E04.1080p.CAM.mkv"),
            ("Big.Show.S05E03.mkv", "Big.Show.S05E03.S05E04.mkv"),
            ("Some.Serial.Stagione.2.mkv", "Some.Serial.Stagione.2.E05.mkv"),
            ("Some.Serial.Stagione.2.mkv", "Some.Serial.Stagione.2.Ep05.mkv"),
            ("Some.Serial.S02.ITA.mkv", "Some.Serial.S02.ITA.E05.mkv"),
            ("Some.Serial.S02.ITA.mkv", "Some.Serial.S02.ITA.S03.mkv"),
            ("Big.Show.S05E03.mkv", "Big.Show.S05E03-E04.mkv"),
            ("Some.Film.2025.ITA.mkv", "Some.Film.2025.ITA.4K.HDR.mkv"),
            ("Some.Film.2025.ITA.mkv", "Some.Film.2025.ITA.CD1.mkv"),
            ("Some.Serial.1x04.ITA.1080p", "Some.Serial.1x04.ITA.2160p.WEB.mkv"),
            ("Some.Serial.1x04.ITA", "Some.Serial.1x04.SUB.ENG.CAM.mkv"),
            (
                "Some.Serial.1x04.ITA.WEB.x264.UBi",
                "Some.Serial.1x04.ITA.WEB.x264-NovaRip.mkv",
            ),
            ("Some.Serial.1x04v", "Some.Serial.1x05.mkv"),
            ("Some.Serial.1x04.ITA.U", "Some.Serial.1x04.ITA.UBi.pdf"),
        ] {
            let lab = Lab::new(&["test"]);
            lab.add(packet);
            lab.heard("test", title, 0);
            assert_eq!(lab.grab(title).await, None, "{title}");
            // a film without a year has no words to ask for
            assert_eq!(lab.asked().len(), usize::from(!title.starts_with("Alien")), "{title}");
        }
        assert!(kind_of("Some.Serial.1x04v") == Kind::Other);
    }

    #[tokio::test(start_paused = true)]
    async fn grabs_at_the_same_time() {
        let lab = Arc::new(Lab::new(&["test"]));
        *lab.silent.lock().unwrap() = true;
        let grab = |title: String| {
            let lab = lab.clone();
            tokio::spawn(async move { lab.grab(&title).await })
        };
        lab.heard("test", SHOW, 0);
        let began = Instant::now();
        let same: Vec<_> = (0..3).map(|_| grab(SHOW.into())).collect();
        for grab in same {
            assert_eq!(grab.await.unwrap(), None);
        }
        assert_eq!((lab.asked().len(), began.elapsed().as_secs()), (1, 45));
        {
            let mut showcases = lab.app.networks.showcases.as_ref().unwrap().lock().unwrap();
            assert_eq!(showcases.items.values().next().unwrap().attempts, 1);
            showcases.items.clear();
        }

        // each waits for up to 45 seconds
        let titles: Vec<String> = (0..=MAX_WAITING)
            .map(|n| format!("New.Show.1x{n:02}.ITA.mkv"))
            .collect();
        for title in &titles {
            lab.heard("test", title, 0);
        }
        let first: Vec<_> = titles[..MAX_WAITING].iter().cloned().map(grab).collect();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let began = Instant::now();
        assert_eq!(lab.grab(&titles[MAX_WAITING]).await, None);
        lab.heard("test", PACKETS[1], 0);
        assert!(lab.grab(PACKETS[1]).await.is_some(), "a known packet needs no wait");
        assert!(began.elapsed().as_millis() < 100);
        for grab in first {
            assert_eq!(grab.await.unwrap(), None);
        }
        assert!(
            lab.titles("t=tvsearch").await.0.contains(&titles[MAX_WAITING]),
            "not hidden"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_search_asks_the_bots() {
        let lab = Lab::new(&["test", "other"]);
        for (query, asked) in [
            ("t=search", &[][..]),
            ("t=tvsearch&cat=5000", &[]),
            ("t=movie", &[]),
            ("t=search&q=Lioness&offset=100", &[]),
            // the groups have no music
            ("t=music&q=&artist=Some+Band&album=Some+Album", &[]),
            ("t=search&q=Some+Band&cat=3000,3010", &[]),
            ("t=tvsearch&q=Altro+Show&season=2&ep=5", &["altro show"]),
            ("t=movie&q=Some+Movie+2014", &["some movie 2014"]),
            ("t=search&q=Lioness+-ita", &["lioness"]),
            ("t=search&q=Lioness&cat=2000,5000", &[]),
        ] {
            lab.api(query).await;
            let expected: Vec<String> = asked
                .iter()
                .flat_map(|title| [format!("test: {title}"), format!("other: {title}")])
                .collect();
            assert_eq!(lab.asked(), expected, "{query}");
        }
        *lab.finds.lock().unwrap() = Some("MobLand.1x01.Stick.Or.Twist.ITA.mkv");
        let (titles, _) = lab.titles("t=tvsearch&q=MobLand&season=1&ep=1").await;
        assert_eq!(titles, ["MobLand.1x01.Stick.Or.Twist.ITA.mkv"]);
        // the bots found the subtitles too, which are no result
        *lab.finds.lock().unwrap() = Some("Alice.2x01.Episodio.1.it.srt");
        assert!(lab.titles("t=tvsearch&q=Alice&season=2&ep=1").await.0.is_empty());
        // no search takes longer than a minute
        *lab.silent.lock().unwrap() = true;
        let began = Instant::now();
        lab.api("t=search&q=Gomorra").await;
        assert_eq!(began.elapsed().as_secs(), 60);
    }
}
