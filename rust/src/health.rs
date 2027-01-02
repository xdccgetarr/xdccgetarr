//! What keeps XG from searching or downloading, for System › Status and the connections: only what XG
//! knows already, so a page can ask often.

use std::any::Any;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use serde::Serialize;
use tokio::task::spawn_blocking;
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::App;
use crate::environment::{Get, variable};
use crate::model::{Model, Server};
use crate::networks::engines::Site;
use crate::policy::Policy;
use crate::server::Web;

/// how long a folder may take
const PATIENCE: Duration = Duration::from_secs(2);
/// for the connections: the networks get a moment to connect
const FIRST_CHECK: Duration = Duration::from_secs(30);
const CHECKS: Duration = Duration::from_secs(60);

/// A notice is worth knowing, and no connection is told of it.
#[derive(Serialize, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Notice,
    Warning,
    Error,
}

/// As /api/v1 has it.
#[derive(Serialize, PartialEq, Debug)]
pub struct Problem {
    /// the check that found it
    pub source: &'static str,
    pub r#type: Level,
    pub message: String,
}

fn problem(source: &'static str, r#type: Level, message: impl Into<String>) -> Problem {
    Problem {
        source,
        r#type,
        message: message.into(),
    }
}

/// All that is wrong. It waits for the folders: not on the thread of the web server.
pub fn check(app: &App, policy: &Policy, get: Get) -> Vec<Problem> {
    let mut problems = of_model(&app.model.lock().unwrap());
    if policy.is_open() {
        let message = "Allowed Hosts is not configured, XG will accept requests for any hostname or IP address. Set \
                       Allowed Hosts in General settings to restrict which hostnames can be used to reach XG.";
        problems.push(problem("AllowedHostsCheck", Level::Warning, message));
    }
    problems.extend(of_reset_token(get("XG__AUTH__RESETTOKEN").as_deref()));
    let folders = {
        let settings = app.settings.lock().unwrap();
        [("temporary folder", "TempPath"), ("download folder", "ReadyPath")]
            .map(|(name, setting)| (name, settings.text(setting).to_string()))
    };
    problems.extend(folders.into_iter().filter_map(|(name, path)| of_folder(name, path)));
    let wrong = app.downloads.wrong_folder.clone();
    problems.extend(wrong.map(|message| problem("FolderCheck", Level::Error, message)));
    let paused = app.model.lock().unwrap().space.warning();
    problems.extend(paused.map(|message| problem("FreeSpaceCheck", Level::Warning, message)));
    problems.extend(app.networks.sites.iter().filter_map(of_engine));
    problems
}

/// The checks with what XG has now.
pub fn now(web: &Web) -> Vec<Problem> {
    check(&web.app, &web.login.policy(), &variable)
}

/// Tells the connections, each minute, what is new.
pub async fn watch(web: Arc<Web>) {
    let mut look = interval_at(Instant::now() + FIRST_CHECK, CHECKS);
    look.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        look.tick().await;
        let checked = web.clone();
        if let Ok(problems) = spawn_blocking(move || now(&checked)).await {
            let told = for_connections(&problems).into_iter();
            let level = |level| if level == Level::Error { "error" } else { "warning" };
            let told = told.map(|problem| (problem.source.into(), (level(problem.r#type), problem.message)));
            web.app.connect.health(told.collect());
        }
    }
}

fn of_model(model: &Model) -> Vec<Problem> {
    let mut problems = Vec::new();
    let enabled: Vec<&Server> = model.servers.iter().filter(|s| s.common.enabled).collect();
    let off: Vec<String> = enabled
        .iter()
        .filter(|server| !server.common.connected)
        .map(|server| server.common.name().into())
        .collect();
    let names = off.join(", ");
    const SERVERS: &str = "ServerCheck";
    if enabled.is_empty() {
        let message = "No server is enabled: XG neither searches nor downloads";
        problems.push(problem(SERVERS, Level::Warning, message));
    } else if off.len() == enabled.len() {
        problems.push(problem(
            SERVERS,
            Level::Error,
            format!("No server is connected: {names}"),
        ));
    } else if !off.is_empty() {
        problems.push(problem(
            SERVERS,
            Level::Warning,
            format!("Servers not connected: {names}"),
        ));
    }

    // XG joins again after a while: until then the bots are out of reach
    let mut refused = Vec::new();
    for server in &enabled {
        for channel in &server.channels {
            let code = channel.error_code;
            if channel.common.enabled && !channel.common.connected && code != 0 {
                let (channel, server) = (channel.common.name(), server.common.name());
                refused.push(format!("{channel} on {server} ({})", join_error(code)));
            }
        }
    }
    if !refused.is_empty() {
        let message = format!("Channels that refused the join: {}", refused.join(", "));
        problems.push(problem("ChannelCheck", Level::Warning, message));
    }
    if !model.api_keys.iter().any(|key| key.common.enabled) {
        let message = "No API key is enabled: Prowlarr, Sonarr and Radarr cannot log in";
        problems.push(problem("ApiKeyCheck", Level::Warning, message));
    }
    problems
}

/// The numerics that refuse a join, in words.
fn join_error(code: i32) -> String {
    let words = match code {
        405 => "too many channels",
        451 => "not registered yet",
        471 => "the channel is full",
        473 => "invite only",
        474 => "banned",
        477 => "needs a registered nick",
        485 => "needs special rights",
        _ => return format!("IRC error {code}"),
    };
    words.into()
}

fn of_reset_token(token: Option<&str>) -> Option<Problem> {
    const SOURCE: &str = "PasswordResetTokenCheck";
    let token = token.filter(|token| !token.trim().is_empty())?;
    Some(if token.encode_utf16().count() < 20 {
        let message = "The configured password reset token is shorter than 20 characters and is being ignored";
        problem(SOURCE, Level::Warning, message)
    } else {
        let message = "A password reset token is configured. Remove the XG__AUTH__RESETTOKEN environment variable once \
                       you no longer need it";
        problem(SOURCE, Level::Notice, message)
    })
}

fn of_engine(site: &Site) -> Option<Problem> {
    let name = site.engine.name;
    let message = format!(
        "{name} gave a page that XG can not read, maybe because it changed. If this stays, look for a new version of XG."
    );
    site.is_unreadable()
        .then(|| problem("SearchEngineCheck", Level::Warning, message))
}

fn of_folder(name: &str, path: String) -> Option<Problem> {
    let folder = PathBuf::from(&path);
    let what = match look(format!("health:{path}"), PATIENCE, move || folder.is_dir()) {
        Some(true) => return None,
        Some(false) => "exist",
        None => "answer",
    };
    let message = format!("The {name} {path} does not {what}");
    Some(problem("FolderCheck", Level::Error, message))
}

/// What a look at a folder finds; none when it takes too long, as at a network share that is gone. While
/// a look with this key still runs, no other is started: who asks meanwhile gets what that one finds.
pub fn look<T: Clone + Send + 'static>(
    key: String,
    patience: Duration,
    look: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    struct Look<T> {
        found: Mutex<Option<T>>,
        ended: Condvar,
    }
    static RUNNING: Mutex<BTreeMap<String, Arc<dyn Any + Send + Sync>>> = Mutex::new(BTreeMap::new());

    let mut running = RUNNING.lock().unwrap();
    let same = running
        .get(&key)
        .and_then(|look| look.clone().downcast::<Look<T>>().ok());
    let one = match same {
        Some(look) => look,
        None => {
            let one = Arc::new(Look {
                found: Mutex::new(None),
                ended: Condvar::new(),
            });
            let (done, by) = (key.clone(), one.clone());
            // no thread of the runtime: the end of XG would wait for it
            let thread = std::thread::Builder::new().spawn(move || {
                let found = look();
                RUNNING.lock().unwrap().remove(&done);
                *by.found.lock().unwrap() = Some(found);
                by.ended.notify_all();
            });
            thread.ok()?;
            running.insert(key, one.clone());
            one
        }
    };
    drop(running);
    let found = one.found.lock().unwrap();
    let (found, _) = one
        .ended
        .wait_timeout_while(found, patience, |found| found.is_none())
        .unwrap();
    found.clone()
}

/// What a connection is told: each check once, with its worst level and all its messages.
pub fn for_connections(problems: &[Problem]) -> Vec<Problem> {
    let mut told: Vec<Problem> = Vec::new();
    for found in problems.iter().filter(|problem| problem.r#type != Level::Notice) {
        match told.iter_mut().find(|problem| problem.source == found.source) {
            Some(known) => {
                known.message = format!("{} {}", known.message, found.message);
                if found.r#type == Level::Error {
                    known.r#type = Level::Error;
                }
            }
            None => told.push(problem(found.source, found.r#type, found.message.as_str())),
        }
    }
    told
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Channel;
    use crate::model::{ApiKey, Common};

    fn common(name: &str, enabled: bool, connected: bool) -> Common {
        Common {
            enabled,
            connected,
            ..Common::new(name)
        }
    }

    fn server(name: &str, enabled: bool, connected: bool, channels: Vec<Channel>) -> Server {
        Server {
            common: common(name, enabled, connected),
            port: 6667,
            choice: None,
            error: None,
            channels,
        }
    }

    fn channel(name: &str, enabled: bool, connected: bool, error: i32) -> Channel {
        Channel {
            common: common(name, enabled, connected),
            error_code: error,
            ..Channel::new(name)
        }
    }

    /// All is well.
    fn model() -> Model {
        Model {
            servers: vec![server("irc.test", true, true, vec![channel("#test", true, true, 0)])],
            api_keys: vec![ApiKey {
                common: common("Prowlarr", true, false),
                error_count: 0,
                success_count: 0,
            }],
            ..Model::default()
        }
    }

    fn found(model: &Model) -> String {
        let problems = of_model(model);
        let text = |p: &Problem| format!("{} {:?}: {}", p.source, p.r#type, p.message);
        problems.iter().map(text).collect::<Vec<_>>().join(" | ")
    }

    #[test]
    fn servers() {
        let mut model = model();
        assert_eq!(found(&model), "");
        model.servers.push(server("irc.off", false, false, Vec::new()));
        assert_eq!(found(&model), "");
        model.servers.push(server("irc.down", true, false, Vec::new()));
        assert_eq!(found(&model), "ServerCheck Warning: Servers not connected: irc.down");
        model.servers[0].common.connected = false;
        assert_eq!(
            found(&model),
            "ServerCheck Error: No server is connected: irc.test, irc.down"
        );
        model.servers.retain(|server| !server.common.enabled);
        assert_eq!(
            found(&model),
            "ServerCheck Warning: No server is enabled: XG neither searches nor downloads"
        );
    }

    #[test]
    fn channels_that_refused_the_join() {
        let mut model = model();
        model.servers[0].channels.extend([
            channel("#vip", true, false, 474),
            channel("#new", true, false, 999),
            // no refusal: it is off, or not joined yet
            channel("#off", false, false, 473),
            channel("#later", true, false, 0),
        ]);
        let off = server("irc.off", false, false, vec![channel("#banned", true, false, 474)]);
        model.servers.push(off);
        assert_eq!(
            found(&model),
            "ChannelCheck Warning: Channels that refused the join: #vip on irc.test (banned), #new on irc.test \
             (IRC error 999)"
        );
    }

    #[test]
    fn no_api_key() {
        let mut model = model();
        model.api_keys[0].common.enabled = false;
        let message = "ApiKeyCheck Warning: No API key is enabled: Prowlarr, Sonarr and Radarr cannot log in";
        assert_eq!(found(&model), message);
        model.api_keys.clear();
        assert_eq!(found(&model), message);
    }

    #[test]
    fn the_reset_token_and_what_a_connection_is_told() {
        assert_eq!(of_reset_token(None), None);
        assert_eq!(of_reset_token(Some(" ")), None);
        let short = of_reset_token(Some("short")).unwrap();
        assert_eq!(short.r#type, Level::Warning);
        let notice = of_reset_token(Some("a token that is long enough")).unwrap();
        assert_eq!(notice.r#type, Level::Notice);
        assert_eq!(serde_json::to_value(&notice).unwrap()["type"], "notice");

        let one = problem("FolderCheck", Level::Warning, "one");
        let two = problem("FolderCheck", Level::Error, "two");
        let told = for_connections(&[notice, one, short, two]);
        assert_eq!(told[0], problem("FolderCheck", Level::Error, "one two"));
        assert_eq!((told.len(), told[1].source), (2, "PasswordResetTokenCheck"));
    }

    #[tokio::test]
    async fn an_engine_that_changed_its_page() {
        let site = Site::new(&crate::networks::xdcc_eu::ENGINE);
        assert_eq!(of_engine(&site), None);
        let changed = async |_: String| Ok("<html>new</html>".into());
        let deadline = Instant::now() + Duration::from_secs(60);
        assert_eq!(site.search("u", "mobland", deadline, false, changed).await, None);
        let message = "xdcc.eu gave a page that XG can not read, maybe because it changed. If this stays, look for a new version of XG.";
        assert_eq!(
            of_engine(&site),
            Some(problem("SearchEngineCheck", Level::Warning, message))
        );
    }

    #[test]
    fn folders() {
        assert_eq!(of_folder("download folder", "/".into()), None);
        let missing = of_folder("download folder", "/no/such/folder".into()).unwrap();
        assert_eq!(missing.message, "The download folder /no/such/folder does not exist");

        // pages that ask together get the answer of one look: one after the other they would take 3 seconds
        std::thread::scope(|threads| {
            let ask = || {
                look("slow".into(), Duration::from_secs(1), || {
                    std::thread::sleep(Duration::from_millis(200));
                    true
                })
            };
            let asked: Vec<_> = (0..16).map(|_| threads.spawn(ask)).collect();
            for answer in asked {
                assert_eq!(answer.join().unwrap(), Some(true));
            }
        });

        let wait = Duration::from_millis(20);
        let hang = || {
            look("hang".into(), wait, || {
                std::thread::sleep(Duration::from_millis(300));
            })
        };
        assert!(hang().is_none());
        // no second one, and again once the first has ended
        assert!(look("hang".into(), wait, || ()).is_none());
        assert!(look("hang".into(), wait * 100, || ()).is_some());
    }
}
