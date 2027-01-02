//! What `/api/v1` answers to reads. `server.rs` has checked the login before they are asked.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::io;
use std::str::FromStr;
use std::sync::Arc;
use std::time::SystemTime;

use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use icu_collator::CollatorBorrowed;
use icu_collator::options::CollatorOptions;
use serde::Serialize;
use serde_json::json;
use serde_json::ser::{CompactFormatter, Formatter, Serializer};
use tokio::sync::{Semaphore, SemaphorePermit};
use uuid::Uuid;

use crate::App;
use crate::config::{config, disk_space, status};
use crate::connections;
use crate::log::{Level, log};
use crate::login::{Call, hex, internal_error, sha256};
use crate::model::{ApiKey, Bot, BotState, Channel, Common, File, Model, NetDate, Packet, Search, Server};
use crate::names::{TYPES, said_by, upper};
use crate::newznab::{Request, guid};
use crate::search::{Filter, Sort, found, label_all, search_typed};
use crate::server::{Web, parameters};
use crate::store::{DOWNLOAD_FILTERS, DOWNLOAD_SORT_KEYS, Download, Store};

/// JSON that also escapes these three, which end a line in some languages.
struct Escaping;

impl Formatter for Escaping {
    fn write_string_fragment<W: io::Write + ?Sized>(&mut self, writer: &mut W, fragment: &str) -> io::Result<()> {
        let mut rest = fragment;
        while let Some((at, c)) = rest
            .char_indices()
            .find(|(_, c)| matches!(c, '\u{85}' | '\u{2028}' | '\u{2029}'))
        {
            CompactFormatter.write_string_fragment(writer, &rest[..at])?;
            write!(writer, "\\u{:04x}", c as u32)?;
            rest = &rest[at + c.len_utf8()..];
        }
        CompactFormatter.write_string_fragment(writer, rest)
    }
}

fn write_json(json: &mut Vec<u8>, value: &impl Serialize) {
    let written = value.serialize(&mut Serializer::with_formatter(json, Escaping));
    // no map with other keys than texts, and memory takes everything
    written.expect("it can be written as JSON");
}

pub fn json_text(value: &impl Serialize) -> String {
    let mut json = Vec::new();
    write_json(&mut json, value);
    String::from_utf8(json).expect("JSON is UTF-8")
}

fn json_answer(status: StatusCode, json: Vec<u8>) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        json,
    )
        .into_response()
}

pub fn answer(status: StatusCode, body: &impl Serialize) -> Response {
    let mut json = Vec::new();
    write_json(&mut json, body);
    json_answer(status, json)
}

/// A list, written one by one: they never are in memory together.
pub fn list(items: impl Iterator<Item = impl Serialize>) -> Response {
    let mut json = vec![b'['];
    for item in items {
        if json.len() > 1 {
            json.push(b',');
        }
        write_json(&mut json, &item);
    }
    json.push(b']');
    json_answer(StatusCode::OK, json)
}

pub fn error(status: StatusCode, message: &str) -> Response {
    answer(status, &json!({ "message": message }))
}

/// An error has the response that tells it.
pub type Answer = Result<Response, Box<Response>>;

pub fn wrong(message: impl AsRef<str>) -> Box<Response> {
    Box::new(error(StatusCode::BAD_REQUEST, message.as_ref()))
}

/// The answer to a read, none for one that is no route.
pub async fn read(web: &Web, path: &str, uri: &Uri, call: &Call) -> Option<Response> {
    let query = parameters(uri);
    let query = |name: &str| Some(query(name).trim().to_string()).filter(|value| !value.is_empty());
    let model = || web.app.model.lock().unwrap();
    let answer = match path {
        "/servers" => Ok(servers(&model())),
        "/channels" => channels(&model(), query),
        "/bots" => bots(&model(), query),
        "/packets" => packets(&web.app, query).await,
        "/release" => releases(&web.app, query).await,
        "/files" => {
            let model = model();
            let files = by_name(&model.files, |file| &file.common).into_iter();
            Ok(list(files.map(|found| file(&model, found))))
        }
        "/searches" => Ok(list(
            by_name(&model().searches, |search| &search.common)
                .into_iter()
                .map(search),
        )),
        "/apikeys" => Ok(list(
            by_name(&model().api_keys, |key| &key.common).into_iter().map(api_key),
        )),
        "/history" => history(web, query).await,
        "/notifications" => web.app.events.list(query),
        "/notification" => Ok(connections::list(web)),
        "/notification/schema" => Ok(connections::schema()),
        "/networks" => Ok(networks(web)),
        "/config" => Ok(config(web, &call.caller)),
        "/system/status" => Ok(status(web)),
        "/diskspace" => Ok(disk_space(web).await),
        _ => return None,
    };
    Some(answer.unwrap_or_else(|error| *error))
}

/// The network files in use, and what XG ships.
fn networks(web: &Web) -> Response {
    let has_password = !web.login.settings().text("IrcPasswort").is_empty();
    let all = web.app.networks.all();
    let files = all.iter().filter(|network| !network.file.is_empty());
    let files = files.map(|network| (Some(&*network.file), &network.definition));
    let shipped = web.app.networks.shipped.iter().map(|definition| (None, definition));
    list(files.chain(shipped).map(|(file, definition)| {
        let host = definition.host();
        let name = definition.name.as_ref().filter(|name| !name.trim().is_empty());
        let showcases = definition.showcases.iter();
        json!({
            "id": definition.id,
            "file": file,
            "name": name.unwrap_or(&definition.id),
            "host": host,
            "port": definition.server.port,
            "tls": definition.server.port == 6697 || host.starts_with("ircs://"),
            "channels": definition.channels,
            "xdccEu": definition.xdcc_eu.is_some(),
            "xdccSearchCom": definition.xdcc_search_com.is_some(),
            "search": definition.search.is_some(),
            "showcases": showcases.map(|s| format!("{} {}", s.channel, s.nick)).collect::<Vec<_>>(),
            "hasNickServPassword": has_password,
        })
    }))
}

/// In the order of names of no language in particular: none, `eb`, `Éa`.
fn by_name<'a, T>(items: impl IntoIterator<Item = &'a T>, common: impl Fn(&T) -> &Common) -> Vec<&'a T> {
    let order = CollatorBorrowed::try_new(Default::default(), CollatorOptions::default());
    let order = order.expect("the rules are in the program");
    let mut items: Vec<&T> = items.into_iter().collect();
    items.sort_by(|a, b| match (&common(a).name, &common(b).name) {
        (Some(a), Some(b)) => order.compare(a, b),
        (a, b) => a.is_some().cmp(&b.is_some()),
    });
    items
}

/// The object that a parameter or a path names.
pub fn find<T>(
    text: &str,
    mut objects: impl Iterator<Item = T>,
    common: impl Fn(&T) -> &Common,
) -> Result<T, Box<Response>> {
    let guid = guid(text).ok_or_else(|| wrong("Invalid guid"))?;
    objects
        .find(|object| common(object).guid == guid)
        .ok_or_else(|| Box::new(error(StatusCode::NOT_FOUND, "Unknown guid")))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerResource<'a> {
    guid: String,
    name: Option<&'a str>,
    port: i32,
    enabled: bool,
    connected: bool,
    error_code: Option<&'a str>,
    channel_count: usize,
    definition: Option<&'a str>,
    engine: Option<&'a str>,
    season: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelResource<'a> {
    guid: String,
    server_guid: String,
    name: Option<&'a str>,
    enabled: bool,
    connected: bool,
    user_count: i32,
    topic: Option<&'a str>,
    error_code: Option<i32>,
    bot_count: usize,
    ask_for_version: bool,
    message_after_connect: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BotResource<'a> {
    guid: String,
    channel_guid: String,
    name: Option<&'a str>,
    enabled: bool,
    connected: bool,
    state: &'a str,
    queue_position: i32,
    queue_time: i32,
    speed: i64,
    packet_count: usize,
    last_message: Option<&'a str>,
    last_message_time: Option<String>,
    last_contact: Option<String>,
    info_speed_max: i64,
    info_speed_current: i64,
    info_slot_total: i32,
    info_slot_current: i32,
    info_queue_total: i32,
    info_queue_current: i32,
    has_network_problems: bool,
    offers_passive_dcc_only: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PacketResource<'a> {
    guid: String,
    bot_guid: String,
    bot_name: Option<&'a str>,
    channel_name: Option<&'a str>,
    server_name: Option<&'a str>,
    id: i32,
    name: Option<&'a str>,
    size: i64,
    enabled: bool,
    connected: bool,
    last_updated: Option<String>,
    last_mentioned: Option<String>,
    downloading: bool,
    progress: f64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Page<'a, T> {
    pub page: i32,
    pub page_size: i32,
    pub sort_key: &'a str,
    pub sort_direction: &'a str,
    pub total_records: usize,
    pub records: Vec<T>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileResource<'a> {
    guid: String,
    name: Option<&'a str>,
    size: i64,
    current_size: i64,
    speed: i64,
    time_missing: i64,
    packet_guid: Option<String>,
    bot_name: Option<&'a str>,
    state: &'a str,
    /// that waits for the packet
    arr_job: Option<ArrJob<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ArrJob<'a> {
    nzo_id: &'a str,
    category: &'a str,
    client: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HistoryResource {
    id: i64,
    nzo_id: Option<Box<str>>,
    name: Option<Box<str>>,
    category: Option<Box<str>>,
    manual: bool,
    client: Option<Box<str>>,
    bot: Option<Box<str>>,
    network: Option<Box<str>>,
    status: &'static str,
    size: i64,
    added: Option<String>,
    completed: Option<String>,
    duration: Option<i64>,
    fail_message: Option<Box<str>>,
    storage: Option<Box<str>>,
}

#[derive(Serialize)]
pub struct SearchResource<'a> {
    guid: String,
    name: Option<&'a str>,
    size: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyResource<'a> {
    id: String,
    name: Option<&'a str>,
    key: String,
    enabled: bool,
    success_count: i32,
    error_count: i32,
}

pub fn server(server: &Server) -> ServerResource<'_> {
    let choice = server.choice.as_ref();
    ServerResource {
        guid: server.common.guid.to_string(),
        name: server.common.name.as_deref(),
        port: server.port,
        enabled: server.common.enabled,
        connected: server.common.connected,
        error_code: server.error.as_deref(),
        channel_count: server.channels.len(),
        definition: choice.and_then(|choice| choice.definition.as_deref()),
        engine: choice.and_then(|choice| choice.engine.as_deref()),
        season: choice.and_then(|choice| choice.season.as_deref()),
    }
}

pub fn channel<'a>(server: &Server, channel: &'a Channel) -> ChannelResource<'a> {
    ChannelResource {
        guid: channel.common.guid.to_string(),
        server_guid: server.common.guid.to_string(),
        name: channel.common.name.as_deref(),
        enabled: channel.common.enabled,
        connected: channel.common.connected,
        user_count: channel.user_count,
        topic: channel.topic.as_deref(),
        error_code: Some(channel.error_code).filter(|code| *code != 0),
        bot_count: channel.bots.len(),
        ask_for_version: channel.ask_for_version,
        message_after_connect: channel
            .message_after_connect
            .as_deref()
            .filter(|m| !m.trim().is_empty()),
    }
}

fn bot<'a>(channel: &Channel, bot: &'a Bot) -> BotResource<'a> {
    BotResource {
        guid: bot.common.guid.to_string(),
        channel_guid: channel.common.guid.to_string(),
        name: bot.common.name.as_deref(),
        enabled: bot.common.enabled,
        connected: bot.common.connected,
        state: match bot.state {
            BotState::Idle => "idle",
            BotState::Active => "active",
            BotState::Waiting => "waiting",
        },
        queue_position: bot.queue_position,
        queue_time: bot.queue_time,
        speed: bot.speed,
        packet_count: bot.packets.len(),
        last_message: bot.last_message.as_deref(),
        last_message_time: bot.last_message_time.iso(),
        last_contact: bot.last_contact.iso(),
        info_speed_max: bot.info_speed_max,
        info_speed_current: bot.info_speed_current,
        info_slot_total: bot.info_slot_total,
        info_slot_current: bot.info_slot_current,
        info_queue_total: bot.info_queue_total,
        info_queue_current: bot.info_queue_current,
        has_network_problems: bot.has_network_problems,
        offers_passive_dcc_only: bot.offers_passive_dcc_only(),
    }
}

/// None is downloaded yet: a part that is kept for a resume.
pub fn file<'a>(model: &'a Model, file: &'a File) -> FileResource<'a> {
    // the bot may no longer have it
    let sender = file.packet.filter(|&packet| model.packet(file.bot, packet).is_some());
    FileResource {
        guid: file.common.guid.to_string(),
        name: file.common.name.as_deref(),
        size: file.size,
        current_size: file.current_size,
        speed: file.speed,
        time_missing: (file.size - file.current_size)
            .checked_div(file.speed.max(0))
            .unwrap_or(0),
        packet_guid: sender.map(|packet| packet.to_string()),
        bot_name: sender.and_then(|_| model.bot(model.find_bot(file.bot)?).common.name.as_deref()),
        state: if sender.is_some() { "downloading" } else { "incomplete" },
        arr_job: file.packet.and_then(|packet| model.job_of(packet)).map(|job| ArrJob {
            nzo_id: job.id(),
            category: job.category(),
            client: job.client.as_deref(),
        }),
    }
}

fn download((id, download): (i64, Download)) -> HistoryResource {
    let duration = |started: NetDate| (download.finished.ticks() - started.ticks()) / NetDate::PER_SECOND;
    HistoryResource {
        id,
        duration: download.started.map(|started| duration(started).max(0)),
        nzo_id: download.nzo_id,
        name: download.name,
        category: download.category,
        manual: download.manual,
        client: download.client,
        bot: download.bot,
        network: download.network,
        status: if download.completed { "completed" } else { "failed" },
        size: download.size,
        added: download.started.and_then(NetDate::iso),
        completed: download.finished.iso(),
        fail_message: download.message,
        storage: download.path,
    }
}

pub fn search(search: &Search) -> SearchResource<'_> {
    SearchResource {
        guid: search.common.guid.to_string(),
        name: search.common.name.as_deref(),
        size: search.size,
    }
}

/// It names the key in a URL and does not give it away.
pub fn api_key_id(guid: Uuid) -> String {
    hex(&sha256(&format!("apikey:{guid}"))[..8])
}

pub fn api_key(key: &ApiKey) -> ApiKeyResource<'_> {
    ApiKeyResource {
        id: api_key_id(key.common.guid),
        name: key.common.name.as_deref(),
        key: key.common.guid.to_string(),
        enabled: key.common.enabled,
        success_count: key.success_count,
        error_count: key.error_count,
    }
}

fn servers(model: &Model) -> Response {
    list(by_name(&model.servers, |server| &server.common).into_iter().map(server))
}

fn channels(model: &Model, query: impl Fn(&str) -> Option<String>) -> Answer {
    let servers = match query("server") {
        Some(guid) => vec![find(&guid, model.servers.iter(), |server| &server.common)?],
        None => by_name(&model.servers, |server| &server.common),
    };
    Ok(list(servers.into_iter().flat_map(|server| {
        let channels = by_name(&server.channels, |channel| &channel.common);
        channels.into_iter().map(|of_server| channel(server, of_server))
    })))
}

fn bots(model: &Model, query: impl Fn(&str) -> Option<String>) -> Answer {
    let channels = || model.servers.iter().flat_map(|server| &server.channels);
    // where each bot is, sorted by its name
    struct Place<'a>(&'a Channel, &'a Bot);
    let places: Vec<Place> = match query("channel") {
        Some(guid) => {
            let channel = find(&guid, channels(), |channel| &channel.common)?;
            channel.bots.iter().map(|bot| Place(channel, bot)).collect()
        }
        None => channels()
            .flat_map(|channel| channel.bots.iter().map(move |bot| Place(channel, bot)))
            .collect(),
    };
    let places = by_name(&places, |place| &place.1.common);
    Ok(list(places.into_iter().map(|place| bot(place.0, place.1))))
}

pub const ASCENDING: &str = "ascending";
pub const DESCENDING: &str = "descending";

/// A number: NULs may follow.
pub fn number<T: FromStr>(value: &str) -> Option<T> {
    value.trim().trim_end_matches('\0').trim_end().parse().ok()
}

/// The number of a page, from 1, and its size.
pub fn paging(query: &impl Fn(&str) -> Option<String>) -> Result<(i32, i32), Box<Response>> {
    let number = |name: &str, default: i32| match query(name).map(|value| number(&value)) {
        None => Ok(default),
        Some(Some(number @ 1..)) => Ok(number),
        Some(_) => Err(wrong(format!("{name} must be a number from 1"))),
    };
    let (page, size) = (number("page", 1)?, number("pageSize", 50)?.min(500));
    match page.checked_mul(size) {
        Some(_) => Ok((page, size)),
        None => Err(wrong("page is too large")),
    }
}

/// One of a few words.
pub fn choice(
    query: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: &str,
    choices: &[&'static str],
) -> Result<&'static str, Box<Response>> {
    let value = query(name).unwrap_or(default.into());
    let known = choices.iter().find(|choice| **choice == value);
    known
        .copied()
        .ok_or_else(|| wrong(format!("{name} must be one of {}", choices.join(", "))))
}

/// Does what takes long on another thread. The place is taken until it is done, also when nobody waits for
/// it any more.
async fn aside<T: Send + 'static>(
    place: SemaphorePermit<'static>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Box<Response>> {
    blocking(move || {
        let _place = place;
        work()
    })
    .await
}

/// Does what waits for the disk or takes long on another thread, to its end also when nobody waits any more.
pub async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, Box<Response>> {
    let done = tokio::task::spawn_blocking(work).await;
    done.map_err(|error| Box::new(internal_error(&error.to_string())))
}

fn without_control(term: &str) -> Result<(), Box<Response>> {
    match term.contains(char::is_control) {
        true => Err(wrong("term must not contain control characters")),
        false => Ok(()),
    }
}

/// The packets of a bot, or those that a term finds.
async fn packets(app: &App, query: impl Fn(&str) -> Option<String>) -> Answer {
    let (page, page_size) = paging(&query)?;
    let sorts = [
        ("name", Sort::Name),
        ("id", Sort::Id),
        ("size", Sort::Size),
        ("lastUpdated", Sort::LastUpdated),
        ("lastMentioned", Sort::LastMentioned),
    ];
    let sort_key = choice(&query, "sortKey", "name", &sorts.map(|sort| sort.0))?;
    let sort_direction = match query("sortDirection").as_deref() {
        None | Some(ASCENDING) => ASCENDING,
        Some(DESCENDING) => DESCENDING,
        Some(_) => return Err(wrong("sortDirection must be ascending or descending")),
    };
    let offline = match query("offline").map(|value| value.to_lowercase()).as_deref() {
        None | Some("false" | "0") => false,
        Some("true" | "1") => true,
        Some(_) => return Err(wrong("offline must be true or false")),
    };
    let size = query("size").map_or(Some(0), |size| number::<i64>(&size));
    let Some(size) = size.filter(|size| *size >= 0) else {
        return Err(wrong("size must be a whole number from 0"));
    };
    let of_type = match query("type") {
        None => None,
        Some(_) => Some(choice(&query, "type", "", &TYPES)?),
    };

    let sort = sorts.iter().find(|sort| sort.0 == sort_key).unwrap().1;
    let descending = sort_direction == DESCENDING;
    let start = (page - 1) as usize * page_size as usize;

    let guids;
    let model;
    let (total_records, records) = match query("bot") {
        Some(bot) => {
            let total;
            (total, guids) = packets_of_bot(app, &bot, (sort, descending), start, page_size as usize).await?;
            model = app.model.lock().unwrap();
            // the bot may be gone meanwhile
            let place = find(&bot, places(&model), |place| &place.2.common).ok();
            let mut packets: HashMap<Uuid, &Packet> = HashMap::new();
            if let Some((.., bot)) = place {
                packets.extend(bot.packets.iter().map(|packet| (packet.common.guid, packet)));
            }
            let packets = guids.iter().filter_map(|guid| packets.get(guid).copied());
            let records = packets.zip(place.into_iter().cycle());
            let records =
                records.map(|(packet, (server, channel, bot))| packet_resource(&model, server, channel, bot, packet));
            (total, records.collect())
        }
        None => {
            let term = query("term").unwrap_or_default();
            without_control(&term)?;
            let filter = Filter {
                offline,
                larger_than: Some(size),
                of_type,
                ..Filter::default()
            };
            if of_type.is_some() {
                label_all(app).await;
            }
            let page = search_typed(app, &term, &filter, (sort, descending), (start, page_size as usize)).await;
            let Some((total, places)) = page else {
                return Err(Box::new(internal_error("this term can not be searched")));
            };
            model = app.model.lock().unwrap();
            let found = found(&model, &places).into_iter();
            let records =
                found.map(|(server, channel, bot, packet)| packet_resource(&model, server, channel, bot, packet));
            (total, records.collect())
        }
    };
    let page = Page {
        page,
        page_size,
        sort_key,
        sort_direction,
        total_records,
        records,
    };
    Ok(answer(StatusCode::OK, &page))
}

pub fn places(model: &Model) -> impl Iterator<Item = (&Server, &Channel, &Bot)> {
    model.servers.iter().flat_map(|server| {
        let channels = server.channels.iter();
        channels.flat_map(move |channel| channel.bots.iter().map(move |bot| (server, channel, bot)))
    })
}

/// `file` is the one it is being downloaded to.
pub fn packet_resource<'a>(
    model: &Model,
    server: &'a Server,
    channel: &'a Channel,
    bot: &'a Bot,
    packet: &'a Packet,
) -> PacketResource<'a> {
    let sender = Some(packet.common.guid);
    let file = model.files.iter().find(|file| file.packet == sender);
    PacketResource {
        guid: packet.common.guid.to_string(),
        bot_guid: bot.common.guid.to_string(),
        bot_name: bot.common.name.as_deref(),
        channel_name: channel.common.name.as_deref(),
        server_name: server.common.name.as_deref(),
        id: packet.id,
        name: title(packet),
        size: packet.best_size(),
        enabled: packet.common.enabled,
        // whether its bot is in the channel; its own download is `downloading`
        connected: bot.common.connected,
        last_updated: packet.last_updated.iso(),
        last_mentioned: packet.last_mentioned.iso(),
        downloading: file.is_some(),
        progress: file.map_or(0.0, |file| progress(file.current_size, file.size)),
    }
}

/// In percent, with one decimal, a half to the even one.
fn progress(current: i64, size: i64) -> f64 {
    if size <= 0 {
        return 0.0;
    }
    (1000.0 * current.clamp(0, size) as f64 / size as f64).round_ties_even() / 10.0
}

fn title(packet: &Packet) -> Option<&str> {
    Some(packet.title()).filter(|title| !title.is_empty() || packet.common.name.is_some())
}

/// A packet and what it is sorted by.
struct Listed {
    guid: Uuid,
    /// a number, or where its name starts in the copy of all names, -1 without one
    key: i64,
    /// of the name
    length: u32,
    /// equal ones stay in the order of the store
    place: u32,
}

/// How many packets a bot has, and those of a page. Many take long to sort: XG goes on meanwhile.
async fn packets_of_bot(
    app: &App,
    bot: &str,
    (sort, descending): (Sort, bool),
    start: usize,
    limit: usize,
) -> Result<(usize, Vec<Uuid>), Box<Response>> {
    // each has a copy of all names
    static SORTS: Semaphore = Semaphore::const_new(1);
    let place = SORTS.acquire().await.expect("it is never closed");
    let (mut listed, names) = {
        let model = app.model.lock().unwrap();
        listed(&find(bot, places(&model), |place| &place.2.common)?.2.packets, sort)
    };
    let total = listed.len();
    let work = move || page_of(&mut listed, &names, sort, descending, start, start + limit);
    Ok((total, aside(place, work).await?))
}

/// What the packets are sorted by, and the names for it.
fn listed(packets: &[Packet], sort: Sort) -> (Vec<Listed>, String) {
    let (mut listed, mut names) = (Vec::new(), String::new());
    for packet in packets {
        let mut length = 0;
        let key = match sort {
            Sort::Id => packet.id.into(),
            Sort::Size => packet.best_size(),
            Sort::LastUpdated => packet.last_updated.utc_ticks(),
            Sort::LastMentioned => packet.last_mentioned.utc_ticks(),
            Sort::Name => title(packet).map_or(-1, |name| {
                let start = names.len();
                names.push_str(name);
                length = name.len() as u32;
                start as i64
            }),
        };
        listed.push(Listed {
            guid: packet.common.guid,
            key,
            length,
            place: listed.len() as u32,
        });
    }
    (listed, names)
}

/// Those from `start` to `end` in the order asked for. Only they are sorted.
fn page_of(found: &mut [Listed], names: &str, sort: Sort, descending: bool, start: usize, end: usize) -> Vec<Uuid> {
    let name = |found: &Listed| {
        let start = usize::try_from(found.key).ok()?;
        Some(&names[start..start + found.length as usize])
    };
    let compare = |a: &Listed, b: &Listed| {
        let order = match sort {
            Sort::Name => match (name(a), name(b)) {
                (Some(a), Some(b)) => ignoring_case(a, b),
                (a, b) => a.is_some().cmp(&b.is_some()),
            },
            _ => a.key.cmp(&b.key),
        };
        let order = if descending { order.reverse() } else { order };
        order.then(a.place.cmp(&b.place))
    };
    let end = end.min(found.len());
    if start >= end {
        return Vec::new();
    }
    found.select_nth_unstable_by(end - 1, compare);
    let found = &mut found[..end];
    found.select_nth_unstable_by(start, compare);
    found[start..].sort_unstable_by(compare);
    found[start..].iter().map(|found| found.guid).collect()
}

/// The packets of a term, or of a season or an episode, with their age.
async fn releases(app: &Arc<App>, query: impl Fn(&str) -> Option<String>) -> Answer {
    let term = query("term").unwrap_or_default();
    without_control(&term)?;
    let function = match (query("season"), query("ep")) {
        (None, None) => "search",
        (None, _) => return Err(wrong("ep needs season")),
        _ => "tvsearch",
    };
    let request = Request::parse(function, |name| match name {
        "q" => term.clone(),
        "season" | "ep" => query(name).unwrap_or_default(),
        _ => String::new(),
    });
    let request = request.map_err(|problem| wrong(problem.1))?;
    let places = request.find(app).await;
    let (total, places) = places.map_err(|problem| Box::new(internal_error(&problem.1)))?;
    let now = SystemTime::now();
    let model = app.model.lock().unwrap();
    let releases: Vec<_> = found(&model, &places)
        .into_iter()
        .filter(|found| !found.3.title().trim().is_empty())
        .map(|(server, channel, bot, packet)| {
            let published = packet.last_updated.time().or(packet.last_mentioned.time());
            json!({
                "guid": packet.common.guid.to_string(),
                "title": packet.title(),
                "size": packet.best_size(),
                "botName": bot.common.name(),
                "channelName": channel.common.name(),
                "serverName": server.common.name(),
                "packetId": packet.id,
                "types": packet.types(said_by(bot.common.name(), channel.common.name())),
                "age": published.map(|time| now.duration_since(time).unwrap_or_default().as_secs()),
            })
        })
        .collect();
    let message = format!("SearchReleases() '{term}' returned {} of {total}", releases.len());
    log(Level::Info, "PacketHandler", &message);
    Ok(answer(StatusCode::OK, &releases))
}

fn ignoring_case(a: &str, b: &str) -> Ordering {
    a.chars().map(upper).cmp(b.chars().map(upper))
}

/// Where the history is, and the date from which on it has the downloads.
pub fn history_of(web: &Web) -> (String, NetDate) {
    let (path, days) = {
        let settings = web.login.settings();
        (Store::path(&settings.folder), settings.number("HistoryMaxAge"))
    };
    let oldest = match days {
        1.. => {
            let age = i64::from(days).saturating_mul(NetDate::PER_DAY);
            NetDate::utc((NetDate::now().ticks() - age).max(0))
        }
        _ => NetDate(0),
    };
    (path, oldest)
}

async fn history(web: &Web, query: impl Fn(&str) -> Option<String>) -> Answer {
    // each has memory of its own to sort a long history
    static READS: Semaphore = Semaphore::const_new(2);
    let (page, page_size) = paging(&query)?;
    let sort_key = choice(&query, "sortKey", "completed", &DOWNLOAD_SORT_KEYS.map(|key| key.0))?;
    let sort_direction = choice(&query, "sortDirection", DESCENDING, &[ASCENDING, DESCENDING])?;
    let filter = choice(&query, "filter", "all", &DOWNLOAD_FILTERS.map(|filter| filter.0))?;
    let (path, oldest) = history_of(web);
    let place = READS.acquire().await.expect("it is never closed");
    // a connection of its own: the store writes at the same time
    let read = aside(place, move || {
        let columns = DOWNLOAD_SORT_KEYS.iter().find(|key| key.0 == sort_key).unwrap().1;
        let filter = DOWNLOAD_FILTERS.iter().find(|known| known.0 == filter).unwrap().1;
        let skip = i64::from(page - 1) * i64::from(page_size);
        Store::read(&path)?.downloads(oldest, filter, columns, sort_direction == DESCENDING, skip, page_size)
    });
    let (downloads, total) = read
        .await?
        .map_err(|error| Box::new(internal_error(&error.to_string())))?;
    let page = Page {
        page,
        page_size,
        sort_key,
        sort_direction,
        total_records: total as usize,
        records: downloads.into_iter().map(download).collect(),
    };
    Ok(answer(StatusCode::OK, &page))
}

#[cfg(test)]
mod tests {
    use std::task::{Context, Waker};
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_page_is_what_a_whole_sorted_list_has_there() {
        let page = |sort, descending, start, end| {
            // in "bAéb": b, none, A, é, b, empty
            let names = [(0, 1), (-1, 0), (1, 1), (2, 2), (4, 1), (0, 0)];
            let found = (0..).zip(names).map(|(place, (key, length))| Listed {
                guid: Uuid::from_u128(place.into()),
                key,
                length,
                place,
            });
            let mut found: Vec<Listed> = found.collect();
            let guids = page_of(&mut found, "bAéb", sort, descending, start, end);
            guids.iter().map(Uuid::as_u128).collect::<Vec<_>>()
        };
        // equal ones stay in their order, also the other way round
        assert_eq!(page(Sort::Name, false, 0, 50), [1, 5, 2, 0, 4, 3]);
        assert_eq!(page(Sort::Name, true, 0, 50), [3, 0, 4, 2, 5, 1]);
        assert_eq!(page(Sort::Name, false, 2, 4), [2, 0]);
        assert_eq!(page(Sort::Name, false, 4, 8), [4, 3]);
        assert_eq!(page(Sort::Name, false, 6, 8), []);
        assert_eq!(page(Sort::Size, true, 0, 3), [4, 3, 2]);
    }

    #[tokio::test]
    async fn packets_are_filtered_by_type() {
        let app = crate::search::tests::app();
        // the status, and the number of all packets and of those on the page
        let ask = async |query: &str| {
            let uri: Uri = format!("/packets?{query}").parse().unwrap();
            let values = parameters(&uri);
            let value = |name: &str| Some(values(name).to_string()).filter(|value| !value.is_empty());
            let answer = packets(&app, value).await.unwrap_or_else(|wrong| *wrong);
            let status = answer.status().as_u16();
            let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let count = body["records"].as_array().map_or(0, Vec::len);
            (status, body["totalRecords"].as_u64().unwrap_or(0), count)
        };
        assert_eq!(ask("").await, (200, 6, 6));
        assert_eq!(ask("type=tv&pageSize=3&page=2").await, (200, 4, 1));
        assert_eq!(ask("type=movies").await, (200, 1, 1));
        assert_eq!(ask("type=x").await, (400, 0, 0));
        app.model.lock().unwrap().servers[0].channels[0].bots[0]
            .common
            .connected = false;
        assert_eq!(ask("type=tv").await, (200, 0, 0));
        assert_eq!(ask("type=tv&offline=true").await, (200, 4, 4));
    }

    #[tokio::test]
    async fn long_work_holds_up_nobody_and_keeps_its_place() {
        static PLACES: Semaphore = Semaphore::const_new(2);
        let (go, wait) = std::sync::mpsc::channel();
        let long = aside(PLACES.acquire().await.unwrap(), move || {
            wait.recv_timeout(Duration::from_secs(5)).is_ok()
        });
        let mut long = Box::pin(long);
        // it runs, and this goes on
        let mut context = Context::from_waker(Waker::noop());
        assert!(long.as_mut().poll(&mut context).is_pending());
        // nobody waits for it any more, but it still runs
        drop(long);
        assert_eq!(PLACES.available_permits(), 1);
        go.send(()).unwrap();
        let both = tokio::time::timeout(Duration::from_secs(5), PLACES.acquire_many(2));
        assert!(both.await.is_ok());
    }
}
