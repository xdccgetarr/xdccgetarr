//! The environment variables that go over a setting of xg.config, and what the start logs of both.
//! A wrong value is logged and changes nothing; none is ever written to the file.

use std::fmt::Display;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;
use unicode_normalization::UnicodeNormalization;

use crate::log::{Level, log};
use crate::settings::{Settings, flag};

/// The value of a variable: `variable` below, or what a test sets.
pub type Get<'a> = &'a dyn Fn(&str) -> Option<String>;

pub fn variable(name: &str) -> Option<String> {
    std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
}

const LISTS: [char; 6] = [',', ';', ' ', '\t', '\r', '\n'];

fn list(text: &str) -> impl Iterator<Item = &str> {
    text.split(LISTS).filter(|entry| !entry.is_empty())
}

/// The name that is `text` in any case.
pub fn one_of(names: &[&'static str], text: &str) -> Option<&'static str> {
    names
        .iter()
        .find(|name| name.eq_ignore_ascii_case(text.trim()))
        .copied()
}

pub const LEVELS: [&str; 3] = ["info", "debug", "trace"];

pub const LOG_LEVEL: &str = "XG__LOG__LEVEL";

/// That of the variable, none for a wrong one.
pub fn level_of_variable(get: Get) -> Option<&'static str> {
    one_of(&LEVELS, &get(LOG_LEVEL)?)
}

/// info, debug or trace; none when nobody chose one.
pub fn log_level(settings: &Settings, get: Get) -> Option<&'static str> {
    if let Some(value) = get(LOG_LEVEL) {
        if let Some(level) = one_of(&LEVELS, &value) {
            return Some(level);
        }
        let message = format!("Main() {LOG_LEVEL} '{value}' is not one of info, debug, trace: using the setting");
        log(Level::Error, "Programm", &message);
    }
    one_of(&LEVELS, settings.text("LogLevel"))
}

pub const CERTIFICATES: [&str; 3] = ["Enabled", "DisabledForLocalAddresses", "Disabled"];

/// None for what is none of the three.
pub fn certificate_mode(settings: &Settings) -> Option<&'static str> {
    one_of(&CERTIFICATES, settings.text("CertificateValidation"))
}

/// It has no variable.
pub fn certificate_validation(settings: &Settings) {
    let mode = certificate_mode(settings).unwrap_or_else(|| {
        let value = settings.text("CertificateValidation");
        let message = format!(
            "Load() CertificateValidation '{value}' is not Enabled, DisabledForLocalAddresses or Disabled: Enabled"
        );
        log(Level::Error, "CertificateValidation", &message);
        "Enabled"
    });
    let effect = match mode {
        "Disabled" => "Disabled (Settings › General › Security): no certificate is checked",
        "DisabledForLocalAddresses" => {
            "Disabled for Local Addresses (Settings › General › Security): certificates of servers on local addresses are not checked"
        }
        _ => return,
    };
    log(
        Level::Warn,
        "CertificateValidation",
        &format!("Load() Certificate Validation is {effect}"),
    );
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct PassiveDcc {
    /// the port XG listens on, and the one the bot is told
    pub ports: Vec<(u16, u16)>,
    pub ports_file: Option<String>,
    /// none: it is looked up at `address_url`
    pub address: Option<Ipv4Addr>,
    pub address_url: Option<String>,
    /// the four as the interface shows them, and whether a variable sets each: a wrong setting too
    pub shown: [(String, bool); 4],
}

/// A setting of the passive DCC, as `/api/v1/config` has it.
pub struct Passive {
    pub field: &'static str,
    pub variable: &'static str,
    pub setting: &'static str,
    /// what is wrong with a value
    pub check: fn(&str) -> Option<String>,
}

/// In the order of `PassiveDcc::shown`.
pub const PASSIVE_DCC: [Passive; 4] = [
    Passive {
        field: "passiveDccPorts",
        variable: "XG_PASSIVE_DCC_PORTS",
        setting: "PassiveDccPorts",
        check: |text| ports(text).err(),
    },
    Passive {
        field: "passiveDccPortsFile",
        variable: "XG_PASSIVE_DCC_PORTS_FILE",
        setting: "PassiveDccPortsFile",
        check: |text| ports_file(text).err(),
    },
    Passive {
        field: "passiveDccAddress",
        variable: "XG_PASSIVE_DCC_IP",
        setting: "PassiveDccAddress",
        check: |text| public_address(text).err(),
    },
    Passive {
        field: "passiveDccAddressUrl",
        variable: "XG_PASSIVE_DCC_IP_URL",
        setting: "PassiveDccAddressUrl",
        check: |text| address_url(text).err(),
    },
];

pub fn passive_dcc(settings: &Settings, get: Get) -> PassiveDcc {
    fn effective<T>(
        (settings, get): (&Settings, Get),
        Passive { variable, setting, .. }: &Passive,
        parse: fn(&str) -> Result<T, String>,
    ) -> (Option<T>, (String, bool)) {
        let valid = |name: &str, value: String| {
            let value = value.trim();
            if value.is_empty() {
                return None;
            }
            parse(value)
                .map_err(|error| {
                    log(
                        Level::Error,
                        "PassiveDcc",
                        &format!("Load() {name} is ignored: {error}"),
                    )
                })
                .ok()
        };
        let value = get(variable).unwrap_or_default();
        if let Some(parsed) = valid(variable, value.clone()) {
            return (Some(parsed), (value.trim().into(), true));
        }
        let saved = settings.text(setting).to_string();
        (valid(setting, saved.clone()), (saved, false))
    }
    let from = (settings, get);
    let [the_ports, the_file, the_address, the_url] = &PASSIVE_DCC;
    let (ports, ports_shown) = effective(from, the_ports, ports);
    let (ports_file, file_shown) = effective(from, the_file, ports_file);
    let (address, address_shown) = effective(from, the_address, public_address);
    let (address_url, url_shown) = effective(from, the_url, address_url);
    let dcc = PassiveDcc {
        ports: ports.unwrap_or_default(),
        ports_file,
        address,
        address_url,
        shown: [ports_shown, file_shown, address_shown, url_shown],
    };
    if !dcc.ports.is_empty() || dcc.ports_file.is_some() {
        let ports = match &dcc.ports_file {
            Some(file) => format!("from {file}"),
            None => joined(
                ", ",
                dcc.ports.iter().map(|&(listen, public)| {
                    if listen == public {
                        listen.to_string()
                    } else {
                        format!("{listen} (public {public})")
                    }
                }),
            ),
        };
        let address = dcc
            .address
            .map_or("detected automatically".into(), |address| address.to_string());
        let message = format!("Configure() passive DCC on ports {ports}, public address {address}");
        log(Level::Info, "PassiveDcc", &message);
    }
    dcc
}

/// `50000-50004`, `50000:61234` and lists of both.
pub fn ports(text: &str) -> Result<Vec<(u16, u16)>, String> {
    let port = |text: &str| match text.trim().parse::<i32>() {
        Ok(port @ 1..=65535) => Ok(port as u16),
        _ => Err(format!("Invalid passive DCC port: {text}")),
    };
    let mut ports: Vec<(u16, u16)> = Vec::new();
    for part in list(text) {
        let found = if part.contains(':') {
            let (listen, public) = part
                .split_once(':')
                .filter(|(_, public)| !public.contains(':'))
                .ok_or_else(|| format!("Invalid passive DCC port: {part}"))?;
            vec![(port(listen)?, port(public)?)]
        } else if let Some((first, last)) = part.split_once('-') {
            let wrong = || format!("Invalid passive DCC port range: {part}");
            if last.contains('-') {
                return Err(wrong());
            }
            let (first, last) = (port(first)?, port(last)?);
            if last < first || last - first > 1000 {
                return Err(wrong());
            }
            (first..=last).map(|port| (port, port)).collect()
        } else {
            vec![(port(part)?, port(part)?)]
        };
        for mapping in found {
            if !ports.iter().any(|(listen, _)| *listen == mapping.0) {
                ports.push(mapping);
            }
        }
    }
    Ok(ports)
}

fn ports_file(file: &str) -> Result<String, String> {
    match file.contains(char::is_control) {
        true => Err("The ports file must not hold control characters".into()),
        false => Ok(file.into()),
    }
}

fn public_address(address: &str) -> Result<Ipv4Addr, String> {
    let wrong = |_| format!("The public address must be an IPv4 address of four dotted numbers: {address}");
    address.parse().map_err(wrong)
}

fn address_url(url: &str) -> Result<String, String> {
    let rest = url
        .split_once("://")
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        .map_or("", |(_, rest)| rest);
    let server = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = server.rsplit('@').next().unwrap_or("");
    let (host, port) = match host.rsplit_once(':') {
        Some((host, port)) if !port.ends_with(']') => (host, port),
        _ => (host, ""),
    };
    let is_port = port.bytes().all(|digit| digit.is_ascii_digit()) && (port.is_empty() || port.parse::<u16>().is_ok());
    let is_host = match host.strip_prefix('[').and_then(|host| host.strip_suffix(']')) {
        Some(address) => address.parse::<Ipv6Addr>().is_ok(),
        None => {
            let host = host.strip_suffix('.').unwrap_or(host);
            let is_letter = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
            host.split('.')
                .all(|label| !label.is_empty() && label.chars().all(is_letter))
        }
    };
    if !is_port || !is_host {
        return Err("The address service must be an http or https URL".into());
    }
    if server.contains('@') {
        return Err("The address service must not hold a user name or password".into());
    }
    Ok(url.into())
}

/// The categories of the *arr apps that have a folder of their own.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Categories {
    /// every category, not only those below
    pub all: bool,
    /// a category and its folder below the download folder, empty for one named as the app writes it
    pub folders: Vec<(String, String)>,
    pub from_variable: bool,
}

impl Categories {
    /// As the interface has them: each with a folder.
    pub fn shown(&self) -> impl Iterator<Item = (&str, &str)> {
        let folders = self.folders.iter();
        folders.map(|(category, folder)| (&**category, if folder.is_empty() { &**category } else { &**folder }))
    }

    pub fn folder<'a>(&'a self, of: &'a str) -> Option<&'a str> {
        let of = of.trim();
        category(of).ok()?;
        match self.folders.iter().find(|(known, _)| known.eq_ignore_ascii_case(of)) {
            Some((_, folder)) if !folder.is_empty() => Some(folder),
            Some(_) => Some(of),
            None => self.all.then_some(of),
        }
    }
}

pub const CATEGORY_FOLDERS: &str = "XG_CATEGORY_FOLDERS";

pub fn category_folders(settings: &Settings, get: Get) -> Categories {
    const NAME: &str = CATEGORY_FOLDERS;
    let value = get(NAME).unwrap_or_default();
    if let Some(mut folders) = categories(NAME, &value) {
        if folders.all {
            category_log("FromVariable() downloads go into a folder per category");
        } else if !is_none(&value) {
            let names = joined(", ", folders.folders.iter().map(|folder| &folder.0));
            category_log(&format!(
                "FromVariable() downloads of {names} go into a folder per category"
            ));
        }
        folders.from_variable = true;
        return folders;
    }

    #[derive(Deserialize)]
    struct Row {
        #[serde(alias = "Category")]
        category: Option<String>,
        #[serde(alias = "Folder")]
        folder: Option<String>,
    }
    let wrong = |error: &str| {
        log(
            Level::Error,
            "CategoryFolders",
            &format!("FromSettings() CategoryFolders{error}"),
        )
    };
    let rows = match settings.text("CategoryFolders").trim() {
        "" => "[]",
        rows => rows,
    };
    let rows: Option<Vec<Option<Row>>> = serde_json::from_str(rows).unwrap_or_else(|error| {
        wrong(&format!(" is no list of category folders: {error}"));
        None
    });
    let mut folders = Categories {
        all: settings.flag("AllCategoryFolders"),
        ..Categories::default()
    };
    for row in rows.unwrap_or_default() {
        let checked = row.ok_or_else(|| "an empty row".to_string()).and_then(|row| {
            let category = category(row.category.as_deref().unwrap_or(""))?;
            Ok((category, folder(row.folder.as_deref().unwrap_or(""))?))
        });
        match checked {
            Ok((category, folder)) => add_category(&mut folders.folders, category, folder),
            Err(error) => wrong(&format!(": {error} is left out")),
        }
    }
    let rows = joined(
        ", ",
        folders
            .folders
            .iter()
            .map(|(category, folder)| format!("{category} into /{folder}")),
    );
    category_log(&match (rows.as_str(), folders.all) {
        ("", true) => "FromSettings() downloads of every category go into a folder named after it".into(),
        ("", false) => "FromSettings() no category folders: downloads go into the Download Folder".into(),
        (_, true) => format!("FromSettings() downloads of {rows}, every other category into a folder named after it"),
        (_, false) => format!("FromSettings() downloads of {rows}"),
    });
    folders
}

fn category_log(message: &str) {
    log(Level::Info, "CategoryFolders", message);
}

/// The categories where each download gets a folder of its own; music without the variable.
pub fn job_folders(get: Get) -> Categories {
    const NAME: &str = "XG_JOB_FOLDER_CATEGORIES";
    let folders = categories(NAME, &get(NAME).unwrap_or_else(|| "music".into())).unwrap_or_default();
    let names = joined(", ", folders.folders.iter().map(|folder| &folder.0));
    let message = match (folders.all, names.as_str()) {
        (true, _) => "the finished file of every job goes into a folder of its own".into(),
        (_, "") => "no job folders: the finished files of every category go into its folder".into(),
        _ => format!("the finished file of a job of {names} goes into a folder of its own"),
    };
    log(Level::Info, "JobFolders", &format!("FromVariable() {message}"));
    folders
}

fn is_none(value: &str) -> bool {
    value.trim() == "0" || value.trim().eq_ignore_ascii_case("false")
}

/// `all` or a list, `false` for none; nothing for an empty value.
fn categories(name: &str, value: &str) -> Option<Categories> {
    let value = value.trim();
    let mut categories = Categories::default();
    if value.is_empty() {
        return None;
    }
    if is_none(value) {
        return Some(categories);
    }
    if value == "1" || one_of(&["true", "all"], value).is_some() {
        categories.all = true;
        return Some(categories);
    }
    for entry in list(value) {
        match category(entry) {
            Ok(category) => add_category(&mut categories.folders, category, String::new()),
            Err(error) => log(
                Level::Error,
                "CategoryFolders",
                &format!("FromVariable() {name}: {error}"),
            ),
        }
    }
    Some(categories)
}

fn add_category(folders: &mut Vec<(String, String)>, category: String, folder: String) {
    if !folders.iter().any(|(known, _)| known.eq_ignore_ascii_case(&category)) {
        folders.push((category, folder));
    }
}

pub fn category(text: &str) -> Result<String, String> {
    let category = text.trim();
    if category.is_empty() || category == "*" {
        return Err("a category must not be empty or *".into());
    }
    let plain = |c: char| c.is_ascii_alphanumeric() || " _.-".contains(c);
    if category.len() > 64 || category.starts_with('.') || !category.chars().all(plain) {
        return Err(format!(
            "the category '{category}' must be a plain name of at most 64 letters, digits, spaces, '.', '_' or '-', not starting with '.'"
        ));
    }
    Ok(category.into())
}

pub fn folder(text: &str) -> Result<String, String> {
    let folder = text.trim();
    if folder.is_empty() {
        return Err("a folder must not be empty".into());
    }
    if folder.encode_utf16().count() > 255 || INVISIBLE.is_match(folder) {
        return Err(format!(
            "the folder '{folder}' must be at most 255 characters, without control or format characters"
        ));
    }
    if folder.starts_with(['/', '~']) || folder.split('/').any(|part| part == "..") {
        return Err(format!(
            "the folder '{folder}' must be relative to the Download Folder: not absolute, and without '..'"
        ));
    }
    Ok(folder.trim_end_matches('/').into())
}

/// Control characters and those that show nothing, such as zero-width spaces.
static INVISIBLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}]").unwrap());

fn joined(separator: &str, items: impl Iterator<Item = impl Display>) -> String {
    items.map(|item| item.to_string()).collect::<Vec<_>>().join(separator)
}

/// The security settings the environment sets, each over that of xg.config.
#[derive(Debug, Default, PartialEq)]
pub struct Security {
    pub method: Option<&'static str>,
    pub required: Option<&'static str>,
    pub trust_cgnat: Option<bool>,
    /// networks as `172.18.0.0/16`
    pub trusted_networks: Option<Vec<String>>,
    pub allowed_hosts: Option<Vec<String>>,
    pub username: Option<String>,
}

pub const METHOD: &str = "XG__AUTH__METHOD";
pub const REQUIRED: &str = "XG__AUTH__REQUIRED";
const TRUST_CGNAT: &str = "XG__AUTH__TRUSTCGNATIPADDRESSES";
pub const TRUSTED_NETWORKS: &str = "XG__SERVER__TRUSTEDNETWORKS";
pub const ALLOWED_HOSTS: &str = "XG__SERVER__ALLOWEDHOSTS";
const USERNAME: &str = "XG__AUTH__USERNAME";

pub fn security(get: Get) -> Security {
    fn read<T>(get: Get, name: &str, parse: impl Fn(&str) -> Result<T, String>) -> Option<T> {
        parse(&get(name)?)
            .map_err(|error| {
                let message = format!("Read() {name} is ignored, xg.config's value stays: {error}");
                log(Level::Error, "SecurityEnvironment", &message);
            })
            .ok()
    }
    let environment = Security {
        method: read(get, METHOD, |text| {
            one_of(&["Forms", "Basic", "External"], text)
                .ok_or_else(|| format!("'{text}' is not Forms, Basic or External"))
        }),
        required: read(get, REQUIRED, |text| {
            one_of(&["Enabled", "DisabledForLocalAddresses", "DisabledForLocalhost"], text)
                .ok_or_else(|| format!("'{text}' is not Enabled, DisabledForLocalAddresses or DisabledForLocalhost"))
        }),
        trust_cgnat: read(get, TRUST_CGNAT, |text| {
            flag(text).ok_or_else(|| format!("'{text}' is not true or false"))
        }),
        trusted_networks: read(get, TRUSTED_NETWORKS, |text| {
            let (networks, wrong) = trusted_networks(text);
            match list(text).count() {
                101.. => Err("it has more than 100 networks".into()),
                _ if !wrong.is_empty() => Err(wrong.join("; ")),
                _ => Ok(networks),
            }
        }),
        allowed_hosts: read(get, ALLOWED_HOSTS, |text| {
            let (hosts, wrong) = allowed_hosts(text);
            match list(text).count() {
                0 => Err("it is empty: write * to allow any host".into()),
                51.. => Err("it has more than 50 hosts".into()),
                _ if !wrong.is_empty() => Err(wrong.join("; ")),
                _ => Ok(hosts),
            }
        }),
        username: read(get, USERNAME, username),
    };
    for name in std::env::vars_os().filter_map(|(name, _)| name.into_string().ok()) {
        let names = [METHOD, REQUIRED, TRUST_CGNAT, TRUSTED_NETWORKS, ALLOWED_HOSTS, USERNAME];
        if let Some(right) = one_of(&names, &name).filter(|right| *right != name) {
            let message = format!("Read() {name} is not read: the name is {right}");
            log(Level::Warn, "SecurityEnvironment", &message);
        }
    }
    let values = [
        (METHOD, environment.method.map(Into::into)),
        (REQUIRED, environment.required.map(Into::into)),
        (TRUST_CGNAT, environment.trust_cgnat.map(|trust| trust.to_string())),
        (
            TRUSTED_NETWORKS,
            environment.trusted_networks.as_ref().map(|networks| networks.join(",")),
        ),
        (
            ALLOWED_HOSTS,
            environment.allowed_hosts.as_ref().map(|hosts| hosts.join(",")),
        ),
        (USERNAME, environment.username.clone()),
    ];
    let set = joined(
        " ",
        values
            .iter()
            .filter_map(|(name, value)| Some(format!("{name}={}", value.as_ref()?))),
    );
    if !set.is_empty() {
        let message = format!("Read() security settings from the environment: {set}");
        log(Level::Info, "SecurityEnvironment", &message);
    }
    environment
}

/// An address, IPv6 also in brackets; IPv4 written as IPv6 is IPv4.
pub fn address(text: &str) -> Option<IpAddr> {
    let bare = text.strip_prefix('[').and_then(|text| text.strip_suffix(']'));
    match bare.unwrap_or(text).parse::<IpAddr>().ok()? {
        IpAddr::V4(_) if bare.is_some() => None,
        address => Some(address.to_canonical()),
    }
}

pub fn network(text: &str) -> Option<(IpAddr, u8)> {
    let (start, length) = text
        .split_once('/')
        .map_or((text, None), |(start, length)| (start, Some(length)));
    let address = address(start)?;
    let bits = if address.is_ipv4() { 32 } else { 128 };
    let length = match length {
        None => bits,
        Some(length) if length.len() > 3 || !length.bytes().all(|digit| digit.is_ascii_digit()) => return None,
        // 96 of the 128 bits say that it is IPv4
        Some(length) if address.is_ipv4() && start.contains(':') => length.parse::<u8>().ok()?.checked_sub(96)?,
        Some(length) => length.parse().ok()?,
    };
    if length > bits {
        return None;
    }
    let first = match address {
        IpAddr::V4(address) => {
            IpAddr::V4((address.to_bits() & u32::MAX.checked_shl(32 - u32::from(length)).unwrap_or(0)).into())
        }
        IpAddr::V6(address) => {
            IpAddr::V6((address.to_bits() & u128::MAX.checked_shl(128 - u32::from(length)).unwrap_or(0)).into())
        }
    };
    Some((first, length))
}

/// The networks of a list, and what is wrong with the others.
pub fn trusted_networks(text: &str) -> (Vec<String>, Vec<String>) {
    trusted_networks_of(list(text))
}

pub fn trusted_networks_of<'a>(entries: impl Iterator<Item = &'a str>) -> (Vec<String>, Vec<String>) {
    let (mut networks, mut wrong, mut every) = (Vec::new(), Vec::new(), Vec::new());
    for entry in entries {
        match network(entry).map(|(address, length)| (format!("{address}/{length}"), length)) {
            None => wrong.push(format!(
                "'{entry}' is not a network like 172.18.0.0/16, fd00::/8 or a single address"
            )),
            Some((network, _)) if networks.contains(&network) || every.contains(&network) => {}
            Some((network, 0)) => every.push(network),
            Some((network, _)) => networks.push(network),
        }
    }
    wrong.extend(every.iter().map(|network| {
        format!("'{network}' is every address, not a reverse proxy: name the network your proxy is on")
    }));
    (networks, wrong)
}

/// The hosts of a list, and what is wrong with the others.
pub fn allowed_hosts(text: &str) -> (Vec<String>, Vec<String>) {
    allowed_hosts_of(list(text))
}

pub fn allowed_hosts_of<'a>(entries: impl Iterator<Item = &'a str>) -> (Vec<String>, Vec<String>) {
    let (mut hosts, mut wrong) = (Vec::new(), Vec::new());
    for entry in entries {
        match allowed_host(entry) {
            Ok(host) if hosts.contains(&host) => {}
            Ok(host) => hosts.push(host),
            Err(error) => wrong.push(format!("'{entry}' {error}")),
        }
    }
    (hosts, wrong)
}

fn allowed_host(entry: &str) -> Result<String, &'static str> {
    if entry == "*" {
        return Ok(entry.into());
    }
    if let Some(below) = entry.strip_prefix("*.") {
        return match allowed_host(below) {
            Ok(host) if host != "*" && address(&host).is_none() => Ok(format!("*.{host}")),
            _ => Err("is not a wildcard like *.example.com"),
        };
    }
    if let Some(address) = address(entry) {
        return Ok(address.to_string());
    }
    let name = entry.strip_suffix('.').unwrap_or(entry).to_ascii_lowercase();
    let label = |label: &str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
    };
    let number = |label: &str| label.bytes().all(|c| c.is_ascii_digit());
    if name.len() > 253 || !name.split('.').all(label) || name.rsplit('.').next().is_some_and(number) {
        return Err(
            "is not a host name like xg or xg.example.com, *.example.com, an IP address (without a port or a scheme) or *",
        );
    }
    Ok(name)
}

/// The username as it is kept: the same for é typed in either way, in lower case.
pub fn canonical(text: &str) -> String {
    // a letter that would become two stays as it is
    let lower = |c: char| {
        Some(c.to_lowercase())
            .filter(|lower| lower.len() == 1)
            .and_then(|mut lower| lower.next())
            .unwrap_or(c)
    };
    text.nfc().map(lower).collect()
}

/// It as it is kept, or what is wrong with it.
pub fn username(text: &str) -> Result<String, String> {
    let kept = canonical(text);
    for name in [text, &kept] {
        let wrong = if name.trim().is_empty() {
            "username must not be empty"
        } else if name.encode_utf16().count() > 256 {
            "username must be at most 256 characters"
        } else if name.trim() != name {
            "username must not start or end with a space"
        } else if INVISIBLE.is_match(name) {
            "username must not contain control or invisible format characters"
        } else if name.contains(':') {
            "username must not contain ':'"
        } else {
            continue;
        };
        return Err(wrong.into());
    }
    Ok(kept)
}

/// XG__AUTH__RESETTOKEN, when it is long enough. The token itself is never logged.
pub fn reset_token(get: Get) -> Option<String> {
    let token = get("XG__AUTH__RESETTOKEN").filter(|token| !token.trim().is_empty())?;
    if token.encode_utf16().count() < 20 {
        let message = "Configured password reset token is shorter than 20 characters and will be ignored";
        log(Level::Error, "Auth", message);
        return None;
    }
    Some(token)
}

/// Brings the security settings of XG 4.0 and before to those of today, once; `hosts` are the
/// Allowed Hosts of the environment. Whether it changed something; the settings are not saved.
pub fn migrate_security(settings: &mut Settings, hosts: Option<&[String]>) -> bool {
    if settings.number("SecuritySettingsVersion") >= 1 {
        return false;
    }
    let log = |level, message: &str| log(level, "SecuritySettings", &format!("Migrate() {message}"));
    if one_of(&["DisabledForTrustedNetworks"], settings.text("AuthenticationRequired")).is_some() {
        let saved = allowed_hosts(settings.text("AllowedHosts")).0;
        let hosts = hosts.unwrap_or(&saved);
        if hosts.is_empty() || hosts.iter().any(|host| host == "*") {
            log(
                Level::Warn,
                "the login was skipped for trusted networks; it is now required everywhere: set Allowed Hosts \
                 (Settings › General › Host), then choose Disabled for Local Addresses",
            );
            settings.set("AuthenticationRequired", "Enabled");
        } else {
            log(
                Level::Info,
                "AuthenticationRequired DisabledForTrustedNetworks is now DisabledForLocalAddresses, as in Sonarr",
            );
            settings.set("AuthenticationRequired", "DisabledForLocalAddresses");
        }
    }
    for (name, why) in [
        (
            "TrustedNetworks",
            "the Trusted Networks now name the reverse proxies whose X-Forwarded-For XG believes, as in Sonarr",
        ),
        ("TrustedHostNames", "Sonarr has no Trusted Host Names"),
        ("AllowedNetworks", "Sonarr has no Allowed Networks"),
    ] {
        let value = settings.text(name).trim();
        if !value.is_empty() {
            log(Level::Info, &format!("{name} '{value}' is dropped: {why}"));
            settings.set(name, "");
        }
    }
    settings.set("SecuritySettingsVersion", "1");
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The settings of a new XG with those of `set`, and an environment of `variables`.
    fn with<T>(set: &[(&str, &str)], variables: &[(&str, &str)], read: impl Fn(&Settings, Get) -> T) -> T {
        let mut settings = Settings::load("/nonexistent/");
        for (name, value) in set {
            settings.set(name, *value);
        }
        read(&settings, &|name| {
            variables
                .iter()
                .find(|variable| variable.0 == name)
                .map(|variable| variable.1.into())
        })
    }

    #[test]
    fn a_variable_wins_over_the_setting_and_a_wrong_one_does_not() {
        let level = |value| with(&[("LogLevel", "Trace")], &[("XG__LOG__LEVEL", value)], log_level);
        assert_eq!(
            (level(" DEBUG "), level("loud"), level("")),
            (Some("debug"), Some("trace"), Some("trace"))
        );

        let set = [("PassiveDccPorts", "6000"), ("PassiveDccAddress", "192.0.2.1")];
        let dcc = with(
            &set,
            &[
                ("XG_PASSIVE_DCC_PORTS", "50000-50001 50001:7;50002:61234"),
                ("XG_PASSIVE_DCC_IP", " "),
            ],
            passive_dcc,
        );
        assert_eq!(dcc.ports, [(50000, 50000), (50001, 50001), (50002, 61234)]);
        assert_eq!(dcc.address, Some(Ipv4Addr::new(192, 0, 2, 1)));
        assert_eq!(
            with(&set, &[("XG_PASSIVE_DCC_PORTS", "0")], passive_dcc).ports,
            [(6000, 6000)]
        );

        let set = [(
            "CategoryFolders",
            r#"[{"Category":"tv","Folder":"series/"},{"Category":"x","Folder":"../x"},null,{"category":"b","folder":"c"}]"#,
        )];
        let folders = |variables| with(&set, variables, category_folders).folders;
        let of_the_setting = [("tv".into(), "series".into()), ("b".into(), "c".into())];
        assert_eq!(folders(&[]), of_the_setting);
        assert_eq!(folders(&[("XG_CATEGORY_FOLDERS", "")]), of_the_setting);
        assert_eq!(folders(&[("XG_CATEGORY_FOLDERS", "false")]), []);
        assert_eq!(
            folders(&[("XG_CATEGORY_FOLDERS", "a,A;../b")]),
            [("a".into(), "".into())]
        );
        let lines = [("tv".into(), "".into()), ("movies".into(), "".into())];
        assert_eq!(folders(&[("XG_CATEGORY_FOLDERS", "tv\r\n\tmovies\n")]), lines);
    }

    #[test]
    fn ports_and_addresses() {
        for wrong in ["1-x", "0", "65536", "5-4", "1-1002", "1-2-3", "1:2:3", "a"] {
            assert!(ports(wrong).is_err(), "{wrong}");
        }
        assert!(address_url("HTTPS://ip.example.com/x?y=@").is_ok());
        assert!(address_url("http://[::1]:65535/").is_ok() && address_url("http://[::1]").is_ok());
        for wrong in [
            "ftp://x",
            "http://",
            "http:///x",
            "http://me:secret@x/",
            "x",
            "http://x:65536/",
            "http://x:y",
            "http://x:+80",
            "http://a..b",
            "http://a%2eb",
            "http://a\\@b",
            "http://[1.2.3.4]",
            "http://::1",
        ] {
            assert!(address_url(wrong).is_err(), "{wrong}");
            assert!(!address_url(wrong).unwrap_err().contains("secret"));
        }
    }

    #[test]
    fn networks() {
        for (text, right) in [
            ("192.168.1.7/16", "192.168.0.0/16"),
            ("10.0.0.1", "10.0.0.1/32"),
            ("FD00::1/8", "fd00::/8"),
            ("[::1]", "::1/128"),
            ("::ffff:10.1.2.3/104", "10.0.0.0/8"),
            ("::ffff:10.1.2.3", "10.1.2.3/32"),
        ] {
            assert_eq!(trusted_networks(text), (vec![right.into()], vec![]));
        }
        for wrong in [
            "10",
            "10.1/8",
            "010.0.0.1",
            "10.0.0.0/33",
            "10.0.0.0/",
            "10.0.0.0/+8",
            "::1%1",
            "::ffff:10.0.0.0/8",
            "fd00::/129",
            "0.0.0.0/0",
            "::/0",
            "a",
        ] {
            assert_eq!(trusted_networks(wrong).1.len(), 1, "{wrong}");
        }
        let of = |text: &str| security(&|name| (name == TRUSTED_NETWORKS).then(|| text.into())).trusted_networks;
        assert_eq!(of(" "), Some(vec![]));
        assert_eq!(of("10.0.0.1,10.0.0.2/x"), None);
        assert_eq!(of(&"10.0.0.1,".repeat(101)), None);
    }

    #[test]
    fn hosts() {
        let (hosts, wrong) = allowed_hosts("XG., xg [::1];*.Example.com,::ffff:192.0.2.1,*");
        assert_eq!(hosts, ["xg", "::1", "*.example.com", "192.0.2.1", "*"]);
        assert!(wrong.is_empty());
        for wrong in [
            "xg:5556",
            "http://xg",
            "*.",
            "*.*",
            "*.192.0.2.1",
            "-xg",
            "x..y",
            "1.2.3",
            "[192.0.2.1]",
            "é",
        ] {
            assert!(allowed_host(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn usernames() {
        assert_eq!(username("Jose\u{301}ΣİẞO"), Ok("josé\u{3c3}İßo".into()));
        for wrong in ["", " ", "a ", "a:b", "a\u{200b}", "a\n", &"a".repeat(257)] {
            assert!(username(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn the_old_security_settings_become_those_of_today_once() {
        let migrated = |allowed: &str, environment: Option<&[String]>| {
            let mut settings = Settings::load("/nonexistent/");
            for (name, value) in [
                ("AuthenticationRequired", " disabledForTrustedNetworks "),
                ("TrustedNetworks", "10.0.0.0/8"),
                ("AllowedHosts", allowed),
            ] {
                settings.set(name, value);
            }
            assert!(migrate_security(&mut settings, environment));
            assert!(!migrate_security(&mut settings, environment));
            assert_eq!(settings.text("TrustedNetworks"), "");
            settings.text("AuthenticationRequired").to_string()
        };
        assert_eq!(migrated("", None), "Enabled");
        assert_eq!(migrated("*", None), "Enabled");
        assert_eq!(migrated("xg", None), "DisabledForLocalAddresses");
        assert_eq!(migrated("", Some(&["xg".into()])), "DisabledForLocalAddresses");
        assert_eq!(migrated("xg", Some(&["*".into()])), "Enabled");
    }

    #[test]
    fn a_reset_token_is_not_short() {
        let token = |value| with(&[], &[("XG__AUTH__RESETTOKEN", value)], |_, get| reset_token(get));
        assert!(token("tiny").is_none() && token(" ").is_none() && token("abcdefghijklmnopqrst").is_some());
    }
}
