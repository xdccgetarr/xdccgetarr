//! xg.config, and the folder it is in. What XG does not know in the file stays:
//! other settings, comments, attributes. A file of XG 3.4 to 4.0 comes out byte for byte the same.

use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use quick_xml::Reader;
use quick_xml::events::Event;
use regex::{Captures, Regex};

use crate::login::{DEFAULT_PASSWORD, Hashed};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

const FILE: &str = "xg.config";
const SECTION: &str = "XG.Config.Properties.Settings";
const NEW_FILE: &str = r#"<?xml version="1.0" encoding="utf-8"?><configuration><configSections>
<sectionGroup name="userSettings" type="System.Configuration.UserSettingsGroup">
<section name="XG.Config.Properties.Settings" type="System.Configuration.ClientSettingsSection" />
</sectionGroup></configSections><userSettings><XG.Config.Properties.Settings></XG.Config.Properties.Settings>
</userSettings></configuration>"#;

/// Every setting that is in the file, in its order. `tools/lab/check-settings.py` compares a new file.
const DEFAULTS: [(&str, &str); 50] = [
    ("MaxDownloads", "5"),
    ("IrcNick", "Anonymous"),
    ("IrcPasswort", "password123"),
    ("IrcRegisterEmail", "anon@ymous.org"),
    ("AutoRegisterNickserv", "False"),
    ("TempPath", ""),
    ("ReadyPath", ""),
    ("Password", ""),
    ("PasswordSalt", ""),
    ("PasswordIterations", "0"),
    ("Username", "xdccgetarr"),
    ("UseWebserver", "True"),
    ("WebserverPort", "5556"),
    ("BindAddress", "*"),
    ("UrlBase", ""),
    ("InstanceName", "XDCCGetarr"),
    ("ApplicationUrl", ""),
    ("AuthenticationMethod", "Forms"),
    ("AuthenticationRequired", "Enabled"),
    ("TrustedNetworks", ""),
    ("TrustedHostNames", ""),
    ("AllowedNetworks", ""),
    ("AllowedHosts", ""),
    ("CertificateValidation", "Enabled"),
    ("TrustCgnatIpAddresses", "False"),
    ("SecuritySettingsVersion", "0"),
    ("FileHandlers", "[]"),
    ("LogLevel", ""),
    ("LogSizeLimit", "1"),
    ("LogRotate", "50"),
    ("Connections", "[]"),
    ("BackupFolder", "Backups"),
    ("BackupInterval", "7"),
    ("BackupRetention", "28"),
    ("HistoryMaxAge", "365"),
    ("ShortDateFormat", "MMM D YYYY"),
    ("LongDateFormat", "dddd, MMMM D YYYY"),
    ("TimeFormat", "HH:mm"),
    ("TimeZone", ""),
    ("ShowRelativeDates", "True"),
    ("Theme", "auto"),
    ("HeaderColor", "fullColor"),
    ("EnableColorImpairedMode", "False"),
    ("CategoryFolders", "[]"),
    ("AllCategoryFolders", "False"),
    ("MinimumFreeSpace", "100"),
    ("PassiveDccPorts", ""),
    ("PassiveDccPortsFile", ""),
    ("PassiveDccAddress", ""),
    ("PassiveDccAddressUrl", ""),
];

/// XG 3.4 to 4.0 kept this one outside of the data folder.
const SPEED_LIMIT: (&str, &str) = ("MaxDownloadSpeedInKB", "0");

/// The data folder, ending with a slash: `$XDG_CONFIG_HOME/XG/`, else `$HOME/.config/XG/`.
pub fn data_folder() -> String {
    let variable = |name| std::env::var_os(name).map(|value| value.to_string_lossy().into_owned());
    let config = variable("XDG_CONFIG_HOME")
        .filter(|folder| folder.starts_with('/'))
        .unwrap_or_else(|| {
            let home = variable("HOME").filter(|home| !home.is_empty()).or_else(home_of_user);
            format!("{}/.config", home.unwrap_or_default().trim_end_matches('/'))
        });
    format!("{config}{}XG/", if config.ends_with('/') { "" } else { "/" })
}

fn home_of_user() -> Option<String> {
    let users = fs::read_to_string("/etc/passwd").ok()?;
    let id = crate::user_id().to_string();
    let user = users.lines().find(|line| line.split(':').nth(2) == Some(&id))?;
    user.split(':').nth(5).map(Into::into)
}

#[derive(Clone)]
pub struct Settings {
    /// ends with a slash
    pub folder: String,
    nodes: Vec<Node>,
    values: HashMap<&'static str, String>,
    /// why the file, which is there, can not be read: then XG has the defaults, but not the web password
    /// of its owner
    pub problem: Option<String>,
}

impl Settings {
    /// The settings of the file, the default of each it does not have. Nothing is ever written to a file
    /// that is there and can not be read.
    pub fn load(folder: &str) -> Settings {
        let (nodes, problem) = match load_nodes(folder) {
            Ok(nodes) => (nodes, None),
            Err(error) => (Vec::new(), Some(error.to_string())),
        };
        let values = DEFAULTS
            .iter()
            .chain([&SPEED_LIMIT])
            .map(|&(name, default)| {
                let value = value_node(&nodes, name).map(|at| text_of(&nodes, at));
                (name, value.unwrap_or_else(|| default.into()))
            })
            .collect();
        Settings {
            folder: folder.into(),
            nodes,
            values,
            problem,
        }
    }

    pub fn text(&self, name: &str) -> &str {
        &self.values[name]
    }

    /// The default for what is no number.
    pub fn number(&self, name: &str) -> i32 {
        number(self.text(name)).unwrap_or_else(|| number(default(name)).unwrap_or_default())
    }

    /// The default for what is neither true nor false.
    pub fn flag(&self, name: &str) -> bool {
        flag(self.text(name)).unwrap_or(default(name) == "True")
    }

    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        *self.values.get_mut(name).unwrap() = value.into();
    }

    /// These with a change, saved. It waits for the disk.
    pub fn changed(&self, change: impl FnOnce(&mut Settings)) -> std::result::Result<Settings, String> {
        let mut next = self.clone();
        change(&mut next);
        next.save().map_err(|error| error.to_string())?;
        Ok(next)
    }

    /// Writes every setting, next to the file and then over it: a full disk leaves the old one whole.
    pub fn save(&mut self) -> Result<()> {
        if let Some(problem) = &self.problem {
            return Err(problem.as_str().into());
        }
        let saved = self.write();
        if saved.is_err() {
            self.nodes = load_nodes(&self.folder)?;
        }
        saved
    }

    fn write(&mut self) -> Result<()> {
        for (name, default) in DEFAULTS.into_iter().chain([SPEED_LIMIT]) {
            let value = &self.values[name];
            // a file without a limit stays without
            if name != SPEED_LIMIT.0 || value != default || value_node(&self.nodes, name).is_some() {
                put(&mut self.nodes, name, value)?;
            }
        }
        let file = format!("{}{FILE}", self.folder);
        write_private(&file, to_xml(&self.nodes).as_bytes()).map_err(|error| format!("{error}: '{file}.tmp'").into())
    }

    /// The download folders, made when they are missing, with a slash at their end.
    pub fn prepare_folders(&mut self) -> io::Result<()> {
        for (name, default) in [("TempPath", "tmp"), ("ReadyPath", "dl")] {
            let mut path = self.text(name).to_string();
            if path.trim().is_empty() {
                path = format!("{}{default}", self.folder);
            }
            if !path.ends_with('/') {
                path.push('/');
            }
            fs::create_dir_all(&path)
                .map_err(|error| io::Error::new(error.kind(), format!("Can not make the folder '{path}': {error}")))?;
            self.set(name, path);
        }
        Ok(())
    }

    /// A web password in plain text becomes its hash, an emptied one that of the default password.
    /// Whether it changed something; the settings are not saved.
    pub fn hash_password(&mut self) -> bool {
        let empty = self.text("Password").trim().is_empty();
        if !empty && !self.text("PasswordSalt").is_empty() {
            return false;
        }
        let password = if empty { DEFAULT_PASSWORD } else { self.text("Password") };
        Hashed::new(password).write_to(self);
        true
    }
}

fn default(name: &str) -> &'static str {
    let mut settings = DEFAULTS.iter().chain([&SPEED_LIMIT]);
    settings.find(|setting| setting.0 == name).unwrap().1
}

/// Also hexadecimal, after `#`, `0x` or `&h`.
fn number(text: &str) -> Option<i32> {
    let text = text.trim();
    match ["#", "0x", "0X", "&h", "&H"]
        .iter()
        .find_map(|mark| text.strip_prefix(mark))
    {
        Some(digits) => u32::from_str_radix(digits, 16).ok().map(|number| number as i32),
        None => text.parse().ok(),
    }
}

pub fn flag(text: &str) -> Option<bool> {
    let text = text.trim();
    (text.eq_ignore_ascii_case("true") || text.eq_ignore_ascii_case("false")).then(|| text.eq_ignore_ascii_case("true"))
}

/// The file as a list, in its order. White space between elements is left out.
#[derive(Clone)]
pub enum Node {
    Start {
        tag: String,
        attributes: Vec<(String, String)>,
        /// `<tag />`, without an end
        empty: bool,
    },
    End(String),
    Text(String),
    CData(String),
    Comment(String),
    /// the declaration, a DOCTYPE, a processing instruction: as it is in the file
    Other(String),
}

/// Writes a file that only XG's user can read, next to the old one and then over it.
pub fn write_private(path: &str, bytes: &[u8]) -> io::Result<()> {
    let new = format!("{path}.tmp");
    let _ = fs::remove_file(&new);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&new)?;
    file.write_all(bytes)?;
    // some file systems say only now that they are full
    file.sync_all()?;
    fs::rename(&new, path)
}

/// Takes a file, or a folder, away from the other users of the host. An error where the file system has no
/// modes.
pub fn make_private(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    let mode = if path.is_dir() { 0o700 } else { 0o600 };
    let open = || fs::metadata(path).map(|file| file.permissions().mode() & 0o7777 & !mode != 0);
    if open()? {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        if open()? {
            return Err(io::Error::other("the file system keeps no modes"));
        }
    }
    Ok(())
}

/// How UTF-16 and UTF-32 start: with their mark, or with a `<`.
const WIDE: [&[u8]; 6] = [b"\xff\xfe", b"\xfe\xff", b"\0\0\xfe\xff", b"<\0", b"\0<", b"\0\0\0<"];

fn load_nodes(folder: &str) -> Result<Vec<Node>> {
    let missing = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
    let path = format!("{folder}{FILE}");
    match fs::read(&path) {
        Ok(bytes) => nodes_of(&bytes),
        // not even a link, whose file may only be away
        Err(error) if missing(&error) && fs::symlink_metadata(&path).is_err_and(|error| missing(&error)) => {
            nodes_of(NEW_FILE.as_bytes())
        }
        Err(error) if missing(&error) => Err("it is a link to a file that is not there".into()),
        Err(error) => Err(error.into()),
    }
}

/// The xg.config of a stranger with the web password of `current` when it has none; that is `None` when it
/// has one. The error says why it is no file for the next start.
pub fn with_password(bytes: &[u8], current: &Settings) -> std::result::Result<Option<String>, String> {
    let (mut nodes, read) = read(bytes);
    let doctype = |node: &Node| matches!(node, Node::Other(text) if text.starts_with("<!DOCTYPE"));
    if let Err(error) = read {
        return Err(format!("it is no XML: {error}"));
    }
    if nodes.iter().any(doctype) {
        return Err("it is no XML: a DOCTYPE is not allowed".into());
    }
    let root = nodes.iter().find(|node| matches!(node, Node::Start { .. }));
    let root = matches!(root, Some(Node::Start { tag, .. }) if tag == "configuration");
    if !root || section(&nodes).is_none() {
        return Err("it is no settings file of XG".into());
    }
    let mut changed = None;
    if password_of(&nodes).is_none() {
        if current.text("Password").trim().is_empty() {
            return Err("it has no web password, and there is none to keep".into());
        }
        for name in ["Password", "PasswordSalt", "PasswordIterations"] {
            put(&mut nodes, name, current.text(name)).map_err(|error| error.to_string())?;
        }
        changed = Some(to_xml(&nodes));
    }
    // what the start asks
    nodes_of(changed.as_deref().map_or(bytes, str::as_bytes)).map_err(|error| error.to_string())?;
    Ok(changed)
}

/// None for one without a value.
fn password_of(nodes: &[Node]) -> Option<String> {
    let password = text_of(nodes, value_node(nodes, "Password")?);
    (!password.trim().is_empty()).then_some(password)
}

/// Those of a file with the settings in it.
fn nodes_of(bytes: &[u8]) -> Result<Vec<Node>> {
    let (nodes, read) = read(bytes);
    if section(&nodes).is_none() {
        read?;
        return Err(format!("it has no {SECTION}").into());
    }
    // nobody asked for the default password there
    if password_of(&nodes).is_none() {
        if password_has_comment(&nodes) {
            return Err("its Password has a comment and no value".into());
        }
        if nodes.iter().any(is_like_password) {
            return Err("it has a setting that looks like Password and is written in another way".into());
        }
        if has_other_password(&nodes) {
            return Err("its Password has no value, but something stands where XG does not read it".into());
        }
        let salt = value_node(&nodes, "PasswordSalt").map(|at| text_of(&nodes, at));
        if salt.is_some_and(|salt| !salt.trim().is_empty()) && !nodes.iter().any(|node| is_setting(node, "Password")) {
            return Err("it has a PasswordSalt and no Password".into());
        }
    }
    Ok(nodes)
}

/// A `Password` that XG does not read: its element, its attribute or its name are in other letters.
fn is_like_password(node: &Node) -> bool {
    let named = |(key, value): &(String, String)| {
        key.eq_ignore_ascii_case("name") && value.trim().eq_ignore_ascii_case("Password")
    };
    matches!(node, Node::Start { tag, attributes, .. }
        if tag.eq_ignore_ascii_case("setting") && attributes.iter().any(named))
        && !is_setting(node, "Password")
}

/// Whether a `Password` holds something that XG does not read: one more setting, or an attribute.
fn has_other_password(nodes: &[Node]) -> bool {
    let settings = nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| is_setting(node, "Password"));
    settings.map(|(at, _)| &nodes[at..=end_of(nodes, at)]).any(|setting| {
        setting.iter().any(|node| match node {
            Node::Text(text) | Node::CData(text) => !text.trim().is_empty(),
            Node::Start { attributes, .. } => attributes
                .iter()
                .any(|(name, value)| !["name", "serializeAs"].contains(&name.as_str()) && !value.trim().is_empty()),
            _ => false,
        })
    })
}

fn password_has_comment(nodes: &[Node]) -> bool {
    nodes.iter().enumerate().any(|(at, node)| {
        is_setting(node, "Password")
            && !matches!(node, Node::Start { empty: true, .. })
            && nodes[at..end_of(nodes, at)]
                .iter()
                .any(|node| matches!(node, Node::Comment(_)))
    })
}

fn is_setting(node: &Node, name: &str) -> bool {
    matches!(node, Node::Start { tag, attributes, .. }
        if tag == "setting" && attributes.iter().any(|(key, value)| key == "name" && value == name))
}

/// The nodes up to the end of the last one that is in no other, which are kept of a broken file, and
/// what is wrong after it.
fn read(bytes: &[u8]) -> (Vec<Node>, Result<()>) {
    let mut nodes = Vec::new();
    if WIDE.iter().any(|start| bytes.starts_with(start)) {
        return (nodes, Err("it is not in UTF-8".into()));
    }
    let bytes = bytes.strip_prefix("\u{feff}".as_bytes()).unwrap_or(bytes);
    // broken at the first byte that is not UTF-8
    let text = bytes.utf8_chunks().next().map_or("", |chunk| chunk.valid());
    // or there: XML has these only as &#x1;
    let end = text.find(|c| never_plain(c) && !"\t\r\n".contains(c));
    let end = end.unwrap_or(text.len());
    let mut whole = 0;
    let mut read = parse(&text[..end], &mut nodes, &mut whole);
    if end < bytes.len() {
        read = Err(format!("a character that no XML in UTF-8 has, after {end} bytes").into());
    }
    if read.is_err() {
        nodes.truncate(whole);
    }
    (nodes, read)
}

fn never_plain(c: char) -> bool {
    c < ' ' || matches!(c, '\u{fffe}' | '\u{ffff}')
}

/// What quick-xml lets through and XML does not, in one pattern for each kind of tag.
struct Syntax {
    declaration: Regex,
    instruction: Regex,
    element: Regex,
    attribute: Regex,
}

impl Syntax {
    fn new() -> Syntax {
        // the classes of Unicode would take 1 MB of memory
        const NAME: &str = r"[a-zA-Z_\x{80}-\x{FFFF}][a-zA-Z0-9_.\-\x{80}-\x{FFFF}]*";
        let regex = |pattern: &str| {
            let pattern = pattern
                .replace("ATTRIBUTE", r#"_+(QNAME)_*=_*("[^"<]*"|'[^'<]*')"#)
                .replace('_', r"[ \t\r\n]")
                .replace("QNAME", "NAME(?::NAME)?")
                .replace("NAME", NAME);
            Regex::new(&pattern).unwrap()
        };
        Syntax {
            declaration: regex(
                r#"^xml_+version_*=_*("1\.0[0-9]*_*"|'1\.0[0-9]*_*')(?:_+encoding_*=_*("[^"]*"|'[^']*'))?(?:_+standalone_*=_*("(?:yes|no)"|'(?:yes|no)'))?_*$"#,
            ),
            instruction: regex(r"(?s)^(NAME)(?:_+(.*))?$"),
            element: regex("^(QNAME)((?:ATTRIBUTE)*)_*$"),
            attribute: regex("ATTRIBUTE"),
        }
    }

    fn element(&self, tag: &str, empty: bool) -> Result<Node> {
        let parts = self.element.captures(tag).ok_or("no right tag")?;
        let mut attributes: Vec<(String, String)> = Vec::new();
        for attribute in self.attribute.captures_iter(&parts[2]) {
            let (name, value) = (&attribute[1], unescape(unquoted(&attribute, 2).unwrap_or_default())?);
            if attributes.iter().any(|(known, _)| known == name) {
                return Err("an attribute that is there twice".into());
            }
            if name.starts_with("xmlns:") && value.is_empty() {
                return Err("a prefix for nothing".into());
            }
            attributes.push((name.into(), value));
        }
        Ok(Node::Start {
            tag: parts[1].into(),
            attributes,
            empty,
        })
    }
}

fn unquoted<'a>(parts: &Captures<'a>, group: usize) -> Option<&'a str> {
    parts.get(group).map(|text| &text.as_str()[1..text.len() - 1])
}

fn unescape(text: &str) -> Result<String> {
    let mut parts = text.split('&');
    let mut plain = String::from(parts.next().unwrap_or_default());
    for part in parts {
        let (name, rest) = part.split_once(';').ok_or("a '&' that starts nothing")?;
        plain.push(character(name)?);
        plain.push_str(rest);
    }
    Ok(plain)
}

/// What `&name;` stands for: every number is right, also 0 and 0xFFFF.
fn character(name: &str) -> Result<char> {
    let number = match name {
        "lt" => return Ok('<'),
        "gt" => return Ok('>'),
        "amp" => return Ok('&'),
        "quot" => return Ok('"'),
        "apos" => return Ok('\''),
        _ => name.strip_prefix('#').ok_or("an unknown entity")?,
    };
    let (digits, base) = number.strip_prefix('x').map_or((number, 10), |digits| (digits, 16));
    if digits.starts_with(['+', '-']) {
        return Err("a number with a sign".into());
    }
    Ok(char::try_from(i32::from_str_radix(digits, base)? as u32)?)
}

/// `whole` counts the nodes up to the end of the last one that is in no other.
pub fn parse(xml: &str, nodes: &mut Vec<Node>, whole: &mut usize) -> Result<()> {
    let syntax = Syntax::new();
    let mut reader = Reader::from_str(xml);
    reader.config_mut().check_comments = true;
    // for each element around this place, the prefixes it declares
    let mut open: Vec<Vec<String>> = Vec::new();
    let always = ["xml".to_string(), "xmlns".to_string()];
    let mut root = false;
    // a text comes in parts, one for each &entity;
    let (mut text, mut blank) = (String::new(), true);
    loop {
        let event = reader.read_event()?;
        match &event {
            Event::Text(part) => {
                if part.contains("]]>") {
                    return Err("the end of a CDATA that did not start".into());
                }
                text.push_str(part);
                blank &= part.trim_ascii().is_empty();
                continue;
            }
            Event::GeneralRef(part) => {
                text.push(character(part)?);
                blank = false;
                continue;
            }
            _ => {}
        }
        if !blank {
            if open.is_empty() {
                return Err("text outside of the root element".into());
            }
            nodes.push(Node::Text(std::mem::take(&mut text)));
        }
        text.clear();
        blank = true;
        let empty = matches!(event, Event::Empty(_));
        match event {
            Event::Start(_) | Event::Empty(_) if open.is_empty() && root => {
                return Err("a second root element".into());
            }
            Event::Start(start) | Event::Empty(start) => {
                let node = syntax.element(&start, empty)?;
                if let Node::Start { tag, attributes, .. } = &node {
                    let names = || attributes.iter().map(|(name, _)| name).chain([tag]);
                    let prefixes = names().filter_map(|name| name.strip_prefix("xmlns:"));
                    open.push(prefixes.map(String::from).collect());
                    let known = |prefix| open.iter().flatten().chain(&always).any(|known| known == prefix);
                    if names().any(|name| name.split_once(':').is_some_and(|(prefix, _)| !known(prefix))) {
                        return Err("an unknown prefix".into());
                    }
                }
                nodes.push(node);
                if empty {
                    open.pop();
                }
                root = true;
            }
            Event::End(end) => {
                nodes.push(Node::End(end.trim_ascii_end().into()));
                open.pop();
            }
            Event::CData(_) if open.is_empty() => return Err("text outside of the root element".into()),
            Event::CData(data) => nodes.push(Node::CData(data.to_string())),
            Event::Comment(comment) => nodes.push(Node::Comment(comment.to_string())),
            Event::PI(instruction) => {
                let parts = syntax
                    .instruction
                    .captures(&instruction)
                    .ok_or("no right instruction")?;
                if parts[1].eq_ignore_ascii_case("xml") {
                    return Err("a declaration that is none".into());
                }
                let data = parts.get(2).map_or("", |data| data.as_str());
                nodes.push(Node::Other(format!("<?{} {data}?>", &parts[1])));
            }
            Event::DocType(_) if root => return Err("a DOCTYPE after the start".into()),
            Event::DocType(doctype) => nodes.push(Node::Other(format!("<!DOCTYPE {}>", &*doctype))),
            Event::Decl(declaration) => {
                if !nodes.is_empty() || !xml.starts_with("<?xml") {
                    return Err("the declaration is not at the start".into());
                }
                let parts = syntax
                    .declaration
                    .captures(&declaration)
                    .ok_or("no right declaration")?;
                let encoding = unquoted(&parts, 2);
                let part = |name: &str, value: Option<&str>| {
                    value.map_or(String::new(), |value| format!(" {name}=\"{value}\""))
                };
                nodes.push(Node::Other(format!(
                    "<?xml{}{}{}?>",
                    part("version", unquoted(&parts, 1).map(str::trim_ascii_end)),
                    part("encoding", encoding),
                    part("standalone", unquoted(&parts, 3))
                )));
                *whole = 1;
                if encoding.is_some_and(|encoding| !encoding.eq_ignore_ascii_case("utf-8")) {
                    return Err("not UTF-8".into());
                }
            }
            Event::Eof if !open.is_empty() || !root => return Err("the file is cut off".into()),
            Event::Eof => return Ok(()),
            Event::Text(_) | Event::GeneralRef(_) => unreachable!("handled above"),
        }
        if open.is_empty() {
            *whole = nodes.len();
        }
    }
}

/// Where the value of a setting is: the first thing in its element that is no comment. When a setting is
/// there twice it is that of the first; when that has none, that of the last, which a save has added.
fn value_node(nodes: &[Node], name: &str) -> Option<usize> {
    let settings = nodes.iter().enumerate().filter(|(_, node)| is_setting(node, name));
    let mut values = settings.map(|(at, node)| {
        let value = (at + 1..nodes.len()).find(|&at| !matches!(nodes[at], Node::Comment(_)))?;
        let empty = matches!(node, Node::Start { empty: true, .. }) || matches!(nodes[value], Node::End(_));
        (!empty).then_some(value)
    });
    values.next()?.or_else(|| values.flatten().last())
}

/// The end of the element that starts at `at`, which is not an empty one.
fn end_of(nodes: &[Node], at: usize) -> usize {
    let mut depth = 0;
    for (i, node) in nodes.iter().enumerate().skip(at) {
        match node {
            Node::Start { empty: false, .. } => depth += 1,
            Node::End(_) => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return i;
        }
    }
    unreachable!("parse() lets no element without an end through")
}

fn text_of(nodes: &[Node], at: usize) -> String {
    match &nodes[at] {
        Node::Text(text) | Node::CData(text) | Node::Comment(text) | Node::Other(text) => text.clone(),
        Node::Start { empty: false, .. } => nodes[at..end_of(nodes, at)]
            .iter()
            .filter_map(|node| match node {
                Node::Text(text) | Node::CData(text) => Some(text.as_str()),
                _ => None,
            })
            .collect(),
        Node::Start { .. } | Node::End(_) => String::new(),
    }
}

fn set_text(nodes: &mut Vec<Node>, at: usize, value: &str) {
    match &mut nodes[at] {
        Node::Text(text) | Node::CData(text) | Node::Comment(text) | Node::Other(text) => *text = value.into(),
        Node::Start { tag, empty, .. } if *empty => {
            *empty = false;
            let end = Node::End(tag.clone());
            nodes.splice(at + 1..at + 1, [Node::Text(value.into()), end]);
        }
        _ => {
            let end = end_of(nodes, at);
            nodes.splice(at + 1..end, [Node::Text(value.into())]);
        }
    }
}

fn section(nodes: &[Node]) -> Option<usize> {
    nodes
        .iter()
        .position(|node| matches!(node, Node::Start { tag, .. } if tag == SECTION))
}

fn put(nodes: &mut Vec<Node>, name: &str, value: &str) -> Result<()> {
    match value_node(nodes, name) {
        Some(at) => set_text(nodes, at, value),
        None => add_setting(nodes, name, value)?,
    }
    Ok(())
}

fn add_setting(nodes: &mut Vec<Node>, name: &str, value: &str) -> Result<()> {
    let section = section(nodes).ok_or("no section")?;
    if let Node::Start {
        empty: empty @ true, ..
    } = &mut nodes[section]
    {
        *empty = false;
        nodes.insert(section + 1, Node::End(SECTION.into()));
    }
    let end = end_of(nodes, section);
    let start = |tag: &str, attributes| Node::Start {
        tag: tag.into(),
        attributes,
        empty: false,
    };
    let attributes = vec![("name".into(), name.into()), ("serializeAs".into(), "String".into())];
    nodes.splice(
        end..end,
        [
            start("setting", attributes),
            start("value", Vec::new()),
            Node::Text(value.into()),
            Node::End("value".into()),
            Node::End("setting".into()),
        ],
    );
    Ok(())
}

/// Two spaces for each level, but nothing added around a text.
fn to_xml(nodes: &[Node]) -> String {
    // the file starts with a byte order mark when its declaration names the encoding
    let mark =
        matches!(nodes.first(), Some(Node::Other(text)) if text.starts_with("<?xml ") && text.contains("encoding"));
    let mut xml = String::from(if mark { "\u{feff}" } else { "" });
    // for each open element, whether it has a text
    let mut open: Vec<bool> = Vec::new();
    let new_line = |xml: &mut String, open: &[bool]| {
        if !open.last().is_some_and(|text| *text) && !matches!(xml.as_str(), "" | "\u{feff}") {
            xml.push('\n');
            xml.push_str(&"  ".repeat(open.len()));
        }
    };
    for node in nodes {
        match node {
            Node::Start { tag, attributes, empty } => {
                new_line(&mut xml, &open);
                xml.push('<');
                xml.push_str(tag);
                for (name, value) in attributes {
                    xml.push_str(&format!(" {name}=\""));
                    escape(&mut xml, value, "\"\r\n");
                    xml.push('"');
                }
                xml.push_str(if *empty { " />" } else { ">" });
                if !empty {
                    open.push(open.last().is_some_and(|text| *text));
                }
            }
            Node::End(tag) => {
                let text = open.pop();
                if text == Some(false) {
                    new_line(&mut xml, &open);
                }
                xml.push_str(&format!("</{tag}>"));
            }
            Node::Text(text) if text.is_empty() => {}
            Node::Text(text) => {
                *open.last_mut().unwrap() = true;
                escape(&mut xml, text, "");
            }
            Node::CData(data) => {
                *open.last_mut().unwrap() = true;
                xml.push_str(&format!("<![CDATA[{data}]]>"));
            }
            Node::Comment(comment) => {
                new_line(&mut xml, &open);
                xml.push_str(&format!("<!--{comment}-->"));
            }
            Node::Other(text) => {
                new_line(&mut xml, &open);
                xml.push_str(text);
            }
        }
    }
    xml
}

fn escape(xml: &mut String, text: &str, also: &str) {
    for c in text.chars() {
        match c {
            '&' => xml.push_str("&amp;"),
            '<' => xml.push_str("&lt;"),
            '>' => xml.push_str("&gt;"),
            '"' if also.contains(c) => xml.push_str("&quot;"),
            '\t' | '\r' | '\n' if !also.contains(c) => xml.push(c),
            _ if never_plain(c) => xml.push_str(&format!("&#x{:X};", c as u32)),
            _ => xml.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file in the data folder of a test, which the next start finds.
    fn load(name: &str, file: &str) -> Settings {
        let folder = std::env::temp_dir().join(format!("xg-settings-{name}-{}/", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let folder = folder.to_str().unwrap();
        std::fs::write(format!("{folder}{FILE}"), file).unwrap();
        Settings::load(folder)
    }

    fn file(settings: &Settings) -> String {
        std::fs::read_to_string(format!("{}{FILE}", settings.folder)).unwrap()
    }

    /// The password that the owner set counts, not the default one, also after a restart.
    #[test]
    fn a_password_with_a_comment_or_without_a_value() {
        let config = |settings: &str| format!("<c><{SECTION}>{settings}</{SECTION}></c>");
        let commented = config("<setting name=\"Password\"><!-- --><value>mine</value></setting>");
        assert_eq!(load("comment", &commented).text("Password"), "mine");
        let mut settings = load("no-value", &config("<setting name=\"Password\"/>"));
        for password in ["one", "two"] {
            settings.set("Password", password);
            settings.save().unwrap();
            settings = Settings::load(&settings.folder);
            assert_eq!(settings.text("Password"), password);
        }
        assert_eq!(file(&settings).matches("name=\"Password\"").count(), 2);
        // one that is commented out is no empty one
        for value in [
            "<!--<value>own</value>-->",
            "<!-- -->",
            "<!--own--><value/>",
            "<value><!--own--></value>",
        ] {
            let settings = config(&format!("<setting name=\"Password\">{value}</setting>"));
            assert!(load("commented-out", &settings).problem.is_some(), "{value}");
        }
        for elsewhere in [
            "<setting name=\"Password\" value=\"own\"/>",
            "<setting name=\"Password\" serializeAs=\"String\" Value=\"own\"><value/></setting>",
            "<setting name=\"Password\"><value value=\"own\"/></setting>",
        ] {
            assert!(load("elsewhere", &config(elsewhere)).problem.is_some(), "{elsewhere}");
        }
        let bare = "<setting name=\"Password\" serializeAs=\"String\"/>";
        assert!(load("bare", &config(bare)).problem.is_none());
        let empty = "<setting name=\"Password\"><value></value></setting>";
        assert!(load("emptied", &config(empty)).problem.is_none());
        for (tag, name, password) in [
            ("Setting", "name", "Password"),
            ("setting", "Name", "Password"),
            ("setting", "name", "PASSWORD"),
            ("SETTING", "NAME", " password "),
        ] {
            for value in ["<value>own</value>", ""] {
                let other = format!("<{tag} {name}=\"{password}\">{value}</{tag}>");
                for settings in [other.clone(), empty.to_string() + &other] {
                    assert!(load("misspelled", &config(&settings)).problem.is_some(), "{settings}");
                }
                let read = format!("{other}<setting name=\"Password\"><value>mine</value></setting>");
                assert_eq!(load("misspelled", &config(&read)).text("Password"), "mine");
            }
        }
    }

    #[test]
    fn a_file_without_a_password_gets_the_current_one() {
        let current = load(
            "current",
            &format!(
                "<c><{SECTION}><setting name=\"Password\"><value>hash</value></setting><setting name=\"PasswordSalt\">\
                 <value>salt</value></setting><setting name=\"PasswordIterations\"><value>7</value></setting></{SECTION}></c>"
            ),
        );
        let config = |settings: &str| format!("<configuration><{SECTION}>{settings}</{SECTION}></configuration>");
        let own = "<setting name=\"PasswordSalt\"><value>other</value></setting>";
        for password in [
            "",
            "<setting name=\"Password\"/>",
            "<setting name=\"Password\"><value> </value></setting>",
            "<setting name=\"Password\"><value><!-- mine --></value></setting>",
            "<setting name=\"Password\"><!--<value>own</value>--></setting>",
        ] {
            let text = config(&format!("{password}{own}"));
            let changed = with_password(text.as_bytes(), &current).unwrap().unwrap();
            let settings = load("kept", &changed);
            assert_eq!(settings.problem, None, "{password}");
            let found = ["Password", "PasswordSalt", "PasswordIterations"].map(|name| settings.text(name));
            assert_eq!(found, ["hash", "salt", "7"], "{password}");
            assert!(with_password(text.as_bytes(), &Settings::load("/no/such/")).is_err());
        }
        let whole = config("<setting name=\"Password\"><value>x</value></setting>");
        assert_eq!(with_password(whole.as_bytes(), &current), Ok(None));
    }

    /// Each pair is a file and what XG makes of it.
    #[test]
    fn a_file_is_written_with_what_it_had() {
        for (read, written) in [
            (
                "<a><o>text <b><c/><d>x</d></b> <e/></o><v></v><w><![CDATA[a<b]]></w><x>  </x><y>&#32;</y><z><!--c--> t</z></a>",
                "<a>\n  <o>text <b><c /><d>x</d></b><e /></o>\n  <v>\n  </v>\n  <w><![CDATA[a<b]]></w>\n  <x>\n  </x>\n  \
                 <y> </y>\n  <z>\n    <!--c--> t</z>\n</a>",
            ),
            (
                "<?xml version='1.0'?>\r\n<a x=\"1&#9;2&#13;3\t4\n5>6&amp;\"\r\n y='\"'>&#1;a&#13;b\r\nc ]]&gt; \"</a>\r\n",
                "<?xml version=\"1.0\"?>\n<a x=\"1\t2&#xD;3\t4&#xA;5&gt;6&amp;\" y=\"&quot;\">&#x1;a\rb\r\nc ]]&gt; \"</a>",
            ),
            (
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><!-- c --><a><?pi x?><b/></a><!-- d -->",
                "\u{feff}<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!-- c -->\n<a>\n  <?pi x?>\n  <b />\n</a>\n<!-- d -->",
            ),
            ("  <a/>", "<a />"),
            (
                "<?xml  version = '1.0'  encoding = 'utf-8' standalone='no' ?><a b='&#xFFFF;'>&#0;&#xFFFE;]]&gt;<?p   x ?></a>",
                "\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"no\"?>\n<a b=\"&#xFFFF;\">&#x0;&#xFFFE;]]&gt;<?p x ?></a>",
            ),
            ("<?xml version='1.00 '?><a/>", "<?xml version=\"1.00\"?>\n<a />"),
            (
                "<a xmlns:x='u'><b x:c='1'/><x:d xml:lang='e'/></a>",
                "<a xmlns:x=\"u\">\n  <b x:c=\"1\" />\n  <x:d xml:lang=\"e\" />\n</a>",
            ),
        ] {
            assert_eq!(to_xml(&super::read(read.as_bytes()).0), written);
        }
    }

    /// How much is kept of each.
    #[test]
    fn broken_files_keep_their_start() {
        for (xml, kept) in [
            ("", 0),
            ("<a><b></a>", 0),
            ("<a>", 0),
            ("<a>&nope;</a>", 0),
            ("<a b='1' b='2'/>", 0),
            ("<a x=1/>", 0),
            ("<a>1 < 2</a>", 0),
            ("<a>a & b</a>", 0),
            ("<a><!-- a -- b --></a>", 0),
            (" <?xml version='1.0'?><a/>", 0),
            ("<?xml version='1.0'?>", 1),
            ("<?xml version='1.0'?><a>", 1),
            ("<!-- c --><a><b></a>", 1),
            ("<a/>text", 1),
            ("<a/><b/>", 1),
            ("<a>\u{1}</a>", 0),
            ("<a b='\u{ffff}'/>", 0),
            ("<a/>\u{1}", 1),
            ("<a>]]></a>", 0),
            ("<a b='<'/>", 0),
            ("<a b='1'c='2'/>", 0),
            ("<a><a$b/></a>", 0),
            ("<a><1b/></a>", 0),
            ("<a><x:y/></a>", 0),
            ("<a><b xmlns:x='u'/><x:c/></a>", 0),
            ("<a x:y='1'/>", 0),
            ("<a xmlns:x=''/>", 0),
            ("<a>&#+65;</a>", 0),
            ("<a>&#x80000000;</a>", 0),
            ("<a><?xml x?></a>", 0),
            ("<a><!DOCTYPE a></a>", 0),
            ("<?xml version='1.1'?><a/>", 0),
            ("<?xml encoding='utf-8'?><a/>", 0),
            ("<?xml version='1.0'encoding='utf-8'?><a/>", 0),
        ] {
            let (nodes, read) = read(xml.as_bytes());
            assert_eq!((nodes.len(), read.is_err()), (kept, true), "{xml}");
        }
    }

    #[test]
    fn a_file_that_can_not_be_read_is_left_alone() {
        for (name, xml) in [
            ("empty", ""),
            ("broken", "<configuration>]]></configuration>"),
            ("cut", "<?xml version=\"1.0\"?><configuration><userSettings>"),
            (
                "section",
                "<configuration><setting name=\"Username\"><value>joe</value></setting></configuration>",
            ),
            (
                "encoding",
                "<?xml version=\"1.0\" encoding=\"iso-8859-1\"?><configuration/>",
            ),
            ("surrogate", "<configuration>&#xD800;</configuration>"),
            ("utf16le", "<\0c\0/\0>\0"),
            ("utf16be", "\0<\0c\0/\0>"),
        ] {
            let mut settings = load(name, xml);
            assert!(settings.problem.is_some());
            assert!(settings.save().is_err());
            assert_eq!(file(&settings), xml);
            std::fs::remove_dir_all(&settings.folder).unwrap();
        }
        for start in WIDE {
            assert!(nodes_of(&[start, b"a"].concat()).is_err());
        }
    }

    #[test]
    fn a_write_that_fails_leaves_the_file_whole() {
        let mut settings = load("full", NEW_FILE);
        settings.save().unwrap();
        let before = file(&settings);
        let new = format!("{}{FILE}.tmp", settings.folder);
        std::fs::create_dir(&new).unwrap();
        settings.set("Username", "joe");
        let error = settings.save().unwrap_err().to_string();
        assert!(error.ends_with(&format!(": '{new}'")), "{error}");
        assert_eq!(file(&settings), before);
        std::fs::remove_dir(&new).unwrap();
        settings.save().unwrap();
        assert_eq!(Settings::load(&settings.folder).text("Username"), "joe");
        std::fs::remove_dir_all(&settings.folder).unwrap();
    }

    #[test]
    fn values_are_read() {
        for (text, value) in [
            (" 7 ", Some(7)),
            ("0x1F", Some(31)),
            ("#ffffffff", Some(-1)),
            ("+5", Some(5)),
            ("", None),
            ("5.0", None),
        ] {
            assert_eq!(number(text), value, "{text}");
        }
        assert_eq!(
            (flag(" TRUE "), flag("false"), flag("1")),
            (Some(true), Some(false), None)
        );
    }
}
