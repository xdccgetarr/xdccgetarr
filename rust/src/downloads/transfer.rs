//! One transfer: from the bot's port into the part in the Temporary Folder, a block at a time.

use std::fs::{File, OpenOptions};
use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::task::spawn_blocking;
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};
use uuid::Uuid;

use super::{Start, find_file, free_name, is_part, part_of, passive};
use crate::log::{Level, log};
use crate::model::{self, Key};
use crate::{App, names};

/// A bot that does not answer, or does not send a full block, for so long.
pub const TIMEOUT: Duration = Duration::from_secs(30);
/// Some bots open their port a moment after the offer.
const REFUSED_ATTEMPTS: usize = 3;
/// All that a transfer keeps in memory; twice while it compares.
const BLOCK: usize = 100 * 1024;
/// How long it waits for the rest of a block.
const GATHER: Duration = Duration::from_millis(250);
/// How often the speed is worked out, and the part's size stored.
const UPDATE: Duration = Duration::from_secs(3);
/// XG resumes this far before the end of a part, and compares what comes with what is there...
pub const ROLLBACK: i64 = 512_000;
/// ...but for the last of it, which may be damaged: from the first difference there it is written again.
pub const TAIL: u64 = 102_400;

/// How a transfer ended.
#[derive(Debug, PartialEq)]
pub enum End {
    /// all bytes are there
    Complete,
    /// some came
    Broken(String),
    /// nothing new came, or next to nothing: the bot is asked again, but not for ever
    Nothing(String),
    /// the part is not the start of this file
    Mismatch(String),
    /// XG can not tell the bot where to connect
    NoAddress,
    /// every port for passive DCC is in use
    NoPort,
    /// XG stopped it
    Stopped,
}

/// Brings the file; whoever drops this in the middle finds all in order.
pub async fn run(app: &Arc<App>, start: &Start) -> End {
    // a passive one keeps its port until the end
    let connected = match &start.passive {
        Some(token) => passive::connect(app, start, token)
            .await
            .map(|(stream, port)| (stream, Some(port))),
        None => match connect(start.address).await {
            Ok(stream) => Ok((stream, None)),
            Err(error) => Err(End::Nothing(error.to_string())),
        },
    };
    let (mut stream, _port) = match connected {
        Ok(connected) => connected,
        Err(end) => return end,
    };
    log(Level::Info, "BotDownload", "StartRun() connected");
    let (file, mut part) = match open(app, start).await {
        Ok(part) => part,
        Err(error) => {
            log(Level::Fatal, "BotDownload", &format!("InitializeWriting() {error}"));
            return End::Nothing(error.to_string());
        }
    };

    let limit = app.downloads.options().bytes_per_second;
    let mut pace = Pace::new(limit);
    let mut block = vec![0; if limit > 0 { BLOCK.min(limit as usize) } else { BLOCK }];
    let (mut updated, mut since_update) = (Instant::now(), 0);
    // how long XG waits for the rest of a block, and how much of it came
    let (mut patience, mut came) = (TIMEOUT, 0);
    let mut is_settled = false;
    while part.position < start.size {
        let waits = Instant::now();
        let most = block
            .len()
            .min((start.size - part.position).try_into().unwrap_or(BLOCK));
        let read = match timeout(patience, stream.read(&mut block[..most])).await {
            Ok(Ok(0)) => Err("the bot closed the connection".into()),
            Ok(Ok(read)) => Ok(fill(&mut stream, &mut block[..most], read).await),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err(format!("no data, or next to none, for {} seconds", TIMEOUT.as_secs())),
        };
        patience = patience.saturating_sub(waits.elapsed());
        let read = match read {
            Ok(read) => read,
            // a few new bytes are no progress
            Err(why) if part.fresh >= block.len() as u64 => return End::Broken(why),
            Err(why) => return End::Nothing(why),
        };
        let taken;
        (part, block, taken) = aside(move || {
            let taken = part.take(&block[..read]);
            (part, block, taken)
        })
        .await;
        match taken {
            Ok(true) => {}
            Ok(false) => {
                let from = start.position;
                return End::Mismatch(format!(
                    "rollback check failed: the bytes sent from {from} on differ from the part already downloaded"
                ));
            }
            // no fault of the bot, so it does not count against it
            Err(error) => {
                log(Level::Fatal, "BotDownload", &format!("SaveData() write: {error}"));
                return End::Broken(error.to_string());
            }
        }

        app.received.fetch_add(read as u64, Ordering::Relaxed);
        since_update += read;
        came += read;
        if came >= block.len() {
            (patience, came) = (TIMEOUT, 0);
        }
        if part.writing {
            let mut model = app.model.lock().unwrap();
            if let Some(f) = model.file(file) {
                let before = std::mem::replace(&mut model.files[f].current_size, part.position as i64);
                model.space.written += (part.position as i64 - before).max(0) as u64;
            }
        }
        if !is_settled && part.fresh >= block.len() as u64 {
            is_settled = true;
            settle(app, start, file).await;
        }
        if updated.elapsed() > UPDATE {
            show_speed(
                app,
                start,
                file,
                (since_update as f64 / updated.elapsed().as_secs_f64()) as i64,
            );
            (updated, since_update) = (Instant::now(), 0);
        }
        pace.wait(read).await;
    }
    if !is_settled {
        settle(app, start, file).await;
    }
    End::Complete
}

/// A packet has one part. Once enough came for this one it is that, also when another packet began it, and
/// what the packet had before goes.
async fn settle(app: &App, start: &Start, file: Uuid) {
    let temp = &app.downloads.options().temp;
    let others: Vec<_> = {
        let mut model = app.model.lock().unwrap();
        let origin = origin(&model, start);
        let Some(f) = model.file(file).filter(|_| origin.is_some()) else {
            return;
        };
        model.files[f].origin = origin;
        let is_other = |file: &model::File| file.origin == origin && !file.common.connected && !file.is_complete();
        let others = (0..model.files.len()).rev().filter(|f| is_other(&model.files[*f]));
        let others: Vec<_> = others.collect();
        let parts = others.into_iter().map(|f| {
            let part = part_of(temp, &model.files[f]);
            model.remove(Key::File(f));
            part
        });
        parts.collect()
    };
    if !others.is_empty() {
        aside(move || others.iter().for_each(|(part, shown)| super::delete(part, shown))).await;
    }
}

/// Reads on for a moment: one large write costs less than many small ones.
async fn fill(stream: &mut TcpStream, block: &mut [u8], mut read: usize) -> usize {
    let until = Instant::now() + GATHER;
    while read < block.len() {
        match timeout_at(until, stream.read(&mut block[read..])).await {
            Ok(Ok(more)) if more > 0 => read += more,
            // an end or an error comes again with the next read
            _ => break,
        }
    }
    read
}

fn show_speed(app: &App, start: &Start, file: Uuid, speed: i64) {
    let mut model = app.model.lock().unwrap();
    let Some(f) = model.file(file) else { return };
    let before = std::mem::replace(&mut model.files[f].speed, speed);
    model.touch(Key::File(f));
    if let Some(at) = model.find_bot(start.bot) {
        model.bot_mut(at).speed += speed - before;
    }
}

async fn connect(address: SocketAddr) -> io::Result<TcpStream> {
    let mut attempt = 1;
    loop {
        let error = match timeout(TIMEOUT, TcpStream::connect(address)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(error)) => error,
            Err(late) => late.into(),
        };
        let message = format!("ConnectToBot() {address} attempt {attempt} failed: {error}");
        log(Level::Warn, "BotDownload", &message);
        if error.kind() != io::ErrorKind::ConnectionRefused || attempt == REFUSED_ATTEMPTS {
            return Err(error);
        }
        attempt += 1;
        sleep(Duration::from_secs(1)).await;
    }
}

/// Finds or makes the part, and shows that it is in use: its GUID, and where to write.
async fn open(app: &Arc<App>, start: &Start) -> io::Result<(Uuid, Part)> {
    let temp = &app.downloads.options().temp;
    let size = start.size as i64;
    let in_use = |file: &model::File| io::Error::other(format!("{file} is already downloading"));
    let known = {
        let model = app.model.lock().unwrap();
        let known = find_file(&model, &start.name, size).map(|f| &model.files[f]);
        if let Some(file) = known
            && file.common.connected
        {
            return Err(in_use(file));
        }
        known.map(|file| {
            let path = temp.join(file.tmp_name.as_deref().unwrap_or_default());
            (file.common.guid, path)
        })
    };
    if let Some((guid, path)) = known
        && !aside(move || is_part(&path)).await
    {
        let mut model = app.model.lock().unwrap();
        if let Some(f) = model.file(guid) {
            let message = format!("TryGetFile() {} is missing", model.files[f]);
            log(Level::Warn, "FileActions", &message);
            model.remove(Key::File(f));
        }
        if start.resume {
            return Err(io::Error::other("the part is missing"));
        }
    }

    let used = {
        let model = app.model.lock().unwrap();
        let names = model.files.iter().filter_map(|file| file.tmp_name.clone());
        names.collect::<Vec<_>>()
    };
    let (folder, name) = (temp.clone(), start.name.clone());
    let tmp_name = aside(move || free_name(&folder, &used, &name, size)).await;
    let (guid, path, is_new) = {
        let mut model = app.model.lock().unwrap();
        let known = find_file(&model, &start.name, size);
        let origin = origin(&model, start);
        let f = known.unwrap_or_else(|| {
            let mut file = model::File::new(&names::file_name(&start.name), &tmp_name, size);
            file.origin = origin;
            model.files.push(file);
            let f = model.files.len() - 1;
            model.added(Key::File(f));
            f
        });
        let file = &mut model.files[f];
        if file.common.connected {
            return Err(in_use(file));
        }
        file.common.connect();
        (file.packet, file.bot) = (Some(start.packet), start.bot);
        let path = temp.join(file.tmp_name.as_deref().unwrap_or_default());
        (file.common.guid, path, known.is_none())
    };
    if is_new {
        // XG knows a part before it is there: a sudden stop leaves no file that nobody knows
        app.save().await;
    }
    let (position, resume) = (start.position, start.resume);
    let part = aside(move || Part::open(&path, position, resume, is_new)).await;

    let mut model = app.model.lock().unwrap();
    let Some(f) = model.file(guid) else {
        return Err(io::Error::other("the part is gone"));
    };
    if part.is_err() && is_new {
        model.remove(Key::File(f));
    }
    let part = part?;
    let message = format!(
        "InitializeWriting() {} started ({} - {})",
        model.files[f], start.position, start.size
    );
    log(Level::Info, "BotDownload", &message);
    model.touch(Key::File(f));
    super::connected(app, &mut model, start);
    Ok((guid, part))
}

/// What `File::origin` is for this transfer.
fn origin(model: &model::Model, start: &Start) -> Option<(Uuid, i64)> {
    let (_, packet) = model.packet(start.bot, start.packet)?;
    Some((start.packet, packet.common.enabled_time.ticks()))
}

/// Away from the thread that serves everything else: a disk can be slow.
async fn aside<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    spawn_blocking(work).await.expect("no work with files panics")
}

/// Where the next byte goes in a part.
struct Part {
    /// always there until the end
    file: Option<File>,
    position: u64,
    /// the end of what is there already, and up to where it must be the same
    length: u64,
    same_until: u64,
    /// something new came, and how much of it was not there before
    writing: bool,
    fresh: u64,
    /// the length before this transfer, also when it starts again
    before: u64,
}

impl Drop for Part {
    /// To close a large file can take a while.
    fn drop(&mut self) {
        let file = self.file.take();
        spawn_blocking(move || drop(file));
    }
}

impl Part {
    /// Without `resume` the part starts again, once something comes.
    fn open(path: &Path, position: u64, resume: bool, is_new: bool) -> io::Result<Part> {
        let mut options = OpenOptions::new();
        let options = options.read(true).write(true).create_new(is_new);
        let options = options.custom_flags(libc::O_NOFOLLOW);
        let file = options.open(path)?;
        let there = file.metadata()?;
        if !there.is_file() {
            return Err(io::Error::other("the part is no file"));
        }
        let length = if resume { there.len() } else { 0 };
        if position > length {
            // it would leave a gap
            let message = format!("cant resume at {position}, the part has only {length} bytes");
            return Err(io::Error::other(message));
        }
        // with less to compare than XG asked for, all of it has to be the same
        let tail = if length - position < ROLLBACK as u64 { 0 } else { TAIL };
        Ok(Part {
            file: Some(file),
            position,
            length,
            same_until: length.saturating_sub(tail),
            writing: false,
            fresh: 0,
            before: there.len(),
        })
    }

    /// Compares while there is something to compare, then writes. False for another file.
    fn take(&mut self, mut data: &[u8]) -> io::Result<bool> {
        let Some(file) = &self.file else { return Ok(false) };
        if !self.writing && self.position < self.length {
            let count = data
                .len()
                .min((self.length - self.position).try_into().unwrap_or(BLOCK));
            let mut there = vec![0; count];
            file.read_exact_at(&mut there, self.position)?;
            let same = there.iter().zip(data).take_while(|(a, b)| a == b).count();
            self.position += same as u64;
            if same < count && self.position < self.same_until {
                return Ok(false);
            }
            data = &data[same..];
        }
        if data.is_empty() {
            return Ok(true);
        }
        if !self.writing {
            // the length of a part is always how much of it is good, also after a sudden stop
            file.set_len(self.position)?;
            self.writing = true;
        }
        file.write_all_at(data, self.position)?;
        self.position += data.len() as u64;
        self.fresh = self.position.saturating_sub(self.before);
        Ok(true)
    }
}

/// The speed limit.
struct Pace {
    bytes_per_second: u64,
    since: Instant,
    bytes: u64,
}

impl Pace {
    fn new(bytes_per_second: u64) -> Pace {
        Pace {
            bytes_per_second,
            since: Instant::now(),
            bytes: 0,
        }
    }

    async fn wait(&mut self, read: usize) {
        if self.bytes_per_second == 0 {
            return;
        }
        self.bytes += read as u64;
        let due = self.since + Duration::from_secs_f64(self.bytes as f64 / self.bytes_per_second as f64);
        if due > Instant::now() {
            sleep_until(due).await;
        } else if self.since.elapsed() > Duration::from_secs(1) {
            // a slow while is not made up for
            (self.since, self.bytes) = (Instant::now(), 0);
        }
    }
}
