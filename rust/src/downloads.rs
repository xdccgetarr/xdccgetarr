//! The downloads: which transfers run, what follows when one ends, and the finished files. How XG asks the
//! bots is in irc/requests.rs, how a file comes in downloads/transfer.rs, how it moves in
//! downloads/finish.rs, how XG listens for a bot in downloads/passive.rs, and what the user runs on a file in
//! downloads/handlers.rs.

mod finish;
mod handlers;
pub mod offer;
pub mod passive;
mod transfer;

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::sync::{Notify, Semaphore, oneshot};
use tokio::task::{JoinHandle, spawn_blocking, yield_now};
use tokio::time::{Instant, timeout, timeout_at};
use uuid::Uuid;

use crate::change::{backup_folder_error, download_folder_error};
use crate::connect::{self, Kind};
use crate::environment::PassiveDcc;
use crate::events::News;
use crate::irc::requests::{self, Before};
use crate::irc::{Lines, Order};
use crate::log::{Level, log};
use crate::model::{BotAt, BotId, BotState, Common, File, Key, Model, NetDate, Packet};
use crate::parsers::{bot_name, packet_name};
use crate::settings::Settings;
use crate::store::Download;
use crate::{App, arr_jobs, names, space};
use finish::Moved;
pub use finish::first_name;
use handlers::Handler;
use passive::{Passive, Token};
use transfer::{End, TIMEOUT};
pub use transfer::{ROLLBACK, TAIL};

/// How often a packet that brings nothing is asked for before XG gives it up.
pub const MAX_FAILURES: u32 = 3;
/// XG's CommandWaitTime and BotWaitTime.
pub const COMMAND_WAIT: Duration = Duration::from_secs(15);
pub const BOT_WAIT: Duration = Duration::from_secs(240);
const WAKE_WAIT: Duration = Duration::from_secs(2);
/// A list of packets that is longer is cut.
const MAX_LIST: u64 = 8 << 20;
const LIST_PORTION: usize = 32 << 10;
/// How many lists XG reads at once, and how long one may take. The others wait as long at most: bots drop an
/// offer after three minutes.
const MAX_LISTS: usize = 4;
const LIST_TIME: Duration = Duration::from_secs(120);
/// How many seconds one may take while others wait.
const LIST_SHORT: u64 = 30;
/// Bytes in a second, after ten seconds. A slower list ends when others wait.
const LIST_SPEED: u64 = 6 << 10;
/// The lowest Minimum Free Space, in MB.
const LEAST_FREE: i32 = 100;
const NOT_MOVED: &str = "XG could not move the finished file into its download folder";
/// Letters a name must keep to be told from others by them alone.
pub const MIN_SHRUNK: usize = 10;

/// As the settings say; the folders as they said at the start.
pub struct Options {
    pub temp: PathBuf,
    pub ready: PathBuf,
    /// 0 for no limit
    pub max_downloads: usize,
    bytes_per_second: u64,
    /// what stays free on each disk, in bytes
    minimum_free: u64,
    handlers: Arc<Vec<Handler>>,
}

impl Options {
    pub fn new(settings: &Settings) -> Options {
        Options {
            temp: full(settings.text("TempPath")),
            ready: full(settings.text("ReadyPath")),
            max_downloads: settings.number("MaxDownloads").max(0) as usize,
            bytes_per_second: settings.number("MaxDownloadSpeedInKB").max(0) as u64 * 1000,
            minimum_free: settings.number("MinimumFreeSpace").max(LEAST_FREE) as u64 * space::MB,
            handlers: handlers::read(settings.text("FileHandlers")).into(),
        }
    }
}

/// `Path.GetFullPath()`: without `..`, which also leaves a link
fn full(text: &str) -> PathBuf {
    let (path, mut full) = (Path::new(text), PathBuf::new());
    if !path.is_absolute() {
        return path.into();
    }
    for part in path.components() {
        match part {
            Component::ParentDir => _ = full.pop(),
            part => full.push(part),
        }
    }
    // it is shown to the user
    if text.ends_with('/') {
        full.push("");
    }
    full
}

pub struct Downloads {
    options: Mutex<Arc<Options>>,
    /// why nothing is downloaded: a folder of an existing xg.config is one of XG's own
    pub wrong_folder: Option<String>,
    running: Mutex<Running>,
    /// one at a time
    moving: tokio::sync::Mutex<()>,
    /// a place for each list of packets that is read
    list_places: Semaphore,
    stopping: AtomicBool,
    pub passive: Passive,
    /// XG looked at the disks again, or stops
    looked: Notify,
}

#[derive(Default)]
struct Running {
    /// by the GUID of the packet
    transfers: HashMap<Uuid, Transfer>,
    failures: HashMap<Uuid, u32>,
    /// the bots whose offer came while there was no place, oldest first
    waiting: Vec<BotId>,
    /// the servers and nicks whose list of packets comes now, or waits for a place
    lists: Vec<(Uuid, String)>,
    /// transfers and moves
    tasks: Vec<JoinHandle<()>>,
}

struct Transfer {
    /// true to remove the part too
    stop: Option<oneshot::Sender<bool>>,
    name: String,
    size: u64,
    /// the bot no longer has the packet, but still sends it: what the history says, unless the file comes
    given_up: Option<Box<Download>>,
}

/// A bot is ready to send.
#[derive(Debug, PartialEq)]
pub struct Start {
    pub bot: BotId,
    pub packet: Uuid,
    pub name: String,
    pub size: u64,
    pub address: SocketAddr,
    pub position: u64,
    /// what is there from `position` on has to be the same; otherwise the part starts again
    pub resume: bool,
    /// the bot connects to XG, from this address
    pub passive: Option<Token>,
}

/// What became of a list: true when something came, false when XG had no time for it.
pub type ListEnd = Arc<OnceLock<bool>>;

/// What a connection to IRC leaves to the downloads.
#[derive(Debug)]
pub enum Event {
    Start(Start),
    /// a packet is no longer wanted, but not because of the user: its transfer goes on. With what the
    /// history says, if anything
    Disabled(Uuid, Option<Box<Download>>),
    /// somebody sends the list of packets XG asked for
    List {
        server: Uuid,
        channel: Uuid,
        nick: String,
        address: SocketAddr,
        size: u64,
        end: ListEnd,
    },
}

impl Downloads {
    pub fn new(settings: &Settings) -> Downloads {
        let options = Options::new(settings);
        let here = std::env::current_dir().unwrap_or_else(|_| "/".into());
        let folders = [("Temporary Folder", &options.temp), ("Download Folder", &options.ready)];
        let wrong_folder = folders.into_iter().find_map(|(name, folder)| {
            let error = download_folder_error(folder, &here, Path::new(&settings.folder))
                .or_else(|| backup_folder_error(&here.join(folder), settings))?;
            let folder = folder.display();
            Some(format!(
                "The {name} {folder} {error}: XG downloads nothing until another one is set and XG is restarted"
            ))
        });
        Downloads {
            options: Mutex::new(options.into()),
            wrong_folder,
            running: Mutex::default(),
            moving: tokio::sync::Mutex::default(),
            list_places: Semaphore::new(MAX_LISTS),
            stopping: AtomicBool::new(false),
            passive: Passive::new(PassiveDcc::default()),
            looked: Notify::new(),
        }
    }

    pub fn options(&self) -> Arc<Options> {
        self.options.lock().unwrap().clone()
    }

    fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Relaxed)
    }
}

/// From the next download on. Other folders are for the next start: the parts are in the old one.
pub fn settings_changed(app: &App, settings: &Settings) {
    let options = {
        let mut options = app.downloads.options.lock().unwrap();
        *options = Arc::new(Options {
            temp: options.temp.clone(),
            ready: options.ready.clone(),
            ..Options::new(settings)
        });
        options.clone()
    };
    let mut model = app.model.lock().unwrap();
    model.space.minimum = options.minimum_free;
    model.jobs.max_downloads = options.max_downloads;
}

/// What the store has of the last run, compared with the Temporary Folder: complete files are finished now.
pub fn start(app: &Arc<App>) {
    {
        let mut model = app.model.lock().unwrap();
        model.passive_dcc = app.downloads.passive.is_enabled();
        model.space.minimum = app.downloads.options().minimum_free;
        model.space.wrong_folder = app.downloads.wrong_folder.clone();
    }
    look_at_disks(app);
    let looking = app.clone();
    std::thread::spawn(move || {
        while !looking.downloads.is_stopping() {
            std::thread::sleep(space::LOOK_EVERY);
            look_at_disks(&looking);
        }
    });

    if let Some(error) = &app.downloads.wrong_folder {
        // nor is a part looked for there, moved or deleted
        return log(Level::Error, "App", &format!("TryToRecoverOpenFiles() {error}"));
    }

    let mut complete = Vec::new();
    {
        let mut model = app.model.lock().unwrap();
        for f in (0..model.files.len()).rev() {
            let file = &model.files[f];
            let size = part_size(&app.downloads.options().temp, file);
            let say = |level, what: &str| log(level, "App", &format!("TryToRecoverOpenFiles() {file} {what}"));
            match size {
                // finished by an old version
                _ if file.common.enabled => remove_part(&mut model, &app.downloads.options().temp, f),
                None if file.is_complete() => complete.push(file.common.guid),
                None => {
                    say(Level::Warn, "is missing");
                    model.remove(Key::File(f));
                }
                Some(size) if size > file.size => {
                    say(Level::Error, &format!("has {size} bytes, more than the file: removed"));
                    remove_part(&mut model, &app.downloads.options().temp, f);
                }
                Some(size) => {
                    if file.current_size != size {
                        let stored = file.current_size;
                        say(Level::Warn, &format!("size mismatch - db:{stored} real:{size}"));
                        model.files[f].current_size = size;
                        model.touch(Key::File(f));
                    }
                    if model.files[f].is_complete() {
                        complete.push(model.files[f].common.guid);
                    }
                }
            }
        }
    }
    let given_up: Vec<(String, i64)> = {
        let model = app.model.lock().unwrap();
        let files = complete
            .iter()
            .filter_map(|file| Some(&model.files[model.file(*file)?]));
        let files = files.filter(|file| wanted_copies(&model, |packet| is_file(packet, file)).is_empty());
        files.map(|file| (file.common.name().into(), file.size)).collect()
    };
    if let Some(store) = app.store.lock().unwrap().as_ref() {
        for (name, size) in given_up {
            // its bot gave it up while it sent it, and the history has that
            if let Err(error) = store.forget_failure(&name, size, NOT_MOVED) {
                log(
                    Level::Error,
                    "SqliteStore",
                    &format!("the history keeps {name} as failed: {error}"),
                );
            }
        }
    }
    for file in complete {
        finish(app, file, None, None);
    }
}

/// Pauses the downloads or goes on with them, as there is space.
fn look_at_disks(app: &App) {
    let written = app.model.lock().unwrap().space.written;
    let disks = space::look(&app.downloads.options().temp, &app.downloads.options().ready);
    let (next, news) = {
        let mut model = app.model.lock().unwrap();
        (space::check(&mut model, disks, written), model.space.news.take())
    };
    if let Some(news) = news {
        app.happened(news);
    }
    if let Some((s, c, b)) = next {
        app.irc.order(s, Order::Ask((c, b), Duration::ZERO));
    }
    app.downloads.looked.notify_waiters();
}

/// Ends the transfers, whose parts stay, and waits for the moves; a copy to another disk is given up, the
/// next start makes it again.
pub async fn stop(app: &App) {
    app.downloads.stopping.store(true, Ordering::Relaxed);
    app.downloads.looked.notify_waiters();
    let tasks = {
        let mut running = app.downloads.running.lock().unwrap();
        for transfer in running.transfers.values_mut() {
            transfer.stop.take().map(|stop| stop.send(false));
        }
        std::mem::take(&mut running.tasks)
    };
    for task in tasks {
        let _ = task.await;
    }
}

fn spawn(app: &App, task: impl Future<Output = ()> + Send + 'static) {
    let mut running = app.downloads.running.lock().unwrap();
    running.tasks.retain(|task| !task.is_finished());
    running.tasks.push(tokio::spawn(task));
}

pub fn act(app: &Arc<App>, events: impl IntoIterator<Item = Event>) {
    for event in events {
        match event {
            Event::Start(start) => begin(app, start),
            Event::Disabled(packet, record) => {
                let mut running = app.downloads.running.lock().unwrap();
                match (running.transfers.get_mut(&packet), record) {
                    (Some(transfer), Some(record)) if transfer.given_up.is_none() => {
                        let mut model = app.model.lock().unwrap();
                        // at once: XG may be killed before the transfer ends. A job says itself how it ended
                        if model.job_of(packet).is_none() {
                            model.ended.push((*record).clone());
                        }
                        transfer.given_up = Some(record);
                    }
                    (Some(_), _) => {}
                    (None, Some(record)) => app.model.lock().unwrap().packet_lost(packet, *record),
                    (None, None) => {}
                }
            }
            Event::List {
                server,
                channel,
                nick,
                address,
                size,
                end,
            } => {
                let list = (server, nick.to_lowercase());
                let mut running = app.downloads.running.lock().unwrap();
                if running.lists.contains(&list) {
                    let message = format!("DownloadXdccList({nick}) is already downloading");
                    log(Level::Error, "Plugin", &message);
                    continue;
                }
                running.lists.push(list.clone());
                let app = app.clone();
                tokio::spawn(async move {
                    let place = timeout(LIST_TIME, app.downloads.list_places.acquire()).await;
                    let read = match &place {
                        Ok(_) => read_list(&app, (server, channel), &nick, address, size, &end).await,
                        Err(_) => {
                            let _ = end.set(false);
                            Err(io::Error::other("too many lists at once, left out"))
                        }
                    };
                    drop(place);
                    if let Err(error) = read {
                        let message = format!("DownloadXdccList({nick}) from {address}: {error}");
                        log(Level::Error, "Plugin", &message);
                    }
                    app.downloads
                        .running
                        .lock()
                        .unwrap()
                        .lists
                        .retain(|other| *other != list);
                });
            }
        }
    }
}

/// Starts a transfer when there is a place for it. Else the bot is asked again when one ends.
fn begin(app: &Arc<App>, start: Start) {
    let (bot, packet, count) = {
        let model = app.model.lock().unwrap();
        let Some(((at, _), packet)) = model.packet(start.bot, start.packet) else {
            return;
        };
        let bot = bot_name(model.bot(at).common.name());
        (bot, packet_name(packet), count_running(&model))
    };
    let say = |level, message: String| log(level, "Plugin", &message);
    let mut running = app.downloads.running.lock().unwrap();
    if app.downloads.is_stopping() || app.downloads.wrong_folder.is_some() {
        return;
    }
    if running.transfers.contains_key(&start.packet) {
        return say(Level::Error, format!("BotConnect({packet}) is already downloading"));
    }
    let max = app.downloads.options().max_downloads;
    let is_full = max > 0 && count >= max;
    let mut others = running.transfers.values();
    // one that still connects does not show yet
    if is_full || others.any(|other| other.size == start.size && is_same_name(&other.name, &start.name)) {
        let why = if is_full {
            format!("already {max} packets are downloading")
        } else {
            "the same file is already downloading".into()
        };
        say(Level::Error, format!("BotConnect({packet}) skipping, because {why}"));
        drop(running);
        return wait_for_place(app, &start, &bot);
    }
    let (stop, stopped) = oneshot::channel();
    let transfer = Transfer {
        stop: Some(stop),
        name: start.name.clone(),
        size: start.size,
        given_up: None,
    };
    running.transfers.insert(start.packet, transfer);
    drop(running);

    {
        let mut model = app.model.lock().unwrap();
        if let Some(at) = model.find_bot(start.bot) {
            let bot = model.bot_mut(at);
            (bot.queue_position, bot.queue_time) = (0, 0);
        }
    }
    let task = app.clone();
    spawn(app, async move {
        let (end, remove) = tokio::select! {
            end = transfer::run(&task, &start) => (end, false),
            stop = stopped => (End::Stopped, stop.unwrap_or(false)),
        };
        if end == End::NoPort {
            let transfer = task.downloads.running.lock().unwrap().transfers.remove(&start.packet);
            if let Some(record) = transfer.and_then(|transfer| transfer.given_up) {
                task.model.lock().unwrap().job_lost(start.packet, &record);
            }
            return wait_for_place(&task, &start, &bot);
        }
        // the part came from the bot that a job had before
        let again =
            matches!(end, End::Mismatch(_)) && !remove && task.model.lock().unwrap().jobs.restarts_file(start.packet);
        if remove || again {
            // while the transfer still counts as running: nobody asks for the file before its part is gone
            delete_part(&task, start.packet).await;
        }
        ended(&task, start, end, remove, again);
    });
}

/// The bot is asked again when a download ends.
fn wait_for_place(app: &App, start: &Start, bot: &str) {
    let mut running = app.downloads.running.lock().unwrap();
    if !running.waiting.contains(&start.bot) {
        let message = format!("WaitForSlot({bot}) asking again when a download is finished");
        log(Level::Info, "Plugin", &message);
        running.waiting.push(start.bot);
    }
    drop(running);
    app.model.lock().unwrap().space.unreserve(start.packet);
    let (s, c, b) = start.bot;
    app.irc.order(s, Order::AskLater((c, b), BOT_WAIT));
}

/// Shows that a transfer runs.
fn connected(app: &App, model: &mut Model, start: &Start) {
    set_connected(model, start, true);
    model.space.unreserve(start.packet);
    if let Some(at) = model.find_bot(start.bot) {
        model.bot_mut(at).set_state(BotState::Active);
    }
    app.happened(news_of(model, start, "botConnected", None));
}

/// Tells what happened to the packet of a transfer.
fn news_of(model: &Model, start: &Start, kind: &'static str, why: Option<&str>) -> News {
    match model.packet(start.bot, start.packet) {
        Some((at, _)) => News::of_packet(kind, model, at, why),
        // the bot no longer has it
        None => News::of(kind, &Common::new(&start.name), Some(&Common::new("")), why),
    }
}

fn set_connected(model: &mut Model, start: &Start, connected: bool) {
    // the bot may no longer have it
    let Some((at, _)) = model.packet(start.bot, start.packet) else {
        return;
    };
    let packet = &mut model.packet_mut(at).common;
    if connected {
        packet.connect();
    } else {
        packet.connected = false;
    }
}

fn ended(app: &Arc<App>, start: Start, end: End, remove: bool, again: bool) {
    let nothing = matches!(end, End::Nothing(_)) && !remove;
    let (given_up, failures) = {
        let mut running = app.downloads.running.lock().unwrap();
        let transfer = running.transfers.remove(&start.packet);
        let failures = running.failures.remove(&start.packet).unwrap_or(0) + 1;
        if nothing && failures < MAX_FAILURES {
            running.failures.insert(start.packet, failures);
        }
        (transfer.and_then(|transfer| transfer.given_up), failures)
    };
    let mut complete = None;
    {
        let mut model = app.model.lock().unwrap();
        let packet = match model.packet(start.bot, start.packet) {
            Some((_, packet)) => packet_name(packet),
            None => format!("Packet|{}", start.name),
        };
        let say = |level, text: &str| log(level, "BotDownload", &format!("FinishWriting({packet}) {text}"));
        set_connected(&mut model, &start, false);
        model.space.unreserve(start.packet);
        let file = model.files.iter().position(|file| file.packet == Some(start.packet));
        let mut speed = 0;
        if let Some(f) = file {
            let file = &mut model.files[f];
            speed = std::mem::take(&mut file.speed);
            file.packet = None;
            // a complete one waits for its move from here on: see finish()
            file.common.connected = end == End::Complete && !remove && !again;
            model.touch(Key::File(f));
        }
        if given_up.is_some()
            && let Some((at, _)) = model.packet(start.bot, start.packet)
        {
            // the packet is another file now
            let packet = model.packet_mut(at);
            (packet.real_name, packet.real_size) = (Some("".into()), 0);
            model.renamed(at);
        }
        if let Some(at) = model.find_bot(start.bot) {
            let bot = model.bot_mut(at);
            bot.speed -= speed;
            bot.set_state(BotState::Idle);
            bot.has_network_problems = nothing;
        }

        let has = file.map_or(0, |f| model.files[f].current_size);
        match &end {
            _ if remove || again => {
                match &end {
                    End::Mismatch(why) if again => {
                        say(Level::Warn, &format!("{why}; starting again without the part"));
                    }
                    _ => say(Level::Info, "stopped, removing file"),
                }
                if let Some(f) = file {
                    model.remove(Key::File(f));
                }
            }
            End::Complete => {
                say(Level::Info, "ready");
                let is_gone = model.packet(start.bot, start.packet).is_none();
                let news = match given_up.as_deref().filter(|_| is_gone) {
                    Some(Download { name, bot, .. }) => {
                        let [name, bot] = [name, bot].map(|name| Common::new(name.as_deref().unwrap_or_default()));
                        News::of("packetCompleted", &name, Some(&bot), None)
                    }
                    None => news_of(&model, &start, "packetCompleted", None),
                };
                app.happened(news);
                complete = file.map(|f| model.files[f].common.guid);
                model.not_failed.extend(given_up.as_deref().cloned());
            }
            End::Broken(why) => {
                let incomplete = format!("incomplete: {has} of {} bytes", start.size);
                say(Level::Error, &format!("{incomplete}: {why}"));
                app.happened(news_of(&model, &start, "packetIncomplete", Some(&incomplete)));
            }
            End::Nothing(why) => say(Level::Error, &format!("downloading did not start: {why}")),
            End::Mismatch(why) => {
                say(Level::Error, why);
                let mut news = news_of(&model, &start, "packetFileMismatch", Some(why));
                if let Some(f) = file {
                    news = news.and(&model.files[f].common);
                }
                app.happened(news);
            }
            End::NoAddress => say(Level::Error, "the public address is unknown, disabling packet"),
            End::Stopped | End::NoPort => say(Level::Info, "stopped"),
        }
        // its jobs waited for this end; without one the history has it already
        if complete.is_none()
            && let Some(record) = &given_up
        {
            model.job_lost(start.packet, record);
        }
    }
    if app.downloads.is_stopping() {
        return;
    }
    if let Some(file) = complete {
        let sender = Some((start.bot, start.packet));
        finish(app, file, sender, given_up);
    }
    let (s, c, b) = start.bot;
    match end {
        End::Nothing(why) if nothing => {
            // the bot keeps its offer, and would make it again with the same port
            app.irc.order(s, Order::Cancel((c, b)));
            let result = if failures < MAX_FAILURES {
                "requesting again"
            } else {
                "disabling packet"
            };
            let message = format!("attempt {failures} of {MAX_FAILURES} failed ({why}), {result}");
            log(
                Level::Warn,
                "Plugin",
                &format!("ConnectFailed({}) {message}", start.name),
            );
            if failures == MAX_FAILURES {
                disable(app, start.bot, start.packet);
                let news = news_of(&app.model.lock().unwrap(), &start, "botConnectFailed", Some(&message));
                app.happened(news);
            }
        }
        End::Mismatch(_) if !remove && !again => disable(app, start.bot, start.packet),
        End::NoAddress if !remove => {
            let why = "XG could not answer the bot's passive DCC offer, its public address is unknown \
                       (set the Public Address in Settings › Downloads, or XG_PASSIVE_DCC_IP)";
            app.model.lock().unwrap().reasons.insert(start.packet, why.into());
            disable(app, start.bot, start.packet);
            let why = "the public address is unknown (set the Public Address in Settings › Downloads)";
            let news = news_of(&app.model.lock().unwrap(), &start, "botSubmittedWrongData", Some(why));
            app.happened(news);
        }
        _ => {}
    }
    app.irc.order(s, Order::Ask((c, b), COMMAND_WAIT));
    wake_waiting_bots(app);
}

/// The downloads that Max Downloads counts: not one whose bot is not connected yet, which may never be, nor
/// a whole file that waits for its move.
fn count_running(model: &Model) -> usize {
    let files = model.files.iter();
    files
        .filter(|file| file.common.connected && file.packet.is_some())
        .count()
}

/// The bots that had to wait for a place are asked again.
fn wake_waiting_bots(app: &App) {
    let mut running = app.downloads.running.lock().unwrap();
    let model = app.model.lock().unwrap();
    running.waiting.retain(|bot| model.find_bot(*bot).is_some());
    let count = count_running(&model);
    drop(model);
    let free = match app.downloads.options().max_downloads {
        0 => usize::MAX,
        max => max.saturating_sub(count),
    };
    let count = free.min(running.waiting.len());
    for (s, c, b) in running.waiting.drain(..count) {
        app.irc.order(s, Order::Ask((c, b), WAKE_WAIT));
    }
}

/// Asks for a packet, as the button of the interface does.
pub fn enable(app: &App, bot: BotId, packet: Uuid) {
    app.downloads.running.lock().unwrap().failures.remove(&packet);
    let mut model = app.model.lock().unwrap();
    let Some((at, _)) = model.packet(bot, packet) else {
        return;
    };
    let (s, c, b) = bot;
    if model.packet_mut(at).common.enable(true) {
        app.irc.order(s, Order::Enabled((c, b), packet));
        let ((s, c, b), p) = at;
        let (server, bot) = (&model.servers[s], model.bot((s, c, b)));
        // told already for a job that moves to another bot
        if model.jobs.is_moved(packet) {
            return;
        }
        let event = connect::Event::of_packet(Kind::Grab, server, &server.channels[c], bot, &bot.packets[p]);
        app.connect.publish(event);
    }
}

/// Gives a packet up: its transfer ends and the part goes, and the bot is told.
pub fn disable(app: &App, bot: BotId, packet: Uuid) {
    {
        let mut model = app.model.lock().unwrap();
        if let Some(record) = take_off(&mut model, bot, packet, false) {
            app.irc.order(bot.0, Order::Disabled((bot.1, bot.2), packet));
            model.ended.extend(record.map(|record| *record));
        }
    }
    stop_transfer(app, packet);
}

/// The same for a packet that the user does not want any more: the history does not say it failed. Its jobs
/// fail, and no other bot is asked.
pub fn cancel(app: &App, bot: BotId, packet: Uuid) {
    {
        let mut model = app.model.lock().unwrap();
        model.jobs.stopped_by_user(packet);
        if take_off(&mut model, bot, packet, false).is_some() {
            app.irc.order(bot.0, Order::Disabled((bot.1, bot.2), packet));
        }
    }
    stop_transfer(app, packet);
}

/// The same for one that did not fail: no job wants it any more, or another bot sends it.
pub fn withdraw(app: &App, bot: BotId, packet: Uuid) {
    if switch_off(&mut app.model.lock().unwrap(), bot, packet).is_some() {
        app.irc.order(bot.0, Order::Disabled((bot.1, bot.2), packet));
    }
    stop_transfer(app, packet);
}

/// The part goes too.
fn stop_transfer(app: &App, packet: Uuid) {
    let mut running = app.downloads.running.lock().unwrap();
    let transfer = running.transfers.get_mut(&packet);
    transfer
        .and_then(|transfer| transfer.stop.take())
        .map(|stop| stop.send(true));
}

/// These packets went with their channel or server: what of them comes now ends, or goes on.
pub fn packets_removed(app: &Arc<App>, wanted: Before, ends: bool) {
    for (packet, record) in wanted {
        if ends {
            app.model.lock().unwrap().packet_lost(packet, *record);
            stop_transfer(app, packet);
        } else {
            act(app, [Event::Disabled(packet, Some(record))]);
        }
    }
}

/// Where the packet is. None when it is off already.
fn switch_off(model: &mut Model, bot: BotId, packet: Uuid) -> Option<(BotAt, usize)> {
    let (at, _) = model.packet(bot, packet)?;
    model.packet_mut(at).common.enable(false).then_some(at)
}

/// Disables a packet that failed, and says what the history gets, if anything. None when it is so already.
pub fn take_off(model: &mut Model, bot: BotId, packet: Uuid, goes_on: bool) -> Option<Option<Box<Download>>> {
    let (bot, p) = switch_off(model, bot, packet)?;
    let found = &model.bot(bot).packets[p];
    let mut others = model.files.iter().filter(|file| file.packet != Some(packet));
    // from another bot, or complete: nothing failed
    let is_coming = others.any(|file| file.common.connected && is_file(found, file));
    let record = stopped(model, bot, p, goes_on);
    Some(record.filter(|_| !is_coming).map(Box::new))
}

/// What follows for a packet that was given up. For the history, unless jobs wanted it: they go on with
/// another bot, and say themselves how they ended. When its transfer `goes_on` they wait for the end of that.
pub fn stopped(model: &mut Model, bot: BotAt, p: usize, goes_on: bool) -> Option<Download> {
    let guid = model.bot(bot).packets[p].common.guid;
    if !goes_on && model.job_stopped(bot, guid) {
        model.reasons.remove(&guid);
        return None;
    }
    let packet = &model.bot(bot).packets[p];
    let why = match sent_by_another(model, packet) {
        Some(_) => "The same file is already downloading from another bot".into(),
        None => why_it_stopped(model, bot, packet, packet.common.enabled_time.ticks()),
    };
    let record = record(model, bot, packet, &why);
    model.reasons.remove(&guid);
    Some(record)
}

/// The packet of another bot that sends the same file now.
pub fn sent_by_another(model: &Model, packet: &Packet) -> Option<Uuid> {
    let mut files = model.files.iter().filter(|file| is_file(packet, file));
    files.find_map(|file| file.packet.filter(|sender| *sender != packet.common.guid))
}

/// `asked` is when, in ticks: what the bot said before does not count.
pub fn why_it_stopped(model: &Model, bot: BotAt, packet: &Packet, asked: i64) -> String {
    let bot = model.bot(bot);
    let is_passive = bot.passive_dcc_time.ticks() > NetDate::ago(600).ticks();
    let mut why = if let Some(why) = model.reasons.get(&packet.common.guid) {
        why
    } else if is_passive && !model.passive_dcc {
        "The bot only offers passive DCC transfers, which need ports forwarded to XG \
         (Settings › Downloads › Passive DCC, or XG_PASSIVE_DCC_PORTS)"
    } else if is_passive && bot.has_network_problems {
        "The bot did not connect to XG's passive DCC port (check that the passive DCC ports are forwarded to XG)"
    } else if bot.has_network_problems {
        "XG could not open the file transfer from the bot (its DCC port refused the connection or sent no data)"
    } else {
        "XG stopped the download (bot unavailable, request denied or disabled in XG)"
    }
    .to_string();
    let said = bot.last_message.as_deref().unwrap_or_default();
    // what XG notes there itself
    let own = ["joined channel ", "parted channel ", "kicked from ", "banned from "];
    let is_own = own.iter().any(|own| said.starts_with(own)) || matches!(said, "quited" | "initial creation");
    if bot.last_message_time.ticks() > asked && !said.trim().is_empty() && !is_own {
        why += &format!(". Last bot message: {said}");
    }
    why
}

/// A download started in XG's own pages that failed.
pub fn record(model: &Model, bot: BotAt, packet: &Packet, why: &str) -> Download {
    let asked = packet.common.enabled_time;
    Download {
        name: Some(packet.title().into()),
        manual: true,
        bot: Some(model.bot(bot).common.name().into()),
        network: Some(model.servers[bot.0].common.name().into()),
        size: packet.best_size(),
        started: asked.iso().map(|_| NetDate::utc(asked.ticks())),
        finished: NetDate::ago(0),
        message: Some(why.into()),
        ..Download::default()
    }
}

/// A complete file goes to the Download Folder: no bot is asked for it from now on. `sender` is the packet
/// it came from, unknown after a restart; `given_up` when its bot has another file there by now.
fn finish(app: &Arc<App>, file: Uuid, sender: Option<(BotId, Uuid)>, given_up: Option<Box<Download>>) {
    let mut model = app.model.lock().unwrap();
    let Some(f) = model.file(file) else { return };
    // one that is found at the start may have its history already
    let is_new = sender.is_some();
    // other bots may have announced it as its sender did, which sent it under another name
    let sent = sender.filter(|_| given_up.is_none());
    let sent = sent.and_then(|(bot, packet)| Some(model.packet(bot, packet)?.1.common.name()));
    let mut wanted = wanted_copies(&model, |packet| {
        let file = &model.files[f];
        is_file(packet, file) || sent.is_some_and(|name| is_announced(packet, name, file.size))
    });
    if let Some((bot, packet)) = sender {
        // whatever name it has now, unless it is wanted anew as another file
        wanted.retain(|(_, other)| *other != packet);
        if given_up.is_none()
            && model
                .packet(bot, packet)
                .is_some_and(|(_, packet)| packet.common.enabled)
        {
            wanted.push((bot, packet));
        }
    }
    let sender_at = sender.or(wanted.first().copied());
    let sender = sender_at.and_then(|(bot, packet)| {
        let ((at, _), packet) = model.packet(bot, packet)?;
        Some((at, packet))
    });
    let told = sender.map(|((s, c, b), packet)| {
        let (server, bot) = (&model.servers[s], model.bot((s, c, b)));
        connect::Event::of_packet(Kind::Download, server, &server.channels[c], bot, packet)
    });
    let told = told.unwrap_or_else(|| {
        // the user removed its server
        let sender = given_up.as_deref();
        let name = |name: fn(&Download) -> &Option<Box<str>>| Some(name(sender?).as_deref()?.to_string());
        connect::Event {
            bot: name(|record| &record.bot),
            network: name(|record| &record.network),
            ..connect::Event::new(Kind::Download, "")
        }
    });
    let mut record = match (given_up, sender) {
        (Some(record), _) => *record,
        (None, Some((bot, packet))) => record(&model, bot, packet, ""),
        (None, None) => Download {
            manual: true,
            ..Download::default()
        },
    };
    record.size = model.files[f].size;
    let packets: Vec<Uuid> = wanted
        .iter()
        .copied()
        .chain(sender_at)
        .map(|(_, packet)| packet)
        .collect();
    let (name, size) = (model.files[f].common.name().to_string(), model.files[f].size);
    model.job_finishing(&name, size, &packets);
    // until it is moved, no bot sends it again
    model.files[f].common.connected = true;
    for (bot, packet) in wanted {
        let Some((at, found)) = model.packet(bot, packet) else {
            continue;
        };
        let nick = bot_name(model.bot(at.0).common.name());
        let message = format!(
            "FinishFile({}) disabling {} from {nick}",
            model.files[f],
            packet_name(found)
        );
        log(Level::Info, "FileActions", &message);
        let (s, c, b) = bot;
        model.packet_mut(at).common.enable(false);
        app.irc.order(s, Order::Disabled((c, b), packet));
    }
    drop(model);
    spawn(app, move_file(app.clone(), file, (record, told), is_new));
}

async fn move_file(app: Arc<App>, file: Uuid, (mut record, told): (Download, connect::Event), is_new: bool) {
    let (part, size, name, stored, shown) = {
        let model = app.model.lock().unwrap();
        let Some(f) = model.file(file) else { return };
        let file = &model.files[f];
        let part = app
            .downloads
            .options()
            .temp
            .join(file.tmp_name.as_deref().unwrap_or_default());
        // cleaned again: an old version stored names as they came
        (
            part,
            file.size,
            names::file_name(file.common.name()),
            file.common.name().to_string(),
            file.to_string(),
        )
    };
    // the store must know that the file is complete and no longer wanted: if XG is killed after the move,
    // the next start would download it again
    app.save().await;

    let mut waits = false;
    let (moved, is_missing) = loop {
        let looked = app.downloads.looked.notified();
        let one_at_a_time = app.downloads.moving.lock().await;
        if app.downloads.is_stopping() {
            return;
        }
        // each time: its job can be removed while it waits
        let folder = arr_jobs::folder_of(&app, &stored, size).await;
        let folder = folder.unwrap_or_else(|| app.downloads.options().ready.clone());
        let mover = app.clone();
        let (part, to) = (part.clone(), name.clone());
        let is_removed = app.model.lock().unwrap().file(file).is_none();
        let moved = spawn_blocking(move || {
            // by the user: an older file with the same name and size is another one, and so is a new part
            if is_removed && !finish::has_size(&part, size as u64) {
                return (Err(io::ErrorKind::NotFound.into()), true);
            }
            let (minimum, stopping) = (mover.downloads.options().minimum_free, &mover.downloads.stopping);
            let moved = finish::move_part(&part, size as u64, &folder, &to, minimum, stopping);
            let not_found = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
            let is_missing = moved.as_ref().is_err_and(not_found) && !is_part(&part);
            (moved, is_missing)
        });
        let moved = moved.await;
        match moved.unwrap_or_else(|error| (Err(io::Error::other(error)), false)) {
            (Ok(Moved::NoSpace(why)), _) => {
                if !std::mem::replace(&mut waits, true) {
                    let message = format!(
                        "FinishFile({name}) waits for space: {why}; the file stays in the Temporary Folder until there is"
                    );
                    log(Level::Warn, "FileActions", &message);
                }
            }
            (Ok(Moved::To(path)), _) => break (Ok(path), false),
            (Err(error), is_missing) => break (Err(error), is_missing),
        }
        drop(one_at_a_time);
        looked.await;
    };

    let is_lost = {
        let mut model = app.model.lock().unwrap();
        // none when the user removed it meanwhile
        let found = model.file(file);
        let say = |level, text: String| log(level, "FileActions", &format!("FinishFile({shown}) {text}"));
        record.finished = NetDate::ago(0);
        match moved {
            Ok(path) => {
                say(Level::Info, format!("moved to {}", path.display()));
                if let Some(f) = found {
                    model.remove(Key::File(f));
                }
                let is_of_job = model.job_moved(&stored, size, Some(&path), &record);
                record.name = path.file_name().map(|name| name.to_string_lossy().into());
                record.path = Some(path.to_string_lossy().into());
                record.completed = true;
                record.message = None;
                model.space.moved(size as u64);
                app.connect.publish(connect::Event {
                    path: record.path.as_deref().map(Into::into),
                    ..told.of_file(Kind::Download, record.name.as_deref().unwrap_or_default(), size)
                });
                if !is_of_job {
                    model.ended.push(record);
                }
                // XG does not wait for them when it stops
                let (folders, used) = (model.jobs.folders.clone(), model.jobs.categories());
                let options = app.downloads.options();
                let data = app.jobs_file.parent().map(Into::into).unwrap_or_default();
                let own = [options.temp.clone(), folders.ui.clone(), data];
                let is_own = move |folder: &Path| {
                    arr_jobs::folders::holds(folder, &own) || folders.holds_category(folder, &used)
                };
                tokio::spawn(handlers::run(options.handlers.clone(), path, is_own));
                false
            }
            Err(error) => {
                if let Some(f) = found {
                    model.files[f].common.connected = false;
                }
                if app.downloads.is_stopping() {
                    return;
                }
                let why = if is_missing {
                    say(Level::Warn, "is missing".into());
                    if let Some(f) = found {
                        model.remove(Key::File(f));
                    }
                    "is missing".into()
                } else {
                    let why = format!("cant move the file: {error}");
                    say(
                        Level::Fatal,
                        format!("{why}; it stays in the Temporary Folder, the next start tries again"),
                    );
                    why
                };
                // a job may have a missing file already: that is looked for below. Not one that the user removed
                let is_lost = is_missing && found.is_some();
                let is_of_job = match is_lost {
                    true => !model.jobs_of(&stored, size).is_empty(),
                    false => model.job_moved(&stored, size, None, &record),
                };
                let is_told = match is_of_job {
                    true => !is_lost,
                    false => !is_missing || is_new || found.is_none(),
                };
                if is_told {
                    app.happened(News::of("fileFinishFailed", &Common::new(&stored), None, Some(&why)));
                    app.connect.publish(connect::Event {
                        message: Some(NOT_MOVED.into()),
                        ..told.of_file(Kind::Failure, &stored, size)
                    });
                    if !is_of_job {
                        record.name = Some(stored.as_str().into());
                        record.message = Some(NOT_MOVED.into());
                        model.ended.push(record);
                    }
                }
                is_lost
            }
        }
    };
    if is_lost {
        arr_jobs::file_missing(&app, &stored, size).await;
    }
    // an app takes the file as soon as it sees the job: after a kill it would be downloaded again
    app.save().await;
}

/// The packets that XG still wants and that are one file, of any bot.
fn wanted_copies(model: &Model, is_file: impl Fn(&Packet) -> bool) -> Vec<(BotId, Uuid)> {
    let mut wanted = Vec::new();
    for server in &model.servers {
        for channel in &server.channels {
            for bot in &channel.bots {
                let packets = bot.packets.iter().filter(|packet| packet.common.enabled);
                // one that is being sent is another file with a similar name
                let copies = packets.filter(|packet| !packet.common.connected && is_file(packet));
                let id = (server.common.guid, channel.common.guid, bot.common.guid);
                wanted.extend(copies.map(|packet| (id, packet.common.guid)));
            }
        }
    }
    wanted
}

/// Whether two names are those of one file: the same letters `a` to `z` and digits, which bots agree on, and
/// no different ones of other scripts.
pub fn is_same_name(a: &str, b: &str) -> bool {
    let others = |name: &str| -> String {
        let letters = name.chars().map(names::lower);
        letters.filter(|c| !c.is_ascii() && c.is_alphanumeric()).collect()
    };
    offer::shrunk(a) == offer::shrunk(b) && {
        let (a, b) = (others(a), others(b));
        a == b || a.is_empty() || b.is_empty()
    }
}

/// Whether a packet is this file, by what its bot offered, or else by what it announced.
fn is_file(packet: &Packet, file: &File) -> bool {
    let is = |name: &str, size| size == file.size && is_same_name(name, file.common.name());
    let (real, name) = (packet.real_name.as_deref().unwrap_or_default(), packet.common.name());
    if !real.is_empty() && is(real, packet.real_size) || !name.is_empty() && is(name, packet.size) {
        return true;
    }
    // never offered: the announced size is rounded
    real.is_empty()
        && offer::shrunk(name).len() >= MIN_SHRUNK
        && is_same_name(name, file.common.name())
        && packet.size.abs_diff(file.size) <= file.size as u64 / 20
}

/// Whether a packet was announced with this name, for a file of this size. Not one that was offered with another.
fn is_announced(packet: &Packet, name: &str, size: i64) -> bool {
    (packet.real_size == 0 || packet.real_size == size)
        && arr_jobs::is_one_file((name, size), (packet.common.name(), packet.size))
}

/// None when the part is missing.
fn part_size(temp: &Path, file: &File) -> Option<i64> {
    let part = temp
        .join(file.tmp_name.as_deref().unwrap_or_default())
        .symlink_metadata();
    part.ok().filter(|part| part.is_file()).map(|part| part.len() as i64)
}

fn is_part(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|part| part.is_file())
}

/// The unfinished file with that name and size.
pub fn find_file(model: &Model, name: &str, size: i64) -> Option<usize> {
    let is = |file: &File| file.size == size && is_same_name(file.common.name(), name);
    model.files.iter().position(is)
}

/// A name for the part of a new file that nothing in the Temporary Folder has, nor any of `used`.
fn free_name(temp: &Path, used: &[Box<str>], name: &str, size: i64) -> String {
    // the letters of a name can be more than fit in the name of a file
    let mut letters = offer::shrunk(name);
    letters.truncate(200);
    let first = format!("{letters}.{size}");
    let mut names = std::iter::once(first.clone()).chain((1..).map(|n| format!("{first}.{n}")));
    let is_free = |name: &String| !used.contains(&name.as_str().into()) && temp.join(name).symlink_metadata().is_err();
    names.find(is_free).unwrap()
}

fn remove_part(model: &mut Model, temp: &Path, f: usize) {
    let file = &model.files[f];
    delete(
        &temp.join(file.tmp_name.as_deref().unwrap_or_default()),
        &file.to_string(),
    );
    model.remove(Key::File(f));
}

/// The user removes a file that no bot sends.
pub async fn remove(app: &App, file: Uuid) {
    let (part, shown) = {
        let mut model = app.model.lock().unwrap();
        let Some(f) = model.file(file) else { return };
        let found = part_of(&app.downloads.options().temp, &model.files[f]);
        model.remove(Key::File(f));
        found
    };
    if app.downloads.wrong_folder.is_none() {
        let _ = spawn_blocking(move || delete(&part, &shown)).await;
    }
}

/// Deletes the part that a transfer writes; a large one takes a while.
async fn delete_part(app: &App, packet: Uuid) {
    let found = {
        let model = app.model.lock().unwrap();
        let file = model.files.iter().find(|file| file.packet == Some(packet));
        file.map(|file| part_of(&app.downloads.options().temp, file))
    };
    if let Some((part, shown)) = found {
        let _ = spawn_blocking(move || delete(&part, &shown)).await;
    }
}

/// Where the part of a file is, and how the log shows the file.
fn part_of(temp: &Path, file: &File) -> (PathBuf, String) {
    let name = file.tmp_name.as_deref().unwrap_or_default();
    (temp.join(name), file.to_string())
}

fn delete(part: &Path, shown: &str) {
    log(Level::Info, "FileActions", &format!("RemoveFile({shown})"));
    if let Err(error) = std::fs::remove_file(part)
        && error.kind() != io::ErrorKind::NotFound
    {
        log(Level::Fatal, "FileSystem", &format!("DeleteFile({shown}) {error}"));
    }
}

/// Waits for more of a list, of which `total` bytes came. A slow one gives its place to those that wait.
async fn unless_slow<T>(
    app: &App,
    began: Instant,
    total: usize,
    next: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    let is_slow = || {
        let seconds = began.elapsed().as_secs();
        let others = app.downloads.running.lock().unwrap().lists.len();
        others > MAX_LISTS && (seconds >= LIST_SHORT || seconds >= 10 && (total as u64) < LIST_SPEED * seconds)
    };
    let mut next = std::pin::pin!(next);
    loop {
        if is_slow() {
            return Err(io::Error::other("too slow while others wait"));
        }
        if let Ok(next) = timeout(Duration::from_secs(1), &mut next).await {
            return next;
        }
    }
}

/// Reads a list of packets as if the bot said each line in the channel. Some lines at a time, so that the
/// rest of XG gets its turn.
async fn read_list(
    app: &App,
    (server, channel): (Uuid, Uuid),
    nick: &str,
    address: SocketAddr,
    size: u64,
    is_read: &ListEnd,
) -> io::Result<()> {
    let began = Instant::now();
    let end = began + LIST_TIME;
    let stream = timeout(TIMEOUT, unless_slow(app, began, 0, TcpStream::connect(address))).await??;
    log(Level::Info, "Download", &format!("DownloadXdccList({nick}) connected"));
    // the last line may have no end
    let mut lines = Lines::new(stream.take(size.min(MAX_LIST)).chain(&b"\n"[..]));
    let (mut some, mut length, mut total) = (Vec::new(), 0, 0);
    loop {
        let next = unless_slow(app, began, total, lines.next());
        let next = timeout_at(end.min(Instant::now() + TIMEOUT), next)
            .await
            .unwrap_or_else(|late| Err(late.into()));
        let end = match next {
            Ok(Some(line)) => {
                length += line.len();
                total += line.len();
                if total > 0 {
                    let _ = is_read.set(true);
                }
                some.push(line);
                if length < LIST_PORTION {
                    continue;
                }
                None
            }
            Ok(None) => Some(Ok(())),
            Err(error) => Some(Err(error)),
        };
        let (asks, before) = {
            let mut model = app.model.lock().unwrap();
            let Some((s, c)) = model.find_channel(channel) else {
                return Ok(());
            };
            requests::read_list(&mut model, s, c, nick, &some)
        };
        if !asks.is_empty() {
            app.irc.order(server, Order::Asked(channel, nick.into(), asks, before));
        }
        if let Some(end) = end {
            return end;
        }
        (some, length) = (Vec::new(), 0);
        yield_now().await;
    }
}

#[cfg(test)]
pub(crate) mod tests;
