//! System › Backup: a zip with the store, `xg.config`, `arr-jobs.json` and `INFO`, in `manual/` or
//! `scheduled/` of the Backup Folder. A restore checks a zip and leaves its files as `*.restore` beside
//! XG's; the next start puts them in place before it reads any, when this XG prepared them, and keeps the old ones as `*.pre-restore`.
//! It also restores the backups of XG 3.4 to 4.0.
//!
//! All of it waits for the disk: never on the thread of the web server.

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::digest;
use regex::Regex;
use serde::Serialize;
use serde::de::IgnoredAny;
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter};

use crate::App;
use crate::log::{Level, date_time, local, log};
use crate::login::{self, sha256};
use crate::model::iso;
use crate::settings::{self, Settings};
use crate::store::{self, XG_VERSION};

const STORE: &str = "xgobjects.sqlite";
const CONFIG: &str = "xg.config";
const JOBS: &str = "arr-jobs.json";
const INFO: &str = "INFO";

/// The largest zip that is taken from an upload.
pub const MAX_UPLOAD: u64 = 500 * 1024 * 1024;
/// The largest store that a restore takes: 500,000 packets need 140 MB.
const MAX_STORE: u64 = 512 * 1024 * 1024;
/// What a backup holds, in the order a restore puts it in place, and how large each may be.
const ENTRIES: [(&str, u64); 4] = [
    (STORE, MAX_STORE),
    (CONFIG, 4 * 1024 * 1024),
    // 1000 jobs that ended, each with hundreds of other packets, and more
    (JOBS, 32 * 1024 * 1024),
    (INFO, 4 * 1024),
];

/// XG keeps 1000 that ended. Each takes some memory at every start.
const MAX_JOBS: usize = 20_000;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// An unfinished backup is younger: another XG may write to the same folder.
const STALE: Duration = DAY;

const RESTORE: &str = ".restore";
const ASIDE: &str = ".restoring";
const KEPT: &str = ".pre-restore";
/// The files of a restore that waits, with their hashes, signed by the XG that prepared it: a start takes no
/// others. It goes when they are in place.
const PREPARED: &str = "restore.signed";
/// Here a restore unpacks its zip. While it is there, not every `*.restore` may be in place.
const UNPACKED: &str = "restore.tmp";

/// The name of an upload starts with it.
const UPLOADED: &str = "restore-upload-";

/// What the backups of an XG share.
#[derive(Default)]
pub struct Backups {
    /// one backup or restore at a time
    one: Mutex<()>,
    /// XG stops: a backup or a restore that runs gives up
    pub stopping: AtomicBool,
}

impl Backups {
    /// Until no backup or restore runs.
    pub fn wait(&self) {
        drop(self.one.lock());
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Scheduled,
    Manual,
}

#[derive(Debug)]
pub struct Backup {
    pub name: String,
    pub path: PathBuf,
    pub kind: Kind,
    size: u64,
    /// the file's last write: a restart does not start the interval again
    time: SystemTime,
}

/// As /api/v1 has a backup.
#[derive(Serialize)]
pub struct BackupResource {
    id: i32,
    name: String,
    /// the zip, below /api/v1
    path: String,
    r#type: &'static str,
    size: u64,
    time: String,
}

impl Kind {
    pub fn folder(self) -> &'static str {
        match self {
            Kind::Scheduled => "scheduled",
            Kind::Manual => "manual",
        }
    }
}

impl Backup {
    /// The same in every run.
    pub fn id(&self) -> i32 {
        let hash = sha256(&format!("{:?}/{}", self.kind, self.name));
        i32::from_le_bytes([hash[0], hash[1], hash[2], hash[3]]) & i32::MAX
    }

    pub fn resource(self) -> BackupResource {
        let id = self.id();
        BackupResource {
            id,
            path: format!("/system/backup/{id}/file"),
            r#type: self.kind.folder(),
            size: self.size,
            time: iso(self.time),
            name: self.name,
        }
    }
}

/// `xg_2026.01.31_1805.zip`, also with `_(1)`, or the name an older XG gave: nothing else in the folder is
/// a backup.
fn is_name(name: &str) -> bool {
    static NAME: LazyLock<Regex> = LazyLock::new(|| {
        let date = r"[0-9]{4}\.[0-9]{2}\.[0-9]{2}_";
        let time = r"[0-9]{2}\.[0-9]{2}\.[0-9]{2}";
        Regex::new(&format!(
            r"(?i)^xg_({date}[0-9]{{4}}(_\([0-9]+\))?|backup_v[0-9.]+_{date}{time}(_[0-9]+)?)\.zip$"
        ))
        .unwrap()
    });
    NAME.is_match(name)
}

pub fn folder_of(settings: &Settings) -> PathBuf {
    let folder = match settings.text("BackupFolder").trim() {
        "" => "Backups",
        folder => folder,
    };
    // an absolute one is taken as it is
    Path::new(&settings.folder).join(folder)
}

/// The backups of both kinds, the newest first.
pub fn list(app: &App) -> Vec<Backup> {
    let folder = folder_of(&app.settings.lock().unwrap());
    let mut backups = Vec::new();
    for kind in [Kind::Scheduled, Kind::Manual] {
        let entries = fs::read_dir(folder.join(kind.folder())).into_iter().flatten().flatten();
        backups.extend(entries.filter_map(|entry| {
            let name = entry.file_name().into_string().ok().filter(|name| is_name(name))?;
            about(entry.path(), name, kind)
        }));
    }
    backups.sort_by_key(|backup| std::cmp::Reverse(backup.time));
    backups
}

fn about(path: PathBuf, name: String, kind: Kind) -> Option<Backup> {
    let about = fs::metadata(&path).ok().filter(fs::Metadata::is_file)?;
    Some(Backup {
        name,
        kind,
        size: about.len(),
        time: about.modified().ok()?,
        path,
    })
}

pub fn find(app: &App, id: i32) -> Option<Backup> {
    list(app).into_iter().find(|backup| backup.id() == id)
}

pub fn remove(app: &App, backup: &Backup) -> io::Result<()> {
    let _one = app.backups.one.lock().unwrap();
    fs::remove_file(&backup.path)?;
    log(Level::Info, "Backups", &format!("Remove() backup {}", backup.name));
    Ok(())
}

/// The files of a backup that is not finished: they go, whatever happens.
struct Unfinished([PathBuf; 3]);

impl Drop for Unfinished {
    fn drop(&mut self) {
        for path in &self.0 {
            if let Err(error) = fs::remove_file(path)
                && error.kind() != ErrorKind::NotFound
            {
                log(Level::Warn, "Backups", &format!("Delete() {}: {error}", path.display()));
            }
        }
    }
}

/// What a backup of this name writes before it has its name: the zip, the journal of the store's copy, the
/// copy. That one is there first and goes last: it takes the name, for the XGs that share the folder.
fn unfinished(folder: &Path, name: &str) -> [PathBuf; 3] {
    [
        folder.join(format!("{name}.tmp")),
        folder.join(format!(".{name}.sqlite-journal")),
        folder.join(format!(".{name}.sqlite")),
    ]
}

/// Those of a backup that a stop of XG cut.
fn remove_stale(folder: &Path) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let file = entry.file_name().to_string_lossy().into_owned();
        let name = file.strip_suffix(".tmp").or_else(|| {
            let name = file.strip_prefix('.')?;
            name.strip_suffix(".sqlite").or(name.strip_suffix(".sqlite-journal"))
        });
        let modified = entry.metadata().and_then(|about| about.modified());
        let old = modified.is_ok_and(|time| time.elapsed().is_ok_and(|age| age > STALE));
        if old && name.is_some_and(is_name) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// A zip that comes as an upload, in XG's data folder: the image of XG has no other one. It goes with this.
pub struct Upload(pub PathBuf);

impl Upload {
    pub fn new(app: &App) -> io::Result<(Upload, File)> {
        let data = app.settings.lock().unwrap().folder.clone();
        let path = Path::new(&data).join(format!("{UPLOADED}{}.zip", Uuid::new_v4()));
        let file = private(&path)?;
        Ok((Upload(path), file))
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// A new file that only XG's user reads: it holds passwords.
fn private(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
}

/// Fails once XG stops.
struct Stoppable<'a, R>(R, &'a AtomicBool);

impl<R: Read> Read for Stoppable<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.1.load(Ordering::Relaxed) {
            return Err(io::Error::other("XG is stopping"));
        }
        self.0.read(buffer)
    }
}

pub fn create(app: &App, kind: Kind) -> Result<Backup, String> {
    let _one = app.backups.one.lock().unwrap();
    let (data, folder) = {
        // each change is in xg.config before it counts
        let settings = app.settings.lock().unwrap();
        if let Some(problem) = &settings.problem {
            return Err(format!("{CONFIG} can not be read: {problem}"));
        }
        (settings.folder.clone(), folder_of(&settings).join(kind.folder()))
    };
    app.save_store()?;
    let failed = |error: io::Error| format!("the backup in {} failed: {error}", folder.display());
    fs::create_dir_all(&folder).map_err(failed)?;
    remove_stale(&folder);

    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let now = date_time(seconds);
    let stem = format!("xg_{}_{}{}", now[..10].replace('-', "."), &now[11..13], &now[14..16]);
    // a second one in the same minute, or one that another XG makes now
    let mut number = 0;
    let (name, files) = loop {
        let name = match number {
            0 => format!("{stem}.zip"),
            _ => format!("{stem}_({number}).zip"),
        };
        number += 1;
        let files = unfinished(&folder, &name);
        match private(&files[2]) {
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            made => made.map_err(failed)?,
        };
        // only now they are of this backup
        let files = Unfinished(files);
        if !folder.join(&name).exists() {
            break (name, files);
        }
    };
    let path = folder.join(&name);
    let [zip, _, copy] = &files.0;

    store::copy(&format!("{data}{STORE}"), &copy.to_string_lossy()).map_err(|error| {
        format!(
            "the copy of the store in {} failed: {}",
            folder.display(),
            store::describe(&error)
        )
    })?;
    let size = fs::metadata(copy).map_err(failed)?.len();
    if size > MAX_STORE {
        let message = format!(
            "Create() the store has {size} bytes, more than a restore takes ({MAX_STORE}): this backup can not be \
             restored by XG"
        );
        log(Level::Warn, "Backups", &message);
    }
    let sources = [
        (STORE, copy.clone()),
        (CONFIG, format!("{data}{CONFIG}").into()),
        (JOBS, format!("{data}{JOBS}").into()),
    ];
    let info = format!("v{XG_VERSION}\n{now}\n");
    pack(zip, &sources, &info, seconds, &app.backups.stopping).map_err(failed)?;
    fs::rename(zip, &path).map_err(failed)?;

    let backup = about(path, name, kind).ok_or("the backup is gone")?;
    let message = format!(
        "Create() {} backup {}, {} bytes",
        kind.folder(),
        backup.name,
        backup.size
    );
    log(Level::Info, "Backups", &message);
    Ok(backup)
}

fn pack(path: &Path, sources: &[(&str, PathBuf)], info: &str, time: i64, stopping: &AtomicBool) -> io::Result<()> {
    let tm = local(time);
    let time = DateTime::from_date_and_time(
        (tm.tm_year + 1900) as u16,
        (tm.tm_mon + 1) as u8,
        tm.tm_mday as u8,
        tm.tm_hour as u8,
        tm.tm_min as u8,
        tm.tm_sec as u8,
    );
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .last_modified_time(time.unwrap_or_default())
        .unix_permissions(0o600);
    let mut zip = ZipWriter::new(private(path)?);
    for (name, source) in sources {
        let source = match File::open(source) {
            Ok(source) => source,
            // XG has no jobs yet
            Err(error) if *name == JOBS && error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(io::Error::new(error.kind(), format!("{name}: {error}"))),
        };
        let large = source.metadata()?.len() >= u32::MAX.into();
        zip.start_file(*name, options.large_file(large))?;
        io::copy(&mut Stoppable(source, stopping), &mut zip)?;
    }
    zip.start_file(INFO, options)?;
    zip.write_all(info.as_bytes())?;
    zip.finish()?.sync_all()
}

// The schedule

/// How often a backup is made: the setting, within what a restore of the page takes.
fn interval(app: &App) -> Duration {
    DAY * app.settings.lock().unwrap().number("BackupInterval").clamp(1, 7) as u32
}

/// The interval and when the next scheduled backup is due; none: now.
pub fn schedule(app: &App) -> (Duration, Option<SystemTime>) {
    let interval = interval(app);
    let newest = list(app).into_iter().find(|backup| backup.kind == Kind::Scheduled);
    (interval, newest.map(|backup| backup.time + interval))
}

/// Makes the scheduled backup when it is due, then deletes the scheduled ones that are too old: whether
/// one was made.
pub fn scheduled(app: &App, now: SystemTime) -> Result<bool, String> {
    if schedule(app).1.is_some_and(|due| now < due) {
        return Ok(false);
    }
    create(app, Kind::Scheduled)?;
    let days = app.settings.lock().unwrap().number("BackupRetention");
    let deleted = remove_old(app, days.clamp(1, 90) as u32, now)?;
    if deleted > 0 {
        let message = format!("Run() deleted {deleted} scheduled backups older than {days} days");
        log(Level::Info, "BackupJob", &message);
    }
    Ok(true)
}

fn remove_old(app: &App, days: u32, now: SystemTime) -> Result<usize, String> {
    let mut old = list(app);
    old.retain(|backup| backup.kind == Kind::Scheduled && backup.time + DAY * days < now);
    for backup in &old {
        remove(app, backup).map_err(|error| format!("{}: {error}", backup.path.display()))?;
    }
    Ok(old.len())
}

// A restore

/// Checks a zip, of the list or of a stranger, and leaves its files for the next start. The error is for
/// the page: then nothing is left behind.
pub fn prepare_restore(app: &App, zip: &Path) -> Result<(), String> {
    let _one = app.backups.one.lock().unwrap();
    let data = app.settings.lock().unwrap().folder.clone();
    let unpacked = format!("{data}{UNPACKED}/");
    let failed = |error: io::Error| format!("The files of the backup can not be put beside XG's: {error}");
    fs::create_dir(&unpacked)
        .and_then(|()| fs::set_permissions(&unpacked, Permissions::from_mode(0o700)))
        .map_err(failed)?;
    let restored = (|| {
        let names = unpack(zip, &unpacked, &app.backups.stopping)?;
        keep_password(app, &names, &unpacked)?;
        validate(&names, &unpacked)?;
        // a restore is all of one zip: what an earlier one left goes first
        remove_pending(&data).map_err(|error| format!("What an earlier restore left can not be deleted: {error}"))?;
        for name in &names {
            let file = format!("{unpacked}{name}");
            let moved = File::open(&file).and_then(|opened| opened.sync_all());
            if let Err(error) = moved.and_then(|()| fs::rename(&file, format!("{data}{name}{RESTORE}"))) {
                let _ = remove_pending(&data);
                return Err(failed(error));
            }
        }
        if let Err(error) = prepared(&data, &names) {
            let _ = remove_pending(&data);
            return Err(failed(error));
        }
        Ok(names)
    })();
    // from here on they are all there
    let removed = fs::remove_dir_all(&unpacked);
    let names = restored?;
    removed.map_err(failed)?;
    let message = format!(
        "PrepareRestore() {}: {} are put in place at the next start",
        zip.file_name().unwrap_or_default().to_string_lossy(),
        names.join(", ")
    );
    log(Level::Info, "Backups", &message);
    Ok(())
}

/// How many files a zip says it holds, from its last bytes: `ZipArchive` keeps the names of all of them in
/// memory, and there can be millions. A zip with a comment, or in the form for more than 65,534 files, is not
/// XG's.
fn entries_of(zip: &mut File) -> io::Result<usize> {
    let mut end = [0; 42];
    zip.seek(SeekFrom::End(-42))?;
    zip.read_exact(&mut end)?;
    zip.rewind()?;
    let (before, end) = end.split_at(20);
    if !end.starts_with(b"PK\x05\x06") || end[20..] != [0, 0] {
        return Err(io::Error::other("its end is missing"));
    }
    match before.starts_with(b"PK\x06\x07") {
        true => Ok(usize::MAX),
        // on this disk, and on all of them
        false => Ok(u16::from_le_bytes([end[8], end[9]])
            .max(u16::from_le_bytes([end[10], end[11]]))
            .into()),
    }
}

/// Writes the files of a zip under their own names, never by the path of an entry.
fn unpack(zip: &Path, folder: &str, stopping: &AtomicBool) -> Result<Vec<&'static str>, String> {
    let no_zip = |error: &dyn std::fmt::Display| format!("It is no zip file: {error}");
    let mut file = File::open(zip).map_err(|error| format!("The zip can not be read: {error}"))?;
    match entries_of(&mut file) {
        Ok(count) if count <= ENTRIES.len() => {}
        Ok(_) => return Err("It is no XG backup: it holds too many files".into()),
        Err(error) => return Err(no_zip(&error)),
    }
    let mut archive = ZipArchive::new(io::BufReader::new(file)).map_err(|error| no_zip(&error))?;
    if archive.has_duplicate_names() {
        return Err("It is no XG backup: it holds a file twice".into());
    }
    let mut found = Vec::new();
    for index in 0..archive.len() {
        let entry = archive.by_index(index).map_err(|error| no_zip(&error))?;
        let stranger = String::from_utf8_lossy(entry.name_raw()).into_owned();
        let Some(&(name, max)) = ENTRIES.iter().find(|(name, _)| *name == stranger) else {
            return Err(format!("It is no XG backup: it holds {}", clipped(&stranger)));
        };
        if !entry.is_file() || entry.is_symlink() {
            return Err(format!("It is no XG backup: its {name} is no file"));
        }
        // what the zip says of the size can be a lie
        let too_large = || format!("{name} is too large");
        if entry.size() > max {
            return Err(too_large());
        }
        let failed = |error: io::Error| match error.kind() {
            ErrorKind::InvalidData | ErrorKind::InvalidInput | ErrorKind::UnexpectedEof => no_zip(&error),
            _ => format!("{name} can not be unpacked: {error}"),
        };
        let mut target = private(Path::new(&format!("{folder}{name}"))).map_err(failed)?;
        let size = io::copy(&mut Stoppable(entry.take(max + 1), stopping), &mut target).map_err(failed)?;
        if size > max {
            return Err(too_large());
        }
        found.push(name);
    }
    // INFO is only for people
    let names = ENTRIES.map(|(name, _)| name);
    let names: Vec<_> = names
        .into_iter()
        .filter(|name| *name != INFO && found.contains(name))
        .collect();
    if !names.contains(&STORE) && !names.contains(&CONFIG) {
        return Err(format!("It is no XG backup: it holds neither {STORE} nor {CONFIG}"));
    }
    Ok(names)
}

/// A name of a stranger, for a message.
fn clipped(name: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    match name.char_indices().nth(80) {
        Some((end, _)) => format!("{}…", &name[..end]),
        None => name,
    }
}

/// Checks the xg.config. One without a web password gets that of now.
fn keep_password(app: &App, names: &[&str], folder: &str) -> Result<(), String> {
    if !names.contains(&CONFIG) {
        return Ok(());
    }
    let path = format!("{folder}{CONFIG}");
    let bytes = fs::read(&path).map_err(|error| format!("{CONFIG}: it can not be read: {error}"))?;
    let changed = settings::with_password(&bytes, &app.settings.lock().unwrap());
    if let Some(text) = changed.map_err(|problem| format!("{CONFIG}: {problem}"))? {
        fs::write(&path, text).map_err(|error| format!("{CONFIG}: it can not be written: {error}"))?;
        let message = format!("PrepareRestore() the {CONFIG} of the backup has no web password: that of now stays");
        log(Level::Warn, "Backups", &message);
    }
    Ok(())
}

fn validate(names: &[&str], folder: &str) -> Result<(), String> {
    for name in names {
        let path = format!("{folder}{name}");
        let checked = match *name {
            STORE => store::check(&path),
            // keep_password() read it
            CONFIG => Ok(()),
            _ => check_jobs(&path),
        };
        checked.map_err(|problem| format!("{name}: {problem}"))?;
    }
    Ok(())
}

fn check_jobs(path: &str) -> Result<(), String> {
    let text = fs::read(path).map_err(|error| format!("it can not be read: {error}"))?;
    let _: IgnoredAny = serde_json::from_slice(&text).map_err(|error| format!("it is no JSON: {error}"))?;
    // they take no memory
    let jobs: Vec<IgnoredAny> = serde_json::from_slice(&text).unwrap_or_default();
    match jobs.len() {
        0..=MAX_JOBS => Ok(()),
        count => Err(format!("it holds {count} jobs, more than {MAX_JOBS}")),
    }
}

fn is_file(path: &str) -> bool {
    Path::new(path).is_file()
}

/// Says to the next start that these files are XG's own.
fn prepared(data: &str, names: &[&str]) -> io::Result<()> {
    let mut files = String::new();
    for name in names {
        let hash = hash_of(&format!("{data}{name}{RESTORE}"))?;
        files += &format!("{name} {hash}\n");
    }
    let signature = login::sign_restore(data, &files);
    settings::write_private(&format!("{data}{PREPARED}"), format!("{files}{signature}\n").as_bytes())?;
    // a key that can not be kept signs nothing for the next start
    what_is_prepared(data)
        .map(drop)
        .ok_or_else(|| io::Error::other("the key of the logins can not be kept"))
}

/// The names and hashes of the restore that XG prepared; none without one.
fn what_is_prepared(data: &str) -> Option<Vec<(String, String)>> {
    let mut text = String::new();
    let file = File::open(format!("{data}{PREPARED}")).ok()?;
    file.take(4096).read_to_string(&mut text).ok()?;
    let (files, signature) = text.strip_suffix('\n')?.rsplit_once('\n')?;
    if !login::is_restore_signed(data, &format!("{files}\n"), signature) {
        return None;
    }
    let files = files.lines().filter_map(|line| line.split_once(' '));
    Some(files.map(|(name, hash)| (name.into(), hash.into())).collect())
}

fn hash_of(path: &str) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hash = digest::Context::new(&digest::SHA256);
    let mut portion = vec![0; 1 << 20];
    loop {
        match file.read(&mut portion)? {
            0 => return Ok(login::hex(hash.finish().as_ref())),
            read => hash.update(&portion[..read]),
        }
    }
}

fn remove_if_there(path: &str) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn remove_pending(data: &str) -> io::Result<()> {
    remove_if_there(&format!("{data}{PREPARED}"))?;
    for (name, _) in ENTRIES {
        let pending = format!("{data}{name}{RESTORE}");
        if is_file(&pending) {
            fs::remove_file(pending)?;
        }
    }
    Ok(())
}

// At the start

/// What a restore did, for the log, which is not open yet.
#[derive(Default, Debug)]
pub struct Restored {
    pub lines: Vec<String>,
    /// A file could not go back: XG must not start, or it would make an empty store in place of its own.
    pub fatal: bool,
}

type Move<'a> = &'a dyn Fn(&str, &str) -> io::Result<()>;

/// Puts the files of a restore in place, all or none, before XG reads any of them. Only for the XG that
/// has the lock.
pub fn restore(data: &str) -> Restored {
    // those that a stop of XG cut
    for entry in fs::read_dir(data).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(UPLOADED) {
            let _ = fs::remove_file(entry.path());
        }
    }
    restore_with(data, &|from, to| fs::rename(from, to))
}

fn restore_with(data: &str, rename: Move) -> Restored {
    let mut result = Restored::default();
    let unpacked = format!("{data}{UNPACKED}");
    if Path::new(&unpacked).exists() {
        // the folder goes last: stopped here, the next start does it again
        if let Err(error) = remove_pending(data).and_then(|()| fs::remove_dir_all(&unpacked)) {
            let message = format!("can not delete what a restore left that did not end, nothing is restored: {error}");
            result.lines.push(message);
            return result;
        }
        let message = "a restore did not end before XG stopped: nothing of it is restored";
        result.lines.push(message.into());
    }
    let prepared = what_is_prepared(data);
    leftovers(data, rename, &mut result);
    if result.fatal {
        return result;
    }
    let mut names = ENTRIES.map(|(name, _)| name).to_vec();
    names.retain(|name| is_file(&format!("{data}{name}{RESTORE}")));
    let is_own = |name: &&str| {
        let hash = hash_of(&format!("{data}{name}{RESTORE}")).unwrap_or_default();
        let mut files = prepared.iter().flatten();
        files.any(|(known, known_hash)| known == name && *known_hash == hash)
    };
    if !names.iter().all(is_own) {
        result.lines.push(match remove_pending(data) {
            Ok(()) => format!(
                "deleted {}: this XG did not prepare it for a restore, nothing is restored",
                names
                    .iter()
                    .map(|name| format!("{name}{RESTORE}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Err(error) => {
                format!("can not delete a restore that this XG did not prepare, nothing is restored: {error}")
            }
        });
        return result;
    }
    if names.is_empty() {
        end(data, prepared.is_some(), &mut result);
        return result;
    }
    let replaced: Vec<String> = names.iter().flat_map(|name| with_wal(data, name)).collect();

    // every move that was made, to be undone from the last on
    let mut done: Vec<(String, String)> = Vec::new();
    let aside = replaced
        .iter()
        .filter(|path| is_file(path))
        .map(|path| (path.clone(), format!("{path}{ASIDE}")));
    let into_place = names
        .iter()
        .map(|name| (format!("{data}{name}{RESTORE}"), format!("{data}{name}")));
    let moves: Vec<_> = aside.chain(into_place).collect();
    for (from, to) in moves {
        let Err(error) = rename(&from, &to) else {
            done.push((from, to));
            continue;
        };
        result.lines.push(format!(
            "can not restore the backup, XG starts on the files it had, the restore waits for the next start: {error}"
        ));
        // Up to the first that fails: what is aside then is as after a stop at that point, and the next
        // start sorts it out. Going on could put an old WAL beside the restored store.
        for (from, to) in done.iter().rev() {
            if let Err(error) = rename(to, from) {
                result.fatal = true;
                result.lines.push(format!(
                    "can not move back {} ({error}): the next start sorts out what is set aside",
                    file_name(to)
                ));
                break;
            }
        }
        return result;
    }

    for name in names {
        let message = format!("restored {name} from a backup, the one it replaced is {name}{KEPT}");
        result.lines.push(message);
    }
    for path in replaced.iter().filter(|path| is_file(&format!("{path}{ASIDE}"))) {
        // it stays aside then, for the next start
        if let Err(error) = keep(path, rename) {
            result.lines.push(format!(
                "can not keep {}{ASIDE} as {}: {error}",
                file_name(path),
                file_name(&kept(path))
            ));
        }
    }
    end(data, true, &mut result);
    result
}

/// All is in place, or nothing was there to restore. The logins of before end with a restore.
fn end(data: &str, restored: bool, result: &mut Restored) {
    let had_logins = is_file(&format!("{data}{}", login::KEY_FILE));
    // the key first: until it is gone, the next start does this again
    let files: &[&str] = if restored {
        &[login::KEY_FILE, login::LOGOUTS_FILE, PREPARED]
    } else {
        &[PREPARED]
    };
    for name in files {
        if let Err(error) = remove_if_there(&format!("{data}{name}")) {
            result
                .lines
                .push(format!("can not delete {name} after a restore: {error}"));
            return;
        }
    }
    if restored && had_logins {
        let message = "every login ended with the restore: log in again";
        result.lines.push(message.into());
    }
}

/// A file of XG, and for the store its WAL, which would be applied to another store in its place.
fn with_wal(data: &str, name: &str) -> Vec<String> {
    let endings: &[&str] = if name == STORE { &["", "-wal", "-shm"] } else { &[""] };
    endings.iter().map(|ending| format!("{data}{name}{ending}")).collect()
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or_default()
}

/// `xg.config.pre-restore`, `xgobjects.sqlite.pre-restore-wal`
fn kept(path: &str) -> String {
    for ending in ["-wal", "-shm"] {
        if let Some(path) = path.strip_suffix(ending) {
            return format!("{path}{KEPT}{ending}");
        }
    }
    format!("{path}{KEPT}")
}

/// What was set aside becomes the `*.pre-restore`, in place of an older one.
fn keep(path: &str, rename: Move) -> io::Result<()> {
    let kept = kept(path);
    rename(&format!("{path}{ASIDE}"), &kept)?;
    // it holds passwords; a file system without modes is no reason to stop
    let _ = fs::set_permissions(kept, Permissions::from_mode(0o600));
    Ok(())
}

/// What a start that was stopped left aside: it goes back where the real file is missing, else it is the
/// one that was replaced. The WAL follows its store, and is never put beside another one.
fn leftovers(data: &str, rename: Move, result: &mut Restored) {
    for (name, _) in ENTRIES {
        let files = with_wal(data, name);
        let back = !is_file(&files[0]) && is_file(&format!("{}{ASIDE}", files[0]));
        // the store last: once it is there, a WAL that is still aside is taken for an old one
        for path in files.iter().rev() {
            if !leftover(path, back && !is_file(path), rename, result) {
                result.fatal = true;
                return;
            }
        }
    }
}

/// False when XG must not start.
fn leftover(path: &str, back: bool, rename: Move, result: &mut Restored) -> bool {
    let aside = format!("{path}{ASIDE}");
    if !is_file(&aside) {
        return true;
    }
    let name = file_name(path);
    let (line, right) = if back {
        match rename(&aside, path) {
            Ok(()) => (format!("put back {name}, which a restore had set aside"), true),
            Err(error) => (format!("can not put back {name} from {name}{ASIDE}: {error}"), false),
        }
    } else {
        match keep(path, rename) {
            Ok(()) => (
                format!("kept {name}{ASIDE} of an earlier restore as {}", file_name(&kept(path))),
                true,
            ),
            // not needed where it is
            Err(error) => match fs::remove_file(&aside) {
                Ok(()) => (format!("deleted {name}{ASIDE} of an earlier restore: {error}"), true),
                Err(error) => (format!("can not move or delete {name}{ASIDE}: {error}"), false),
            },
        }
    };
    result.lines.push(line);
    right
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;
    use crate::login::Login;
    use crate::model::{ApiKey, Common, Key};
    use crate::policy::Policy;
    use crate::store::Store;
    use crate::store::tests::Folder;

    const SETTINGS: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?><configuration><userSettings>\
        <XG.Config.Properties.Settings><setting name=\"IrcNick\" serializeAs=\"String\"><value>xg</value></setting>\
        </XG.Config.Properties.Settings></userSettings></configuration>";

    /// XG's data folder with settings, jobs and a store.
    struct Data {
        folder: Folder,
        path: String,
        app: App,
    }

    fn open(path: &str) -> App {
        let store = Store::open(&format!("{path}{STORE}")).unwrap();
        let model = store.load().unwrap();
        App::new(Settings::load(path), store, model)
    }

    impl Data {
        fn new() -> Data {
            let folder = Folder::new();
            let path = folder.path("");
            fs::write(format!("{path}{CONFIG}"), SETTINGS).unwrap();
            fs::write(format!("{path}{JOBS}"), "[]").unwrap();
            let app = open(&path);
            let mut settings = app.settings.lock().unwrap();
            settings.hash_password();
            settings.save().unwrap();
            drop(settings);
            Data { folder, path, app }
        }

        fn add_key(&self, name: &str) {
            let mut model = self.app.model.lock().unwrap();
            model.api_keys.push(ApiKey {
                common: Common::new(name),
                error_count: 0,
                success_count: 0,
            });
            let key = Key::ApiKey(model.api_keys.len() - 1);
            model.added(key);
        }

        fn close(&self) {
            self.app.close_store();
        }

        /// The names of the API keys that the next start finds.
        fn keys_after_start(&self) -> Vec<String> {
            let store = Store::open(&self.file(STORE)).unwrap();
            let keys = store.load().unwrap().api_keys;
            keys.iter().map(|key| key.common.name().to_string()).collect()
        }

        fn file(&self, name: &str) -> String {
            format!("{}{name}", self.path)
        }

        fn write(&self, name: &str, text: &str) {
            fs::write(self.file(name), text).unwrap();
        }

        fn read(&self, name: &str) -> String {
            String::from_utf8_lossy(&fs::read(self.file(name)).unwrap_or_default()).into_owned()
        }

        /// The files of the data folder with this ending.
        fn files(&self, ending: &str) -> Vec<String> {
            names(&self.folder.0, ending)
        }

        fn zip(&self, entries: &[(&str, &[u8])]) -> PathBuf {
            let path = self.folder.0.join("upload.zip");
            let mut zip = ZipWriter::new(File::create(&path).unwrap());
            for (name, content) in entries {
                zip.start_file(*name, SimpleFileOptions::default()).unwrap();
                zip.write_all(content).unwrap();
            }
            zip.finish().unwrap();
            path
        }

        fn refused(&self, zip: &Path, message: &str) {
            let error = prepare_restore(&self.app, zip).unwrap_err();
            assert!(error.contains(message), "{error}");
            assert_eq!(self.files(RESTORE), [""; 0]);
            assert!(!Path::new(&self.file(UNPACKED)).exists());
        }

        /// A backup of the store as it is now waits for the next start.
        fn pending(&self) {
            let backup = create(&self.app, Kind::Manual).unwrap();
            prepare_restore(&self.app, &backup.path).unwrap();
        }
    }

    fn names(folder: &Path, ending: &str) -> Vec<String> {
        let entries = fs::read_dir(folder).into_iter().flatten().flatten();
        let mut names: Vec<String> = entries
            .filter(|entry| entry.path().is_file())
            .map(|entry| entry.file_name().into_string().unwrap())
            .filter(|name| name.ends_with(ending))
            .collect();
        names.sort();
        names
    }

    fn set_age(path: &Path, days: u32) {
        let file = File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - DAY * days).unwrap();
    }

    #[test]
    fn the_zip_has_the_store_the_settings_and_the_jobs() {
        let data = Data::new();
        // not written yet: the backup has it
        data.add_key("sonarr");
        let backup = create(&data.app, Kind::Manual).unwrap();

        let folder = data.folder.0.join("Backups/manual");
        assert_eq!(backup.path, folder.join(&backup.name));
        assert!(is_name(&backup.name) && !backup.name.contains("4.0"));
        assert_eq!(fs::metadata(&backup.path).unwrap().permissions().mode() & 0o777, 0o600);
        // nothing else is left in the folder
        assert_eq!(names(&folder, ""), [backup.name.as_str()]);

        let mut zip = ZipArchive::new(File::open(&backup.path).unwrap()).unwrap();
        let mut content = |name| {
            let mut bytes = Vec::new();
            zip.by_name(name).unwrap().read_to_end(&mut bytes).unwrap();
            bytes
        };
        fs::write(data.file("copy"), content(STORE)).unwrap();
        // no WAL is needed to read it
        assert_eq!(content(STORE)[18..20], [1, 1]);
        assert_eq!(store::check(&data.file("copy")), Ok(()));
        let copy = Store::open(&data.file("copy")).unwrap().load().unwrap();
        assert_eq!(copy.api_keys[0].common.name(), "sonarr");
        let settings = String::from_utf8(content(CONFIG)).unwrap();
        assert_eq!(settings, data.read(CONFIG));
        assert_eq!(content(JOBS), b"[]");
        assert!(content(INFO).starts_with(b"v4.1.1.0\n20"));
        assert_eq!(zip.len(), 4);

        let listed = list(&data.app);
        assert_eq!((listed.len(), &listed[0].name), (1, &backup.name));
        assert_eq!(find(&data.app, backup.id()).unwrap().path, backup.path);
        remove(&data.app, &backup).unwrap();
        assert!(list(&data.app).is_empty());
    }

    #[test]
    fn the_number_of_a_backup_stays() {
        let backup = Backup {
            name: "xg_2026.12.21_1206.zip".into(),
            path: PathBuf::new(),
            kind: Kind::Manual,
            size: 1,
            time: UNIX_EPOCH,
        };
        // python3 -c "import hashlib; print(int.from_bytes(hashlib.sha256(b'Manual/xg_2026.12.21_1206.zip')
        //     .digest()[:4], 'little') & 0x7fffffff)"
        assert_eq!(backup.id(), 137699088);
    }

    #[test]
    fn a_second_one_in_the_same_minute() {
        let data = Data::new();
        let names: Vec<String> = (0..3).map(|_| create(&data.app, Kind::Manual).unwrap().name).collect();
        assert!(names.iter().all(|name| is_name(name)), "{names:?}");
        assert_eq!(list(&data.app).len(), 3);
        // unless a minute ended
        let stem = names[0].trim_end_matches(".zip");
        if names.iter().all(|name| name.starts_with(stem)) {
            assert_eq!(names[1..], [format!("{stem}_(1).zip"), format!("{stem}_(2).zip")]);
        }
    }

    /// A change that is confirmed stays in the file, whatever a backup does.
    #[test]
    fn while_the_settings_change() {
        let data = Data::new();
        let settings = data.app.settings.clone();
        let policy = Policy::new(&settings.lock().unwrap(), &Default::default());
        let login = Login::new(settings, policy, None, None, String::new());
        let done = AtomicBool::new(false);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    create(&data.app, Kind::Manual).unwrap();
                }
            });
            let wrong = (0..300).map(|n| n.to_string()).find(|nick| {
                let changed = login.change_settings(|settings| settings.set("IrcNick", nick));
                changed.is_err() || Settings::load(&data.path).text("IrcNick") != nick
            });
            done.store(true, Ordering::Relaxed);
            assert_eq!(wrong, None);
        });
    }

    /// Two XGs with one Backup Folder make theirs at the same time.
    #[test]
    fn two_that_share_a_folder() {
        let both = [Data::new(), Data::new()];
        let shared = Folder::new();
        for data in &both {
            let mut settings = data.app.settings.lock().unwrap();
            settings.set("BackupFolder", shared.path("both"));
        }
        const ROUNDS: usize = 15;
        for _ in 0..ROUNDS {
            std::thread::scope(|threads| {
                for data in &both {
                    threads.spawn(|| create(&data.app, Kind::Manual).unwrap());
                }
            });
        }
        let made = list(&both[0].app);
        assert_eq!(made.len(), 2 * ROUNDS);
        assert_eq!(names(&shared.0.join("both/manual"), "").len(), 2 * ROUNDS);
        for backup in made {
            assert_eq!(ZipArchive::new(File::open(backup.path).unwrap()).unwrap().len(), 4);
        }
    }

    #[test]
    fn only_the_jobs_may_be_missing() {
        let data = Data::new();
        fs::remove_file(data.file(JOBS)).unwrap();
        create(&data.app, Kind::Manual).unwrap();
        for (missing, right) in [(JOBS, true), (STORE, false), (CONFIG, false)] {
            let sources = [(missing, data.folder.0.join("missing"))];
            let zip = data.folder.0.join(format!("{missing}.zip"));
            assert_eq!(pack(&zip, &sources, "", 0, &AtomicBool::new(false)).is_ok(), right);
        }
    }

    #[test]
    fn a_restore_without_a_password_keeps_that_of_now() {
        let data = Data::new();
        {
            let mut settings = data.app.settings.lock().unwrap();
            settings.set("Password", "my own");
            settings.hash_password();
        }
        let hash = data.app.settings.lock().unwrap().text("Password").to_string();
        prepare_restore(&data.app, &data.zip(&[(CONFIG, SETTINGS.as_bytes())])).unwrap();
        data.close();
        assert_eq!(restore(&data.path).lines.len(), 2);
        let mut settings = Settings::load(&data.path);
        assert!(!settings.hash_password());
        assert_eq!((settings.text("Password"), settings.text("IrcNick")), (&*hash, "xg"));
    }

    #[test]
    fn the_backups_of_older_ones_count_and_no_other_file() {
        let data = Data::new();
        let made = create(&data.app, Kind::Manual).unwrap().path;
        let folder = data.folder.0.join("Backups/scheduled");
        fs::create_dir(&folder).unwrap();
        for name in [
            "xg_backup_v4.0.0.0_2026.12.01_07.25.30.zip",
            "xg_backup_v3.5.1.0_2026.12.01_07.25.30_2.zip",
            "XG_2025.01.01_0000.zip",
        ] {
            fs::copy(&made, folder.join(name)).unwrap();
            set_age(&folder.join(name), 30);
            assert!(list(&data.app).iter().any(|backup| backup.name == name));
            prepare_restore(&data.app, &folder.join(name)).unwrap();
        }
        let others = [
            "xg_2026.12.21_1206_(x).zip",
            "xg_2026.12.21_1206_1.zip",
            "xg_2026.12.21_1206().zip",
            "xg_2026.12.21_120.zip",
            "xg_2026.12.21_12.06.zip",
            "xg_2026.12.21_1206 (1).zip",
            "xg_backup_.zip",
            "xg_backup_2026.12.01_07.25.30.zip",
            "xg_backup_v4.0.0.0_2026.12.01_07.25.30_(1).zip",
            "xg_backup_v4.0.0.0_2026.12.01_072530.zip",
            "sonarr_backup_v4.0.0.0_2026.12.01_07.25.30.zip",
            "notes.zip",
            "xg_2026.12.21_1206.zip\n",
        ];
        for name in others {
            fs::write(folder.join(name), "no backup").unwrap();
            set_age(&folder.join(name), 30);
        }
        assert_eq!(list(&data.app).len(), 4);
        // the days count, whatever the name; the manual ones stay
        assert_eq!(remove_old(&data.app, 28, SystemTime::now()), Ok(3));
        assert_eq!(names(&folder, "").len(), others.len());
        assert_eq!(list(&data.app).len(), 1);
    }

    #[test]
    fn what_a_stop_left_of_a_backup_goes_with_a_later_one() {
        let data = Data::new();
        let folder = data.folder.0.join("Backups/manual");
        fs::create_dir_all(&folder).unwrap();
        for (name, days) in [
            (".xg_2026.12.21_1206.zip.sqlite", 2),
            (".xg_2026.12.21_1206.zip.sqlite-journal", 2),
            ("xg_2026.12.21_1206.zip.tmp", 2),
            // of another XG that writes now, and of someone else
            ("xg_2026.12.23_1206.zip.tmp", 0),
            ("notes.tmp", 2),
        ] {
            fs::write(folder.join(name), "half").unwrap();
            set_age(&folder.join(name), days);
        }
        let made = create(&data.app, Kind::Manual).unwrap().name;
        let mut left = ["notes.tmp", &made, "xg_2026.12.23_1206.zip.tmp"];
        left.sort();
        assert_eq!(names(&folder, ""), left);
    }

    #[test]
    fn scheduled_ones_come_after_the_interval_and_go_after_the_retention() {
        let data = Data::new();
        let now = SystemTime::now();
        // none yet: now, so that an XG that starts every day has one
        assert_eq!(schedule(&data.app), (DAY * 7, None));
        assert_eq!(scheduled(&data.app, now), Ok(true));
        let first = list(&data.app).remove(0);
        assert_eq!(schedule(&data.app).1, Some(first.time + DAY * 7));
        create(&data.app, Kind::Manual).unwrap();
        assert_eq!(scheduled(&data.app, now + DAY * 6), Ok(false));

        for backup in list(&data.app) {
            set_age(&backup.path, 30);
        }
        // the old one stays until there is a new one
        data.app.settings.lock().unwrap().set("BackupFolder", "/dev/null/no");
        assert!(scheduled(&data.app, now).is_err());
        data.app.settings.lock().unwrap().set("BackupFolder", " ");
        assert_eq!(list(&data.app).len(), 2);
        assert_eq!(scheduled(&data.app, now), Ok(true));
        let kinds: Vec<Kind> = list(&data.app).iter().map(|backup| backup.kind).collect();
        assert_eq!(kinds, [Kind::Scheduled, Kind::Manual]);

        data.app.settings.lock().unwrap().set("BackupInterval", "0");
        assert_eq!(schedule(&data.app).0, DAY);
    }

    #[test]
    fn a_stop_ends_a_backup_and_leaves_nothing() {
        let data = Data::new();
        data.app.backups.stopping.store(true, Ordering::Relaxed);
        assert!(create(&data.app, Kind::Manual).unwrap_err().contains("XG is stopping"));
        assert!(names(&data.folder.0.join("Backups/manual"), "").is_empty());
        data.close();
        assert_eq!(create(&data.app, Kind::Manual).unwrap_err(), "XG is stopping");
    }

    #[test]
    fn a_restore_takes_only_a_backup_of_xg() {
        let data = Data::new();
        let config = SETTINGS.as_bytes();
        let doctype = b"<!DOCTYPE x [<!ENTITY e SYSTEM \"file:///etc/passwd\">]><configuration>&e;</configuration>";
        let no_doctype_but = format!("<!DOCTYPE x>{}", &SETTINGS[SETTINGS.find("<conf").unwrap()..]);
        for (entries, message) in [
            // a path is never followed
            (
                &[("../xg.config", config)][..],
                "It is no XG backup: it holds ../xg.config",
            ),
            (&[("/etc/passwd", config)], "it holds /etc/passwd"),
            (&[("sub/xg.config", config)], "it holds sub/xg.config"),
            (&[("sonarr.db", b"x")], "it holds sonarr.db"),
            (&[("INFO", b"v1")], "neither xgobjects.sqlite nor xg.config"),
            (
                &[("xg.config", b"<configuration/>")],
                "xg.config: it is no settings file of XG",
            ),
            (&[("xg.config", doctype)], "xg.config: it is no XML"),
            (&[("xg.config", no_doctype_but.as_bytes())], "xg.config: it is no XML"),
            (
                &[("xgobjects.sqlite", b"not a database at all")],
                "xgobjects.sqlite: it is no SQLite database",
            ),
            (
                &[("xg.config", config), ("arr-jobs.json", b"[{")],
                "arr-jobs.json: it is no JSON",
            ),
            (&[("INFO", &[0; 5000]), ("xg.config", config)], "INFO is too large"),
            (
                &[("xg.config", config), ("arr-jobs.json", &vec![b' '; (32 << 20) + 1])],
                "arr-jobs.json is too large",
            ),
            (
                &[
                    ("xg.config", config),
                    ("arr-jobs.json", format!("[{}{{}}]", "{},".repeat(20_000)).as_bytes()),
                ],
                "arr-jobs.json: it holds 20001 jobs",
            ),
        ] {
            data.refused(&data.zip(entries), message);
        }
        let many: Vec<String> = (0..5).map(|number| number.to_string()).collect();
        let many: Vec<(&str, &[u8])> = many.iter().map(|name| (name.as_str(), &b""[..])).collect();
        data.refused(&data.zip(&many), "it holds too many files");
        data.write("not.zip", "plain text");
        data.refused(Path::new(&data.file("not.zip")), "It is no zip file");
        let long = "x".repeat(100);
        data.refused(&data.zip(&[(&long, b"")]), &format!("it holds {}…", "x".repeat(80)));
    }

    #[test]
    fn a_restore_takes_no_broken_zip() {
        let data = Data::new();
        let whole = fs::read(create(&data.app, Kind::Manual).unwrap().path).unwrap();
        let broken = |bytes: &[u8]| {
            data.write("broken.zip", "");
            fs::write(data.file("broken.zip"), bytes).unwrap();
            PathBuf::from(data.file("broken.zip"))
        };
        for length in [0, 100, whole.len() / 2, whole.len() - 1] {
            data.refused(&broken(&whole[..length]), "It is no zip file");
        }
        let mut other = whole.clone();
        other[200] ^= 0xff;
        data.refused(&broken(&other), "It is no zip file");

        // a file under the same name twice: the names of the two entries are made the same
        let twice = fs::read(data.zip(&[(CONFIG, SETTINGS.as_bytes()), ("xg.confiG", b"x")])).unwrap();
        let twice: Vec<u8> = twice
            .windows(9)
            .map(|bytes| bytes == b"xg.confiG")
            .chain([false; 8])
            .scan(0, |left, starts| {
                *left = if starts { 9 } else { i32::max(*left - 1, 0) };
                Some(*left == 1)
            })
            .zip(&twice)
            .map(|(last, byte)| if last { b'g' } else { *byte })
            .collect();
        data.refused(&broken(&twice), "it holds a file twice");

        // a link, and a size that is a lie
        let path = data.folder.0.join("link.zip");
        let mut zip = ZipWriter::new(File::create(&path).unwrap());
        zip.add_symlink(CONFIG, "/etc/passwd", SimpleFileOptions::default())
            .unwrap();
        zip.finish().unwrap();
        data.refused(&path, "its xg.config is no file");
        let mut lie = fs::read(data.zip(&[(INFO, &[b'x'; 9000]), (CONFIG, SETTINGS.as_bytes())])).unwrap();
        let size = 9000u32.to_le_bytes();
        while let Some(at) = lie.windows(4).position(|bytes| bytes == size) {
            lie[at..at + 4].copy_from_slice(&10u32.to_le_bytes());
        }
        assert!(prepare_restore(&data.app, &broken(&lie)).is_err());
        assert_eq!(data.files(RESTORE), [""; 0]);
    }

    #[test]
    fn a_restore_takes_no_store_that_xg_does_not_make() {
        let data = Data::new();
        create(&data.app, Kind::Manual).unwrap();
        let changed = |sql: &str| {
            let _ = fs::remove_file(data.file("copy"));
            store::copy(&data.file(STORE), &data.file("copy")).unwrap();
            Connection::open(data.file("copy")).unwrap().execute_batch(sql).unwrap();
            data.zip(&[(STORE, &fs::read(data.file("copy")).unwrap())])
        };
        for (sql, message) in [
            (
                "CREATE TRIGGER t AFTER INSERT ON meta BEGIN DELETE FROM server; END",
                "it holds what XG does not make: trigger t",
            ),
            (
                "CREATE VIEW v AS SELECT * FROM meta",
                "it holds what XG does not make: view v",
            ),
            (
                "DROP TABLE packet; DROP TABLE meta",
                "it is no XG store: no table meta, packet",
            ),
            ("DELETE FROM meta", "it is no XG store: no schema version"),
            (
                "UPDATE meta SET value = '2' WHERE name = 'schema_version'",
                "it has schema version 2, this XG knows up to 1",
            ),
            ("PRAGMA user_version = 2", "it has schema version"),
            ("ALTER TABLE server DROP COLUMN port", "XG does not make: table server"),
            (
                "ALTER TABLE snapshot DROP COLUMN packets",
                "XG does not make: table snapshot",
            ),
            (
                "ALTER TABLE server ADD COLUMN more INTEGER CHECK (name = '')",
                "XG does not make: table server",
            ),
            (
                "DROP INDEX bot_channel; CREATE UNIQUE INDEX bot_channel ON bot (channel_guid)",
                "XG does not make: index bot_channel",
            ),
            (
                "DROP TABLE download; CREATE VIEW é AS SELECT 1; CREATE VIEW \"\" AS SELECT 1",
                "XG does not make: view , view é",
            ),
            (
                "INSERT INTO snapshot SELECT 1, 2, 3, 4, zeroblob(2000000)",
                "a row of more than 1 MB",
            ),
            (
                "INSERT INTO server VALUES ('0f8fad5b-d9cb-469f-a165-70867728950e', hex(zeroblob(1000000)), 1, 0, 0, 1)",
                "a row of more than 1 MB",
            ),
            (
                "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50) \
                 INSERT INTO file SELECT i, hex(zeroblob(400000)), 1, 0, 0, '', 1, 1 FROM n",
                "more long texts than XG can have",
            ),
            (
                "INSERT INTO server VALUES ('no guid', 'x', 1, 0, 0, 6667)",
                "it can not be read",
            ),
        ] {
            data.refused(&changed(sql), message);
        }
        prepare_restore(&data.app, &changed("SELECT 1")).unwrap();
    }

    #[test]
    fn a_restore_replaces_the_one_before_and_is_never_half() {
        let data = Data::new();
        data.pending();
        assert_eq!(data.files(RESTORE).len(), 3);
        prepare_restore(&data.app, &data.zip(&[(CONFIG, SETTINGS.as_bytes())])).unwrap();
        assert_eq!(data.files(RESTORE), ["xg.config.restore"]);

        // something in the way of one
        fs::create_dir(data.file("arr-jobs.json.restore")).unwrap();
        let zip = data.zip(&[(CONFIG, SETTINGS.as_bytes()), (JOBS, b"[]")]);
        data.refused(&zip, "can not be put beside XG's");
        fs::remove_dir(data.file("arr-jobs.json.restore")).unwrap();

        // XG was stopped when only some of the files were there
        data.pending();
        fs::create_dir(data.file(UNPACKED)).unwrap();
        fs::rename(
            data.file("arr-jobs.json.restore"),
            data.file("restore.tmp/arr-jobs.json"),
        )
        .unwrap();
        let done = restore(&data.path);
        assert_eq!(
            done.lines,
            ["a restore did not end before XG stopped: nothing of it is restored"]
        );
        assert!(!done.fatal && data.files(RESTORE).is_empty() && data.files(KEPT).is_empty());
        assert!(!Path::new(&data.file(UNPACKED)).exists());
    }

    #[test]
    fn a_restore_is_put_in_place_at_the_next_start() {
        let data = Data::new();
        data.add_key("from the backup");
        data.pending();
        data.add_key("after the backup");
        data.close();
        data.write(CONFIG, &SETTINGS.replace("<value>xg<", "<value>changed<"));

        let done = restore(&data.path);
        assert_eq!(done.lines.len(), 4, "{done:?}");
        assert!(data.files(RESTORE).is_empty());
        assert!(data.read(CONFIG).contains("<value>xg<"));
        assert!(data.read("xg.config.pre-restore").contains("<value>changed<"));
        for name in [STORE, "xg.config.pre-restore", "xgobjects.sqlite.pre-restore"] {
            let mode = fs::metadata(data.file(name)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{name}");
        }
        assert_eq!(data.keys_after_start(), ["from the backup"]);
        assert!(restore(&data.path).lines.is_empty());
    }

    /// Moves files, but fails for those whose name before the move ends with one of these; from the first
    /// of them on, for those of the second list too.
    fn failing<'a>(first: &'a str, then: &'a str) -> impl Fn(&str, &str) -> io::Result<()> + 'a {
        let undoing = std::cell::Cell::new(false);
        move |from: &str, to: &str| {
            if from.ends_with(first) {
                undoing.set(true);
                return Err(io::Error::other("disk full"));
            }
            if undoing.get() && !then.is_empty() && from.ends_with(then) {
                return Err(io::Error::other("read-only"));
            }
            fs::rename(from, to)
        }
    }

    #[test]
    fn an_upload_goes_at_its_end_or_at_the_next_start() {
        let data = Data::new();
        let (upload, _) = Upload::new(&data.app).unwrap();
        let path = upload.0.clone();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        drop(upload);
        assert!(!path.exists());
        fs::write(&path, "cut").unwrap();
        assert!(
            restore(&format!("{}/", path.parent().unwrap().display()))
                .lines
                .is_empty()
        );
        assert!(!path.exists());
    }

    #[test]
    fn a_restore_that_fails_leaves_all_as_it_was() {
        let data = Data::new();
        data.add_key("from the backup");
        data.pending();
        data.add_key("after the backup");
        data.close();
        data.write("xgobjects.sqlite-wal", "old wal");
        data.write("xg.config.pre-restore", "earlier");
        let all = || -> Vec<_> {
            data.files("")
                .into_iter()
                .map(|name| (data.read(&name), name))
                .collect()
        };
        let before = all();

        let done = restore_with(&data.path, &failing("xg.config.restore", ""));
        assert!(!done.fatal);
        assert_eq!(done.lines.len(), 1, "{done:?}");
        assert!(done.lines[0].contains("can not restore the backup") && done.lines[0].contains("disk full"));
        assert_eq!(all(), before);

        // the next start tries again
        assert_eq!(restore(&data.path).lines.len(), 4);
        assert_eq!(data.read("xgobjects.sqlite.pre-restore-wal"), "old wal");
        assert!(data.files("-wal").len() == 1 && data.read("xg.config.pre-restore").contains("<value>xg<"));
        assert_eq!(data.keys_after_start(), ["from the backup"]);
    }

    #[test]
    fn a_file_that_can_not_go_back_stops_xg() {
        let data = Data::new();
        data.pending();
        data.close();
        let config = data.read(CONFIG);
        // the store can not go back; the settings can not
        for (first, then, name) in [
            ("xg.config.restore", "xgobjects.sqlite.restoring", STORE),
            ("arr-jobs.json.restore", "xg.config.restoring", CONFIG),
        ] {
            let done = restore_with(&data.path, &failing(first, then));
            assert!(done.fatal, "{done:?}");
            let last = done.lines.last().unwrap();
            assert!(
                last.contains("can not move back") && last.contains("read-only"),
                "{last}"
            );
            // nothing may take its place
            assert!(!is_file(&data.file(name)) && is_file(&data.file(&format!("{name}.restoring"))));

            let done = restore(&data.path);
            assert!(!done.fatal);
            assert!(
                done.lines
                    .contains(&format!("put back {name}, which a restore had set aside")),
                "{done:?}"
            );
            assert!(data.files(ASIDE).is_empty() && data.files(RESTORE).is_empty());
            assert_eq!(data.read("xg.config.pre-restore"), config);
            // once more for the second
            let app = open(&data.path);
            let backup = create(&app, Kind::Manual).unwrap();
            prepare_restore(&app, &backup.path).unwrap();
            app.close_store();
        }
    }

    #[test]
    fn what_an_earlier_start_left_does_not_block_the_next() {
        let data = Data::new();
        data.pending();
        data.close();
        // beside the real file: the one that was replaced
        data.write("xg.config.restoring", "replaced earlier");
        data.write("xg.config.pre-restore", "older");
        // without it: XG was stopped in the middle
        data.write("arr-jobs.json.restoring", "[1]");
        fs::remove_file(data.file(JOBS)).unwrap();
        let done = restore(&data.path);
        for line in [
            "kept xg.config.restoring of an earlier restore as xg.config.pre-restore",
            "put back arr-jobs.json, which a restore had set aside",
        ] {
            assert!(done.lines.iter().any(|known| known == line), "{done:?}");
        }
        assert!(data.files(ASIDE).is_empty() && data.files(RESTORE).is_empty());
        assert_eq!(data.read("arr-jobs.json.pre-restore"), "[1]");
    }

    /// What lies there under the right names is taken only when XG prepared it, as it was then.
    #[test]
    fn only_a_restore_that_xg_prepared_is_taken() {
        let other = SETTINGS.replace("<value>xg<", "<value>other<");
        let sign = |data: &Data, text: &str| data.write(PREPARED, text);
        type Stranger<'a> = (&'a str, &'a dyn Fn(&Data));
        let strangers: [Stranger; 5] = [
            ("alone", &|_| {}),
            ("with a list", &|data| {
                let hash = hash_of(&data.file("xg.config.restore")).unwrap();
                sign(data, &format!("xg.config {hash}\n{}\n", "0".repeat(64)));
            }),
            ("in place of XG's", &|data| {
                data.pending();
                data.write("xg.config.restore", &other);
            }),
            ("beside XG's", &|data| {
                prepare_restore(&data.app, &data.zip(&[(CONFIG, SETTINGS.as_bytes())])).unwrap();
                data.write("arr-jobs.json.restore", "[]");
            }),
            ("prepared by another XG", &|data| {
                data.pending();
                fs::remove_file(data.file(login::KEY_FILE)).unwrap();
            }),
        ];
        for (what, stranger) in strangers {
            let data = Data::new();
            data.write("xg.config.restore", &other);
            stranger(&data);
            data.close();
            let before = data.read(CONFIG);
            let done = restore(&data.path);
            assert!(!done.fatal && done.lines.len() == 1, "{what}: {done:?}");
            assert!(done.lines[0].contains("this XG did not prepare it"), "{done:?}");
            assert_eq!(data.read(CONFIG), before, "{what}");
            assert!(
                data.files(RESTORE).is_empty() && !is_file(&data.file(PREPARED)),
                "{what}"
            );
            assert!(restore(&data.path).lines.is_empty());
        }
    }

    /// Without the signature the restore does not go on, but XG has all of its files again.
    #[test]
    fn a_start_that_is_stopped_anywhere_and_loses_the_signature() {
        for lost in [PREPARED, login::KEY_FILE] {
            for moves in 0..9 {
                let data = Data::new();
                data.pending();
                data.add_key("after the backup");
                data.close();
                data.write(JOBS, "[2]");
                stopped_after(&data, moves);
                let _ = fs::remove_file(data.file(lost));
                assert!(!restore(&data.path).fatal, "{lost} {moves}");
                for name in [STORE, CONFIG, JOBS] {
                    assert!(is_file(&data.file(name)), "{lost} {moves} {name}");
                }
                assert!(
                    data.files(ASIDE).is_empty() && data.files(RESTORE).is_empty(),
                    "{lost} {moves}"
                );
            }
        }
    }

    fn stopped_after(data: &Data, moves: u32) {
        let left = std::cell::Cell::new(moves);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            restore_with(&data.path, &|from, to| {
                if left.get() == 0 {
                    std::panic::resume_unwind(Box::new(()));
                }
                left.set(left.get() - 1);
                fs::rename(from, to)
            })
        }));
    }

    #[test]
    fn a_restore_ends_every_login() {
        let data = Data::new();
        data.pending();
        data.close();
        let key = fs::read(data.file(login::KEY_FILE)).unwrap();
        data.write(login::LOGOUTS_FILE, "");
        // it waits: they stay
        restore_with(&data.path, &failing("xg.config.restore", ""));
        assert_eq!(fs::read(data.file(login::KEY_FILE)).unwrap(), key);
        assert_eq!(restore(&data.path).lines.len(), 4);
        for name in [login::KEY_FILE, login::LOGOUTS_FILE, PREPARED] {
            assert!(!is_file(&data.file(name)), "{name}");
        }
    }

    #[test]
    fn an_old_wal_never_comes_beside_the_restored_store() {
        let data = Data::new();
        data.add_key("from the backup");
        data.pending();
        data.add_key("after the backup");
        data.close();
        data.write("xgobjects.sqlite-wal", "the old store's WAL");
        // in place, but the WAL can not be kept
        assert!(!restore_with(&data.path, &failing("-wal.restoring", "")).fatal);
        assert!(is_file(&data.file("xgobjects.sqlite-wal.restoring")));
        assert_eq!(
            restore(&data.path).lines,
            ["kept xgobjects.sqlite-wal.restoring of an earlier restore as xgobjects.sqlite.pre-restore-wal"]
        );
        assert!(!is_file(&data.file("xgobjects.sqlite-wal")));
        assert_eq!(data.read("xgobjects.sqlite.pre-restore-wal"), "the old store's WAL");
        assert_eq!(data.keys_after_start(), ["from the backup"]);
    }

    #[test]
    fn a_store_goes_back_with_its_wal() {
        let data = Data::new();
        data.pending();
        data.close();
        fs::rename(data.file(STORE), data.file("xgobjects.sqlite.restoring")).unwrap();
        data.write("xgobjects.sqlite-wal.restoring", "its WAL");
        let done = restore(&data.path);
        // the WAL first: stopped between the two, the next start still finds the store aside
        assert!(done.lines[0].starts_with("put back xgobjects.sqlite-wal,"));
        assert!(done.lines[1].starts_with("put back xgobjects.sqlite,"));
        assert_eq!(data.read("xgobjects.sqlite.pre-restore-wal"), "its WAL");
        assert!(data.files(ASIDE).is_empty());
    }

    #[test]
    fn an_undo_that_fails_leaves_the_rest_to_the_next_start() {
        let data = Data::new();
        data.add_key("from the backup");
        data.pending();
        data.add_key("after the backup");
        data.close();
        data.write("xgobjects.sqlite-wal", "the old store's WAL");
        // the restored store can not go back to *.restore: its old WAL must not come beside it
        let done = restore_with(&data.path, &failing("xg.config.restore", "xgobjects.sqlite"));
        assert!(done.fatal, "{done:?}");
        assert!(!is_file(&data.file("xgobjects.sqlite-wal")));
        assert!(is_file(&data.file("xgobjects.sqlite-wal.restoring")));

        assert!(!restore(&data.path).fatal);
        assert!(!is_file(&data.file("xgobjects.sqlite-wal")));
        assert_eq!(data.read("xgobjects.sqlite.pre-restore-wal"), "the old store's WAL");
        assert!(data.files(ASIDE).is_empty() && data.files(RESTORE).is_empty());
        assert_eq!(data.keys_after_start(), ["from the backup"]);
    }

    /// Stopped after each move: the next start always ends with the whole backup, and the old store kept.
    #[test]
    fn a_start_that_is_stopped_anywhere() {
        for moves in 0..12 {
            let data = Data::new();
            data.add_key("from the backup");
            data.pending();
            data.add_key("after the backup");
            data.close();
            data.write(JOBS, "[2]");
            stopped_after(&data, moves);
            assert!(!restore(&data.path).fatal, "{moves}");
            assert_eq!(data.keys_after_start(), ["from the backup"], "{moves}");
            assert_eq!(data.read(JOBS), "[]", "{moves}");
            assert_eq!(data.read("arr-jobs.json.pre-restore"), "[2]", "{moves}");
            assert!(
                data.files(ASIDE).is_empty() && data.files(RESTORE).is_empty(),
                "{moves}"
            );
        }
    }
}
