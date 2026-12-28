//! XG on the lab's server, channel and API key.
//! Started by tools/lab/run.sh, in the folder of the build.
//!
//! Usage: xg-lab <irc host> <irc port> <channel> <api key guid> <web port>
//!        xg-lab backup | xg-lab restore <zip>   for check-backup.py, while XG does not run

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use rusqlite::Connection;
use tokio::sync::mpsc;
use uuid::Uuid;
use xg::backups::{Kind, create, prepare_restore};
use xg::lock::Lock;
use xg::model::{Bot, BotAt, Key, Model, NetDate, Packet};
use xg::networks::definition::ANY_PAGE;
use xg::settings::{Settings, data_folder};
use xg::store::{DOWNLOAD_FILTERS, DOWNLOAD_SORT_KEYS, Store};
use xg::{App, Ready, Signals, downloads, irc};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    // SAFETY: nothing has started a thread yet
    unsafe { xg::log::set_time_zone() };
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match &arguments.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["backup"] => return backup(|app| Ok(create(app, Kind::Manual)?.path)),
        ["restore", zip] => return backup(|app| prepare_restore(app, zip.as_ref()).map(|()| zip.into())),
        _ => {}
    }
    let [host, irc_port, channel, api_key, web_port] = &arguments[..] else {
        return Err("usage: xg-lab <irc host> <irc port> <channel> <api key guid> <web port>".into());
    };
    xg::end_on_panic();
    ANY_PAGE.store(true, Ordering::Relaxed);
    let mut signals = Signals::catch()?;
    let folder = data_folder();
    let lock = Lock::take(&folder)?;
    let mut settings = Settings::load(&folder);
    settings.set("TempPath", format!("{folder}tmp/"));
    settings.set("ReadyPath", format!("{folder}dl/"));
    settings.set("WebserverPort", web_port);
    settings.prepare_folders()?;
    settings.hash_password();
    settings.save()?;
    let store = format!("{folder}xgobjects.sqlite");
    // with 3.3's data alone XG has to stop
    if !Path::new(&store).exists() && !Path::new(&format!("{folder}xgobjects.db4o")).exists() {
        seed(&store, host, irc_port.parse()?, channel, &api_key.parse()?)?;
        println!("LAB seeded server {host}:{irc_port} {channel}");
    }
    let mut ready = xg::ready(settings, lock).ok_or("the store can not be opened")?;
    if std::env::var_os("XG_LAB_REWRITE").is_some() {
        rewrite(&mut ready)?;
    }

    let (send, mut commands) = mpsc::unbounded_channel();
    // a thread of its own, which the end of the process does not wait for
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            if send.send(line).is_err() {
                break;
            }
        }
    });
    println!("LAB started");
    let quit = |app: Arc<App>| async move {
        while let Some(line) = commands.recv().await {
            match line.split_whitespace().collect::<Vec<_>>()[..] {
                ["quit"] => break,
                [] => {}
                ref words => {
                    if command(&app, words).is_none() {
                        println!("LAB command failed: '{line}'");
                    }
                }
            }
        }
        "lab"
    };
    xg::run(ready, &mut signals, quit).await;
    // not a return: that waits for a name server that does not answer
    std::process::exit(0)
}

/// None for a command that is not known, and for a server or channel that is not there.
fn command(app: &Arc<App>, words: &[&str]) -> Option<()> {
    let server = |name: &str| {
        let model = app.model.lock().unwrap();
        Some(model.servers[model.server(name)?].common.guid)
    };
    match *words {
        // with the model locked, as an error in XG itself
        ["panic"] => {
            let app = app.clone();
            std::thread::spawn(move || {
                let _model = app.model.lock().unwrap();
                panic!("the lab asked for it");
            });
        }
        ["server", "add", host, port] => {
            irc::add_server(app, host, port.parse().ok()?, Default::default(), &[]);
        }
        ["server", "on" | "off", host] => {
            irc::enable_server(app, server(host)?, words[1] == "on");
        }
        ["channel", "add", host, name] => {
            let name = format!("#{}", name.trim_start_matches('#').to_lowercase());
            irc::add_channel(app, server(host)?, &name, None);
        }
        ["channel", "on" | "off", host, name] => {
            let guid = {
                let model = app.model.lock().unwrap();
                let server = &model.servers[model.server(host)?];
                server.channels[server.channel(name)?].common.guid
            };
            irc::enable_channel(app, guid, words[1] == "on");
        }
        ["enable" | "disable", nick, id] => {
            let model = app.model.lock().unwrap();
            let id: i32 = id.parse().ok()?;
            let is = |bot: &Bot, packet: &Packet| bot.common.name() == nick && packet.id == id;
            let mut packets = packets(&model);
            let (at, packet) = packets.find(|(at, packet)| is(model.bot(*at), packet))?;
            println!("LAB {}d Packet|{}|#{id}", words[0], packet.common.name());
            let (packet, at) = (packet.common.guid, model.bot_id(at));
            drop(packets);
            drop(model);
            if words[0] == "enable" {
                downloads::enable(app, at, packet);
            } else {
                downloads::disable(app, at, packet);
            }
        }
        ["packets"] => {
            let model = app.model.lock().unwrap();
            for (at, packet) in packets(&model) {
                let (bot, id, common) = (model.bot(at).common.name(), packet.id, &packet.common);
                let (enabled, connected, name) = (common.enabled, common.connected, common.name());
                println!("LAB packet {bot} #{id} enabled={enabled} connected={connected} {name}");
            }
        }
        _ => return None,
    }
    Some(())
}

fn packets(model: &Model) -> impl Iterator<Item = (BotAt, &Packet)> {
    model.keys().into_iter().filter_map(|key| match key {
        Key::Packet(s, c, b, p) => Some(((s, c, b), &model.bot((s, c, b)).packets[p])),
        _ => None,
    })
}

fn backup(work: impl Fn(&App) -> Result<PathBuf, String>) -> Result<(), Box<dyn Error + Send + Sync>> {
    let folder = data_folder();
    let lock = Lock::take(&folder)?;
    let ready = xg::ready(Settings::load(&folder), lock).ok_or("the store can not be opened")?;
    let app = App::new(ready.settings, ready.store, ready.model);
    println!("LAB {}", work(&app)?.display());
    Ok(())
}

/// Writes all that the store has once more, for check-store.py: nothing may change.
fn rewrite(ready: &mut Ready) -> Result<(), Box<dyn Error + Send + Sync>> {
    for key in ready.model.keys() {
        ready.model.added(key);
    }
    let (oldest, all, by_time) = (NetDate(0), DOWNLOAD_FILTERS[0].1, DOWNLOAD_SORT_KEYS[0].1);
    let (downloads, _) = ready.store.downloads(oldest, all, by_time, false, 0, i32::MAX)?;
    ready.store.clear_downloads()?;
    for (_, download) in &downloads {
        ready.store.add_download(download, oldest)?;
    }
    // there is no way to remove a sample: each one is there twice then
    for snapshot in ready.store.snapshots(i64::MIN, i64::MAX)? {
        ready.store.add_snapshot(&snapshot)?;
    }
    println!("LAB wrote everything again");
    Ok(())
}

fn seed(path: &str, host: &str, port: u16, channel: &str, api_key: &Uuid) -> Result<(), Box<dyn Error + Send + Sync>> {
    // makes the tables
    drop(Store::open(path)?);
    let store = Connection::open(path)?;
    let (server, never) = (Uuid::new_v4().to_string(), NetDate::NEVER.0);
    store.execute(
        "INSERT INTO server VALUES (?1, ?2, 1, ?3, ?3, ?4)",
        (&server, host, never, port),
    )?;
    store.execute(
        "INSERT INTO channel VALUES (?1, ?2, ?3, 1, ?4, ?4, NULL, 0, 0, NULL)",
        (Uuid::new_v4().to_string(), &server, channel, never),
    )?;
    store.execute(
        "INSERT INTO api_key VALUES (?1, 'lab', 1, ?2, ?2, 0, 0)",
        (api_key.to_string(), never),
    )?;
    Ok(())
}
