//! The Newznab API, with which Prowlarr and the other *arr apps search XG: caps, search, tvsearch,
//! movie, music, the RSS feed and get.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use aws_lc_rs::digest;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use uuid::Uuid;

use crate::log::{Level, log};
use crate::model::{Grab, Model, NetDate, Packet, YEAR_2000_TICKS};
use crate::names::{Kind, Label, feed_label, is_letter_or_digit, item_categories, join_episode, kind_of};
use crate::search::{AnyOf, Filter, Found, Place, Query, Sort, by_keys, found, label_some, search};
use crate::showcases::{self, Item as Listed};
use crate::words::Splitter;
use crate::{App, networks};

const MOVIES: u32 = 2000;
const AUDIO: u32 = 3000;
const TV: u32 = 5000;
const OTHER: u32 = 8000;
const CATEGORIES: [(u32, &str); 4] = [(MOVIES, "Movies"), (AUDIO, "Audio"), (TV, "TV"), (OTHER, "Other")];

/// How long a search waits for the bots and the search engines. What comes later is there for the next search.
const LIVE_SEARCH: Duration = Duration::from_secs(60);

/// of a page
const MAX_LIMIT: i32 = 100;
/// The feed ends here: a page reads all before it. The *arr apps read 1000 items at most.
const MAX_FEED_OFFSET: usize = 10_000;

/// An error of the Newznab specification: its code and what is wrong.
#[derive(Debug, PartialEq)]
pub struct Problem(u32, pub Cow<'static, str>);

impl Problem {
    fn incorrect(parameter: &str) -> Problem {
        Problem(201, format!("Incorrect parameter ({parameter})").into())
    }

    fn missing(parameter: &str) -> Problem {
        Problem(200, format!("Missing parameter ({parameter})").into())
    }
}

type Result<T> = std::result::Result<T, Problem>;

const NO_SUCH_ITEM: u32 = 300;
const INTERNAL: Problem = Problem(900, Cow::Borrowed("Internal error"));

/// A search as XG understands it.
#[derive(Default)]
pub struct Request {
    query: Query,
    /// the words a person typed, without those left out
    title: Vec<String>,
    season: Option<i32>,
    categories: Vec<u32>,
    offset: usize,
    limit: usize,
    offline: bool,
}

/// Italian titles join an article to its word, as L'esorcista: the word without it. Sonarr and Radarr
/// search without the apostrophe, release names have two words. None when it can not start with one.
pub fn without_article(word: &str) -> Option<String> {
    // the longest first: "dellamore" is dell + amore
    const ARTICLES: [&str; 10] = ["quest", "quell", "dall", "dell", "nell", "sull", "all", "un", "l", "d"];
    let word: String = word
        .chars()
        .filter(|c| !matches!(c, '\'' | '’'))
        .map(crate::names::lower)
        .collect();
    ARTICLES.iter().find_map(|article| {
        let rest = word.strip_prefix(article)?;
        // "lei" stays whole
        let long = rest.encode_utf16().count() >= 3;
        (long && rest.starts_with(|c| "aeiouhàèéìòù".contains(c))).then(|| rest.into())
    })
}

fn number(text: &str, name: &str) -> Result<Option<i32>> {
    match text.trim() {
        "" => Ok(None),
        text => crate::web::number(text).map(Some).ok_or(Problem::incorrect(name)),
    }
}

/// None in a text of blanks only, of any kind.
fn typed_words(text: &str) -> impl Iterator<Item = &str> {
    let is_blank = text.trim().is_empty();
    text.split([' ', '\t'])
        .filter(move |word| !is_blank && !word.is_empty())
}

impl Request {
    /// `parameter` gives the value of one, empty without it.
    pub fn parse(function: &str, parameter: impl Fn(&str) -> String) -> Result<Request> {
        let mut request = Request::default();
        let mut splitter = Splitter::default();
        for word in typed_words(&parameter("q")) {
            match word.strip_prefix('-').filter(|word| !word.is_empty()) {
                Some(word) => request.query.excluded.extend(splitter.words(word)),
                None => request.add_word(word, &mut splitter),
            }
        }
        match function {
            "tvsearch" => request.add_episode(&parameter("season"), &parameter("ep"), &mut splitter)?,
            "music" => {
                for text in [parameter("artist"), parameter("album")] {
                    // an album named as its artist is not asked twice
                    let asked: Vec<String> = request.title.iter().flat_map(|word| splitter.words(word)).collect();
                    let words = splitter.words(&text);
                    if !words.is_empty() && words.iter().all(|word| asked.contains(word)) {
                        continue;
                    }
                    typed_words(&text).for_each(|word| request.add_word(word, &mut splitter));
                }
            }
            _ => {}
        }

        request.categories = match function {
            "movie" => vec![MOVIES],
            "tvsearch" => vec![TV],
            "music" => vec![AUDIO],
            _ => {
                let cat = parameter("cat");
                let asked: Vec<i32> = cat.split(',').filter_map(crate::web::number).collect();
                let is_asked = |category: &u32| {
                    asked
                        .iter()
                        .any(|asked| asked.div_euclid(1000) == *category as i32 / 1000)
                };
                [MOVIES, AUDIO, TV].into_iter().filter(is_asked).collect()
            }
        };
        if request.categories.is_empty() {
            request.categories.push(OTHER);
        }
        let offset = number(&parameter("offset"), "offset")?.unwrap_or(0);
        request.offset = usize::try_from(offset).map_err(|_| Problem::incorrect("offset"))?;
        let limit = number(&parameter("limit"), "limit")?.unwrap_or(MAX_LIMIT);
        request.limit = if limit <= 0 { MAX_LIMIT } else { limit.min(MAX_LIMIT) } as usize;
        let offline = parameter("offline");
        request.offline = offline == "1" || offline.eq_ignore_ascii_case("true");
        Ok(request)
    }

    fn add_word(&mut self, word: &str, splitter: &mut Splitter) {
        let joined = splitter.words(word);
        let split = without_article(word).map_or(Vec::new(), |rest| splitter.words(&rest));
        self.title.push(word.into());
        match (&joined[..], &split[..]) {
            ([a], [b]) if a != b => self.query.required.push(vec![a.clone(), b.clone()]),
            _ => self.add_all(joined),
        }
    }

    fn add_all(&mut self, words: Vec<String>) {
        self.query.required.extend(words.into_iter().map(|word| vec![word]));
    }

    fn add_episode(&mut self, season: &str, episode: &str, splitter: &mut Splitter) -> Result<()> {
        let positive = |text, name| match number(text, name)? {
            Some(number) if number < 0 => Err(Problem::incorrect(name)),
            number => Ok(number),
        };
        let Some(number) = positive(season, "season")? else {
            return Ok(());
        };
        if episode.contains('/') {
            // a daily episode: season=2024&ep=05/12
            self.add_all(splitter.words(season));
            self.add_all(splitter.words(&episode.replace('/', " ")));
            return Ok(());
        }
        // release names write S02E05, 2x05 or 02x05; a season is all that starts so
        let mut any_of: AnyOf = match positive(episode, "ep")? {
            None => vec![
                format!("s{number:02}*"),
                format!("{number}x*"),
                format!("{number:02}x*"),
            ],
            Some(ep) => vec![
                format!("s{number:02}e{ep:02}"),
                format!("{number}x{ep:02}"),
                format!("{number:02}x{ep:02}"),
            ],
        };
        any_of.dedup();
        self.season = Some(number);
        self.query.required.push(any_of);
        Ok(())
    }

    /// No word to find: the newest packets.
    fn is_recent(&self) -> bool {
        self.query.required.is_empty()
    }

    /// Nothing was typed at all, as by the RSS syncs.
    fn is_feed(&self) -> bool {
        self.is_recent() && self.title.is_empty() && self.query.excluded.is_empty()
    }

    /// What it is about, none for everything.
    fn labels(&self) -> Vec<Label> {
        let labels = [Label::Tv, Label::Movies, Label::Music];
        let is_asked = |label: &Label| self.categories.contains(&label.category());
        labels.into_iter().filter(is_asked).collect()
    }

    /// Asks the bots of the networks and the search engines first, with all their limits. A feed never does, every
    /// *arr app reads it every few minutes; nor does another page.
    pub async fn find(&self, app: &Arc<App>) -> Result<(usize, Vec<Place>)> {
        if !self.is_recent() && !self.title.is_empty() && self.offset == 0 {
            let (app, title) = (app.clone(), self.title.join(" "));
            let (season, labels) = (self.season, self.labels());
            // a client that leaves does not stop it: the bots were asked
            let search = async move { networks::search(&app, &title, season, &labels, LIVE_SEARCH, None).await };
            let _ = tokio::spawn(search).await;
        }
        self.known(app).await
    }

    async fn known(&self, app: &App) -> Result<(usize, Vec<Place>)> {
        let (has, mut hidden_kinds) = (|category| self.categories.contains(&category), Vec::new());
        if !has(OTHER) {
            if !has(MOVIES) && !has(TV) {
                hidden_kinds.push(Kind::Video);
            }
            if !has(AUDIO) {
                hidden_kinds.push(Kind::Audio);
            }
        }
        let filter = Filter {
            hidden_kinds,
            ..self.filter(app.downloads.passive.is_enabled())
        };
        // bots announce their packets again and again: the newest are those whose file is new
        let sort = match self.is_recent() {
            true => Sort::LastUpdated,
            false => Sort::LastMentioned,
        };
        let page = (self.offset, self.limit);
        search(app, &self.query, &filter, (sort, true), page)
            .await
            .ok_or(INTERNAL)
    }

    fn filter(&self, passive_dcc: bool) -> Filter {
        Filter {
            offline: self.offline,
            hide_passive: !passive_dcc,
            hide_side_files: true,
            ..Filter::default()
        }
    }

    /// The words it looks for, as the log shows them.
    fn wanted(&self) -> String {
        let words = |any_of: &AnyOf| match &any_of[..] {
            [word] => word.clone(),
            _ => format!("({})", any_of.join("|")),
        };
        // single words come first
        let (one, more): (Vec<_>, Vec<_>) = self.query.required.iter().partition(|any_of| any_of.len() == 1);
        one.into_iter().chain(more).map(words).collect::<Vec<_>>().join(" ")
    }
}

/// Answers a request. `url` is the address of the API as the client wrote it, `passive_dcc` whether
/// XG can download from bots that only offer it, `known` whether a key is one of XG's.
pub async fn answer(
    app: &Arc<App>,
    parameter: impl Fn(&str) -> String,
    url: &str,
    known: impl Fn(&str) -> bool,
) -> Response {
    match answered(app, parameter, url, known).await {
        Ok(response) => response,
        Err(Problem(code, message)) => {
            // Prowlarr takes a 404 for a release that is gone, and an error in a 200 for a broken indexer
            let status = match code {
                NO_SUCH_ITEM => StatusCode::NOT_FOUND,
                _ => StatusCode::OK,
            };
            let mut xml = Xml::new();
            let attributes = [("code", code.to_string()), ("description", message.into())];
            xml.element("error", &attributes, None);
            (status, xml.response()).into_response()
        }
    }
}

async fn answered(
    app: &Arc<App>,
    parameter: impl Fn(&str) -> String,
    url: &str,
    known: impl Fn(&str) -> bool,
) -> Result<Response> {
    let function: String = parameter("t").trim().chars().map(crate::names::lower).collect();
    let function = match function.as_str() {
        "" => return Err(Problem::missing("t")),
        "tv" => "tvsearch",
        "m" => "movie",
        "g" => "get",
        "s" => "search",
        function => function,
    };
    let key = parameter("apikey");
    if key.trim().is_empty() {
        return Err(Problem(100, "Missing parameter (apikey)".into()));
    }
    if !known(&key) {
        return Err(Problem(100, "Incorrect user credentials".into()));
    }
    match function {
        "caps" => Ok(capabilities()),
        "search" | "tvsearch" | "movie" | "music" => {
            let request = Request::parse(function, parameter)?;
            let link = |id: Uuid, v: String| format!("{url}?t=get&id={id}&v={v}&apikey={}", escaped(&key));
            match request.is_feed() {
                true => Ok(feed(app, &request, function, url, link).await?),
                false => results(app, &request, function, url, link).await,
            }
        }
        "get" => get(app, parameter("id"), parameter("v"), &parameter("date")).await,
        _ => Err(Problem(202, "No such function".into())),
    }
}

async fn results(
    app: &Arc<App>,
    request: &Request,
    function: &str,
    url: &str,
    link: impl Fn(Uuid, String) -> String,
) -> Result<Response> {
    let (total, places) = request.find(app).await?;
    let model = app.model.lock().unwrap();
    let found = found(&model, &places)
        .into_iter()
        .filter(|found| !found.3.title().trim().is_empty());
    let items: Vec<Item> = found
        .map(|found| {
            Item::of(
                &model,
                found,
                item_categories(kind_of(found.3.title()), &request.categories),
                &link,
            )
        })
        .collect();
    let what = match request.is_recent() {
        true => " (recent)".into(),
        false => format!(" '{}'", request.wanted()),
    };
    log_results(function, &what, items.len(), total);
    Ok(rss(&items, request.offset, total, url))
}

/// The newest packets and what the showcases list. No search says what is wanted, so each has the category
/// of its name: Sonarr gets only episodes, Radarr only films. A listed release that XG has packets of is one
/// item, with their size.
async fn feed(
    app: &App,
    request: &Request,
    function: &str,
    url: &str,
    link: impl Fn(Uuid, String) -> String,
) -> Result<Response> {
    let labels = request.labels();
    if !labels.is_empty() {
        let mut next = Some((0, 0));
        while let Some(from) = next {
            next = label_some(&mut app.model.lock().unwrap(), from);
            tokio::task::yield_now().await;
        }
    }
    let of_label = |label| labels.is_empty() || labels.contains(&label);
    let mut listed = match &app.networks.showcases {
        Some(showcases) => showcases.lock().unwrap().offered(),
        None => Vec::new(),
    };
    {
        let model = app.model.lock().unwrap();
        let connected = |host: &str| model.server(host).is_some_and(|s| model.servers[s].common.connected);
        listed.retain(|item| {
            let is_there = request.offline || item.sources.iter().any(|source| connected(&source.shop.host));
            of_label(item.label) && is_there
        });
    }
    let keys: Vec<&str> = listed.iter().map(|item| &*item.key).collect();
    let known = by_keys(app, &keys, &request.filter(app.downloads.passive.is_enabled())).await;
    let mut copies: HashSet<Place> = known.iter().flatten().copied().collect();
    let filter = Filter {
        labels,
        ..request.filter(app.downloads.passive.is_enabled())
    };
    copies.retain(|place| {
        let model = app.model.lock().unwrap();
        let packet = found(&model, &[*place]).pop();
        packet.is_some_and(|found| feed_label(found.3.title(), &filter.labels).is_some())
    });
    // an *arr app reads no further than the first date before its last visit
    copies.extend(with_old_date(&app.model.lock().unwrap(), &filter));
    let wanted = match request.offset <= MAX_FEED_OFFSET {
        true => request.offset + request.limit,
        false => 0,
    };
    let newest = (Sort::LastUpdated, true);
    let search = search(app, &Query::default(), &filter, newest, (0, wanted + copies.len())).await;
    let (total, mut places) = search.ok_or(INTERNAL)?;
    places.retain(|place| !copies.contains(place));

    let mut listed: Vec<(i64, Arc<Listed>, Option<Place>)> = listed
        .into_iter()
        .zip(known)
        .map(|(item, same)| {
            let (packet, updated) = showcases::best(app, &item, &same).unzip();
            // a packet that came after the item is as new as any other
            let since = item.since().max(updated.unwrap_or(0));
            (sent(&app.model.lock().unwrap(), &item, packet, since), item, packet)
        })
        .collect();
    listed.sort_by_key(|(since, ..)| std::cmp::Reverse(*since));

    let model = app.model.lock().unwrap();
    let total = (total + listed.len()).saturating_sub(copies.len());
    let packets = found(&model, &places).into_iter();
    let mut packets = packets.filter(|found| !found.3.title().trim().is_empty()).peekable();
    let mut listed = listed.into_iter().peekable();
    let mut items = Vec::new();
    for at in 0..wanted {
        let since = listed.peek().map(|(since, ..)| *since);
        let is_newer = |found: &Found| since.is_none_or(|since| found.3.last_updated.utc_ticks() > since);
        let item = if let Some(found) = packets.next_if(is_newer) {
            // only what is on the page is written
            (at >= request.offset).then(|| {
                let label = feed_label(found.3.title(), &filter.labels).unwrap_or(Label::Other);
                Item::of(&model, found, vec![label.category()], &link)
            })
        } else if let Some((since, item, place)) = listed.next() {
            (at >= request.offset).then(|| {
                let packet = place.and_then(|place| found(&model, &[place]).pop());
                Item::listed(&item, packet.map(|found| found.3), since, &link)
            })
        } else {
            break;
        };
        items.extend(item);
    }
    log_results(function, " (recent)", items.len(), total);
    Ok(rss(&items, request.offset, total, url))
}

fn log_results(function: &str, what: &str, items: usize, total: usize) {
    let message = format!("Newznab {function}{what} returned {items} of {total}");
    log(Level::Info, "NewznabHandler", &message);
}

/// The NZB of a packet: it only carries its GUID through the *arr app back to XG. The packet of a showcase
/// item is looked for now.
async fn get(app: &Arc<App>, id: String, mut v: String, date: &str) -> Result<Response> {
    if id.trim().is_empty() {
        return Err(Problem::missing("id"));
    }
    let mut guid = guid(&id).ok_or_else(|| Problem::incorrect("id"))?;
    // the IDs of packets are of version 4
    let item = showcases::item_of(app, guid, &v);
    if let Some(item) = &item {
        let packet = showcases::resolve(app, item.clone()).await;
        guid = packet.ok_or_else(|| Problem(NO_SUCH_ITEM, item.no_pack().into()))?;
        v.clear();
    }
    let mut model = app.model.lock().unwrap();
    let bots = model.servers.iter().flat_map(|s| &s.channels).flat_map(|c| &c.bots);
    let mut packets = bots.flat_map(|bot| &bot.packets);
    let packet = packets
        .find(|packet| packet.common.guid == guid)
        .filter(|packet| packet.is_indexed())
        .ok_or(Problem(NO_SUCH_ITEM, "No such item".into()))?;
    // bots use their pack numbers again: the packet of a search may be another file by now
    if !v.is_empty() && v != fingerprint(packet) {
        let message = format!("Newznab get {guid} rejected, the packet changed since it was found");
        log(Level::Warn, "NewznabHandler", &message);
        let message = "No such item, the XG packet changed since it was found";
        return Err(Problem(NO_SUCH_ITEM, message.into()));
    }
    let title = packet.title();
    log(Level::Info, "NewznabHandler", &format!("Newznab get {guid} '{title}'"));
    let (packet_guid, guid) = (guid, guid.to_string());
    let subject = format!("XG XDCC packet {guid} (1/1)");
    let mut xml = Xml::new();
    xml.open("nzb", &[("xmlns", "http://www.newzbin.com/DTD/2003/nzb".into())]);
    xml.open("head", &[]);
    let size = packet.best_size().to_string();
    for (name, value) in [
        ("name", title),
        ("xg-packet-guid", &guid),
        ("xg-title", title),
        ("xg-size", &size),
    ] {
        xml.element("meta", &[("type", name.into())], Some(value));
    }
    xml.close("head");
    let file = [
        ("poster", "XG <xg@xg.invalid>".into()),
        ("date", "0".into()),
        ("subject", subject),
    ];
    xml.open("file", &file);
    xml.open("groups", &[]);
    xml.element("group", &[], Some("xg.xdcc.compatibility"));
    xml.close("groups");
    xml.open("segments", &[]);
    let segment = [("bytes", "1".into()), ("number", "1".into())];
    xml.element("segment", &segment, Some(&format!("{guid}@xg.invalid")));
    xml.close("segments");
    xml.close("file");
    xml.close("nzb");

    let mut disposition = b"attachment; filename=\"".to_vec();
    disposition.extend(latin_1(&safe_file_name(title)));
    disposition.extend(b".nzb\"");
    let disposition = HeaderValue::from_bytes(&disposition).map_err(|_| INTERNAL)?;
    remember(&mut model, packet_guid, item.as_deref(), date);
    let headers = [
        (CONTENT_TYPE, HeaderValue::from_static(NZB)),
        (CONTENT_DISPOSITION, disposition),
    ];
    Ok((headers, xml.0).into_response())
}

const NZB: &str = "application/x-nzb";

/// An app grabs a packet, perhaps as what a showcase lists: from now on XG sends the date that the app got.
/// `date` is that of the link, which only an item of a showcase has: its own changes with its packets.
pub fn remember(model: &mut Model, packet: Uuid, item: Option<&Listed>, date: &str) {
    let Some(((s, c, b), packet)) = model.find(packet) else {
        return;
    };
    let sent = match item {
        Some(_) => date
            .parse()
            .ok()
            .filter(|ticks| (YEAR_2000_TICKS..=NetDate::now().utc_ticks()).contains(ticks))
            .map(NetDate::utc),
        None => offered_since(packet),
    };
    let p = packet.common.guid;
    let server = &model.servers[s];
    let bot = &server.channels[c].bots[b];
    let packet = bot.packets.iter().find(|packet| packet.common.guid == p);
    if let (Some(sent), Some(packet)) = (sent, packet) {
        let grab = Grab::of(server, bot, packet);
        model.remember(grab, sent);
        if let Some(item) = item {
            model.remember(Grab::listed(&item.key), sent);
        }
    }
}

/// The packets that came back after an app grabbed them: they have the date of then.
fn with_old_date(model: &Model, filter: &Filter) -> Vec<Place> {
    let mut grabs: HashMap<(&str, &str), HashMap<&str, NetDate>> = HashMap::new();
    for (grab, sent) in &model.grabs {
        let of_bot = grabs.entry((&grab.network, &grab.bot)).or_default();
        of_bot.insert(&grab.name, *sent);
    }
    let mut places = Vec::new();
    for (s, server) in model.servers.iter().enumerate() {
        for (c, channel) in server.channels.iter().enumerate() {
            for (b, bot) in channel.bots.iter().enumerate() {
                let Some(grabs) = grabs.get(&(server.common.name(), bot.common.name())) else {
                    continue;
                };
                if !filter.offline && !bot.common.connected {
                    continue;
                }
                for (p, packet) in bot.packets.iter().enumerate() {
                    let sent = grabs.get(packet.common.name());
                    let is_old = sent.is_some_and(|sent| sent.utc_ticks() < packet.last_updated.utc_ticks());
                    if is_old && filter.has(packet) {
                        places.push((s, c, b, p, packet.common.guid));
                    }
                }
            }
        }
    }
    places
}

/// The date of what a showcase lists, perhaps with a packet of it: that of a grab, or `since`.
fn sent(model: &Model, item: &Listed, packet: Option<Place>, since: i64) -> i64 {
    let of_packet = || {
        let (server, _, bot, packet) = found(model, &[packet?]).pop()?;
        model.grabs.get(&Grab::of(server, bot, packet))
    };
    let sent = model.grabs.get(&Grab::listed(&item.key)).or_else(of_packet);
    sent.map_or(since, |sent| sent.utc_ticks())
}

/// When the packet started to offer its file; it is on offer now in any case.
fn offered_since(packet: &Packet) -> Option<NetDate> {
    // here the start of 2000 is no date either
    [packet.last_updated, packet.last_mentioned]
        .into_iter()
        .find(|date| date.time().is_some() && date.utc_ticks() > YEAR_2000_TICKS)
}

/// `Guid.TryParse`, without its rarest form.
pub fn guid(text: &str) -> Option<Uuid> {
    let text = text.trim();
    let bare = [('{', '}'), ('(', ')')]
        .iter()
        .find_map(|(start, end)| text.strip_prefix(*start)?.strip_suffix(*end));
    match bare.unwrap_or(text) {
        bare if bare.len() == 36 || (bare.len() == 32 && bare.len() == text.len()) => Uuid::try_parse(bare).ok(),
        _ => None,
    }
}

/// What a packet offers, to notice when its number is another file.
pub fn fingerprint(packet: &Packet) -> String {
    hash(&format!("{}|{}", packet.title(), packet.best_size()))
}

pub fn hash(text: &str) -> String {
    let hash = digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, text.as_bytes());
    hash.as_ref()[..6].iter().map(|byte| format!("{byte:02x}")).collect()
}

fn safe_file_name(name: &str) -> String {
    let is_kept = |c: char| is_letter_or_digit(c) || ".-_ ".contains(c);
    let mut safe = String::new();
    for c in name.chars() {
        match is_kept(c) {
            true => safe.push(c),
            // one for each UTF-16 unit: two above U+FFFF
            false => safe.push_str(&"_"[..].repeat(c.len_utf16())),
        }
    }
    match safe.trim() {
        "" => "xg".into(),
        safe => safe.into(),
    }
}

fn latin_1(text: &str) -> impl Iterator<Item = u8> {
    text.chars().map(|c| u8::try_from(c).unwrap_or(b'?'))
}

/// `Uri.EscapeDataString`
pub fn escaped(text: &str) -> String {
    let mut escaped = String::new();
    for byte in text.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => escaped.push(byte.into()),
            _ => write!(escaped, "%{byte:02X}").unwrap(),
        }
    }
    escaped
}

fn capabilities() -> Response {
    let mut xml = Xml::new();
    xml.open("caps", &[]);
    let server = [
        ("version", "1.0"),
        ("title", "XG"),
        ("strapline", "XDCC Grabscher Newznab compatibility"),
    ];
    xml.element("server", &server.map(|(name, value)| (name, value.into())), None);
    let limit = MAX_LIMIT.to_string();
    xml.element("limits", &[("max", limit.clone()), ("default", limit)], None);
    // Lidarr sends the artist and the album only when all three are named
    xml.open("searching", &[]);
    for (name, parameters) in [
        ("search", "q"),
        ("tv-search", "q,season,ep"),
        ("movie-search", "q"),
        ("audio-search", "q,artist,album"),
        ("book-search", ""),
    ] {
        let available = if parameters.is_empty() { "no" } else { "yes" };
        let attributes = [("available", available.into()), ("supportedParams", parameters.into())];
        xml.element(name, &attributes, None);
    }
    xml.close("searching");
    xml.open("categories", &[]);
    for (id, name) in CATEGORIES {
        xml.element("category", &[("id", id.to_string()), ("name", name.into())], None);
    }
    xml.close("categories");
    xml.close("caps");
    xml.response()
}

/// One of a page of results.
struct Item {
    id: Uuid,
    title: String,
    description: String,
    size: i64,
    time: Option<SystemTime>,
    categories: Vec<u32>,
    link: String,
}

impl Item {
    /// `link` gives where to download something, by its ID and what tells whether it changed.
    fn of(model: &Model, found: Found, categories: Vec<u32>, link: impl Fn(Uuid, String) -> String) -> Item {
        let (server, channel, bot, packet) = found;
        let sent = model.grabs.get(&Grab::of(server, bot, packet)).copied();
        let (bot, channel, server) = (bot.common.name(), channel.common.name(), server.common.name());
        Item {
            id: packet.common.guid,
            title: packet.title().into(),
            description: format!("XDCC #{} from {bot} in {channel} on {server}", packet.id),
            size: packet.best_size(),
            time: sent.or(offered_since(packet)).and_then(NetDate::time),
            categories,
            link: link(packet.common.guid, fingerprint(packet)),
        }
    }

    /// What a showcase lists, perhaps with a packet of it. Its time is not the day the bot wrote: an *arr
    /// app reads no further than the first one before its last visit.
    fn listed(item: &Listed, packet: Option<&Packet>, since: i64, link: impl Fn(Uuid, String) -> String) -> Item {
        let sources = item.sources.iter().map(|source| {
            let (channel, host) = (&source.shop.channel, &source.shop.host);
            format!("{} in {channel} on {host}", source.nick)
        });
        let sources: Vec<String> = sources.collect();
        let (_, month, day) = item.posted;
        Item {
            id: item.id(),
            title: packet.map_or(item.title.clone(), |packet| join_episode(packet.title())),
            description: format!("Showcase {}, posted {day:02}/{month:02}", sources.join("; ")),
            // 0 is unknown to the *arr apps
            size: packet.map_or(0, Packet::best_size),
            time: NetDate::utc(since).time(),
            categories: vec![item.label.category()],
            link: link(item.id(), format!("{}&date={since}", hash(&item.key))),
        }
    }
}

/// A page of results.
fn rss(items: &[Item], offset: usize, total: usize, url: &str) -> Response {
    let mut xml = Xml::new();
    let namespace = "http://www.newznab.com/DTD/2010/feeds/attributes/";
    xml.open("rss", &[("version", "2.0".into()), ("xmlns:newznab", namespace.into())]);
    xml.open("channel", &[]);
    xml.element("title", &[], Some("XG"));
    xml.element("description", &[], Some("XG XDCC packets"));
    xml.element("link", &[], Some(url));
    let page = [("offset", offset.to_string()), ("total", total.to_string())];
    xml.element("newznab:response", &page, None);
    for item in items {
        let size = item.size.to_string();
        let date = httpdate::fmt_http_date(item.time.unwrap_or_else(SystemTime::now)).replace("GMT", "+0000");
        xml.open("item", &[]);
        xml.element("title", &[], Some(&item.title));
        xml.element("guid", &[("isPermaLink", "false".into())], Some(&item.id.to_string()));
        xml.element("link", &[], Some(&item.link));
        xml.element("pubDate", &[], Some(&date));
        xml.element("description", &[], Some(&item.description));
        let enclosure = [
            ("url", item.link.clone()),
            ("length", size.clone()),
            ("type", NZB.into()),
        ];
        xml.element("enclosure", &enclosure, None);
        for category in &item.categories {
            let category = [("name", "category".into()), ("value", category.to_string())];
            xml.element("newznab:attr", &category, None);
        }
        xml.element("newznab:attr", &[("name", "size".into()), ("value", size)], None);
        xml.close("item");
    }
    xml.close("channel");
    xml.close("rss");
    xml.response()
}

/// A document, two spaces deeper for each element.
struct Xml(String, usize);

impl Xml {
    fn new() -> Xml {
        Xml("<?xml version=\"1.0\" encoding=\"utf-8\"?>".into(), 0)
    }

    fn line(&mut self) {
        self.0.push('\n');
        self.0.extend(std::iter::repeat_n("  ", self.1));
    }

    fn start(&mut self, name: &str, attributes: &[(&str, String)]) {
        self.line();
        self.0.push('<');
        self.0.push_str(name);
        for (name, value) in attributes {
            write!(self.0, " {name}=\"").unwrap();
            self.escape(value, true);
            self.0.push('"');
        }
    }

    fn open(&mut self, name: &str, attributes: &[(&str, String)]) {
        self.start(name, attributes);
        self.0.push('>');
        self.1 += 1;
    }

    fn close(&mut self, name: &str) {
        self.1 -= 1;
        self.line();
        write!(self.0, "</{name}>").unwrap();
    }

    /// One without others in it.
    fn element(&mut self, name: &str, attributes: &[(&str, String)], text: Option<&str>) {
        self.start(name, attributes);
        match text {
            Some(text) => {
                self.0.push('>');
                self.escape(text, false);
                write!(self.0, "</{name}>").unwrap();
            }
            None => self.0.push_str(" />"),
        }
    }

    /// Without the characters that XML can't have. The end of a line is \n in a text, as `XmlWriter` does.
    fn escape(&mut self, text: &str, in_attribute: bool) {
        let kept = |c: &char| !matches!(c, '\0'..='\x08' | '\x0B' | '\x0C' | '\x0E'..='\x1F' | '\u{FFFE}' | '\u{FFFF}');
        let mut before = ' ';
        for c in text.chars().filter(kept) {
            match c {
                '&' => self.0.push_str("&amp;"),
                '<' => self.0.push_str("&lt;"),
                '>' => self.0.push_str("&gt;"),
                '"' if in_attribute => self.0.push_str("&quot;"),
                '\n' | '\r' | '\t' if in_attribute => write!(self.0, "&#x{:X};", u32::from(c)).unwrap(),
                '\r' => self.0.push('\n'),
                '\n' if before == '\r' => {}
                _ => self.0.push(c),
            }
            before = c;
        }
    }

    fn response(self) -> Response {
        ([(CONTENT_TYPE, "application/xml; charset=utf-8")], self.0).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::without_article;

    #[test]
    fn an_article_is_told_from_its_word() {
        for (word, rest) in [
            ("lesorcista", "esorcista"),
            ("L'Esorcista", "esorcista"),
            ("dellamore", "amore"),
            ("unaltra", "altra"),
            ("lhotel", "hotel"),
            ("lago", "ago"),
        ] {
            assert_eq!(without_article(word).as_deref(), Some(rest), "{word}");
        }
        for word in ["lei", "ii", "1977", "borderland", "its", ""] {
            assert_eq!(without_article(word), None, "{word}");
        }
    }
}
