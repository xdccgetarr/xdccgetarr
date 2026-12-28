//! XG, but for the command line: README.md says what is where.

pub mod arr_jobs;
pub mod backups;
mod body;
mod change;
mod channel_text;
mod config;
mod connect;
mod connections;
pub mod downloads;
pub mod environment;
mod events;
pub mod health;
mod hub;
pub mod irc;
mod jobs;
pub mod lock;
pub mod log;
mod login;
pub mod model;
pub mod names;
pub mod networks;
mod newznab;
pub mod parsers;
pub mod policy;
mod sabnzbd;
pub mod scheduler;
mod search;
mod server;
pub mod settings;
mod showcases;
pub mod space;
pub mod stats;
pub mod store;
mod system;
mod tls;
mod web;
mod words;
mod write;

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use arr_jobs::{Jobs, folders::Folders};
use backups::{Backups, Restored};
use config::Started;
use connect::Connect;
use downloads::passive::Passive;
use environment::{Categories, PassiveDcc, variable};
use events::Events;
use hub::Hub;
use lock::Lock;
use log::{Level, log};
use login::Login;
use model::Model;
use policy::Policy;
use scheduler::Scheduler;
use server::{Host, Server};
use settings::Settings;
use store::Store;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::Notify;
use tokio::task::spawn_blocking;
use tokio::time::timeout;

/// XG writes a batch at most every two seconds.
const BATCH: Duration = Duration::from_secs(2);
/// what a backup or a restore gets to clean up when XG stops
const CLEAN_UP: Duration = Duration::from_secs(5);

/// What the parts of XG share. A lock is held for a moment only, but that of the store: it is never
/// taken on the thread of the web server, and always before that of the model.
pub struct App {
    pub model: Mutex<Model>,
    hub: Hub,
    connect: Arc<Connect>,
    events: Events,
    pub irc: irc::Irc,
    pub networks: networks::Networks,
    pub downloads: downloads::Downloads,
    /// held by the search that runs
    pub searching: tokio::sync::Mutex<()>,
    pub settings: Arc<Mutex<Settings>>,
    /// none once XG has stopped
    pub store: Mutex<Option<Store>>,
    /// that of the *arr apps
    jobs_file: PathBuf,
    pub scheduler: Arc<Scheduler>,
    pub backups: Backups,
    /// the bytes that came over DCC since the last sample of the statistics
    pub received: AtomicU64,
    restart: Notify,
}

impl App {
    pub fn new(settings: Settings, store: impl Into<Option<Store>>, model: Model) -> App {
        let mut store = store.into();
        if let Some(store) = &mut store {
            store.keep(&settings);
        }
        App {
            model: Mutex::new(model),
            hub: Hub::new(),
            connect: Connect::new(&settings).into(),
            events: Events::default(),
            irc: irc::Irc::new(&settings),
            networks: Default::default(),
            downloads: downloads::Downloads::new(&settings),
            searching: Default::default(),
            jobs_file: format!("{}arr-jobs.json", settings.folder).into(),
            settings: Arc::new(Mutex::new(settings)),
            store: Mutex::new(store),
            scheduler: Arc::default(),
            backups: Backups::default(),
            received: AtomicU64::new(0),
            restart: Notify::new(),
        }
    }

    #[cfg(test)]
    fn of_a_test() -> App {
        App::new(Settings::load("/nonexistent/"), None, Model::default())
    }

    #[cfg(test)]
    fn for_test(model: Model, networks: networks::Networks) -> App {
        App {
            networks,
            ..search::tests::app_of(model)
        }
    }

    /// Writes what changed. A failed write is logged and tried again later.
    pub fn save_store(&self) -> Result<(), String> {
        let mut store = self.store.lock().unwrap();
        let store = store.as_mut().ok_or("XG is stopping")?;
        self.save_with(store);
        Ok(())
    }

    /// The jobs first: the history gets with the store what they say of their end.
    fn save_with(&self, store: &mut Store) -> bool {
        arr_jobs::save(&self.model, &self.jobs_file);
        store.save(&self.model)
    }

    /// Writes what changed now. A failed write stops nothing.
    pub async fn save(self: &Arc<App>) {
        let app = self.clone();
        let _ = spawn_blocking(move || app.save_store()).await;
    }

    /// The jobs alone, when they changed. Also waits for a write that runs.
    pub async fn save_jobs(self: &Arc<App>) {
        let app = self.clone();
        let save = move || {
            let _writer = app.store.lock().unwrap();
            arr_jobs::save(&app.model, &app.jobs_file);
        };
        let _ = spawn_blocking(save).await;
    }

    /// The last batch; then nobody has the store.
    fn close_store(&self) {
        let store = self.store.lock().unwrap().take();
        if store.is_some_and(|mut store| !self.save_with(&mut store)) {
            log(Level::Fatal, "SqliteStore", "Dispose() the last changes are lost");
        }
    }

    /// Stops XG once the answer to a restore is sent: Docker starts it again.
    pub fn restart_soon(self: &Arc<App>) {
        let app = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            app.restart.notify_one();
        });
    }

    /// What works with other settings at once.
    fn settings_changed(&self, settings: &Settings) {
        self.connect.settings_changed(settings);
        self.irc.settings_changed(settings);
        downloads::settings_changed(self, settings);
        if let Some(store) = &mut *self.store.lock().unwrap() {
            store.keep(settings);
        }
    }

    /// Hides the API keys in the log: at the start, and whenever they change.
    pub fn hide_api_keys(&self) {
        let model = self.model.lock().unwrap();
        log::set_api_keys(model.api_keys.iter().map(|key| key.common.guid));
    }
}

/// A panic ends XG: what it had locked stays locked for ever, and Docker only starts again what has ended.
pub fn end_on_panic() {
    static ENDS: AtomicBool = AtomicBool::new(false);
    std::panic::set_hook(Box::new(|panic| {
        if ENDS.swap(true, Ordering::Relaxed) {
            // the first one ends XG
            loop {
                std::thread::park();
            }
        }
        let message = format!("Main() XG stops after an error in its own code: {panic}");
        // on another thread: this one may be in the middle of a line of the log
        let (logged, is_logged) = mpsc::channel();
        let write = move || {
            log(Level::Fatal, "Programm", &message);
            let _ = logged.send(());
        };
        let started = std::thread::Builder::new().spawn(write);
        if started.is_err() || is_logged.recv_timeout(Duration::from_secs(2)).is_err() {
            eprintln!("XG stops after an error in its own code at {:?}", panic.location());
        }
        std::process::exit(1);
    }));
}

/// The user XG runs as: 0 is root.
pub fn user_id() -> u32 {
    // SAFETY: it takes nothing and always succeeds
    unsafe { libc::geteuid() }
}

/// The signals that stop XG: `docker stop` sends SIGTERM, Ctrl+C SIGINT.
pub struct Signals([(Signal, &'static str, i32); 3]);

impl Signals {
    /// From here on they do not end the process by themselves.
    pub fn catch() -> std::io::Result<Signals> {
        let catch = |kind: SignalKind, name| Ok::<_, std::io::Error>((signal(kind)?, name, kind.as_raw_value()));
        Ok(Signals([
            catch(SignalKind::terminate(), "SIGTERM")?,
            catch(SignalKind::interrupt(), "SIGINT")?,
            catch(SignalKind::quit(), "SIGQUIT")?,
        ]))
    }

    /// The name and the number of the next one.
    pub async fn next(&mut self) -> (&'static str, i32) {
        let [term, int, quit] = &mut self.0;
        tokio::select! {
            _ = term.0.recv() => (term.1, term.2),
            _ = int.0.recv() => (int.1, int.2),
            _ = quit.0.recv() => (quit.1, quit.2),
        }
    }
}

/// Settings, lock and store: what XG needs before it runs.
pub struct Ready {
    pub settings: Settings,
    pub store: Store,
    pub model: Model,
    /// the last field: the store closes first
    _lock: Lock,
}

/// The start until the store is open. Root is refused before anything is written. Nothing is written to xg.config by a second XG on the same folder. None after a FATAL about the
/// data: XG must not run without it.
pub fn start(folder: &str) -> Option<Ready> {
    if user_id() == 0 {
        let message = "Sorry, you can't run XG with these permissions. Safety first!";
        log(Level::Fatal, "Programm", message);
        std::process::exit(255);
    }
    let lock = Lock::take(folder);
    // before anything is read or written: a default xg.config would take the place of the real one
    let restored = match &lock {
        Ok(_) => backups::restore(folder),
        Err(_) => Restored::default(),
    };
    let say_restored = || {
        for line in &restored.lines {
            log(Level::Warn, "Programm", &format!("Main() {line}"));
        }
    };
    if restored.fatal {
        say_restored();
        let message = "Main() a restore could not put every file in place: XG stops before it reads or writes anything; \
                       restart XG and it sorts the *.restoring files out itself (do not rename them by hand), see the \
                       lines above";
        log(Level::Fatal, "Programm", message);
        return None;
    }
    let mut settings = Settings::load(folder);
    if let Err(error) = settings.prepare_folders() {
        eprintln!("{error}");
        std::process::abort();
    }
    let mut hashed = false;
    if lock.is_ok() && settings.problem.is_none() {
        hashed = settings.hash_password();
        if let Err(error) = settings.save() {
            eprintln!("Can not write the settings: {error}");
            hashed = false;
        }
    }
    // a save made it so: this is for a file that XG only reads
    let config = format!("{folder}xg.config");
    let private = match lock.is_ok() && std::path::Path::new(&config).exists() {
        true => settings::make_private(&config),
        false => Ok(()),
    };
    log::set_secrets("nickserv", [settings.text("IrcPasswort").to_string()]);
    let limits = [settings.number("LogSizeLimit"), settings.number("LogRotate")];
    let failed = |error| {
        log(
            Level::Error,
            "Programm",
            &format!("Main() can not write the log files: {error}"),
        )
    };
    if let Err(error) = log::start(folder, limits[0], limits[1]) {
        failed(error);
    }
    if let Err(error) = log::set(environment::log_level(&settings, &variable), limits[0], limits[1]) {
        failed(error);
    }
    if let Err(error) = private {
        let message = format!(
            "Main() can not make {config} readable by XG's user only ({error}): others on the host may read its passwords"
        );
        log(Level::Warn, "Programm", &message);
    }
    if std::fs::metadata(format!("{folder}log4net.xml")).is_ok_and(|file| file.len() > 0) {
        let message =
            "Main() log4net.xml is no longer read: delete it, the log is that of Settings › General › Logging";
        log(Level::Warn, "Programm", message);
    }
    say_restored();
    if hashed {
        let message = "Main() the web password of xg.config was in plain text or empty: it is a salted hash now";
        log(Level::Info, "Programm", message);
    }
    if let Some(problem) = &settings.problem {
        let message = format!(
            "Main() can not read {folder}xg.config, which XG leaves as it is: {problem}. Until then XG runs with the \
             default settings and without the web server, where the default password would let anyone in. Repair the \
             file, or delete it to start with new settings, and restart XG"
        );
        log(Level::Error, "Programm", &message);
    }
    environment::certificate_validation(&settings);
    match lock {
        Ok(lock) => ready(settings, lock),
        Err(error) => {
            log(Level::Fatal, "Programm", &format!("Main() {error}"));
            None
        }
    }
}

/// Opens the store of the folder that `lock` is on, a new one when there is none.
pub fn ready(settings: Settings, lock: Lock) -> Option<Ready> {
    let folder = &settings.folder;
    match open_store(folder) {
        Ok((store, model)) => Some(Ready {
            settings,
            store,
            model,
            _lock: lock,
        }),
        Err(error) => {
            log(Level::Fatal, "Storage", &format!("Open() {error}"));
            None
        }
    }
}

fn open_store(folder: &str) -> Result<(Store, Model), String> {
    let path = Store::path(folder);
    let db4o = format!("{folder}xgobjects.db4o");
    if Path::new(&db4o).is_file() {
        if !Path::new(&path).is_file() {
            return Err(format!(
                "xgobjects.db4o is the data of XG 3.3, which this version no longer reads: start XG 3.4.0.0 \
                 once on {folder} to import it into xgobjects.sqlite, then this version again"
            ));
        }
        let (level, message) = about_db4o(&path, &db4o);
        log(level, "Storage", &format!("Open() {message}"));
    }
    let open = || {
        let store = Store::open(&path)?;
        let mut model = store.load()?;
        let duplicates = model.remove_duplicates();
        if duplicates > 0 {
            let message = format!("App() removed {duplicates} packets a bot offers in several channels");
            log(Level::Info, "App", &message);
        }
        model.index_all();
        Ok((store, model))
    };
    open().map_err(|error: Box<dyn Error + Send + Sync>| {
        let error = match error.downcast_ref() {
            Some(error) => store::describe(error),
            None => error.to_string(),
        };
        format!("XG can not open its data in {folder} and stops: {error}")
    })
}

/// What to do with the data of XG 3.3 next to the store: XG 3.4 notes the size and the time of what it
/// imports.
fn about_db4o(store: &str, db4o: &str) -> (Level, &'static str) {
    const IMPORTED: (Level, &str) = (
        Level::Info,
        "xgobjects.db4o is no longer used, its data is in xgobjects.sqlite: it can be deleted",
    );
    let Ok(meta) = store::read_meta(store) else {
        // said also of a store that can't be read
        return IMPORTED;
    };
    let (Some(size), Some(time)) = (meta.get("db4o_size"), meta.get("db4o_time")) else {
        return (
            Level::Warn,
            "xgobjects.db4o was never imported into xgobjects.sqlite, which XG started empty: XG does not use it. \
             To import it, move xgobjects.sqlite away and start XG 3.4.0.0 once; otherwise leave it, it is not read",
        );
    };
    let file =
        std::fs::metadata(db4o).and_then(|file| Ok((file.len().to_string(), model::file_time(file.modified()?))));
    if file.is_ok_and(|file| (Some(file.0), Some(file.1)) == (size.clone(), time.clone())) {
        return IMPORTED;
    }
    (
        Level::Warn,
        "xgobjects.db4o changed after it was imported into xgobjects.sqlite (XG 3.3 ran again?): XG uses \
         xgobjects.sqlite, without those changes. XG 3.4.0.0 with XG_DB_IMPORT=force imports it again; \
         otherwise delete xgobjects.db4o",
    )
}

/// Runs XG until a signal or `quit`, which says who asks for the stop. A second signal ends it at once.
pub async fn run<Q>(ready: Ready, signals: &mut Signals, quit: impl FnOnce(Arc<App>) -> Q)
where
    Q: Future<Output = &'static str>,
{
    let Ready {
        settings,
        store,
        mut model,
        _lock,
    } = ready;
    let passive_dcc = environment::passive_dcc(&settings, &variable);
    // without its settings XG does not know its folders: it would take every part for missing
    let knows_folders = settings.problem.is_none();
    // the jobs of the apps are only followed while the apps can ask for them
    let is_served = settings.flag("UseWebserver") && knows_folders;
    let categories = match is_served {
        true => environment::category_folders(&settings, &variable),
        false => Categories::default(),
    };
    let history_is_new = store.history_is_new;
    let networks = networks::Networks::load(&settings.folder, &mut model);
    let mut app = App::new(settings, store, model);
    app.networks = networks;
    app.downloads.passive = Passive::new(passive_dcc.clone());
    if is_served {
        let options = app.downloads.options();
        let folders = Folders::new(
            options.ready.clone(),
            // without it no folder is right
            server::ui_folder().unwrap_or_default(),
            categories.clone(),
            environment::job_folders(&variable),
        );
        let silent = arr_jobs::silent_seconds();
        app.model.get_mut().unwrap().jobs = Jobs::new(folders, options.max_downloads, silent, app.connect.clone());
    }
    let app = Arc::new(app);
    if is_served {
        arr_jobs::load(&app, &app.jobs_file, history_is_new);
    }
    if knows_folders {
        downloads::start(&app);
    }
    if is_served {
        arr_jobs::start(&app);
    }
    // what the start settled, before an app sees it
    let _ = app.save_store();
    // the store may have more than XG keeps
    app.model.lock().unwrap().unasked = model::MAX_UNASKED;
    let counted = app.clone();
    let _ = spawn_blocking(move || jobs::make_room(&counted)).await;
    let (writing, stopped) = mpsc::channel::<()>();
    let saved = app.clone();
    let writes = spawn_blocking(move || {
        let save_showcases = |at_once| {
            if let Some(showcases) = &saved.networks.showcases {
                showcases::save(showcases, at_once);
            }
        };
        while stopped.recv_timeout(BATCH) == Err(mpsc::RecvTimeoutError::Timeout) {
            let _ = saved.save_store();
            jobs::make_room(&saved);
            save_showcases(false);
        }
        save_showcases(true);
        saved.close_store();
    });

    jobs::add(&app);
    if knows_folders {
        downloads::passive::prepare(&app);
        irc::start(&app);
    }
    if is_served {
        arr_jobs::watch(&app);
    }
    let server = match is_served {
        true => serve(app.clone(), categories, passive_dcc),
        false => None,
    };
    let news = tokio::spawn(hub::run(app.clone()));
    let messages = tokio::spawn(connect::run(app.clone()));

    let reason = tokio::select! {
        (name, _) = signals.next() => name,
        reason = quit(app.clone()) => reason,
        () = app.restart.notified() => "the restore of a backup",
    };
    log(Level::Info, "App", &format!("OnShutdown() triggered by {reason}"));
    app.scheduler.stop();
    app.backups.stopping.store(true, Ordering::Relaxed);
    irc::stop(&app);
    app.networks.stop();
    // the last requests, the last batch, then the store closes
    let stop = async {
        news.abort();
        messages.abort();
        app.hub.stop();
        if let Some(server) = server {
            server.stop().await;
        }
        downloads::stop(&app).await;
        drop(writing);
        if writes.await.is_err() {
            log(Level::Error, "App", "OnShutdown() the writer of the store failed");
        }
        let backups = app.clone();
        let _ = timeout(CLEAN_UP, spawn_blocking(move || backups.backups.wait())).await;
    };
    tokio::select! {
        () = stop => {}
        (_, signal) = signals.next() => std::process::exit(128 + signal),
    }
    log(
        Level::Info,
        "App",
        "OnShutdown() done: plugins stopped, the store written and closed",
    );
}

/// The web server, with what its settings and variables say. XG runs on without it when it
/// can not listen.
fn serve(app: Arc<App>, categories: Categories, passive_dcc: PassiveDcc) -> Option<Server> {
    app.hide_api_keys();
    log::set_secrets("resettoken", variable("XG__AUTH__RESETTOKEN"));
    let mut settings = app.settings.lock().unwrap();
    let security = environment::security(&variable);
    let reset_token = environment::reset_token(&variable);
    if environment::migrate_security(&mut settings, security.allowed_hosts.as_deref())
        && let Err(error) = settings.save()
    {
        let message = "StartRun() can not save the security settings of Sonarr's model; they are migrated again at the next start";
        log(Level::Error, "Plugin", &format!("{message}: {error}"));
        *settings = Settings::load(&settings.folder);
    }
    let policy = Policy::new(&settings, &security);
    let host = Host::new(&settings);
    drop(settings);
    let username = security.username.clone();
    let started = Started::new(categories, passive_dcc, security);
    let login = Login::new(
        app.settings.clone(),
        policy,
        username,
        reset_token,
        host.instance.clone(),
    );
    Server::start(host, app, login, started)
        .inspect_err(|error| {
            let message = format!("StartRun() XG.Plugin.Webserver.Plugin: {error}");
            log(Level::Fatal, "AWorker", &message);
        })
        .ok()
}
