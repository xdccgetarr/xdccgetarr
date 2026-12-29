//! The SABnzbd API, with which Sonarr, Radarr, Lidarr and Prowlarr have XG download: they send an NZB of
//! XG's own Newznab API, watch the queue and the history, and remove what they imported.

pub mod form;

use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{Value, json};
use tokio::task::spawn_blocking;
use uuid::Uuid;

use crate::arr_jobs::folders::DEFAULT_CATEGORIES;
use crate::arr_jobs::{GONE, Job, State};
use crate::log::{Level, log};
use crate::model::NetDate;
use crate::names::lower;
use crate::newznab::{fingerprint, guid, remember};
use crate::settings::{Node, parse};
use crate::web::answer;
use crate::{App, downloads, server, showcases};
use form::MAX_NZB;

/// The apps do something else for each; from 4.3 on they do it as now.
const VERSION: &str = "4.3.0";
/// in UTF-16 units
const MAX_TITLE: usize = 1024;
/// in characters
const MAX_CATEGORY: usize = 100;

type Result<T> = std::result::Result<T, String>;

const NOT_SUPPORTED: &str = "Not supported by XG";

/// Who asks, and for what.
pub struct Request<P> {
    /// gives the value of a parameter, empty without it
    pub parameter: P,
    pub upload: Option<Vec<u8>>,
    pub client: Option<String>,
}

/// `known` says whether a key is one of XG's.
pub async fn respond<P: Fn(&str) -> String>(
    app: &Arc<App>,
    request: Request<P>,
    known: impl Fn(&str) -> bool,
) -> Response {
    let answered = answered(app, request, known).await;
    let body = answered.unwrap_or_else(|error| json!({ "status": false, "error": error }));
    answer(StatusCode::OK, &body)
}

async fn answered<P: Fn(&str) -> String>(
    app: &Arc<App>,
    request: Request<P>,
    known: impl Fn(&str) -> bool,
) -> Result<Value> {
    let parameter = &request.parameter;
    let mode: String = parameter("mode").trim().chars().map(lower).collect();
    if mode == "version" {
        return Ok(json!({ "version": VERSION }));
    }
    let key = parameter("apikey");
    if key.trim().is_empty() {
        return Err("API Key Required".into());
    }
    if !known(&key) {
        return Err("API Key Incorrect".into());
    }
    match mode.as_str() {
        "get_config" => Ok(config(app).await),
        "fullstatus" => Ok(json!({ "status": { "completedir": complete_dir(app) } })),
        "get_cats" => Ok(json!({ "categories": categories(app) })),
        "addfile" => {
            let upload = request.upload.as_deref().unwrap_or_default();
            if upload.is_empty() {
                return Err("No NZB file uploaded".into());
            }
            let (packet, title) = read_nzb(upload).map_err(|error| {
                log(Level::Warn, "SabnzbdHandler", &format!("addfile rejected: {error}"));
                format!("Not an XG NZB: {error}")
            })?;
            add(app, packet, &title, &request).await
        }
        "addurl" => {
            let packet = packet_of(app, &parameter("name")).await?;
            add(app, packet, "", &request).await
        }
        "queue" => queue(app, parameter).await,
        "history" => history(app, parameter).await,
        "retry" => {
            let id = parameter("value").trim().to_string();
            if id.is_empty() {
                return Err("Missing job id".into());
            }
            let (bot, packet) = app.model.lock().unwrap().retry_job(&id)?;
            downloads::enable(app, bot, packet);
            app.save().await;
            Ok(json!({ "status": true, "nzo_id": id }))
        }
        "" => Err("Missing mode".into()),
        _ => Err(NOT_SUPPORTED.into()),
    }
}

/// The Download Folder as XG sees it: an app elsewhere needs a Remote Path Mapping.
fn complete_dir(app: &App) -> String {
    let options = app.downloads.options();
    let path = options.ready.to_string_lossy();
    match path.len() {
        0 | 1 => path.into(),
        _ => path.trim_end_matches(['/', '\\']).into(),
    }
}

/// Those of the settings too, before a job has them.
fn categories(app: &App) -> Vec<String> {
    let jobs = &app.model.lock().unwrap().jobs;
    let configured = jobs
        .folders
        .categories
        .folders
        .iter()
        .map(|(category, _)| category.clone());
    let all = DEFAULT_CATEGORIES.map(String::from).into_iter().chain(configured);
    let mut categories: Vec<String> = Vec::new();
    for category in all.chain(jobs.categories()) {
        let is_same = |known: &String| known.chars().map(lower).eq(category.chars().map(lower));
        if category != "*" && !categories.iter().any(is_same) {
            categories.push(category);
        }
    }
    categories
}

async fn config(app: &App) -> Value {
    let categories = std::iter::once("*".to_string()).chain(categories(app));
    let folders = app.model.lock().unwrap().jobs.folders.clone();
    let categories = categories.map(move |name| {
        // empty for the Download Folder
        let folder = folders.of_category(&name).unwrap_or_default();
        json!({ "name": name, "order": 0, "pp": "", "script": "Default", "dir": folder, "newzbin": "", "priority": -100 })
    });
    // a disk may sleep, a share hang
    let categories: Vec<Value> = spawn_blocking(|| categories.collect()).await.unwrap_or_default();
    // the apps complain about sorting, and about a history that is not kept
    json!({ "config": {
        "misc": {
            "complete_dir": complete_dir(app),
            "tv_categories": [],
            "enable_tv_sorting": false,
            "movie_categories": [],
            "enable_movie_sorting": false,
            "date_categories": [],
            "enable_date_sorting": false,
            "pre_check": false,
            "history_retention": "",
            "history_retention_option": "all",
            "history_retention_number": 0,
        },
        "categories": categories,
        "servers": [],
        "sorters": [],
    } })
}

/// The packet and the title of an NZB that XG made. Nothing else in it counts, and the title only has to
/// be that of the packet.
fn read_nzb(nzb: &[u8]) -> Result<(Uuid, String)> {
    if nzb.len() > MAX_NZB {
        return Err("nzb too large".into());
    }
    let malformed = |error: &dyn std::fmt::Display| format!("malformed nzb: {error}");
    let nzb = str::from_utf8(nzb).map_err(|error| malformed(&error))?;
    if nzb.contains(|c: char| c < ' ' && !"\t\r\n".contains(c)) {
        return Err(malformed(&"a control character"));
    }
    let mut nodes = Vec::new();
    parse(nzb.trim_start_matches('\u{feff}'), &mut nodes, &mut 0).map_err(|error| malformed(&error))?;
    fn local(tag: &str) -> &str {
        tag.rsplit(':').next().unwrap_or_default()
    }
    let (mut root, mut files) = (None, 0);
    let (mut packet, mut title) = (None, None);
    let mut nodes = nodes.into_iter();
    while let Some(node) = nodes.next() {
        let (tag, attributes) = match node {
            Node::Other(text) if text.starts_with("<!DOCTYPE") => return Err(malformed(&"a DTD is prohibited")),
            Node::Start { empty: true, tag, .. } if root.is_some() && local(&tag) == "meta" => continue,
            Node::Start { tag, attributes, .. } => (tag, attributes),
            _ => continue,
        };
        if root.get_or_insert_with(|| local(&tag).to_string()) != "nzb" {
            return Err("root element is not nzb".into());
        }
        match local(&tag) {
            "file" => files += 1,
            "meta" => {
                let mut value = String::new();
                loop {
                    match nodes.next() {
                        Some(Node::Text(text) | Node::CData(text)) => value.push_str(&text),
                        Some(Node::Comment(_) | Node::Other(_)) => {}
                        Some(Node::End(_)) => break,
                        _ => return Err(malformed(&"an element in a meta")),
                    }
                }
                let kind = attributes.iter().find(|(name, _)| name == "type");
                match kind.map(|(_, kind)| kind.as_str()) {
                    Some("xg-packet-guid") => _ = packet.get_or_insert(value),
                    Some("xg-title") => _ = title.get_or_insert(value),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    if files == 0 {
        return Err("nzb contains no file".into());
    }
    let packet = packet.unwrap_or_default();
    let packet = match packet.trim() {
        "" => return Err("nzb contains no XG packet guid".into()),
        packet if packet.len() == 36 => Uuid::try_parse(packet).ok(),
        _ => None,
    };
    let packet = packet.filter(|packet| !packet.is_nil());
    let title = title.unwrap_or_default();
    let mut units = 0;
    let title = title.trim().chars().take_while(|c| {
        units += c.len_utf16();
        units <= MAX_TITLE
    });
    Ok((packet.ok_or("nzb contains an invalid XG packet guid")?, title.collect()))
}

/// The packet of a download link of XG's Newznab API, which Prowlarr sends when it redirects. XG reads the
/// link and never opens it.
async fn packet_of(app: &Arc<App>, url: &str) -> Result<Uuid> {
    let url = url.trim();
    let (scheme, rest) = url.split_once(':').unwrap_or_default();
    let is_scheme = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme.bytes().all(|c| c.is_ascii_alphanumeric() || b"+-.".contains(&c));
    const NOT_OURS: &str = "Only XG Newznab download links are supported";
    if is_scheme && !["http", "https"].contains(&scheme.to_ascii_lowercase().as_str()) || url.starts_with('/') {
        return Err(NOT_OURS.into());
    }
    let server = rest.strip_prefix("//").unwrap_or_default();
    if !is_scheme || server.is_empty() || server.starts_with(['/', '?', '#']) {
        return Err("Missing or invalid url".into());
    }
    let url = url.split('#').next().unwrap_or_default();
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let query = server::fields(query);
    let parameter = |name: &str| {
        let mut query = query.iter();
        let value = query.find(|(known, _)| known.eq_ignore_ascii_case(name));
        value.map_or("", |(_, value)| value)
    };
    if !path.trim_end_matches('/').to_ascii_lowercase().ends_with("/api") || parameter("t") != "get" {
        return Err(NOT_OURS.into());
    }
    let mut packet = guid(parameter("id")).ok_or("Invalid XG packet id")?;
    let mut v = parameter("v");
    // or what a showcase lists
    let item = showcases::item_of(app, packet, v);
    if let Some(item) = &item {
        let found = showcases::resolve(app, item.clone()).await;
        (packet, v) = (found.ok_or_else(|| item.no_pack())?, "");
    }
    let mut model = app.model.lock().unwrap();
    let found = model.find(packet).filter(|(_, packet)| packet.is_indexed());
    let (_, found) = found.ok_or(GONE)?;
    if !v.is_empty() && v != fingerprint(found) {
        return Err("The XG packet changed since it was found".into());
    }
    remember(&mut model, packet, item.as_deref(), parameter("date"));
    Ok(packet)
}

async fn add<P: Fn(&str) -> String>(app: &Arc<App>, packet: Uuid, title: &str, request: &Request<P>) -> Result<Value> {
    let parameter = &request.parameter;
    let priority = parameter("priority").trim().parse().unwrap_or(-100);
    let category = parameter("cat");
    if category.chars().count() > MAX_CATEGORY {
        return Err(format!("The category must be at most {MAX_CATEGORY} characters"));
    }
    let (id, wanted) = {
        let mut model = app.model.lock().unwrap();
        model.add_job(packet, title, &category, priority, request.client.clone())?
    };
    if let Some((bot, packet)) = wanted {
        downloads::enable(app, bot, packet);
    }
    // the app forgets the release now
    app.save().await;
    Ok(json!({ "status": true, "nzo_ids": [id] }))
}

fn ids(value: &str) -> Result<Vec<String>> {
    if value.trim().is_empty() {
        return Err("Missing job id".into());
    }
    let ids = value.split(',').map(str::trim).filter(|id| !id.is_empty());
    Ok(ids.map(String::from).collect())
}

fn number(value: String) -> i32 {
    value.trim().parse().unwrap_or(0)
}

/// The part of a list that is asked for.
fn page<T>(items: Vec<T>, parameter: &impl Fn(&str) -> String) -> impl Iterator<Item = T> {
    let limit = usize::try_from(number(parameter("limit"))).unwrap_or(0);
    let start = usize::try_from(number(parameter("start"))).unwrap_or(0);
    items
        .into_iter()
        .skip(start)
        .take(if limit > 0 { limit } else { usize::MAX })
}

/// `count / unit` with two digits, a half rounded up.
fn decimal(count: i64, unit: i64) -> String {
    let (count, unit) = (i128::from(count), i128::from(unit));
    let hundredths = (count * 200 + unit).div_euclid(unit * 2);
    format!("{}.{:02}", hundredths / 100, hundredths % 100)
}

fn time_left(seconds: i64) -> String {
    format!("{}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60)
}

async fn queue(app: &Arc<App>, parameter: &impl Fn(&str) -> String) -> Result<Value> {
    match parameter("name").as_str() {
        "" => {}
        "delete" => {
            let ids = ids(&parameter("value"))?;
            let (removed, stopped) = app.model.lock().unwrap().remove_from_queue(&ids);
            for (bot, packet) in stopped {
                downloads::withdraw(app, bot, packet);
            }
            app.save().await;
            return Ok(json!({ "status": true, "nzo_ids": ids, "removed": removed }));
        }
        _ => return Err(NOT_SUPPORTED.into()),
    }
    const MEGABYTE: i64 = 1 << 20;
    let (items, is_paused) = {
        let mut model = app.model.lock().unwrap();
        (model.queue(&parameter("category")), model.space.is_paused())
    };
    let (total, speed) = (items.len(), items.iter().map(|item| item.speed).sum());
    let status = match items.iter().any(|item| item.status == "Downloading") {
        // Sonarr takes it as every item paused
        _ if is_paused => "Paused",
        true => "Downloading",
        false => "Idle",
    };
    let first = number(parameter("start"));
    let slots = page(items, parameter).enumerate().map(|(n, item)| {
        let percentage = match item.size {
            ..=0 => 0,
            size => ((i128::from(size - item.missing) * 100) / i128::from(size)).clamp(0, 100) as i64,
        };
        json!({
            "status": item.status,
            "index": i64::from(first) + n as i64,
            "timeleft": time_left(item.seconds_left),
            "mb": decimal(item.size, MEGABYTE),
            "mbleft": decimal(item.missing, MEGABYTE),
            "filename": item.job.title,
            "priority": "Normal",
            "cat": item.job.category,
            "percentage": percentage,
            "nzo_id": item.job.id,
        })
    });
    let slots: Vec<Value> = slots.collect();
    Ok(json!({ "queue": {
        "status": status,
        "paused": is_paused,
        "kbpersec": decimal(speed, 1024),
        "noofslots": slots.len(),
        "noofslots_total": total,
        "slots": slots,
    } }))
}

async fn history(app: &Arc<App>, parameter: &impl Fn(&str) -> String) -> Result<Value> {
    match parameter("name").as_str() {
        "" => {}
        "delete" => {
            let ids = ids(&parameter("value"))?;
            let with_files = parameter("del_files") == "1";
            let (removed, folders, used, left) = {
                let mut model = app.model.lock().unwrap();
                // before: the last job of a category takes it along
                let used = model.jobs.categories();
                let removed = model.remove_from_history(&ids);
                let jobs = &model.jobs;
                (removed, jobs.folders.clone(), used, jobs.history(""))
            };
            let count = removed.len();
            app.save().await;
            let wrong_folder = app.downloads.wrong_folder.clone();
            // a folder can be large
            let delete = move || {
                for job in removed {
                    let with = if with_files { " with files" } else { "" };
                    let message = format!("RemoveFromHistory() {}{with}", job.id());
                    log(Level::Info, "CompatJobTracker", &message);
                    if with_files && job.state == State::Completed {
                        if let Some(why) = &wrong_folder {
                            let message = format!("DeleteJobFile() {} keeps its file. {why}", job.id());
                            log(Level::Warn, "CompatJobTracker", &message);
                            continue;
                        }
                        folders.delete(&job, &used, &left);
                    }
                }
            };
            let _ = spawn_blocking(delete).await;
            return Ok(json!({ "status": true, "removed": count }));
        }
        _ => return Err(NOT_SUPPORTED.into()),
    }
    let jobs = app.model.lock().unwrap().jobs.history(&parameter("category"));
    // the app imports what it sees here: a job that is not stored yet would be downloaded again after a kill
    app.save_jobs().await;
    let total = jobs.len();
    let slots: Vec<Value> = page(jobs, parameter).map(|job| slot(&job)).collect();
    Ok(json!({ "history": { "paused": false, "noofslots": total, "slots": slots } }))
}

fn slot(job: &Job) -> Value {
    let completed = job.state == State::Completed;
    // a folder of its own as SABnzbd's: Lidarr imports it, Unpackerr unpacks in it
    let storage = job.job_folder.as_ref().or(job.storage_path.as_ref());
    let time = job.finished.map_or(0, |finished| finished.ticks() - job.added.ticks());
    json!({
        "nzo_id": job.id,
        "name": job.title,
        "nzb_name": format!("{}.nzb", job.title()),
        "category": job.category,
        "bytes": job.size,
        "status": if completed { "Completed" } else { "Failed" },
        "fail_message": job.fail_message.as_ref().filter(|_| !completed).map_or("", |message| message),
        "storage": storage.filter(|_| completed).map_or("", |storage| storage),
        "download_time": time.max(0) / NetDate::PER_SECOND,
        "completed": job.finished.map_or(0, NetDate::unix_seconds),
    })
}

#[cfg(test)]
mod tests;
