//! XG's log: the console, `2026-01-31 18:05:00 INFO  App: …`, and the files of System › Log Files in
//! `logs/`, `2026-01-31 18:05:00.3|INFO|XG.Business.App|…`. A message is one line, whatever is in it,
//! and without the secrets.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Result, Write};
use std::ops::Range;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use regex::Regex;
use uuid::Uuid;

use crate::settings::make_private;

#[derive(Clone, Copy, PartialEq, PartialOrd)]
pub enum Level {
    /// nothing in XG logs at it, but `xg.trace.txt` starts here
    Trace,
    /// only for the files
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
}

/// The log levels of the setting.
pub const LEVELS: [(&str, Level); 3] = [("info", Level::Info), ("debug", Level::Debug), ("trace", Level::Trace)];

/// `logger` is a short name of `LOGGERS`, or a full one.
pub fn log(level: Level, logger: &str, message: &str) {
    write(level, logger, message, None);
}

/// With a text that only the console shows: the files, which the interface shows too, have a mask for it.
/// False when the console did not take it.
pub fn log_for_console(level: Level, logger: &str, message: &str, secret: &str) -> bool {
    write(level, logger, message, Some(secret))
}

fn write(level: Level, logger: &str, message: &str, secret: Option<&str>) -> bool {
    // it goes around cargo's capture, and a test reads many messages
    if cfg!(test) {
        return true;
    }
    let mut files = FILES.lock().unwrap();
    if level < files.as_ref().map_or(Level::Info, |files| files.level) {
        return false;
    }
    let mut is_shown = false;
    let message = clean(message, &SECRETS.read().unwrap());
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let time = date_time(now.as_secs() as i64);
    if level >= Level::Info {
        let short = logger.rsplit('.').next().unwrap_or_default();
        let line = format!("{time} {:<5} {short}: {message}\n", name(level));
        // SAFETY: XG never closes its console
        let console = unsafe { BorrowedFd::borrow_raw(libc::STDOUT_FILENO) };
        is_shown = CONSOLE.lock().unwrap().write(console, line.as_bytes());
    }
    if let Some(files) = files.as_mut() {
        let tenth = now.subsec_millis() / 100;
        let message = for_files(&message, secret);
        let line = format!("{time}.{tenth}|{}|{}|{message}\n", name(level), full_name(logger));
        files.write(level, &line);
    }
    is_shown
}

static CONSOLE: Mutex<Console> = Mutex::new(Console { is_read: true });

/// Nobody may read the container's log, and XG still has to run and to stop: it waits once, and then leaves
/// lines out until somebody reads again.
struct Console {
    is_read: bool,
}

impl Console {
    const PATIENCE: Duration = Duration::from_secs(1);
    /// a pipe that has room takes that much without a wait
    const PART: usize = libc::PIPE_BUF;

    /// Whether the line is written. A closed one stops nothing.
    fn write(&mut self, console: BorrowedFd, line: &[u8]) -> bool {
        for part in line.chunks(Self::PART) {
            let mut room = libc::pollfd {
                fd: console.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            let patience = if self.is_read { Self::PATIENCE } else { Duration::ZERO };
            // SAFETY: `room` is valid for the call
            self.is_read = unsafe { libc::poll(&mut room, 1, patience.as_millis() as i32) } > 0;
            if !self.is_read {
                return false;
            }
            // SAFETY: `part` is valid for its length
            if unsafe { libc::write(room.fd, part.as_ptr().cast(), part.len()) } != part.len() as isize {
                return false;
            }
        }
        true
    }
}

fn for_files(message: &str, secret: Option<&str>) -> String {
    secret.map_or(message.into(), |secret| message.replace(secret, MASK))
}

fn name(level: Level) -> &'static str {
    match level {
        Level::Trace => "TRACE",
        Level::Debug => "DEBUG",
        Level::Info => "INFO",
        Level::Warn => "WARN",
        Level::Error => "ERROR",
        Level::Fatal => "FATAL",
    }
}

/// The time on the clock of the machine, a while from now.
pub fn local_time_in(wait: Duration) -> String {
    let then = SystemTime::now() + wait;
    date_time(then.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64)
}

/// `yyyy-MM-dd HH:mm:ss` in local time
pub fn date_time(seconds: i64) -> String {
    let date = local(seconds);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        date.tm_year + 1900,
        date.tm_mon + 1,
        date.tm_mday,
        date.tm_hour,
        date.tm_min,
        date.tm_sec
    )
}

/// `TZ` as the user set it, for the commands of file handlers.
pub static USERS_TIME_ZONE: OnceLock<String> = OnceLock::new();

/// What `TZ` means: the name of a zone file, and UTC when there is no such file. musl would also
/// take a rule such as `UTC+2`, and `EST5EDT` for one without summer time.
fn time_zone(name: &str) -> String {
    let file = Path::new("/usr/share/zoneinfo").join(name.strip_prefix(':').unwrap_or(name));
    if file.is_file() {
        format!(":{}", file.display())
    } else {
        "UTC0".into()
    }
}

/// # Safety
/// Only while the program has a single thread.
pub unsafe fn set_time_zone() {
    if let Ok(name) = std::env::var("TZ") {
        // SAFETY: as above
        unsafe { std::env::set_var("TZ", time_zone(&name)) };
        let _ = USERS_TIME_ZONE.set(name);
    }
}

/// Seconds since 1970 in the time zone of `TZ`, else of the system.
pub fn local(seconds: i64) -> libc::tm {
    // SAFETY: both are valid for the call, and all zeros is a valid `tm`
    unsafe {
        let mut date: libc::tm = std::mem::zeroed();
        libc::localtime_r(&seconds, &mut date);
        date
    }
}

/// What stands before the names of those that log: the files have the full name. `Plugin` is there twice, the
/// one of IRC logs as `XG.Plugin.Irc.Plugin`.
const LOGGERS: [(&str, &str); 19] = [
    ("XG.Application", "Programm"),
    ("XG.Business", "App"),
    (
        "XG.Business.Helper",
        "Backups CertificateValidation DownloadHistory FileActions FileLogging FileSystem FreeSpace PassiveDcc \
         Process Showcases",
    ),
    ("XG.Business.Job", "BackupJob BotWatchdog"),
    ("XG.Config", "XgSettingsProvider"),
    ("XG.DB", "SqliteStore Storage"),
    ("XG.Plugin", "AWorker Scheduler"),
    (
        "XG.Plugin.Irc",
        "BotDownload ChannelText Download IrcConnection XdccClient",
    ),
    ("XG.Plugin.Irc.Job", "ConnectionWatcher"),
    (
        "XG.Plugin.Irc.Networks",
        "BotSearch NetworkDefinitions XdccEuSearch XdccSearchCom",
    ),
    ("XG.Plugin.Irc.Parser", "AParser"),
    ("XG.Plugin.Webserver", "HostOptions Plugin"),
    ("XG.Plugin.Webserver.Compat.Newznab", "NewznabHandler ShowcaseResolver"),
    (
        "XG.Plugin.Webserver.Compat.Sabnzbd",
        "CategoryFolders CompatJobStore CompatJobTracker JobFolders SabnzbdHandler",
    ),
    ("XG.Plugin.Webserver.Connect", "ConnectService"),
    ("XG.Plugin.Webserver.Kestrel", "KestrelHost SecurityGate"),
    ("XG.Plugin.Webserver.Search", "Packets"),
    ("XG.Plugin.Webserver.Security", "SecurityEnvironment SecuritySettings"),
    ("XG.Plugin.Webserver.V1", "ApiV1Module ConfigUpdate MessageForwarder"),
];

fn full_name(logger: &str) -> String {
    let known = LOGGERS
        .iter()
        .find(|(_, classes)| classes.split(' ').any(|class| class == logger));
    match known {
        Some((namespace, _)) => format!("{namespace}.{logger}"),
        None => logger.into(),
    }
}

// What is hidden

const MASK: &str = "[redacted]";
/// a shorter secret would hide ordinary words
const SHORTEST_SECRET: usize = 4;

/// of a longer one, only this much is looked for: no line of IRC has more
const LONGEST_SECRET: usize = 1024;

struct Secrets {
    /// whose they are, and what they are
    all: Vec<(&'static str, String)>,
    /// finds any of them
    found: Option<Regex>,
    /// not in the pattern: there is no limit on them, and a pattern of many takes long to make
    api_keys: BTreeSet<Uuid>,
}

static SECRETS: RwLock<Secrets> = RwLock::new(Secrets::new());

/// The secrets of one owner, in place of those it had: `nickserv`, `resettoken`, `connect`. It can take
/// a while, and who logs meanwhile does not wait for it.
pub fn set_secrets(owner: &'static str, secrets: impl IntoIterator<Item = String>) {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap();
    let mut all = SECRETS.read().unwrap().all.clone();
    let found = replace(&mut all, owner, secrets);
    let mut known = SECRETS.write().unwrap();
    (known.all, known.found) = (all, found);
}

pub fn set_api_keys(keys: impl IntoIterator<Item = Uuid>) {
    let keys = keys.into_iter().collect();
    SECRETS.write().unwrap().api_keys = keys;
}

impl Secrets {
    const fn new() -> Secrets {
        Secrets {
            all: Vec::new(),
            found: None,
            api_keys: BTreeSet::new(),
        }
    }

    /// Where they are in a text, in its order. Two can overlap.
    fn places(&self, text: &str) -> Vec<Range<usize>> {
        let found = self.found.iter().flat_map(|found| found.find_iter(text));
        let mut places: Vec<_> = found.map(|found| found.range()).collect();
        if !self.api_keys.is_empty() {
            let bytes = text.as_bytes();
            let keys = (0..bytes.len()).filter_map(|at| Some(at..at + self.api_key(&bytes[at..])?));
            places.extend(keys);
            places.sort_by_key(|place| place.start);
        }
        places
    }

    /// How long the API key is that a text starts with: with or without its dashes, in any case, and each
    /// sign as in `any_form()`.
    fn api_key(&self, text: &[u8]) -> Option<usize> {
        let mut key = [0; 36];
        let mut end = 0;
        for at in 0..key.len() {
            let number = |digits: &[u8]| u8::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok();
            let (sign, length) = match &text[end..] {
                [b'%', digits @ ..] => (number(digits.get(..2)?)?, 3),
                [b'\\', b'u', b'0', b'0', digits @ ..] => (number(digits.get(..2)?)?, 6),
                [sign, ..] => (*sign, 1),
                [] => return None,
            };
            if !sign.is_ascii_hexdigit() && sign != b'-' {
                return None;
            }
            key[at] = sign;
            end += length;
            let is_key = |key| Uuid::try_parse_ascii(key).is_ok_and(|key| self.api_keys.contains(&key));
            if matches!(at + 1, 32 | 36) && is_key(&key[..=at]) {
                return Some(end);
            }
        }
        None
    }
}

/// Puts the secrets of one owner in place of those it had. A pattern that finds any secret of all.
fn replace(
    all: &mut Vec<(&'static str, String)>,
    owner: &'static str,
    secrets: impl IntoIterator<Item = String>,
) -> Option<Regex> {
    all.retain(|(of, _)| *of != owner);
    let long = |secret: &String| secret.encode_utf16().count() >= SHORTEST_SECRET;
    let secrets = secrets.into_iter().filter(long);
    all.extend(secrets.map(|secret| (owner, secret)));
    // the longest first: a secret that contains another is hidden whole
    all.sort_by_key(|(_, secret)| std::cmp::Reverse(secret.len()));
    let pattern = |secret: &str| secret.chars().take(LONGEST_SECRET).map(any_form).collect();
    let patterns: Vec<String> = all.iter().map(|(_, secret)| pattern(secret)).collect();
    let regex = regex::RegexBuilder::new(&patterns.join("|"))
        .size_limit(usize::MAX)
        .build();
    (!patterns.is_empty()).then(|| regex.unwrap())
}

/// A pattern for a sign as it is, in JSON (`\"`, `\u0022`) or in a URL (`%22`).
fn any_form(sign: char) -> String {
    let mut units = [0; 2];
    let units = sign.encode_utf16(&mut units).iter();
    let json: String = units.map(|unit| format!(r"\\u(?i:{unit:04x})")).collect();
    let mut bytes = [0; 4];
    let bytes = sign.encode_utf8(&mut bytes).bytes();
    let url: String = bytes.map(|byte| format!("%(?i:{byte:02x})")).collect();
    let short = match sign {
        '"' | '\\' | '/' => format!(r"|\\{}", regex::escape(&sign.to_string())),
        '\t' => r"|\\t".into(),
        ' ' => r"|\+".into(),
        _ => String::new(),
    };
    format!("(?:{}|{json}|{url}{short})", regex::escape(&sign.to_string()))
}

/// The text without what the log hides.
pub fn redacted(text: &str) -> String {
    redact(text, &SECRETS.read().unwrap())
}

/// Without the secrets, and in one line: a blank for each control character and line separator.
fn clean(message: &str, secrets: &Secrets) -> String {
    let text = redact(message, secrets);
    text.replace(|c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'), " ")
}

fn redact(message: &str, secrets: &Secrets) -> String {
    static PARAMETER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)((?:(?-u:\b)(?:apikey|api_key|password|passwort|pass|token)|\[redacted\])=)[^&\s"']+"#)
            .unwrap()
    });
    let (mut text, mut end) = (String::new(), 0);
    for place in secrets.places(message) {
        // one that overlaps the one before is hidden with it
        if place.start >= end {
            text += &message[end..place.start];
            text += MASK;
        }
        end = end.max(place.end);
    }
    text += &message[end..];
    // after them: it ends at a blank, and a secret can have one. One that is such a word hid the name too
    PARAMETER.replace_all(&text, "${1}[redacted]").into_owned()
}

// The files

const FILE_NAMES: [(&str, Level); 3] = [
    ("xg", Level::Info),
    ("xg.debug", Level::Debug),
    ("xg.trace", Level::Trace),
];

static FILES: Mutex<Option<Files>> = Mutex::new(None);

struct Files {
    folder: PathBuf,
    level: Level,
    /// a file of this many bytes becomes `xg.1.txt`
    limit: u64,
    /// how many of them there are at most
    rotate: u32,
    open: Vec<LogFile>,
}

struct LogFile {
    name: &'static str,
    from: Level,
    file: File,
    size: u64,
}

/// A file of System › Log Files.
pub struct About {
    pub name: String,
    pub modified: SystemTime,
    pub size: u64,
}

/// Opens the files, from Info on.
pub fn start(folder: &str, size_limit: i32, rotate: i32) -> Result<()> {
    let mut files = Files {
        folder: format!("{folder}logs").into(),
        level: Level::Info,
        limit: 0,
        rotate: 0,
        open: Vec::new(),
    };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&files.folder)?;
    let opened = files.set(Level::Info, size_limit, rotate);
    let open = files.make_private();
    if opened.is_ok() {
        *FILES.lock().unwrap() = Some(files);
    }
    // a network share can refuse it
    for (path, error) in open {
        let message = format!("Main() can not make {path} readable by XG's user only: {error}");
        log(Level::Warn, "Programm", &message);
    }
    opened
}

/// Another level, size limit or number of archives, at once. Whether the level is another one.
pub fn set(level: Option<&str>, size_limit: i32, rotate: i32) -> Result<bool> {
    let known = LEVELS.iter().find(|(name, _)| Some(*name) == level);
    let level = known.map_or(Level::Info, |(_, level)| *level);
    let mut files = FILES.lock().unwrap();
    let Some(files) = files.as_mut() else { return Ok(false) };
    let changed = files.level != level;
    files.set(level, size_limit, rotate)?;
    Ok(changed)
}

/// info, debug or trace: what the files are written at.
pub fn level() -> &'static str {
    let level = FILES.lock().unwrap().as_ref().map_or(Level::Info, |files| files.level);
    LEVELS
        .iter()
        .find(|(_, known)| *known == level)
        .map_or("info", |(name, _)| name)
}

/// The log files, the newest first.
pub fn files() -> Vec<About> {
    folder().map_or(Vec::new(), |folder| list(&folder))
}

/// Who asks for it reads the disk without the lock, which every line of the log needs.
fn folder() -> Option<PathBuf> {
    FILES.lock().unwrap().as_ref().map(|files| files.folder.clone())
}

/// A log file by its name; none for what is no name of one.
pub fn path_of(name: &str) -> Option<PathBuf> {
    let path = folder()?.join(name);
    (is_file_name(name) && path.is_file()).then_some(path)
}

/// Deletes every log file, the open ones start again empty: how many there were.
pub fn clear() -> usize {
    FILES.lock().unwrap().as_mut().map_or(0, Files::clear)
}

/// The only check before a name becomes a path.
fn is_file_name(name: &str) -> bool {
    let stem = name.strip_suffix(".txt").unwrap_or_default();
    !stem.is_empty() && stem.bytes().all(|c| c.is_ascii_alphanumeric() || b"-.".contains(&c))
}

impl Files {
    fn set(&mut self, level: Level, size_limit: i32, rotate: i32) -> Result<()> {
        self.level = level;
        self.limit = size_limit.clamp(1, 10) as u64 * 1024 * 1024;
        self.rotate = rotate.clamp(1, 100) as u32;
        self.open.retain(|file| file.from >= level);
        self.open_missing()
    }

    /// The files of the level: one is made as it is opened.
    fn open_missing(&mut self) -> Result<()> {
        for (name, from) in FILE_NAMES {
            if from >= self.level && !self.open.iter().any(|file| file.name == name) {
                let (file, size) = open(&self.folder, name)?;
                self.open.push(LogFile { name, from, file, size });
            }
        }
        Ok(())
    }

    fn write(&mut self, level: Level, line: &str) {
        for log in self.open.iter_mut().filter(|log| level >= log.from) {
            if log.size >= self.limit
                && let Ok((file, size)) = roll(&self.folder, log.name, self.rotate)
            {
                (log.file, log.size) = (file, size);
            }
            match log.file.write_all(line.as_bytes()) {
                Ok(()) => log.size += line.len() as u64,
                // a full disk: half a line would run into the next one
                Err(_) => {
                    let _ = log.file.set_len(log.size);
                }
            }
        }
    }

    /// The folder, and the files that are there: those that other users can still read, and why.
    fn make_private(&self) -> Vec<(String, std::io::Error)> {
        let files = list(&self.folder).into_iter().map(|file| self.folder.join(file.name));
        let all = [self.folder.clone()].into_iter().chain(files);
        all.filter_map(|path| Some((path.display().to_string(), make_private(&path).err()?)))
            .collect()
    }

    fn clear(&mut self) -> usize {
        let deleted = |file: &About| std::fs::remove_file(self.folder.join(&file.name)).is_ok();
        let count = list(&self.folder).into_iter().filter(deleted).count();
        self.open.clear();
        // one that can not be made again is gone, as on a full disk; the console still has the log
        let _ = self.open_missing();
        count
    }
}

fn list(folder: &Path) -> Vec<About> {
    let mut files: Vec<About> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok().filter(|name| is_file_name(name))?;
            let about = std::fs::metadata(entry.path()).ok().filter(|about| about.is_file())?;
            Some(About {
                name,
                modified: about.modified().ok()?,
                size: about.len(),
            })
        })
        .collect();
    files.sort_by_key(|file| std::cmp::Reverse(file.modified));
    files
}

fn open(folder: &Path, name: &str) -> Result<(File, u64)> {
    let path = folder.join(format!("{name}.txt"));
    let file = OpenOptions::new().append(true).create(true).mode(0o600).open(path)?;
    let size = file.metadata()?.len();
    Ok((file, size))
}

/// `xg.txt` becomes `xg.1.txt`, that one `xg.2.txt` and so on, the one after the last is overwritten.
/// The numbers move up only below the first that is free: when XG was stopped in the middle, the next
/// time goes on there and nothing is lost.
fn roll(folder: &Path, name: &str, rotate: u32) -> Result<(File, u64)> {
    let archive = |number: u32| folder.join(format!("{name}.{number}.txt"));
    let free = (1..rotate).find(|&number| !archive(number).exists()).unwrap_or(rotate);
    for number in (1..free).rev() {
        std::fs::rename(archive(number), archive(number + 1))?;
    }
    match std::fs::rename(folder.join(format!("{name}.txt")), archive(1)) {
        // someone deleted it
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    // those of a larger Log Rotate
    for number in rotate + 1.. {
        if std::fs::remove_file(archive(number)).is_err() {
            break;
        }
    }
    open(folder, name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::Folder;

    fn files(folder: &Folder, level: Level, limit: u64, rotate: u32) -> Files {
        let mut files = Files {
            folder: folder.0.clone(),
            level,
            limit,
            rotate,
            open: Vec::new(),
        };
        files.open_missing().unwrap();
        files
    }

    fn read(folder: &Folder, name: &str) -> String {
        std::fs::read_to_string(folder.0.join(name)).unwrap_or_default()
    }

    fn names(files: &Files) -> Vec<String> {
        let mut names: Vec<String> = list(&files.folder).into_iter().map(|file| file.name).collect();
        names.sort();
        names
    }

    #[test]
    fn a_console_that_nobody_reads_holds_nothing_up() {
        use std::io::Read;
        use std::os::fd::AsFd;
        let (mut reader, writer) = std::io::pipe().unwrap();
        let (ended, end) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut console = Console { is_read: true };
            // more than a pipe holds
            for _ in 0..1000 {
                console.write(writer.as_fd(), format!("{}\n", "x".repeat(999)).as_bytes());
            }
            ended.send((console, writer)).unwrap();
        });
        let ended = end.recv_timeout(Duration::from_secs(20));
        let (mut console, writer) = ended.expect("it waits for a reader");
        assert!(!console.is_read && !console.write(writer.as_fd(), b"left out\n"));
        reader.read_exact(&mut [0; 30_000]).unwrap();
        assert!(console.write(writer.as_fd(), b"again\n") && console.is_read);
        drop(writer);
        let mut rest = String::new();
        reader.read_to_string(&mut rest).unwrap();
        assert!(rest.ends_with("x\nagain\n"), "{:?}", &rest[rest.len() - 20..]);
    }

    #[test]
    fn a_text_for_the_console_is_masked_in_the_files() {
        assert_eq!(for_files("token: aB3 valid", Some("aB3")), "token: [redacted] valid");
        assert_eq!(for_files("token: aB3 valid", None), "token: aB3 valid");
    }

    #[test]
    fn only_a_zone_file_is_a_time_zone() {
        for (name, zone) in [
            ("Europe/Rome", ":/usr/share/zoneinfo/Europe/Rome"),
            (":Europe/Rome", ":/usr/share/zoneinfo/Europe/Rome"),
            ("EST5EDT", ":/usr/share/zoneinfo/EST5EDT"),
            ("Nowhere/Town", "UTC0"),
            ("Europe", "UTC0"),
            ("UTC+2", "UTC0"),
            ("", "UTC0"),
        ] {
            assert_eq!(time_zone(name), zone, "{name}");
        }
    }

    #[test]
    fn a_logger_has_its_full_name_in_the_files() {
        for (name, full) in [
            ("App", "XG.Business.App"),
            ("Process", "XG.Business.Helper.Process"),
            ("XdccClient", "XG.Plugin.Irc.XdccClient"),
            ("Plugin", "XG.Plugin.Webserver.Plugin"),
            ("XG.Plugin.Irc.Plugin", "XG.Plugin.Irc.Plugin"),
            ("Auth", "Auth"),
        ] {
            assert_eq!(full_name(name), full);
        }
    }

    fn set(secrets: &mut Secrets, owner: &'static str, new: impl IntoIterator<Item = String>) {
        secrets.found = replace(&mut secrets.all, owner, new);
    }

    #[test]
    fn the_secrets_and_the_parameters_are_hidden() {
        let mut secrets = Secrets::new();
        set(
            &mut secrets,
            "nickserv",
            ["hunter22", "hunter22-longer", "two words"].map(String::from),
        );
        for (text, hidden) in [
            (
                "WriteLine(PRIVMSG Services :IDENTIFY hunter22)",
                "WriteLine(PRIVMSG Services :IDENTIFY [redacted])",
            ),
            ("hunter22-longer", "[redacted]"),
            (
                "GET /api?t=search&apikey=0123-4567&q=x",
                "GET /api?t=search&apikey=[redacted]&q=x",
            ),
            ("password=two words&x", "password=[redacted]&x"),
            ("password=s3cret Pass=other", "password=[redacted] Pass=[redacted]"),
            ("compass=north", "compass=north"),
        ] {
            assert_eq!(clean(text, &secrets), hidden);
        }
        // a secret that is the name of a parameter does not open what follows
        set(&mut secrets, "nickserv", ["password".to_string()]);
        assert_eq!(
            clean("GET /?password=other&x", &secrets),
            "GET /?[redacted]=[redacted]&x"
        );

        // a new password replaces the old one of the same owner; a short one would hide ordinary words
        set(&mut secrets, "nickserv", ["hunter22", "abc"].map(String::from));
        set(&mut secrets, "nickserv", ["newpass1".to_string()]);
        assert_eq!(
            clean("newpass1 NEWPASS1 hunter22 abc", &secrets),
            "[redacted] NEWPASS1 hunter22 abc"
        );
        set(&mut secrets, "nickserv", []);
        assert_eq!(clean("newpass1", &secrets), "newpass1");
    }

    #[test]
    fn a_secret_is_hidden_in_json_and_in_a_url() {
        let secret = "a\"b\\c d/é+😀%25&";
        let mut secrets = Secrets::new();
        set(&mut secrets, "nickserv", [secret.to_string()]);
        for text in [
            secret,
            serde_json::to_string(secret).unwrap().trim_matches('"'),
            r"a\u0022b\\c d\/\u00E9\u002b\ud83d\ude00%25\u0026",
            "a%22b%5Cc%20d%2F%C3%A9%2B%F0%9F%98%80%2525%26",
            "a%22b%5cc+d/%c3%a9%2b%f0%9f%98%80%2525%26",
        ] {
            assert_eq!(clean(&format!("x {text} y"), &secrets), "x [redacted] y");
        }
        // the longest that the page takes
        set(&mut secrets, "nickserv", ["é".repeat(1024)]);
        assert_eq!(clean(&"é".repeat(1024), &secrets), "[redacted]");
    }

    #[test]
    fn an_api_key_is_hidden_in_any_form() {
        let key = "0f8fad5b-d9cb-469f-a165-70867728950e";
        let simple = key.replace('-', "");
        let mut secrets = Secrets::new();
        secrets.api_keys = (0..10_000)
            .map(|n| Uuid::from_u128(n | 0xf << 124))
            .chain([key.parse().unwrap()])
            .collect();
        for text in [
            key.to_string(),
            key.to_uppercase(),
            simple.to_uppercase(),
            key.replace('-', "%2D"),
            key.replace('-', "%2d").replace('f', "%46"),
            simple.replace('a', "\\u0061").replace('b', "\\u0042"),
            format!("f{:031x}", 9_999),
        ] {
            // also right after other digits, and next to a sign that is no key
            for (before, after) in [("x ", " y"), ("ab-", "0f"), ("é%", "%"), ("\\u00", "é"), ("%3D", "")] {
                let hidden = format!("{before}[redacted]{after}");
                assert_eq!(clean(&format!("{before}{text}{after}"), &secrets), hidden);
            }
        }
        let other = "0f8fad5b-d9cb-469f-a165-70867728950f 0f8fad5bd9cb-469f-a165-70867728950e %0 \\u00";
        assert_eq!(clean(other, &secrets), other);
        // a longer secret with a key in it, and one that ends within a key
        set(&mut secrets, "connect", [format!("hook/{key}/end"), "word0f8f".into()]);
        assert_eq!(
            clean(&format!("hook/{key}/end word{key}"), &secrets),
            "[redacted] [redacted]"
        );
    }

    #[test]
    fn only_the_user_of_xg_reads_the_files() {
        use std::os::unix::fs::PermissionsExt;
        let folder = Folder::new();
        let mode = |name: &str| std::fs::metadata(folder.0.join(name)).unwrap().permissions().mode() & 0o777;
        for name in ["xg.txt", "xg.1.txt"] {
            std::fs::write(folder.0.join(name), "old\n").unwrap();
            std::fs::set_permissions(folder.0.join(name), std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        std::fs::set_permissions(&folder.0, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut files = files(&folder, Level::Debug, 1, 5);
        assert!(files.make_private().is_empty());
        files.write(Level::Info, "new\n");
        assert_eq!(mode(""), 0o700);
        for name in ["xg.txt", "xg.1.txt", "xg.2.txt", "xg.debug.txt"] {
            assert_eq!(mode(name), 0o600, "{name}");
        }
        files.clear();
        assert_eq!(mode("xg.txt"), 0o600);
        // a folder that is not there is said, and no reason to stop
        files.folder = folder.0.join("missing");
        assert_eq!(files.make_private().len(), 1);
    }

    #[test]
    fn a_text_of_a_stranger_stays_in_its_line() {
        let packet = "a\u{b}b\u{c}c\u{85}d\u{2028}e\u{2029}f\r\ng\u{1b}[31mh\0i\u{7f}";
        assert_eq!(clean(packet, &Secrets::new()), "a b c d e f  g [31mh i ");
    }

    #[test]
    fn the_files_follow_the_level() {
        let folder = Folder::new();
        let mut files = files(&folder, Level::Info, 1, 50);
        files.set(Level::Info, 1, 50).unwrap();
        files.write(Level::Info, "info\n");
        files.write(Level::Debug, "debug\n");
        assert_eq!(names(&files), ["xg.txt"]);
        assert_eq!(read(&folder, "xg.txt"), "info\n");

        files.set(Level::Debug, 1, 50).unwrap();
        files.write(Level::Debug, "debug 2\n");
        assert_eq!(names(&files), ["xg.debug.txt", "xg.txt"]);
        assert_eq!(read(&folder, "xg.debug.txt"), "debug 2\n");
        assert_eq!(read(&folder, "xg.txt"), "info\n");

        files.set(Level::Trace, 1, 50).unwrap();
        assert_eq!(names(&files), ["xg.debug.txt", "xg.trace.txt", "xg.txt"]);

        // the files written stay until they are cleared
        files.set(Level::Info, 1, 50).unwrap();
        files.write(Level::Debug, "debug 3\n");
        assert_eq!(read(&folder, "xg.debug.txt"), "debug 2\n");
    }

    #[test]
    fn full_files_move_up() {
        let folder = Folder::new();
        let mut files = files(&folder, Level::Info, 10, 3);
        for line in 1..=9 {
            files.write(Level::Info, &format!("line {line}\n"));
        }
        // a file is full once it has the size, so with two lines here
        assert_eq!(names(&files), ["xg.1.txt", "xg.2.txt", "xg.3.txt", "xg.txt"]);
        assert_eq!(read(&folder, "xg.txt"), "line 9\n");
        assert_eq!(read(&folder, "xg.1.txt"), "line 7\nline 8\n");
        assert_eq!(read(&folder, "xg.3.txt"), "line 3\nline 4\n");

        // fewer of them from now on, and after a start the size goes on
        files.rotate = 1;
        files.open.clear();
        files.open_missing().unwrap();
        files.write(Level::Info, "line 10\n");
        files.write(Level::Info, "line 11\n");
        assert_eq!(names(&files), ["xg.1.txt", "xg.txt"]);
        assert_eq!(read(&folder, "xg.1.txt"), "line 9\nline 10\n");
    }

    #[test]
    fn a_rotation_that_was_stopped_goes_on() {
        let folder = Folder::new();
        let mut files = files(&folder, Level::Info, 1, 5);
        files.write(Level::Info, "new\n");
        // 3 had become 4, and 2 become 3
        for (name, text) in [("xg.1.txt", "1"), ("xg.3.txt", "2"), ("xg.4.txt", "3")] {
            std::fs::write(folder.0.join(name), text).unwrap();
        }
        files.write(Level::Info, "newer\n");
        for (name, text) in [
            ("xg.txt", "newer\n"),
            ("xg.1.txt", "new\n"),
            ("xg.2.txt", "1"),
            ("xg.3.txt", "2"),
            ("xg.4.txt", "3"),
        ] {
            assert_eq!(read(&folder, name), text, "{name}");
        }
    }

    #[test]
    fn cleared_files_start_again() {
        let folder = Folder::new();
        let mut files = files(&folder, Level::Debug, 1000, 50);
        files.write(Level::Debug, "before\n");
        std::fs::write(folder.0.join("xg.1.txt"), "an archive").unwrap();
        std::fs::write(folder.0.join("notes.md"), "not a log").unwrap();
        assert_eq!(files.clear(), 3);
        files.write(Level::Info, "after\n");
        assert_eq!(names(&files), ["xg.debug.txt", "xg.txt"]);
        assert_eq!(read(&folder, "xg.debug.txt"), "after\n");
        assert_eq!(read(&folder, "notes.md"), "not a log");
    }

    #[test]
    fn only_names_of_log_files() {
        for (name, right) in [
            ("xg.txt", true),
            ("xg.debug.12.txt", true),
            ("..txt", true),
            ("notes.md", false),
            (".txt", false),
            ("../xg.config", false),
            ("..%2Fxg.txt", false),
            ("sub/xg.txt", false),
            ("xg.txt\n", false),
            ("", false),
        ] {
            assert_eq!(is_file_name(name), right, "{name}");
        }
    }
}
