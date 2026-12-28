//! `PUT /api/v1/config`: the settings of the interface, checked, saved, and in effect at once but for those
//! that need a restart (address, port, URL base, instance name of the web server).

use std::io;
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::Response;
use fancy_regex::{Regex, RegexBuilder};
use serde_json::{Value, json};

use crate::backups::{self, Kind};
use crate::body::Body;
use crate::config::{self, CHOICES, Choice, is_time_zone};
use crate::environment::{
    ALLOWED_HOSTS, CATEGORY_FOLDERS, CERTIFICATES, LEVELS, LOG_LEVEL, METHOD, PASSIVE_DCC,
    REQUIRED as REQUIRED_VARIABLE, TRUSTED_NETWORKS, allowed_hosts_of, category, folder, level_of_variable, one_of,
    passive_dcc, trusted_networks_of, variable,
};
use crate::log::{Level, log};
use crate::login::{Call, MAX_PASSWORD, header, internal_error, texts};
use crate::policy::{Caller, METHODS, Policy, REQUIRED, clipped, name_of};
use crate::server::{Web, bind_address, instance_name, url_base};
use crate::settings::Settings;
use crate::web::{Answer, answer, blocking, json_text, wrong};
use crate::write::{log_info, valid};

const INT: i64 = i32::MAX as i64;
const TEXT: usize = 1024;
const UI_FOLDER: &str = "must not be inside XG's ui folder, whose files are served to anyone";

fn camel_case_list(names: &[&str]) -> String {
    let names: Vec<String> = names.iter().map(|name| config::camel_case(name)).collect();
    names.join(", ")
}

/// Empty for none.
pub fn application_url(text: &str) -> Result<String, String> {
    let text = text.trim();
    let is_right = |text: &str| {
        crate::connect::http_url(text).is_some_and(|url| {
            let login = !url.username().is_empty() || url.password().is_some();
            let more = [url.query(), url.fragment()]
                .iter()
                .flatten()
                .any(|part| !part.is_empty());
            !login && !more
        })
    };
    let short = text.encode_utf16().count() <= 1024 && !text.contains(char::is_control);
    if text.is_empty() || short && is_right(text) {
        return Ok(text.into());
    }
    Err(format!(
        "'{}' is not a URL like https://xg.example.com:5556/xg: http(s)://, a host, an optional port and URL base, \
         without a user name, password, query or fragment",
        clipped(text)
    ))
}

/// Whether a folder, below `base` when it is not absolute, is the interface's or in it: its files are served
/// without the login. Links are followed. A path that can not be followed is as good as inside.
fn inside_the_ui(folder: &str, base: &Path, ui: &Path) -> bool {
    if folder.split('/').any(|part| part == "..") {
        return true;
    }
    let lower = |path: PathBuf| path.to_string_lossy().to_lowercase();
    match (real_path(&base.join(folder), &mut 0), real_path(ui, &mut 0)) {
        (Ok(folder), Ok(ui)) => Path::new(&lower(folder)).starts_with(lower(ui)),
        _ => true,
    }
}

/// XG's own folders in its data folder, beside those of the downloads.
const OWN_FOLDERS: [&str; 3] = ["Backups", "networks", "logs"];
/// How the names of XG's own files there begin.
const OWN_FILES: [&str; 6] = ["xg.", "xgobjects.", "restore.", "arr-jobs.", "showcase.", "networks."];

/// What is wrong with a folder for downloads, below `base` when it is not absolute: they must not come among
/// the files of XG itself. Links are followed.
pub fn download_folder_error(folder: &Path, base: &Path, data: &Path) -> Option<&'static str> {
    let real = |path: &Path| lower_path(path);
    let (Some(folder), Some(whole)) = (real(&base.join(folder)), real(&base.join(data))) else {
        return Some("has a link that can not be followed");
    };
    let is_own = |name: &&str| real(&base.join(data).join(name)).is_none_or(|own| folder.starts_with(own));
    let in_data = folder.strip_prefix(&whole).ok().and_then(|path| path.iter().next());
    let is_file = in_data.is_some_and(|name| {
        let name = name.to_string_lossy();
        OWN_FILES.iter().any(|own| name.starts_with(own))
    });
    if is_file {
        return Some("has the name of a file of XG in its data folder");
    }
    (whole.starts_with(&folder) || OWN_FOLDERS.iter().any(is_own))
        .then_some("is XG's data folder, above it, or one of XG's own in it (Backups, networks, logs)")
}

fn lower_path(path: &Path) -> Option<PathBuf> {
    let path = real_path(path, &mut 0).ok()?;
    Some(PathBuf::from(path.to_string_lossy().to_lowercase()))
}

/// What is wrong with an absolute folder for downloads, for the backups that XG makes.
pub fn backup_folder_error(folder: &Path, settings: &Settings) -> Option<&'static str> {
    let backups = backups::folder_of(settings);
    let folder = lower_path(folder)?;
    let kinds = [Kind::Manual, Kind::Scheduled].map(|kind| lower_path(&backups.join(kind.folder())));
    let is_in = kinds.iter().flatten().any(|backups| folder.starts_with(backups));
    is_in.then_some("is where the backups go: manual or scheduled in the Backup Folder, or below them")
}

/// As the system walks it; what does not exist yet is taken as it is written.
fn real_path(path: &Path, links: &mut u32) -> io::Result<PathBuf> {
    let mut real = PathBuf::from("/");
    for part in path.components() {
        match part {
            Component::ParentDir => {
                real.pop();
            }
            Component::Normal(name) => {
                real.push(name);
                match std::fs::read_link(&real) {
                    Ok(target) => {
                        *links += 1;
                        if *links > 40 {
                            return Err(io::Error::other("too many links"));
                        }
                        real.pop();
                        real = real_path(&real.join(target), links)?;
                    }
                    // no link, or not there
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::InvalidInput | io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) => {}
                    Err(error) => return Err(error),
                }
            }
            _ => {}
        }
    }
    Ok(real)
}

/// What a body changes.
#[derive(Default)]
struct Update {
    /// the settings of xg.config, but those below
    settings: Vec<(&'static str, String)>,
    method: Option<&'static str>,
    required: Option<&'static str>,
    networks: Option<Vec<String>>,
    hosts: Option<Vec<String>>,
    certificates: Option<&'static str>,
    folders: Option<Vec<(String, String)>>,
    all_folders: Option<bool>,
    /// by their place in PASSIVE_DCC
    passive: Vec<(usize, String)>,
    confirm: bool,
}

/// The entries of a list, and what is wrong with the others.
type Parse = fn(&[&str]) -> (Vec<String>, Vec<String>);

impl Update {
    fn set(&mut self, name: &'static str, value: impl ToString) {
        self.settings.push((name, value.to_string()));
    }

    fn get(&self, name: &str) -> Option<&str> {
        let setting = self.settings.iter().find(|setting| setting.0 == name);
        setting.map(|setting| setting.1.as_str())
    }

    fn flag(&mut self, body: &mut Body, field: &str, name: &'static str) {
        if let Some(flag) = body.flag(field) {
            self.set(name, if flag { "True" } else { "False" });
        }
    }

    fn number(&mut self, body: &mut Body, field: &str, name: &'static str, from: i64, to: i64) {
        if let Some(number) = body.number(field, from, to) {
            self.set(name, number);
        }
    }

    /// `parse` makes of it what is saved, or says what is wrong.
    fn text(
        &mut self,
        body: &mut Body,
        field: &str,
        name: &'static str,
        length: usize,
        parse: impl FnOnce(&str) -> Result<String, String>,
    ) {
        match body.text(field, length).map(|text| parse(&text)) {
            Some(Ok(text)) => self.set(name, text),
            Some(Err(error)) => body.wrong.push(error),
            None => {}
        }
    }

    fn parse(body: &mut Body, data: &Path, ui: &Path) -> Update {
        let mut update = Update::default();
        let as_it_is = |text: &str| Ok(text.to_string());
        // a relative folder is below where XG was started
        let here = std::env::current_dir().unwrap_or_else(|_| "/".into());
        let unsafe_folder = |name, folder: &str, base: &Path| {
            inside_the_ui(folder, base, ui)
                .then(|| format!("{name} {UI_FOLDER}, nor hold a '..' or a link that can not be followed"))
        };
        update.flag(body, "autoRegisterNickserv", "AutoRegisterNickserv");
        let nick = body.text("ircNick", TEXT);
        // an unchanged form sends it empty
        let password = body.text("ircPassword", TEXT).filter(|password| !password.is_empty());
        password
            .into_iter()
            .for_each(|password| update.set("IrcPasswort", password));
        update.text(body, "ircRegisterEmail", "IrcRegisterEmail", TEXT, as_it_is);
        update.number(body, "maxDownloadSpeedInKB", "MaxDownloadSpeedInKB", 0, INT);
        let folders = [("readyPath", "ReadyPath"), ("tempPath", "TempPath")]
            .map(|(field, name)| (field, name, body.text(field, TEXT)));
        update.flag(body, "useWebserver", "UseWebserver");
        update.number(body, "webserverPort", "WebserverPort", 1, 65535);
        update.number(body, "maxDownloads", "MaxDownloads", 0, INT);
        update.number(body, "backupInterval", "BackupInterval", 1, 7);
        update.number(body, "backupRetention", "BackupRetention", 1, 90);
        update.number(body, "historyMaxAge", "HistoryMaxAge", 0, 3650);
        if let Some(nick) = nick {
            // it goes into the commands of IRC
            if nick.is_empty() || nick.contains(char::is_whitespace) {
                body.wrong.push("ircNick must not be empty or contain spaces".into());
            }
            update.set("IrcNick", nick);
        }
        for (field, name, folder) in folders {
            let Some(folder) = folder.filter(|folder| !folder.trim().is_empty()) else {
                continue;
            };
            let folder = folder.trim();
            let own = || download_folder_error(Path::new(folder), &here, data).map(|error| format!("{field} {error}"));
            body.wrong.extend(unsafe_folder(field, folder, &here).or_else(own));
            // the name of a file is put behind it
            update.set(
                name,
                if folder.ends_with('/') {
                    folder.into()
                } else {
                    format!("{folder}/")
                },
            );
        }
        let named = |name: &'static str| move |error: String| format!("{name}: {error}");
        update.text(body, "bindAddress", "BindAddress", 64, |text| {
            bind_address(text).map_err(named("bindAddress"))
        });
        update.text(body, "urlBase", "UrlBase", 256, |text| {
            url_base(text).map_err(named("urlBase"))
        });
        update.text(body, "instanceName", "InstanceName", 256, |text| {
            instance_name(text).map_err(named("instanceName"))
        });
        update.text(body, "applicationUrl", "ApplicationUrl", 2048, |text| {
            application_url(text).map_err(named("applicationUrl"))
        });
        update.text(body, "backupFolder", "BackupFolder", TEXT, |folder| {
            let folder = folder.trim();
            if folder.is_empty() {
                return Err("backupFolder must not be empty or hold control characters".into());
            }
            unsafe_folder("backupFolder", folder, data).map_or(Ok(folder.into()), Err)
        });
        update.security(body);
        update.text(body, "logLevel", "LogLevel", 16, |text| {
            let level = one_of(&LEVELS, text);
            let level = level.ok_or_else(|| format!("logLevel must be one of {}", LEVELS.join(", ")))?;
            match level_of_variable(&variable) {
                Some(set) if set != level => Err(format!("logLevel is set by {LOG_LEVEL} in the environment")),
                _ => Ok(level.into()),
            }
        });
        if level_of_variable(&variable).is_some() {
            // that of the variable is not saved
            update.settings.retain(|setting| setting.0 != "LogLevel");
        }
        update.number(body, "logSizeLimit", "LogSizeLimit", 1, 10);
        update.interface(body);
        update.downloads(body);
        update.confirm = body.flag("confirm").unwrap_or_default();
        update
    }

    fn security(&mut self, body: &mut Body) {
        let mut choice = |field: &str, names: &[&'static str]| {
            let text = body.text(field, 64)?;
            let name = one_of(names, &text);
            if name.is_none() {
                body.wrong
                    .push(format!("{field} must be one of {}", camel_case_list(names)));
            }
            name
        };
        self.method = choice("authenticationMethod", &METHODS);
        self.required = choice("authenticationRequired", &REQUIRED);
        self.certificates = choice("certificateValidation", &CERTIFICATES);
        let mut entries = |field: &str, count, length, parse: Parse| {
            let texts = body.texts(field, count, length)?;
            let texts = texts.iter().map(|text| text.trim()).filter(|text| !text.is_empty());
            let (entries, wrong) = parse(&texts.collect::<Vec<_>>());
            let wrong = wrong.into_iter().map(|error| format!("{field}: {error}"));
            body.wrong.extend(wrong);
            Some(entries)
        };
        self.networks = entries("trustedNetworks", 100, 64, |texts| {
            trusted_networks_of(texts.iter().copied())
        });
        self.hosts = entries("allowedHosts", 50, 255, |texts| allowed_hosts_of(texts.iter().copied()));
    }

    fn choices(&mut self, body: &mut Body, choices: &[Choice]) {
        for (field, name, choices) in choices {
            self.text(body, field, name, 32, |choice| match choices.contains(&choice) {
                true => Ok(choice.into()),
                false => Err(format!("{field} must be one of {}", choices.join(", "))),
            });
        }
    }

    fn interface(&mut self, body: &mut Body) {
        let (dates, looks) = CHOICES.split_at(3);
        self.choices(body, dates);
        self.text(body, "timeZone", "TimeZone", 32, |zone| match is_time_zone(zone) {
            true => Ok(zone.into()),
            false => Err(format!("timeZone {zone} is not one of the time zones of Settings › UI")),
        });
        self.flag(body, "showRelativeDates", "ShowRelativeDates");
        self.choices(body, looks);
        self.flag(body, "enableColorImpairedMode", "EnableColorImpairedMode");
    }

    fn downloads(&mut self, body: &mut Body) {
        if let Some(rows) = body.field("categoryFolders") {
            self.folders = category_folders(rows, &mut body.wrong);
        }
        self.all_folders = body.flag("allCategoryFolders");
        self.number(body, "minimumFreeSpace", "MinimumFreeSpace", 100, INT);
        for (at, passive) in PASSIVE_DCC.iter().enumerate() {
            let Some(value) = body.text(passive.field, TEXT) else {
                continue;
            };
            let value = value.trim();
            // empty: not set
            match (passive.check)(value).filter(|_| !value.is_empty()) {
                Some(error) => body.wrong.push(format!("{}: {error}", passive.field)),
                None => self.passive.push((at, value.into())),
            }
        }
    }

    /// What a variable sets is refused when it changes, and not saved when it does not.
    fn check(&mut self, web: &Web, policy: &Policy, ui: &Path) -> Vec<String> {
        let mut wrong = Vec::new();
        let mut refuse = |changed: bool, field: &str, variable: &str| {
            if changed {
                wrong.push(format!(
                    "{field} is set from the environment ({variable}): change it there"
                ));
            }
        };
        let same = |one: &Option<Vec<String>>, other: &[String]| {
            let same = |one: &Vec<String>| one.len() == other.len() && one.iter().all(|entry| other.contains(entry));
            one.as_ref().is_none_or(same)
        };
        let set = &web.started.security;
        let (method, required) = (self.method, self.required);
        refuse(
            set.method.is_some() && method.is_some_and(|method| method != policy.method),
            "authenticationMethod",
            METHOD,
        );
        refuse(
            set.required.is_some() && required.is_some_and(|required| required != policy.required),
            "authenticationRequired",
            REQUIRED_VARIABLE,
        );
        refuse(
            set.trusted_networks.is_some() && !same(&self.networks, &policy.trusted_networks()),
            "trustedNetworks",
            TRUSTED_NETWORKS,
        );
        refuse(
            set.allowed_hosts.is_some() && !same(&self.hosts, &policy.allowed_hosts),
            "allowedHosts",
            ALLOWED_HOSTS,
        );
        {
            let known = web.started.categories.lock().unwrap();
            if known.from_variable {
                let (folders, all) = (self.folders.take(), self.all_folders.take());
                let same = folders.is_none_or(|folders| {
                    let same = |(category, folder): &(String, String)| {
                        let mut known = known.shown();
                        known.any(|known| known.0.eq_ignore_ascii_case(category) && known.1 == folder)
                    };
                    folders.len() == known.folders.len() && folders.iter().all(same)
                });
                refuse(
                    !same || all.is_some_and(|all| all != known.all),
                    "categoryFolders",
                    CATEGORY_FOLDERS,
                );
            }
        }
        let shown = web.started.passive_dcc.lock().unwrap().shown.clone();
        self.passive.retain(|(at, value)| {
            let ((set, from_variable), passive) = (&shown[*at], &PASSIVE_DCC[*at]);
            refuse(*from_variable && value != set, passive.field, passive.variable);
            !from_variable
        });
        let ready = match self.get("ReadyPath") {
            Some(ready) => ready.to_string(),
            None => web.login.settings().text("ReadyPath").into(),
        };
        let settings = web.login.settings().clone();
        let data = Path::new(&settings.folder);
        let folders = self.folders.iter().flatten();
        let unsafe_folders = folders.filter_map(|(_, folder)| place_error(folder, &ready, ui, data));
        wrong.extend(unsafe_folders.map(|error| format!("categoryFolders: {error}")));
        let places = ["ReadyPath", "TempPath", "BackupFolder"];
        if self.folders.is_some() || places.iter().any(|name| self.get(name).is_some()) {
            let mut next = settings.clone();
            for name in places {
                if let Some(folder) = self.get(name) {
                    next.set(name, folder);
                }
            }
            let here = std::env::current_dir().unwrap_or_else(|_| "/".into());
            let ready = here.join(next.text("ReadyPath"));
            let categories = self.folders.iter().flatten();
            let categories = categories.map(|(_, folder)| ("categoryFolders", ready.join(folder)));
            let folders = [
                ("readyPath", ready.clone()),
                ("tempPath", here.join(next.text("TempPath"))),
            ];
            for (field, folder) in folders.into_iter().chain(categories) {
                // that has an error of its own
                if download_folder_error(&folder, &here, data).is_none()
                    && let Some(error) = backup_folder_error(&folder, &next)
                {
                    wrong.push(format!("{field} {error}"));
                }
            }
        }
        wrong
    }

    fn next_policy(&self, policy: &Policy) -> Option<Policy> {
        let changes =
            self.method.is_some() || self.required.is_some() || self.networks.is_some() || self.hosts.is_some();
        changes.then(|| {
            policy.changed(
                self.method,
                self.required,
                self.networks.as_deref(),
                self.hosts.as_deref(),
            )
        })
    }
}

fn category_folders(rows: Value, wrong: &mut Vec<String>) -> Option<Vec<(String, String)>> {
    let Some(rows) = rows.as_array().filter(|rows| rows.len() <= 100) else {
        wrong.push("categoryFolders must be a list of at most 100 {category, folder}".into());
        return None;
    };
    let before = wrong.len();
    let mut folders: Vec<(String, String)> = Vec::new();
    for row in rows {
        let (Some(name), Some(below)) = (row["category"].as_str(), row["folder"].as_str()) else {
            wrong.push("categoryFolders: each must be {category, folder}, both strings".into());
            continue;
        };
        let row = category(name).and_then(|category| Ok((category, folder(below)?)));
        match row {
            Ok((name, _)) if folders.iter().any(|known| known.0.eq_ignore_ascii_case(&name)) => {
                wrong.push(format!("categoryFolders: the category '{name}' is there twice"));
            }
            Ok(row) => folders.push(row),
            Err(error) => wrong.push(format!("categoryFolders: {error}")),
        }
    }
    (wrong.len() == before).then_some(folders)
}

/// None for a folder where the files of a category may go.
fn place_error(folder: &str, ready: &str, ui: &Path, data: &Path) -> Option<String> {
    let here = std::env::current_dir().unwrap_or_else(|_| "/".into());
    let place = Path::new(ready).join(folder);
    let error = match inside_the_ui(&place.to_string_lossy(), &here, ui) {
        true => Some(UI_FOLDER),
        false => download_folder_error(&place, &here, data),
    };
    error.map(|error| format!("the folder '{folder}' {error}"))
}

/// Who asks, for what the change means to them.
struct Asker {
    caller: Caller,
    peer: IpAddr,
    forwarded: String,
    host: String,
}

/// What could lock out who asks, or lets more people in.
fn warnings(now: &Policy, next: &Policy, asker: &Asker) -> Vec<String> {
    let mut warnings = Vec::new();
    let external = next.method == "External";
    let skipped = |policy: &Policy| policy.method != "External" && policy.required != "Enabled";
    if next.allowed_hosts != now.allowed_hosts && !next.allows_host(&asker.host) {
        let host = name_of(&asker.host).map_or(String::new(), |host| format!(" ({host})"));
        warnings.push(format!(
            "The host this page was opened under{host} is not in the new Allowed Hosts: XG will answer 400 to \
             everything under it, this page included. Only editing xg.config undoes it."
        ));
    }
    if next.method != now.method && external {
        warnings.push(
            "Authentication becomes External: XG asks nobody for a password. Only safe behind a proxy that does the \
             login, with XG reachable through that proxy only."
                .into(),
        );
    } else if next.method != now.method && next.method == "Basic" {
        warnings.push(
            "Authentication becomes Basic: the browser asks for the username and the web password in a window of its \
             own, and there is no logout."
                .into(),
        );
    }
    let local = next.required == "DisabledForLocalAddresses";
    if skipped(next) && next.required != now.required && (now.required == "Enabled" || local) {
        let shared = if next.trust_cgnat { ", or 100.64.0.0/10," } else { "" };
        warnings.push(match local {
            true => format!(
                "Authentication is no longer required from local addresses: anyone in 10.0.0.0/8, 172.16.0.0/12, \
                 192.168.0.0/16, 169.254.0.0/16 or a local IPv6 network{shared} uses XG without a password, and so \
                 does whoever a trusted proxy names as one."
            ),
            false => "Authentication is no longer required from this host itself: whatever runs on it uses XG without \
                      a password."
                .into(),
        });
    }
    if skipped(next) {
        let known = now.trusted_networks();
        let mut added = next.trusted_networks();
        added.retain(|network| !known.contains(network));
        if !added.is_empty() {
            warnings.push(format!(
                "XG believes X-Forwarded-For from {} too: whoever is there can name a local address and skip the \
                 login. Add only your reverse proxy.",
                added.join(", ")
            ));
        }
    }
    // a page that points its own name at XG
    let open = |policy: &Policy| skipped(policy) && policy.allows_any_host();
    if open(next) && !open(now) {
        let who = if local { "local addresses" } else { "this host itself" };
        warnings.push(format!(
            "Any host is allowed while the login is skipped for {who}: any site a browser on your network opens can \
             point a name of its own at XG and use it without a password (DNS rebinding). Set Allowed Hosts to the \
             names you open XG under."
        ));
    }
    let caller = next.caller(asker.peer, &asker.forwarded);
    if now.login_bypassed(&asker.caller) && !next.login_bypassed(&caller) {
        warnings.push(format!("Your address {} will need the web password.", caller.text));
    }
    warnings
}

fn certificate_warning(now: &str, next: &str) -> Option<&'static str> {
    let place = |mode| CERTIFICATES.iter().position(|known| *known == mode);
    if place(next) <= place(now) {
        return None;
    }
    Some(if next == "Disabled" {
        "Certificate Validation becomes Disabled: no certificate is checked, so anyone between XG and a search engine, an IRC \
         server on TLS, the IP lookup or a webhook can read and change what XG sends, the NickServ password and \
         webhook tokens included."
    } else {
        "Certificate Validation becomes Disabled for Local Addresses: certificates of servers that resolve to local \
         addresses only are no longer checked, so anyone on your network who poses as such a server, or makes a \
         server's name resolve to a local address, can read and change what XG sends it, the NickServ password and \
         webhook tokens included."
    })
}

pub async fn config(web: &Arc<Web>, call: &Call, mut body: Body) -> Answer {
    valid(&body)?;
    let password = body.text("password", MAX_PASSWORD);
    valid(&body)?;
    let asker = Asker {
        caller: call.caller.clone(),
        peer: call.caller.proxy.unwrap_or(call.caller.client),
        forwarded: texts(&call.headers, "x-forwarded-for").collect::<Vec<_>>().join(","),
        host: header(&call.headers, "host").into(),
    };
    let asker = Arc::new(asker);
    let try_it = |has_password| {
        let (web, asker, body) = (web.clone(), asker.clone(), body.clone());
        // a folder may be on a share that does not answer
        blocking(move || update(&web, &asker, body, has_password))
    };
    if let Some(done) = try_it(false).await?? {
        return Ok(done);
    }
    let needed = "The web password is needed to change who needs the login";
    let words = ["UpdateConfig", needed, "the settings stay"];
    if let Some(denied) = web.login.password_denied(&call.caller, password, words).await {
        return Err(Box::new(denied));
    }
    let done = try_it(true).await??;
    done.ok_or_else(|| Box::new(internal_error("the settings were not saved")))
}

/// None when it needs the web password first: nothing is changed then.
fn update(web: &Web, asker: &Asker, mut body: Body, has_password: bool) -> Result<Option<Response>, Box<Response>> {
    // one after the other, from the first check to the last effect
    let _one = web.started.changing.lock().unwrap();
    let ui = &web.folder;
    let data = web.login.settings().folder.clone();
    let mut update = Update::parse(&mut body, Path::new(&data), ui);
    valid(&body)?;
    let policy = web.login.policy();
    let refused = update.check(web, &policy, ui);
    if !refused.is_empty() {
        return Err(wrong(refused.join("; ")));
    }
    let next = update.next_policy(&policy);
    let asks_others = next.as_ref().is_some_and(|next| !next.asks_as(&policy));
    if asks_others && web.login.password_is_default() {
        let message = "Set a web password of your own first: until then, who needs the login stays as it is";
        return Err(wrong(message));
    }
    let needs_password = asks_others && !has_password;
    let mode = config::certificates(&web.login.settings());
    let certificates = update.certificates.filter(|next| *next != mode);
    let mut changes = next.as_ref().map_or(Vec::new(), |next| warnings(&policy, next, asker));
    changes.extend(
        certificates
            .and_then(|next| certificate_warning(mode, next))
            .map(Into::into),
    );
    if !changes.is_empty() && !update.confirm {
        let mut body = json!({
            "message": format!("Confirm these changes with confirm: true: {}", changes.join(" ")),
            "confirmationRequired": true,
            "changes": changes,
        });
        if needs_password {
            body["passwordRequired"] = true.into();
        }
        return Err(Box::new(answer(StatusCode::BAD_REQUEST, &body)));
    }
    if needs_password {
        return Ok(None);
    }

    for folder in [update.get("ReadyPath"), update.get("TempPath")].into_iter().flatten() {
        if let Err(error) = std::fs::create_dir_all(folder) {
            let message = format!("ApplyTo() cant create {folder}: {error}");
            log(Level::Error, "ConfigUpdate", &message);
        }
    }
    let folders = |settings: &crate::settings::Settings| {
        ["ReadyPath", "CategoryFolders"].map(|name| settings.text(name).to_string())
    };
    let before = folders(&web.login.settings());
    web.login
        .change_settings(|settings| {
            for (name, value) in &update.settings {
                settings.set(name, value);
            }
            if let Some(mode) = update.certificates {
                settings.set("CertificateValidation", mode);
            }
            if let Some(rows) = &update.folders {
                let rows = rows.iter();
                let rows = rows.map(|(category, folder)| json!({ "Category": category, "Folder": folder }));
                settings.set("CategoryFolders", json_text(&rows.collect::<Vec<_>>()));
            }
            if let Some(all) = update.all_folders {
                settings.set("AllCategoryFolders", if all { "True" } else { "False" });
            }
            for (at, value) in &update.passive {
                settings.set(PASSIVE_DCC[*at].setting, value);
            }
            if let Some(next) = &next {
                next.write_to(settings, &web.started.security);
            }
        })
        .map_err(|error| Box::new(internal_error(&error)))?;
    let settings = web.login.settings().clone();
    web.app.settings_changed(&settings);
    if update.get("LogLevel").or(update.get("LogSizeLimit")).is_some() {
        let level = level_of_variable(&variable).or(one_of(&LEVELS, settings.text("LogLevel")));
        let limits = ["LogSizeLimit", "LogRotate"].map(|name| settings.number(name));
        match crate::log::set(level, limits[0], limits[1]) {
            Ok(true) => log(
                Level::Info,
                "FileLogging",
                &format!("Apply() log level {}", crate::log::level()),
            ),
            Ok(false) => {}
            Err(error) => log(
                Level::Error,
                "FileLogging",
                &format!("Apply() can not write the log files: {error}"),
            ),
        }
    }
    if !update.passive.is_empty() {
        let passive_dcc = passive_dcc(&settings, &variable);
        *web.started.passive_dcc.lock().unwrap() = passive_dcc.clone();
        crate::downloads::passive::change(&web.app, passive_dcc);
    }
    let (folders_changed, ready) = (before != folders(&settings), settings.text("ReadyPath"));
    let categories = {
        let mut categories = web.started.categories.lock().unwrap();
        if let Some(folders) = update.folders {
            categories.folders = folders;
        }
        categories.all = update.all_folders.unwrap_or(categories.all);
        // from the next job on
        web.app.model.lock().unwrap().jobs.folders.categories = categories.clone();
        // those of the variable are not made
        let made = folders_changed && !categories.from_variable;
        if made { categories.folders.clone() } else { Vec::new() }
    };
    // the *arr apps look for them before the first download
    for (category, folder) in categories {
        if place_error(&folder, ready, ui, Path::new(&data)).is_none()
            && let Err(error) = std::fs::create_dir_all(Path::new(ready).join(folder))
        {
            let message = format!("ApplyDownloads() can not create the folder of {category}: {error}");
            log(Level::Error, "ApiV1Module", &message);
        }
    }
    let by = &asker.caller.text;
    let warn = |message: String| log(Level::Warn, "ApiV1Module", &message);
    if let Some(mode) = certificates {
        let label = match mode {
            "DisabledForLocalAddresses" => "Disabled for Local Addresses",
            mode => mode,
        };
        warn(format!("UpdateConfig() {by} changed Certificate Validation to {label}"));
    }
    if let Some(next) = next {
        let networks = next.trusted_networks();
        warn(format!(
            "UpdateConfig() {by} changed the security settings: authentication {}, required {}, trusted networks {}, \
             allowed hosts {}",
            next.method,
            next.required,
            if networks.is_empty() {
                "none".into()
            } else {
                networks.join(",")
            },
            if next.allows_any_host() {
                "any".into()
            } else {
                next.allowed_hosts.join(",")
            },
        ));
        web.login.set_policy(next);
    } else if certificates.is_none() {
        log_info("UpdateConfig() saved the settings");
    }
    Ok(Some(config::config(web, &asker.caller)))
}

/// What XG runs after a download: only with the web password.
pub async fn file_handlers(web: &Arc<Web>, call: &Call, mut body: Body) -> Answer {
    valid(&body)?;
    let handlers = handlers(&mut body);
    let password = body.text("password", MAX_PASSWORD);
    valid(&body)?;
    let needed = "The web password is needed to change the file handlers";
    let words = ["UpdateFileHandlers", needed, "the file handlers stay"];
    if let Some(denied) = web.login.password_denied(&call.caller, password, words).await {
        return Err(Box::new(denied));
    }
    let (web, caller) = (web.clone(), call.caller.clone());
    let saved = blocking(move || {
        // many patterns take a while
        for (at, handler) in handlers.iter().enumerate() {
            if let Err(error) = pattern(handler["Regex"].as_str().unwrap_or_default()) {
                body.wrong.push(format!("fileHandlers[{at}].regex {error}"));
            }
        }
        valid(&body)?;
        let text = json_text(&handlers);
        let _one = web.started.changing.lock().unwrap();
        let saved = web.login.change_settings(|settings| settings.set("FileHandlers", text));
        saved.map_err(|error| Box::new(internal_error(&error)))?;
        let settings = web.login.settings().clone();
        web.app.settings_changed(&settings);
        let message = format!(
            "UpdateFileHandlers() {} saved {} file handlers",
            caller.text,
            handlers.len()
        );
        log(Level::Warn, "ApiV1Module", &message);
        Ok(config::config(&web, &caller))
    });
    saved.await?
}

/// The pattern of a file handler, which takes names in any case of letters, or what is wrong with it.
fn pattern(text: &str) -> Result<Regex, &'static str> {
    /// of the compiled pattern, in bytes
    const MAX: usize = 1 << 20;
    if means_something_else(text) {
        return Err("has a '[', '&&', '--' or '~~' inside of [ ], or a '{,': put a \\ before it");
    }
    let regex = RegexBuilder::new(&format!("(?i){text}"))
        .delegate_size_limit(MAX)
        .build();
    regex.map_err(|_| "is not a valid regular expression, or too large")
}

/// Whether the pattern may mean something else to who wrote it for another kind of expression: `[a-z-[aeiou]]`, `[[:alpha:]]`, `[a&&b]`, `a{,3}`.
fn means_something_else(pattern: &str) -> bool {
    let mut rest = pattern;
    let mut inside = false;
    while let Some(c) = rest.chars().next() {
        let after = &rest[c.len_utf8()..];
        rest = match (inside, c) {
            (_, '\\') => after
                .get(after.chars().next().map_or(0, char::len_utf8)..)
                .unwrap_or_default(),
            (false, '[') => {
                inside = true;
                let after = after.strip_prefix('^').unwrap_or(after);
                // the first one is a sign as any other
                after.strip_prefix(']').unwrap_or(after)
            }
            (true, ']') => {
                inside = false;
                after
            }
            (true, '[') => return true,
            (true, '&' | '-' | '~') if after.starts_with(c) => return true,
            (false, '{') if after.trim_start().starts_with(',') => return true,
            _ => after,
        };
    }
    false
}

/// As xg.config has them; their patterns are not checked yet.
fn handlers(body: &mut Body) -> Vec<Value> {
    const MAX: usize = 50;
    let Some(Value::Array(items)) = body.field("fileHandlers") else {
        body.wrong.push("fileHandlers is required, a list".into());
        return Vec::new();
    };
    if items.len() > MAX {
        body.wrong.push(format!("fileHandlers must be at most {MAX}"));
        return Vec::new();
    }
    let mut handlers = Vec::new();
    for (at, item) in items.into_iter().enumerate() {
        let name = format!("fileHandlers[{at}]");
        let Value::Object(item) = item else {
            body.wrong.push(format!("{name} must be an object"));
            continue;
        };
        let mut item = Body::of(item);
        let [regex] = required(&mut item, &name, [("regex", TEXT)]);
        let process = match item.field("process") {
            Some(process) => command(process, &name, &format!("{name}.process"), 1, &mut item.wrong),
            None => {
                item.wrong
                    .push(format!("{name}.process is required: a handler needs a command"));
                Value::Null
            }
        };
        body.wrong.append(&mut item.wrong);
        handlers.push(json!({ "Regex": regex, "Process": process }));
    }
    handlers
}

/// Texts that must not be blank; what is no text has its error already.
fn required<const N: usize>(body: &mut Body, name: &str, fields: [(&str, usize); N]) -> [String; N] {
    let texts = fields.map(|(field, length)| (field, body.has(field), body.text(field, length)));
    texts.map(|(field, has, text)| {
        let blank = text.as_ref().is_none_or(|text| text.trim().is_empty());
        if blank && has == text.is_some() {
            body.wrong.push(format!("{name}.{field} is required"));
        }
        text.unwrap_or_default()
    })
}

/// A command and those after it.
fn command(item: Value, handler: &str, name: &str, count: usize, wrong: &mut Vec<String>) -> Value {
    const MAX: usize = 20;
    let Value::Object(item) = item else {
        wrong.push(format!("{name} must be an object"));
        return Value::Null;
    };
    if count > MAX {
        wrong.push(format!("{handler} must have at most {MAX} commands"));
        return Value::Null;
    }
    let mut item = Body::of(item);
    let [command_line, arguments] = required(&mut item, name, [("command", TEXT), ("arguments", 4096)]);
    let next = item.field("next");
    wrong.append(&mut item.wrong);
    let next = next.map_or(Value::Null, |next| {
        command(next, handler, &format!("{name}.next"), count + 1, wrong)
    });
    json!({ "Command": command_line.trim(), "Arguments": arguments.trim(), "Next": next })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::environment::Security;

    // the security settings; the other ones are in tools/lab/check-writes.py

    fn policy(method: &str, required: &str, trusted: &str, hosts: &str, cgnat: &str) -> Policy {
        let mut settings = Settings::load("/nonexistent/");
        for (name, value) in [
            ("AuthenticationMethod", method),
            ("AuthenticationRequired", required),
            ("TrustedNetworks", trusted),
            ("AllowedHosts", hosts),
            ("TrustCgnatIpAddresses", cgnat),
        ] {
            settings.set(name, value);
        }
        Policy::new(&settings, &Security::default())
    }

    #[test]
    fn patterns_of_file_handlers() {
        for right in [
            r".*\.rar$",
            r"[]a]+",
            r"[^]a]",
            r"[a\[b]",
            r"\[[a-z-]+\]",
            r"a{2,3}",
            r"a\{,3}",
            r"[{,}]",
            r"[-a]--&&",
            r"(?<=x)y",
            "é\\é",
            r"[\w-]+",
        ] {
            assert!(pattern(right).is_ok(), "{right}");
        }
        for other in [
            r"[a-z-[aeiou]]+$",
            r"[[:alpha:]]",
            r"a{,3}",
            r"(?x)a{ ,3}",
            r"[]a[]",
            r"[a&&b]",
            r"[+--]",
            r"[a~~b]",
            r"\\[a[b]]",
        ] {
            assert!(pattern(other).is_err_and(|error| error.starts_with("has a")), "{other}");
        }
        for wrong in ["(", "a\\", r"(\w{900}){900}"] {
            assert!(
                pattern(wrong).is_err_and(|error| error.starts_with("is not")),
                "{wrong}"
            );
        }
        assert!(pattern(r"\.RAR$").unwrap().is_match("x.rar").unwrap());
    }

    #[test]
    fn what_must_be_confirmed() {
        const LOCAL: &str = "DisabledForLocalAddresses";
        const HERE: &str = "DisabledForLocalhost";
        let forms = |required, trusted, hosts| policy("Forms", required, trusted, hosts, "False");
        let usual = || forms("Enabled", "", "xg");
        let local = || forms(LOCAL, "", "xg");
        let proxied = "172.18.0.0/16,203.0.113.0/24";
        let rebinding = "DNS rebinding";
        for (now, next, peer, host, said) in [
            (usual(), usual(), "192.168.1.5", "xg:5556", &[][..]),
            (
                usual(),
                forms("Enabled", "", "xg,localhost"),
                "192.168.1.5",
                "xg:5556",
                &[],
            ),
            (
                usual(),
                forms("Enabled", "172.18.0.0/16", "xg"),
                "192.168.1.5",
                "xg:5556",
                &[],
            ),
            (
                policy("Basic", "Enabled", "", "xg", ""),
                usual(),
                "192.168.1.5",
                "xg",
                &[],
            ),
            (local(), forms(HERE, "", "xg"), "127.0.0.1", "xg", &[]),
            // the host of the page
            (
                usual(),
                forms("Enabled", "", "xg.example.com"),
                "192.168.1.5",
                "xg:5556",
                &["(xg) is not in the new Allowed Hosts"],
            ),
            (
                forms("Enabled", "", "other"),
                forms("Enabled", "", "other"),
                "192.168.1.5",
                "xg:5556",
                &[],
            ),
            (
                usual(),
                forms("Enabled", "", "*.example.com"),
                "192.168.1.5",
                "xg.example.com",
                &[],
            ),
            (usual(), forms("Enabled", "", "*"), "192.168.1.5", "anything", &[]),
            // no login page
            (
                usual(),
                policy("Basic", "Enabled", "", "xg", ""),
                "192.168.1.5",
                "xg",
                &["becomes Basic"],
            ),
            (
                usual(),
                policy("External", "Enabled", "", "xg", ""),
                "192.168.1.5",
                "xg",
                &["becomes External"],
            ),
            // no login from some addresses
            (
                usual(),
                local(),
                "192.168.1.5",
                "xg",
                &["no longer required from local addresses"],
            ),
            (
                usual(),
                policy("Forms", LOCAL, "", "xg", "True"),
                "192.168.1.5",
                "xg",
                &["100.64.0.0/10"],
            ),
            (
                usual(),
                forms(HERE, "", "xg"),
                "127.0.0.1",
                "xg",
                &["no longer required from this host itself"],
            ),
            (
                forms(HERE, "", "xg"),
                local(),
                "127.0.0.1",
                "xg",
                &["no longer required from local addresses"],
            ),
            // and under any name
            (
                forms("Enabled", "", ""),
                forms(LOCAL, "", ""),
                "192.168.1.5",
                "xg",
                &["no longer required", "the login is skipped for local addresses"],
            ),
            (
                forms("Enabled", "", ""),
                forms(HERE, "", ""),
                "127.0.0.1",
                "xg",
                &["no longer required", "the login is skipped for this host itself"],
            ),
            (local(), forms(LOCAL, "", ""), "192.168.1.5", "xg", &[rebinding]),
            (local(), forms(LOCAL, "", "xg,*"), "192.168.1.5", "xg", &[rebinding]),
            (forms(LOCAL, "", ""), forms(LOCAL, "", ""), "192.168.1.5", "xg", &[]),
            (
                forms("Enabled", "", ""),
                policy("External", LOCAL, "", "", ""),
                "192.168.1.5",
                "xg",
                &["becomes External"],
            ),
            // proxies
            (
                local(),
                forms(LOCAL, proxied, "xg"),
                "192.168.1.5",
                "xg",
                &["X-Forwarded-For from 172.18.0.0/16, 203.0.113.0/24 too"],
            ),
            (
                forms(LOCAL, proxied, "xg"),
                forms(LOCAL, "172.18.0.0/16", "xg"),
                "192.168.1.5",
                "xg",
                &[],
            ),
            // who asks
            (
                local(),
                usual(),
                "192.168.1.5",
                "xg",
                &["192.168.1.5 will need the web password"],
            ),
            (
                forms(LOCAL, "172.18.0.0/16", "xg"),
                local(),
                "172.18.0.2",
                "xg",
                &["will need the web password"],
            ),
        ] {
            let peer = peer.parse().unwrap();
            let forwarded = if peer == IpAddr::from([172, 18, 0, 2]) {
                "192.168.1.9"
            } else {
                ""
            };
            let asker = Asker {
                caller: now.caller(peer, forwarded),
                peer,
                forwarded: forwarded.into(),
                host: host.into(),
            };
            let warnings = warnings(&now, &next, &asker);
            let expected = warnings.len() == said.len();
            let all = warnings.iter().zip(said).all(|(warning, said)| warning.contains(said));
            assert!(expected && all, "{warnings:?}, not {said:?}");
        }
    }

    #[test]
    fn fewer_checks_of_certificates_are_confirmed() {
        let [all, not_local, none] = CERTIFICATES;
        for (now, next, says) in [
            (all, not_local, Some("only are no longer checked")),
            (all, none, Some("no certificate is checked")),
            (not_local, none, Some("no certificate is checked")),
            (none, not_local, None),
            (not_local, all, None),
            (none, none, None),
        ] {
            let warning = certificate_warning(now, next);
            assert_eq!(warning.is_some(), says.is_some(), "{now} {next}");
            assert!(warning.unwrap_or_default().contains(says.unwrap_or_default()));
        }
    }

    #[test]
    fn who_needs_the_login() {
        let now = policy("Forms", "Enabled", "172.18.0.0/16,10.0.0.0/8", "xg", "");
        for (method, required, trusted, is_same) in [
            ("Forms", "Enabled", "10.0.0.0/8,172.18.0.0/16", true),
            ("External", "Enabled", "172.18.0.0/16,10.0.0.0/8", false),
            ("Forms", "DisabledForLocalhost", "172.18.0.0/16,10.0.0.0/8", false),
            ("Forms", "Enabled", "172.18.0.0/16", false),
            ("Forms", "Enabled", "172.18.0.0/16,10.0.0.0/8,10.1.0.0/16", false),
        ] {
            // another name for XG is no matter of the login
            let next = policy(method, required, trusted, "other", "");
            assert_eq!(next.asks_as(&now), is_same, "{method} {required} {trusted}");
        }
    }

    #[test]
    fn folders_for_downloads() {
        let base = std::env::temp_dir().join(format!("xg-own-{}", uuid::Uuid::new_v4()));
        let data = base.join("up/data");
        std::fs::create_dir_all(data.join("Backups/manual")).unwrap();
        std::fs::create_dir_all(base.join("elsewhere")).unwrap();
        for (link, to) in [
            ("home", "up/data"),
            ("a", "b"),
            ("b", "a"),
            ("up/data/logs", "../../elsewhere"),
        ] {
            std::os::unix::fs::symlink(to, base.join(link)).unwrap();
        }
        let is_wrong = |path: &str| download_folder_error(Path::new(path), &base, &data).is_some();
        for path in [
            "up/data",
            "up/data/",
            "UP/Data",
            "up",
            ".",
            "/",
            "home",
            "home/Backups",
            "up/data/dl/..",
            "up/data/backups/new",
            "up/data/networks",
            "up/data/logs/x",
            "up/data/xg.config.tmp",
            "up/data/Restore.signed",
            "home/restore.tmp/x",
            "up/data/xgobjects.sqlite-wal",
            "elsewhere",
            "a",
        ] {
            assert!(is_wrong(path), "{path}");
        }
        for path in [
            "up/data/dl/",
            "home/tmp",
            "up/data2",
            "up/dl",
            "dl",
            "/dl",
            "up/data/dl/Backups",
            "up/data/dl/xg.config",
            "up/data/xg",
            "up/xg.data",
        ] {
            assert!(!is_wrong(path), "{path}");
        }
        // a link in the Download Folder is as good as the folder it leads to
        std::fs::create_dir(base.join("dl")).unwrap();
        std::os::unix::fs::symlink("../up/data", base.join("dl/tv")).unwrap();
        let ready = base.join("dl");
        let place = |folder| place_error(folder, &ready.to_string_lossy(), &base.join("ui"), &data);
        assert!(place("tv").is_some() && place("tv/logs").is_some());
        assert_eq!(place("movies"), None);
        // backups go to two folders in the Backup Folder, and downloads may be beside them
        let mut settings = Settings::load(&format!("{}/", data.display()));
        settings.set("BackupFolder", base.display().to_string());
        for (path, is_wrong) in [
            ("complete", false),
            ("", false),
            ("manual", true),
            ("up/../Scheduled/x", true),
            ("manual2", false),
        ] {
            let error = backup_folder_error(&base.join(path), &settings);
            assert_eq!(error.is_some(), is_wrong, "{path}");
        }
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn folders_of_the_interface() {
        let folder = std::env::temp_dir().join(format!("xg-ui-{}", uuid::Uuid::new_v4()));
        let ui = folder.join("ui");
        std::fs::create_dir_all(ui.join("assets")).unwrap();
        for (link, to) in [("link", "ui"), ("a", "b"), ("b", "a"), ("up", "../../../../../../..")] {
            std::os::unix::fs::symlink(to, folder.join(link)).unwrap();
        }
        let inside = |path: &str| inside_the_ui(path, &folder, &ui);
        for path in [
            "ui",
            "ui/",
            "UI/new",
            "./ui/assets",
            "link",
            "link/new/one",
            "x/../y",
            "..",
            "a/x",
        ] {
            assert!(inside(path), "{path}");
        }
        for path in ["ui2", "new/ui", "assets", ".", "/dl", "up/etc"] {
            assert!(!inside(path), "{path}");
        }
        std::fs::remove_dir_all(folder).unwrap();
    }
}
