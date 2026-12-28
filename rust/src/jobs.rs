//! The jobs of XG that need nothing but the store and the settings. A job of another part of XG is added
//! by that part, with `Scheduler::add()`; the order of the tasks gives them their numbers.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use crate::App;
use crate::backups::{self, Kind};
use crate::log::{Level, log};
use crate::model::{MAX_BOTS, MAX_UNASKED, NetDate};
use crate::scheduler::{Job, Task};
use crate::stats;

// in seconds, in no file
const BOT_OFFLINE: i64 = 7200;
const BOT_CHECK: Duration = Duration::from_secs(1200);

/// a backup that is overdue is made soon after the start
const FIRST_BACKUP_CHECK: Duration = Duration::from_secs(60);
const BACKUP_CHECK: Duration = Duration::from_secs(60 * 60);

pub fn add(app: &Arc<App>) {
    let (watched, ran) = (app.clone(), AtomicBool::new(false));
    app.scheduler.add(Job {
        class: "BotWatchdog",
        name: "BotWatchdog",
        group: "Core",
        first: Duration::ZERO,
        interval: BOT_CHECK,
        task: Some(Task {
            name: "RemoveOfflineBots",
            title: "Remove Offline Bots",
            on_demand: true,
            schedule: None,
        }),
        work: Box::new(move |on_demand| {
            // the first run is at the start: XG does not know yet who is there
            remove_offline_bots(&watched, ran.swap(true, Ordering::Relaxed) || on_demand);
            Ok(true)
        }),
    });
    let sampled = app.clone();
    app.scheduler.add(Job {
        class: "StatsSampler",
        name: "StatsSampler",
        group: "Core",
        first: stats::INTERVAL,
        interval: stats::INTERVAL,
        task: Some(Task {
            name: "StatsSample",
            title: "Stats Sample",
            // a sample stands for an interval
            on_demand: false,
            schedule: None,
        }),
        work: Box::new(move |_| stats::sample(&sampled, SystemTime::now()).map(|()| true)),
    });
    // it only looks every hour whether a backup is due: a restart does not start the days again, and
    // another setting counts at once
    let (saved, due) = (app.clone(), app.clone());
    app.scheduler.add(Job {
        class: "BackupJob",
        name: "Backup",
        group: "Core",
        first: FIRST_BACKUP_CHECK,
        interval: BACKUP_CHECK,
        task: Some(Task {
            name: "Backup",
            title: "Backup",
            on_demand: true,
            schedule: Some(Box::new(move || backups::schedule(&due))),
        }),
        work: Box::new(move |on_demand| {
            if !on_demand {
                return backups::scheduled(&saved, SystemTime::now());
            }
            let backup = backups::create(&saved, Kind::Manual)?;
            log(
                Level::Info,
                "BackupJob",
                &format!("ExecuteOnDemand() made {}", backup.name),
            );
            Ok(true)
        }),
    });
}

fn remove_offline_bots(app: &App, bots_too: bool) {
    // the writer and a search keep the places of bots and packets for as long as they have these; the store
    // first: no search waits for the disk
    let _store = app.store.lock().unwrap();
    let _searching = app.searching.blocking_lock();
    let mut model = app.model.lock().unwrap();
    let since = NetDate::utc(NetDate::now().ticks() - BOT_OFFLINE * 10_000_000);
    let bots = if bots_too { model.remove_offline_bots(since) } else { 0 };
    let copies = model.remove_packet_copies();
    drop(model);
    if bots > 0 {
        let message = format!("Execute() removed {bots} offline bot(s)");
        log(Level::Info, "BotWatchdog", &message);
    }
    if copies > 0 {
        let message = format!("Execute() removed {copies} packets a bot offers in several channels");
        log(Level::Info, "BotWatchdog", &message);
    }
}

/// Removes bots when XG keeps too much that nobody asked for. Called with every batch of the store.
pub fn make_room(app: &App) {
    if !app.model.lock().unwrap().is_full() {
        return;
    }
    // as above
    let _store = app.store.lock().unwrap();
    let _searching = app.searching.blocking_lock();
    let since = NetDate::ago(BOT_OFFLINE);
    let (bots, packets) = app.model.lock().unwrap().make_room(since);
    if bots + packets > 0 {
        let message = format!(
            "MakeRoom() removed {bots} bot(s) and {packets} packets that nobody asked for: XG keeps {} MB and {MAX_BOTS} bots of these",
            MAX_UNASKED >> 20
        );
        log(Level::Warn, "BotWatchdog", &message);
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::sleep;

    use super::*;
    use crate::model::{Model, tests::server};

    #[tokio::test(start_paused = true)]
    async fn offline_bots_stay_at_the_start() {
        let mut model = Model::default();
        model.servers.push(server("irc", true, &[&[("a", false, &[1])]]));
        let app = Arc::new(App::for_test(model, Default::default()));
        let bots = || app.model.lock().unwrap().servers[0].channels[0].bots.len();
        add(&app);
        sleep(BOT_CHECK / 2).await;
        assert_eq!(bots(), 1);
        sleep(BOT_CHECK).await;
        assert_eq!(bots(), 0);
    }
}
