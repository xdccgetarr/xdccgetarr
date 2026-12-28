//! The settings that the interface shows, the status of XG and the space of its folders. Never a password.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::Response;
use serde::de::Error;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout};

use crate::environment::{
    CERTIFICATES, Categories, PASSIVE_DCC, PassiveDcc, Security, certificate_mode, level_of_variable, log_level,
    variable,
};
use crate::model::NetDate;
use crate::policy::Caller;
use crate::server::Web;
use crate::settings::Settings;
use crate::store::{SCHEMA_VERSION, XG_VERSION};
use crate::web::answer;

/// What the start made of the settings and the variables over them.
pub struct Started {
    pub categories: Mutex<Categories>,
    pub passive_dcc: Mutex<PassiveDcc>,
    pub security: Security,
    /// for one change of the settings at a time
    pub changing: Mutex<()>,
    /// the fields that a variable sets
    from_environment: Vec<&'static str>,
    time: NetDate,
    clock: Instant,
}

impl Started {
    pub fn new(categories: Categories, passive_dcc: PassiveDcc, security: Security) -> Started {
        let fields = [
            ("authenticationMethod", security.method.is_some()),
            ("authenticationRequired", security.required.is_some()),
            ("trustCgnatIpAddresses", security.trust_cgnat.is_some()),
            ("trustedNetworks", security.trusted_networks.is_some()),
            ("allowedHosts", security.allowed_hosts.is_some()),
            ("username", security.username.is_some()),
            ("logLevel", level_of_variable(&variable).is_some()),
            ("categoryFolders", categories.from_variable),
            ("allCategoryFolders", categories.from_variable),
        ];
        let passive = PASSIVE_DCC.iter().zip(&passive_dcc.shown);
        let passive = passive.map(|(passive, shown)| (passive.field, shown.1));
        let set = fields.into_iter().chain(passive).filter(|(_, set)| *set);
        Started {
            from_environment: set.map(|(field, _)| field).collect(),
            categories: Mutex::new(categories),
            passive_dcc: Mutex::new(passive_dcc),
            security,
            changing: Mutex::default(),
            time: NetDate::now(),
            clock: Instant::now(),
        }
    }
}

/// The time zones that the interface offers.
const TIME_ZONES: &str = include_str!("../../ui/src/Utilities/Date/timeZones.json");

/// A number or a flag is taken for a text.
fn text<'de, D: Deserializer<'de>>(value: D) -> Result<Option<String>, D::Error> {
    match Value::deserialize(value)? {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text)),
        value @ (Value::Number(_) | Value::Bool(_)) => Ok(Some(value.to_string())),
        _ => Err(D::Error::custom("no text")),
    }
}

/// A command after a download, and the next one.
#[derive(Deserialize, Serialize)]
struct Process {
    #[serde(alias = "Command", default, deserialize_with = "text")]
    command: Option<String>,
    #[serde(alias = "Arguments", default, deserialize_with = "text")]
    arguments: Option<String>,
    #[serde(alias = "Next")]
    next: Option<Box<Process>>,
}

#[derive(Deserialize, Serialize)]
struct FileHandler {
    #[serde(alias = "Regex", default, deserialize_with = "text")]
    regex: Option<String>,
    #[serde(alias = "Process")]
    process: Option<Process>,
}

fn file_handlers(settings: &Settings) -> Vec<Option<FileHandler>> {
    // of a name that is there twice, a value keeps the last
    let read = serde_json::from_str::<Value>(settings.text("FileHandlers"));
    let read: Option<Option<_>> = read.and_then(serde_json::from_value).ok();
    read.flatten().unwrap_or_default()
}

pub type Choice = (&'static str, &'static str, &'static [&'static str]);

/// The fields of Settings › UI with their setting and what they may be, the first one for what is none of it.
pub const CHOICES: [Choice; 5] = [
    (
        "shortDateFormat",
        "ShortDateFormat",
        &[
            "MMM D YYYY",
            "DD MMM YYYY",
            "MM/D/YYYY",
            "MM/DD/YYYY",
            "DD/MM/YYYY",
            "YYYY-MM-DD",
        ],
    ),
    (
        "longDateFormat",
        "LongDateFormat",
        &["dddd, MMMM D YYYY", "dddd, D MMMM YYYY"],
    ),
    ("timeFormat", "TimeFormat", &["HH:mm", "h(:mm)a"]),
    ("theme", "Theme", &["auto", "light", "dark"]),
    ("headerColor", "HeaderColor", &["fullColor", "gradient"]),
];

/// Empty: that of the browser.
pub fn is_time_zone(value: &str) -> bool {
    let zones: Vec<Map<String, Value>> = serde_json::from_str(TIME_ZONES).unwrap_or_default();
    value.is_empty() || zones.iter().any(|zone| zone["key"] == value)
}

pub fn certificates(settings: &Settings) -> &'static str {
    certificate_mode(settings).unwrap_or(CERTIFICATES[0])
}

/// `DisabledForLocalhost` as `disabledForLocalhost`
pub fn camel_case(name: &str) -> String {
    name[..1].to_ascii_lowercase() + &name[1..]
}

pub fn config(web: &Web, caller: &Caller) -> Response {
    let settings = web.login.settings();
    let (policy, started) = (web.login.policy(), &web.started);
    let (categories, passive_dcc) = (started.categories.lock().unwrap(), started.passive_dcc.lock().unwrap());
    let username = web.login.username();
    let folders = categories.shown();
    let folders = folders.map(|(category, folder)| json!({ "category": category, "folder": folder }));
    let passive = |at: usize| &passive_dcc.shown[at].0;
    let (text, number, flag) = (
        |name| json!(settings.text(name)),
        |name| json!(settings.number(name)),
        |name| json!(settings.flag(name)),
    );
    let choice = |at: usize| {
        let (field, name, choices) = CHOICES[at];
        let value = choices.iter().find(|choice| **choice == settings.text(name));
        (field, json!(value.unwrap_or(&choices[0])))
    };
    let fields = [
        ("autoRegisterNickserv", flag("AutoRegisterNickserv")),
        ("fileHandlers", json!(file_handlers(&settings))),
        ("ircNick", text("IrcNick")),
        ("ircPasswordSet", json!(!settings.text("IrcPasswort").is_empty())),
        ("ircRegisterEmail", text("IrcRegisterEmail")),
        ("maxDownloadSpeedInKB", number("MaxDownloadSpeedInKB")),
        ("readyPath", text("ReadyPath")),
        ("tempPath", text("TempPath")),
        ("useWebserver", flag("UseWebserver")),
        ("webserverPort", number("WebserverPort")),
        ("maxDownloads", number("MaxDownloads")),
        ("bindAddress", text("BindAddress")),
        ("urlBase", text("UrlBase")),
        ("instanceName", text("InstanceName")),
        ("applicationUrl", text("ApplicationUrl")),
        ("backupFolder", text("BackupFolder")),
        ("backupInterval", number("BackupInterval")),
        ("backupRetention", number("BackupRetention")),
        ("historyMaxAge", number("HistoryMaxAge")),
        ("authenticationMethod", json!(camel_case(policy.method))),
        ("authenticationRequired", json!(camel_case(policy.required))),
        ("username", json!(username)),
        ("trustedNetworks", json!(policy.trusted_networks())),
        ("allowedHosts", json!(policy.allowed_hosts)),
        ("certificateValidation", json!(camel_case(certificates(&settings)))),
        ("logLevel", json!(log_level(&settings, &variable).unwrap_or("info"))),
        ("logSizeLimit", number("LogSizeLimit")),
        choice(0),
        choice(1),
        choice(2),
        (
            "timeZone",
            json!(
                Some(settings.text("TimeZone"))
                    .filter(|zone| is_time_zone(zone))
                    .unwrap_or_default()
            ),
        ),
        ("showRelativeDates", flag("ShowRelativeDates")),
        choice(3),
        choice(4),
        ("enableColorImpairedMode", flag("EnableColorImpairedMode")),
        ("categoryFolders", folders.collect()),
        ("allCategoryFolders", json!(categories.all)),
        ("minimumFreeSpace", json!(settings.number("MinimumFreeSpace").max(100))),
        ("passiveDccPorts", json!(passive(0))),
        ("passiveDccPortsFile", json!(passive(1))),
        ("passiveDccAddress", json!(passive(2))),
        ("passiveDccAddressUrl", json!(passive(3))),
        (
            "passiveDccDetectedAddress",
            json!(web.app.downloads.passive.found_address()),
        ),
        ("fromEnvironment", json!(started.from_environment)),
        ("clientAddress", json!(caller.client)),
        ("proxyAddress", json!(caller.proxy)),
    ];
    let fields: Map<String, Value> = fields.into_iter().map(|(name, value)| (name.into(), value)).collect();
    answer(StatusCode::OK, &fields)
}

pub fn status(web: &Web) -> Response {
    let exists = |path| Path::new(path).exists();
    let docker = exists("/.dockerenv")
        || std::fs::read_to_string("/proc/1/cgroup").is_ok_and(|cgroup| cgroup.contains("/docker/"));
    let container = docker || exists("/run/.containerenv") || variable("container").is_some();
    let program = std::env::current_exe().unwrap_or_default();
    let status = json!({
        "version": XG_VERSION,
        "startTime": web.started.time.iso(),
        "uptimeSeconds": web.started.clock.elapsed().as_secs(),
        "runtime": "Rust",
        "appData": web.login.settings().folder,
        "isNetCore": false,
        "runtimeVersion": null,
        "runtimeName": "Rust",
        "isDocker": docker,
        "isContainerized": container,
        "databaseType": "sqLite",
        "databaseVersion": rusqlite::version(),
        "migrationVersion": SCHEMA_VERSION,
        "startupPath": program.parent()
    });
    answer(StatusCode::OK, &status)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DiskSpace {
    path: String,
    label: &'static str,
    free_space: Option<u64>,
    total_space: Option<u64>,
    error: Option<String>,
}

pub async fn disk_space(web: &Web) -> Response {
    let folders = {
        let settings = web.login.settings();
        [("Temporary Folder", "TempPath"), ("Download Folder", "ReadyPath")]
            .map(|(label, name)| (label, settings.text(name).to_string()))
    };
    let mut spaces = Vec::new();
    for (label, path) in folders {
        let space = space(&path).await;
        let (free_space, total_space) = space.as_ref().ok().copied().unzip();
        spaces.push(DiskSpace {
            path,
            label,
            free_space,
            total_space,
            error: space.err(),
        });
    }
    answer(StatusCode::OK, &spaces)
}

/// What XG may still write to the disk of a folder, and the size of that disk. A folder on a network share
/// that is gone hangs the thread that looks: then no other looks at it, and nobody waits for it.
async fn space(path: &str) -> Result<(u64, u64), String> {
    static LOOKING: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let no_answer = || "The folder does not answer".to_string();
    if !LOOKING.lock().unwrap().insert(path.into()) {
        return Err(no_answer());
    }
    let (tell, told) = oneshot::channel();
    let path = path.to_string();
    let looks = std::thread::Builder::new().spawn(move || {
        let _ = tell.send(look(&path));
        LOOKING.lock().unwrap().remove(&path);
    });
    looks.map_err(|error| error.to_string())?;
    let told = timeout(Duration::from_secs(2), told).await;
    told.ok().and_then(Result::ok).unwrap_or_else(|| Err(no_answer()))
}

fn look(path: &str) -> Result<(u64, u64), String> {
    if !Path::new(path).is_dir() {
        return Err("The folder does not exist".into());
    }
    let path = CString::new(path).map_err(|error| error.to_string())?;
    // SAFETY: all zeros is a valid `statvfs`, and both are valid for the call
    unsafe {
        let mut disk: libc::statvfs = std::mem::zeroed();
        match libc::statvfs(path.as_ptr(), &mut disk) {
            0 => Ok((disk.f_bavail * disk.f_frsize, disk.f_blocks * disk.f_frsize)),
            _ => Err(std::io::Error::last_os_error().to_string()),
        }
    }
}
