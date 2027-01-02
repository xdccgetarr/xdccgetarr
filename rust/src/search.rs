//! The search over the packets: the results of .NET's index, in its order.
//!
//! There is no list of words. Each packet has 32 bytes that say what it can match, and the names that
//! may match are split into words again.

mod keys;

use std::cmp::Ordering;
use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::App;
use crate::model::{Bot, Channel, Model, Packet, Server};
use crate::names::{Kind, Label, Types, is_side_file, kind_of, label_of, lower, said_by, types_of};
use crate::words::{Splitter, bits};
pub use keys::{by_key_start, by_keys};

/// So much of a name is indexed, in UTF-16 units.
const MAX_NAME: usize = 4096;
/// Lucene takes no more conditions in a query.
const MAX_CONDITIONS: usize = 1024;
/// How long a search keeps the rest of XG waiting, which then runs before the search goes on.
const SLICE: Duration = Duration::from_millis(5);

/// What the search keeps of a packet.
#[derive(Clone, Copy, Default)]
pub struct Indexed {
    /// `bits` of all its words
    words: u64,
    /// when it was indexed, as a number that grows; 0 is never. Equal results come in this order.
    order: u64,
    /// of the name it was indexed with
    name: u32,
    kind: Option<Kind>,
    side_file: bool,
    passive_only: bool,
    /// set when a feed first needs it: it takes fifty times as long as all the others
    label: Option<Label>,
    /// of its name as showcases compare it; also set when one is first needed
    key: Option<NonZeroU32>,
}

impl Packet {
    pub fn index(&mut self, order: u64, passive_only: bool, splitter: &mut Splitter) {
        let old = self.indexed;
        let Some(name) = self.indexed_name() else {
            self.indexed = Indexed::default();
            return;
        };
        let hash = name.bytes().fold(0x811c_9dc5, |hash: u32, byte| {
            (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
        });
        let mut new = Indexed {
            order,
            passive_only,
            ..old
        };
        if old.order == 0 || old.name != hash {
            let mut words = 0;
            splitter.split(cut(name), |word| words |= bits(word));
            new = Indexed {
                words,
                name: hash,
                kind: Some(kind_of(name)),
                side_file: is_side_file(name),
                label: None,
                key: None,
                ..new
            };
        }
        self.indexed = new;
    }

    /// None when the store has none.
    fn indexed_name(&self) -> Option<&str> {
        let real_name = self.real_name.as_deref().filter(|name| !name.is_empty());
        real_name.or(self.common.name.as_deref())
    }

    pub fn is_indexed(&self) -> bool {
        self.indexed.order > 0
    }

    /// Whether a search of the *arr apps shows it, while its bot is there.
    pub fn is_offered(&self, passive_dcc: bool) -> bool {
        self.is_indexed() && !self.indexed.side_file && (passive_dcc || !self.indexed.passive_only)
    }

    fn label(&self) -> Label {
        let name = || cut(self.indexed_name().unwrap_or_default());
        self.indexed.label.unwrap_or_else(|| label_of(name(), None).0)
    }

    /// As the Search page filters them; `said` is what `said_by` gives for its bot.
    pub fn types(&self, said: Option<Types>) -> Types {
        types_of(self.indexed_name().unwrap_or_default(), said, || self.label())
    }

    fn lower_name(&self) -> impl Iterator<Item = char> {
        cut(self.indexed_name().unwrap_or_default()).chars().map(lower)
    }
}

fn cut(name: &str) -> &str {
    if name.len() <= MAX_NAME {
        return name;
    }
    let mut units = 0;
    let end = name.char_indices().find(|(_, c)| {
        units += c.len_utf16();
        units > MAX_NAME
    });
    &name[..end.map_or(name.len(), |(at, _)| at)]
}

/// Labels all packets that have none. A feed and a search by type need them, and the first one pays for them.
pub async fn label_all(app: &App) {
    let mut next = Some((0, 0));
    while let Some(from) = next {
        next = label_some(&mut app.model.lock().unwrap(), from);
        tokio::task::yield_now().await;
    }
}

/// Labels the next packets that have none, from the bot and packet `from` on. None at the end.
///
/// `label_all` calls this again and again: nobody waits long for the model.
fn label_some(model: &mut Model, from: (usize, usize)) -> Option<(usize, usize)> {
    const AT_ONCE: usize = 100;
    let mut labelled = 0;
    let bots = model
        .servers
        .iter_mut()
        .flat_map(|s| &mut s.channels)
        .flat_map(|c| &mut c.bots);
    for (b, bot) in bots.enumerate().skip(from.0) {
        let first = if b == from.0 { from.1 } else { 0 };
        for (p, packet) in bot.packets.iter_mut().enumerate().skip(first) {
            if packet.indexed.label.is_none() {
                if labelled == AT_ONCE {
                    return Some((b, p));
                }
                packet.indexed.label = Some(packet.label());
                labelled += 1;
            }
        }
    }
    None
}

/// Words of which a name must have one. A word with a `*` at its end stands for all that start so.
pub type AnyOf = Vec<String>;

#[derive(Default)]
pub struct Query {
    pub required: Vec<AnyOf>,
    pub excluded: Vec<String>,
}

impl Query {
    /// The words between blanks; a `-` in front leaves one out.
    fn of(term: &str, splitter: &mut Splitter) -> Query {
        let mut query = Query::default();
        for word in term.split(' ') {
            match word.strip_prefix('-').filter(|word| !word.is_empty()) {
                Some(word) => query.excluded.extend(splitter.words(word)),
                None => query
                    .required
                    .extend(splitter.words(word).into_iter().map(|word| vec![word])),
            }
        }
        query
    }

    /// The queries of what a person types: `**` stands for the numbers from 01 on, one query for each.
    /// None where .NET fails.
    async fn typed(term: &str) -> Option<Vec<Query>> {
        let term: String = term.chars().map(lower).collect();
        let terms: Vec<String> = match term.matches("**").count() {
            count @ (1 | 2) => {
                let edge = |is_there: bool| is_there.then_some("");
                let between = term.split("**").filter(|part| !part.is_empty());
                let mut parts = edge(term.starts_with("**"))
                    .into_iter()
                    .chain(between)
                    .chain(edge(term.ends_with("**")));
                let (first, second) = (parts.next()?, parts.next()?);
                if count == 1 {
                    (1..=99).map(|n| format!("{first}{n:02}{second}")).collect()
                } else {
                    let third = parts.next()?;
                    let numbers = (1..=10).flat_map(|n| (1..=30).map(move |m| (n, m)));
                    numbers
                        .map(|(n, m)| format!("{first}{n:02}{second}{m:02}{third}"))
                        .collect()
                }
            }
            _ => vec![term],
        };
        let mut splitter = Splitter::default();
        let mut queries = Vec::new();
        for term in terms {
            queries.push(Query::of(&term, &mut splitter));
            tokio::task::yield_now().await;
        }
        Some(queries)
    }
}

#[derive(Default)]
pub struct Filter {
    /// also the bots that are not there
    pub offline: bool,
    pub hide_passive: bool,
    /// subtitles, info files and pictures
    pub hide_side_files: bool,
    pub hidden_kinds: Vec<Kind>,
    pub larger_than: Option<i64>,
    /// all without any
    pub labels: Vec<Label>,
    /// one of `TYPES`, all without one
    pub of_type: Option<&'static str>,
}

impl Filter {
    /// `said` is what `said_by` gives for the bot of the packet; only a search by type needs it.
    pub fn has(&self, packet: &Packet, said: Option<Types>) -> bool {
        let indexed = &packet.indexed;
        let is_kind = |kind| indexed.kind == Some(kind);
        packet.is_indexed()
            && !(self.hide_passive && indexed.passive_only)
            && !(self.hide_side_files && indexed.side_file)
            && !self.hidden_kinds.iter().any(|kind| is_kind(*kind))
            && self.larger_than.is_none_or(|size| is_larger(packet.size, size))
            && (self.labels.is_empty()
                || self.labels.contains(&packet.label())
                // albums mostly come in one, and no name tells
                || (self.labels.contains(&Label::Music) && is_kind(Kind::Archive)))
            && self.of_type.is_none_or(|of_type| packet.types(said).contains(&of_type))
    }
}

/// .NET compares them as texts of at least 12 digits.
fn is_larger(size: i64, than: i64) -> bool {
    const TWELVE_DIGITS: std::ops::Range<i64> = 0..1_000_000_000_000;
    if TWELVE_DIGITS.contains(&size) && TWELVE_DIGITS.contains(&than) {
        return size > than;
    }
    let text = |size: i64| format!("{}{:012}", if size < 0 { "-" } else { "" }, size.unsigned_abs());
    text(size) > text(than)
}

#[derive(Clone, Copy, PartialEq)]
pub enum Sort {
    Name,
    Id,
    Size,
    LastUpdated,
    LastMentioned,
}

/// The indexes of a server, its channel, its bot and its packet, and the packet's GUID: another one may
/// come to its place.
pub type Place = (usize, usize, usize, usize, Uuid);
pub type Found<'a> = (&'a Server, &'a Channel, &'a Bot, &'a Packet);

/// Those that are still there. `places` are of a search that has just ended.
pub fn found<'a>(model: &'a Model, places: &[Place]) -> Vec<Found<'a>> {
    let get = |&(s, c, b, p, guid): &Place| {
        let server = model.servers.get(s)?;
        let channel = server.channels.get(c)?;
        let bot = channel.bots.get(b)?;
        let packet = bot.packets.get(p).filter(|packet| packet.common.guid == guid)?;
        Some((server, channel, bot, packet))
    };
    places.iter().filter_map(get).collect()
}

/// A packet that matches, small: there may be as many as the store has.
#[derive(Clone, Copy)]
struct Hit {
    /// what it is sorted by; of a name only the start
    key: u64,
    bot: u32,
    packet: u32,
    /// `Indexed::name`: another packet may take its place before the search ends
    name: u32,
}

/// A query by the numbers of its conditions, sorted.
struct Numbered {
    required: Vec<usize>,
    excluded: Vec<usize>,
}

/// The conditions of some queries, each only once.
#[derive(Default)]
struct Conditions<'a> {
    all: Vec<&'a [String]>,
    numbers: HashMap<&'a [String], usize>,
}

impl<'a> Conditions<'a> {
    fn number(&mut self, any_of: &'a [String]) -> usize {
        *self.numbers.entry(any_of).or_insert_with(|| {
            self.all.push(any_of);
            self.all.len() - 1
        })
    }
}

/// What the names say to the queries.
struct Matches {
    /// the servers, channels and bots that `Hit::bot` counts
    bots: Vec<(usize, usize, usize)>,
    /// that have what all queries want
    hits: Vec<Hit>,
    /// by condition, for those that not all queries have: which hits have it
    having: Vec<Vec<u32>>,
    /// the conditions of all queries, which the hits meet
    common: Vec<bool>,
}

/// Numbers of `Matches::hits`.
enum Hits {
    These(Vec<u32>),
    AllBut(Vec<u32>),
}

/// The packets of a page that a query finds, and how many there are on all pages. None for a query that
/// is too long.
///
/// A search lets others work in between: what changes meanwhile may be found as it was or as it is. Only
/// one runs at a time, so that many together do not take much memory.
pub async fn search(
    app: &App,
    query: &Query,
    filter: &Filter,
    sort: (Sort, bool),
    page: (usize, usize),
) -> Option<(usize, Vec<Place>)> {
    let _alone = app.searching.lock().await;
    search_all(app, std::slice::from_ref(query), filter, sort, page).await
}

/// `search` for what a person types. The results of the first number for `**` come first.
pub async fn search_typed(
    app: &App,
    term: &str,
    filter: &Filter,
    sort: (Sort, bool),
    page: (usize, usize),
) -> Option<(usize, Vec<Place>)> {
    let _alone = app.searching.lock().await;
    let queries = Query::typed(term).await?;
    search_all(app, &queries, filter, sort, page).await
}

/// Goes once over all packets, however many queries and words there are.
async fn search_all(
    app: &App,
    queries: &[Query],
    filter: &Filter,
    (sort, reverse): (Sort, bool),
    (start, limit): (usize, usize),
) -> Option<(usize, Vec<Place>)> {
    let filters = [
        !filter.offline,
        filter.hide_passive,
        filter.hide_side_files,
        filter.larger_than.is_some(),
    ];
    let filters = filters.into_iter().filter(|set| *set).count() + filter.hidden_kinds.len();
    let too_long = |query: &Query| {
        // without a word to find .NET adds the condition that all match
        let words = query.required.len() + query.excluded.len();
        let all = query.required.is_empty() && filter.larger_than.is_none();
        words + filters + usize::from(all) > MAX_CONDITIONS
    };
    if queries.iter().any(too_long) {
        return None;
    }

    let mut conditions = Conditions::default();
    let sorted = |mut numbers: Vec<usize>| {
        numbers.sort_unstable();
        numbers.dedup();
        numbers
    };
    let mut numbered = Vec::new();
    for Query { required, excluded } in queries {
        let excluded = excluded.iter().map(std::slice::from_ref);
        numbered.push(Numbered {
            required: sorted(required.iter().map(|any_of| conditions.number(any_of)).collect()),
            excluded: sorted(excluded.map(|word| conditions.number(word)).collect()),
        });
        tokio::task::yield_now().await;
    }

    let mut matches = matches(&app.model, filter, &conditions.all, &numbered, sort).await;
    let page_of = |bots: &[(usize, usize, usize)], hits: &mut [Hit], page| {
        let model = app.model.lock().unwrap();
        let place = |hit: &Hit| {
            let (s, c, b) = bots[hit.bot as usize];
            (s, c, b, hit.packet as usize)
        };
        let packet = |hit: &Hit| {
            let (s, c, b, p) = place(hit);
            model.servers.get(s)?.channels.get(c)?.bots.get(b)?.packets.get(p)
        };
        sorted_page(hits, packet, (sort, reverse), page)
            .iter()
            .filter_map(|hit| {
                let packet = packet(hit).filter(|packet| packet.indexed.name == hit.name)?;
                let (s, c, b, p) = place(hit);
                Some((s, c, b, p, packet.common.guid))
            })
            .collect::<Vec<Place>>()
    };
    if let [_] = &numbered[..] {
        let page = page_of(&matches.bots, &mut matches.hits, (start, limit));
        return Some((matches.hits.len(), page));
    }
    let (mut total, mut skip, mut page) = (0, start, Vec::new());
    // a query that wants a word which it leaves out finds nothing
    let can_match = |query: &&Numbered| !query.required.iter().any(|n| query.excluded.binary_search(n).is_ok());
    for query in numbered.iter().filter(can_match) {
        let hits = matches.of(query);
        let count = matches.count(&hits);
        if page.len() < limit && skip < count {
            let from = (skip, limit - page.len());
            page.extend(page_of(&matches.bots, &mut matches.list(hits), from));
        }
        skip = skip.saturating_sub(count);
        total += count;
        tokio::task::yield_now().await;
    }
    Some((total, page))
}

/// Goes over all packets.
async fn matches(
    model: &Mutex<Model>,
    filter: &Filter,
    conditions: &[&[String]],
    queries: &[Numbered],
    sort: Sort,
) -> Matches {
    let is_required = |n| queries.iter().all(|query| query.required.binary_search(&n).is_ok());
    let is_excluded = |n| queries.iter().all(|query| query.excluded.binary_search(&n).is_ok());
    let required: Vec<bool> = (0..conditions.len()).map(is_required).collect();
    let excluded: Vec<bool> = (0..conditions.len()).map(is_excluded).collect();
    let wanted = required.iter().filter(|required| **required).count();

    // what decides without a look at the name: bits it must have, and sets of bits of which it must have one
    let mut must = 0;
    let mut any: Vec<Vec<u64>> = Vec::new();
    let mut words: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut starts: Vec<(&str, usize)> = Vec::new();
    let mut known = 0;
    for (n, any_of) in conditions.iter().enumerate() {
        for word in *any_of {
            match word.strip_suffix('*') {
                Some(start) => starts.push((start, n)),
                None => {
                    words.entry(word).or_default().push(n);
                    known |= bits(word);
                }
            }
        }
        if required[n] && !any_of.iter().any(|word| word.ends_with('*')) {
            match any_of {
                [word] => must |= bits(word),
                _ => any.push(any_of.iter().map(|word| bits(word)).collect()),
            }
        }
    }

    let mut hits = Vec::new();
    let mut having = vec![Vec::new(); conditions.len()];
    // the last packet that met each condition
    let mut met = vec![usize::MAX; conditions.len()];
    let mut others: Vec<usize> = Vec::new();
    let mut splitter = Splitter::default();
    let mut number = 0;
    let mut seen = 0_usize;
    let mut next = (0, 0);
    let bots = places_of_bots(&model.lock().unwrap());
    while next.0 < bots.len() {
        {
            let model = model.lock().unwrap();
            let end = Instant::now() + SLICE;
            'slice: while let Some(&(s, c, b)) = bots.get(next.0) {
                let bot = model
                    .servers
                    .get(s)
                    .and_then(|server| server.channels.get(c)?.bots.get(b));
                let bot = bot.filter(|bot| filter.offline || bot.common.connected);
                let packets = bot.map_or(&[][..], |bot| &bot.packets);
                let said = bot.filter(|_| filter.of_type.is_some()).and_then(|bot| {
                    let channel = &model.servers[s].channels[c];
                    said_by(bot.common.name(), channel.common.name())
                });
                for (p, packet) in packets.iter().enumerate().skip(next.1) {
                    seen += 1;
                    if seen.is_multiple_of(64) && Instant::now() > end {
                        next.1 = p;
                        break 'slice;
                    }
                    let has = |bits: &u64| packet.indexed.words & bits == *bits;
                    if !has(&must) || !any.iter().all(|any| any.iter().any(has)) || !filter.has(packet, said) {
                        continue;
                    }
                    if !conditions.is_empty() {
                        number += 1;
                        let (mut found, mut refused) = (0, false);
                        others.clear();
                        let mut meet = |n: usize| {
                            if std::mem::replace(&mut met[n], number) != number {
                                found += usize::from(required[n]);
                                refused |= excluded[n];
                                if !required[n] && !excluded[n] {
                                    others.push(n);
                                }
                            }
                        };
                        splitter.split(cut(packet.indexed_name().unwrap_or_default()), |word| {
                            let bits = bits(word);
                            if known & bits == bits
                                && let Some(numbers) = words.get(word)
                            {
                                numbers.iter().for_each(|n| meet(*n));
                            }
                            for (start, n) in &starts {
                                if word.starts_with(start) {
                                    meet(*n);
                                }
                            }
                        });
                        if refused || found < wanted {
                            continue;
                        }
                        others.iter().for_each(|n| having[*n].push(hits.len() as u32));
                    }
                    hits.push(Hit {
                        key: sort_key(packet, sort),
                        bot: next.0 as u32,
                        packet: p as u32,
                        name: packet.indexed.name,
                    });
                }
                next = (next.0 + 1, 0);
            }
        }
        tokio::task::yield_now().await;
    }
    let common = required.iter().zip(&excluded).map(|(r, e)| *r || *e).collect();
    Matches {
        bots,
        hits,
        having,
        common,
    }
}

fn places_of_bots(model: &Model) -> Vec<(usize, usize, usize)> {
    let mut places = Vec::new();
    for (s, server) in model.servers.iter().enumerate() {
        for (c, channel) in server.channels.iter().enumerate() {
            places.extend((0..channel.bots.len()).map(|b| (s, c, b)));
        }
    }
    places
}

impl Matches {
    /// The hits of one of several queries.
    fn of(&self, query: &Numbered) -> Hits {
        let own = |numbers: &[usize]| -> Vec<&Vec<u32>> {
            let own = numbers.iter().filter(|n| !self.common[**n]);
            own.map(|n| &self.having[*n]).collect()
        };
        let (mut required, excluded) = (own(&query.required), own(&query.excluded));
        required.sort_unstable_by_key(|having| having.len());
        let has = |having: &Vec<u32>, hit: u32| having.binary_search(&hit).is_ok();
        match required.split_first() {
            Some((first, others)) => {
                let is_hit = |hit: &u32| others.iter().all(|o| has(o, *hit)) && !excluded.iter().any(|e| has(e, *hit));
                Hits::These(first.iter().copied().filter(is_hit).collect())
            }
            None => {
                let mut without: Vec<u32> = excluded.into_iter().flatten().copied().collect();
                without.sort_unstable();
                without.dedup();
                Hits::AllBut(without)
            }
        }
    }

    fn count(&self, hits: &Hits) -> usize {
        match hits {
            Hits::These(hits) => hits.len(),
            Hits::AllBut(without) => self.hits.len() - without.len(),
        }
    }

    fn list(&self, hits: Hits) -> Vec<Hit> {
        match hits {
            Hits::These(hits) => hits.iter().map(|n| self.hits[*n as usize]).collect(),
            Hits::AllBut(without) => {
                let mut without = without.into_iter().map(|n| n as usize).peekable();
                let all = self.hits.iter().enumerate();
                all.filter(|(n, _)| without.next_if_eq(n).is_none())
                    .map(|(_, hit)| *hit)
                    .collect()
            }
        }
    }
}

fn sort_key(packet: &Packet, sort: Sort) -> u64 {
    // in the order of the signed numbers
    let number = |number: i64| number as u64 ^ 1 << 63;
    match sort {
        Sort::Name => {
            let mut start = [0; 8];
            let mut at = 0;
            for c in packet.lower_name() {
                for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                    if at == start.len() {
                        return u64::from_be_bytes(start);
                    }
                    start[at] = byte;
                    at += 1;
                }
            }
            u64::from_be_bytes(start)
        }
        Sort::Id => number(packet.id.into()),
        Sort::Size => number(packet.size),
        Sort::LastUpdated => number(packet.last_updated.seconds()),
        Sort::LastMentioned => number(packet.last_mentioned.seconds()),
    }
}

/// The hits from `start` on, sorted. Only these are: the others are just put before or after them.
fn sorted_page<'a>(
    hits: &mut [Hit],
    packet: impl Fn(&Hit) -> Option<&'a Packet>,
    (sort, reverse): (Sort, bool),
    (start, limit): (usize, usize),
) -> Vec<Hit> {
    let order = |a: &Hit, b: &Hit| {
        let by_name = || match sort {
            Sort::Name => {
                let name = |hit| packet(hit).into_iter().flat_map(Packet::lower_name);
                name(a).cmp(name(b))
            }
            _ => Ordering::Equal,
        };
        let by = a.key.cmp(&b.key).then_with(by_name);
        // also in reverse the first indexed comes first
        let by = if reverse { by.reverse() } else { by };
        let order = |hit| packet(hit).map(|packet| packet.indexed.order);
        by.then_with(|| order(a).cmp(&order(b)))
    };
    let end = start.saturating_add(limit).min(hits.len());
    if start >= end {
        return Vec::new();
    }
    if end < hits.len() {
        hits.select_nth_unstable_by(end, order);
    }
    if start > 0 {
        hits[..end].select_nth_unstable_by(start, order);
    }
    hits[start..end].sort_unstable_by(order);
    hits[start..end].to_vec()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::model::{Common, Key, NetDate};

    const NAMES: [&str; 6] = [
        "Some.Show.S01E01.mkv",
        "Some.Show.S01E02.mkv",
        "some_show_s02e01.avi",
        "Pokémon.2019.mkv",
        "Some.Show.S01E02.mkv",
        "???",
    ];

    fn packet(id: i32, name: &str) -> Packet {
        Packet {
            common: Common::new(name),
            id,
            size: 1000,
            real_size: 0,
            real_name: None,
            last_updated: NetDate::NEVER,
            last_mentioned: NetDate::NEVER,
            indexed: Indexed::default(),
        }
    }

    /// One bot that is there, with a packet for each name, numbered from 1.
    pub fn app() -> App {
        let packets = (1..).zip(NAMES).map(|(id, name)| packet(id, name)).collect();
        let mut bot = Bot::new(Common::new("bot"));
        bot.packets = packets;
        let mut channel = Channel::new("#channel");
        channel.bots.push(bot);
        let mut model = Model::default();
        model.servers.push(Server {
            common: Common::new("server"),
            port: 6667,
            choice: None,
            error: None,
            channels: vec![channel],
        });
        model.index_all();
        model.servers[0].channels[0].bots[0].common.connected = true;
        model.touch(Key::Bot(0, 0, 0));
        app_of(model)
    }

    pub fn app_of(model: Model) -> App {
        let folder = crate::store::tests::Folder::new();
        let store = crate::store::Store::open(&folder.path("store")).unwrap();
        App::new(crate::settings::Settings::load("/none/"), store, model)
    }

    fn run<T>(work: impl Future<Output = T>) -> T {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        runtime.block_on(work)
    }

    /// How many packets a search finds, and the numbers of those of a page.
    fn ids(app: &App, filter: &Filter, term: &str, sort: (Sort, bool), page: (usize, usize)) -> (usize, Vec<i32>) {
        let (total, places) = run(search_typed(app, term, filter, sort, page)).unwrap();
        let model = app.model.lock().unwrap();
        (total, found(&model, &places).iter().map(|found| found.3.id).collect())
    }

    pub fn typed(app: &App, term: &str, page: (usize, usize)) -> (usize, Vec<i32>) {
        ids(app, &Filter::default(), term, (Sort::Name, false), page)
    }

    #[test]
    fn words_match_whole_and_in_any_writing() {
        let app = app();
        let all = (0, 50);
        assert_eq!(typed(&app, "SOME.show mkv", all), (3, vec![1, 2, 5]));
        assert_eq!(typed(&app, "pokemon", all), (1, vec![4]));
        assert_eq!(typed(&app, "poke", all), (0, vec![]));
        assert_eq!(typed(&app, "show -mkv", all), (1, vec![3]));
        assert_eq!(typed(&app, "-show", all), (2, vec![6, 4]));
    }

    #[test]
    fn two_stars_are_a_number() {
        let app = app();
        // by the numbers first, then by name; a page may have the results of several
        assert_eq!(typed(&app, "some s**e**", (0, 50)), (4, vec![1, 2, 5, 3]));
        assert_eq!(typed(&app, "some s**e**", (1, 2)), (4, vec![2, 5]));
        assert_eq!(typed(&app, "show s01e**", (2, 50)), (3, vec![5]));
        assert!(run(Query::typed("a****b")).is_none());
        // the query for 01 wants the word that all leave out
        assert_eq!(typed(&app, "show -s01e01 s**e**", (0, 50)).0, 3);
        assert_eq!(typed(&app, "-01 **", (0, 50)).0, 0);
    }

    #[test]
    fn a_change_moves_a_packet_to_the_end_of_its_equals() {
        let app = app();
        let by_size = |app: &App, reverse| ids(app, &Filter::default(), "", (Sort::Size, reverse), (0, 50)).1;
        assert_eq!(by_size(&app, false), [1, 2, 3, 4, 5, 6]);
        let mut model = app.model.lock().unwrap();
        let bot = &mut model.servers[0].channels[0].bots[0];
        bot.packets[1].common.name = Some("Other.Film.mkv".into());
        bot.packets.push(packet(7, "Some.Show.S01E07.mkv"));
        model.touch(Key::Packet(0, 0, 0, 1));
        model.added(Key::Packet(0, 0, 0, 6));
        drop(model);
        assert_eq!(by_size(&app, false), [1, 3, 4, 5, 6, 2, 7]);
        assert_eq!(by_size(&app, true), [1, 3, 4, 5, 6, 2, 7]);
        assert_eq!(typed(&app, "some show", (0, 50)).0, 4);
        assert_eq!(typed(&app, "other", (0, 50)).0, 1);

        // the bot refuses the one that is asked for
        let mut model = app.model.lock().unwrap();
        model.servers[0].channels[0].bots[0].packets[0].common.enabled = true;
        crate::parsers::read(
            &mut model,
            0,
            0,
            "bot",
            "** XDCC SEND denied, I don't send transfers to xg!xg@host",
        );
        drop(model);
        assert_eq!(by_size(&app, false), [3, 4, 5, 6, 2, 7, 1]);

        // the bot goes, and comes back
        for (connected, found) in [(false, 0), (true, 7)] {
            let mut model = app.model.lock().unwrap();
            model.servers[0].channels[0].bots[0].common.connected = connected;
            model.touch(Key::Bot(0, 0, 0));
            drop(model);
            assert_eq!(by_size(&app, false).len(), found);
        }
        assert_eq!(by_size(&app, false), [1, 2, 3, 4, 5, 6, 7]);
    }

    #[test]
    fn labels_come_when_a_feed_wants_them() {
        let app = app();
        let films = Filter {
            labels: vec![Label::Movies],
            ..Filter::default()
        };
        let films = |app: &App| ids(app, &films, "", (Sort::Id, false), (0, 50)).1;
        assert_eq!(films(&app), [4]);
        assert_eq!(label_some(&mut app.model.lock().unwrap(), (0, 0)), None);
        assert_eq!(films(&app), [4]);
        // a new name has a label of its own
        let mut model = app.model.lock().unwrap();
        model.servers[0].channels[0].bots[0].packets[5].common.name = Some("Film.2020.mkv".into());
        model.touch(Key::Packet(0, 0, 0, 5));
        drop(model);
        assert_eq!(films(&app), [4, 6]);
    }

    #[test]
    fn a_query_has_at_most_1024_conditions() {
        let app = app();
        let find = |words: usize| {
            let term = vec!["a"; words].join(" ");
            run(search_typed(
                &app,
                &term,
                &Filter::default(),
                (Sort::Name, false),
                (0, 50),
            ))
            .is_some()
        };
        // one is for the bots that are there
        assert!(find(1023) && !find(1024));
    }

    /// Searches while a bot replaces its packets: how often it went on in between, and what was found.
    fn during_a_search(term: &str, page: (usize, usize), name: &str) -> (usize, Vec<String>) {
        let app = app();
        let replace = |name: &str| {
            let mut model = app.model.lock().unwrap();
            model.servers[0].channels[0].bots[0].packets = (1..=30_000).map(|id| packet(id, name)).collect();
            model.index_all();
        };
        replace("Some.Show.S01E03.720p.mkv");
        let filter = Filter::default();
        let mut turns = 0;
        let others = async {
            loop {
                turns += 1;
                if turns == 5 {
                    replace(name);
                }
                tokio::task::yield_now().await;
            }
        };
        let (_, places) = run(async {
            tokio::select! {
                biased;
                found = search_typed(&app, term, &filter, (Sort::Id, false), page) => found.unwrap(),
                () = others => unreachable!(),
            }
        });
        let model = app.model.lock().unwrap();
        let names = found(&model, &places)
            .iter()
            .map(|found| found.3.title().into())
            .collect();
        (turns, names)
    }

    #[test]
    fn a_grab_gets_no_packet_that_took_the_place_of_another() {
        let (app, guid) = (app(), Uuid::new_v4());
        let replace = |name: &str| {
            let mut model = app.model.lock().unwrap();
            // a number that is used again keeps the packet
            let mut packet = packet(1, name);
            packet.common.guid = guid;
            model.servers[0].channels[0].bots[0].packets = vec![packet];
            model.index_all();
        };
        let key = crate::names::key_of("Some.Show.S01E03.720p.mkv");
        for (other, count) in [("Some.Show.S01E03.720p.mkv", 1), ("Other.mkv", 0)] {
            replace("Some.Show.S01E03.720p.mkv");
            let filter = Filter::default();
            let keys = [&*key];
            // the first turn finds it, and lets others work then
            let found = run(async {
                tokio::select! {
                    biased;
                    found = by_keys(&app, &keys, &filter) => found,
                    () = async {
                        replace(other);
                        std::future::pending().await
                    } => unreachable!(),
                }
            });
            assert_eq!(found[0].len(), count, "{other}");
        }
    }

    #[test]
    fn others_work_during_a_long_search() {
        let (turns, names) = during_a_search("show -zzz", (0, 50), "Some.Show.S01E04.720p.mkv");
        assert!(turns >= 5);
        // those that it had found before have another name now
        assert!(names.iter().all(|name| name.contains("E04")), "{names:?}");
        assert_eq!(during_a_search("show -zzz", (0, 50), "Other.mkv").1, [""; 0]);
    }

    #[test]
    fn what_came_to_the_place_of_a_packet_is_not_found() {
        let app = app();
        let filter = Filter::default();
        let search = search_typed(&app, "", &filter, (Sort::Id, false), (0, 50));
        let (total, places) = run(search).unwrap();
        let mut model = app.model.lock().unwrap();
        assert_eq!(found(&model, &places).len(), total);
        model.servers[0].channels[0].bots[0].packets.remove(1);
        assert_eq!(found(&model, &places).len(), 1);
    }
}
