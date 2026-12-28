//! The samples of the page Stats, one every five minutes while XG runs, and those that a page asks for.
//! What is missing in between is a time XG was off.

use std::collections::HashSet;
use std::sync::LazyLock;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde::Serialize;

use crate::App;
use crate::model::{Model, iso, lower_name, seconds_of};
use crate::store::{Network, Snapshot, describe};

pub const INTERVAL: Duration = Duration::from_secs(5 * 60);

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const LONGEST_DAYS: u32 = 35;
/// 9999-12-31T23:59:59Z
const LAST_SECOND: i64 = 253_402_300_799;

/// Takes a sample and keeps it.
pub fn sample(app: &App, now: SystemTime) -> Result<(), String> {
    let mut snapshot = snapshot(&app.model.lock().unwrap());
    snapshot.time = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let mut store = app.store.lock().unwrap();
    let store = store.as_mut().ok_or("XG is stopping")?;
    snapshot.bytes_received = app.received.swap(0, Ordering::Relaxed) as i64;
    store.add_snapshot(&snapshot).map_err(|error| {
        // they belong to the next sample then
        app.received
            .fetch_add(snapshot.bytes_received as u64, Ordering::Relaxed);
        describe(&error)
    })
}

/// Without its time and the bytes.
fn snapshot(model: &Model) -> Snapshot {
    let enabled = model.servers.iter().filter(|server| server.common.enabled);
    let networks = enabled.map(|server| Network {
        server: server.common.guid,
        name: server.common.name.clone(),
        connected: server.common.connected,
    });
    // a bot in several channels of a network is one bot
    let mut online = HashSet::new();
    let mut packets = 0;
    for server in &model.servers {
        for bot in server.channels.iter().flat_map(|channel| &channel.bots) {
            packets += bot.packets.len();
            if bot.common.connected {
                online.insert((server.common.guid, lower_name(bot.common.name())));
            }
        }
    }
    Snapshot {
        time: 0,
        bytes_received: 0,
        bots_online: online.len() as i32,
        packets: packets as i32,
        networks: networks.collect(),
    }
}

/// As /api/v1 has them.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsResource {
    from: String,
    to: String,
    interval_seconds: u64,
    /// the oldest that is kept, in any range
    first_sample: Option<String>,
    samples: Vec<SampleResource>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SampleResource {
    time: String,
    bytes_received: i64,
    bots_online: i32,
    packets: i32,
    networks: Vec<NetworkResource>,
}

#[derive(Serialize)]
struct NetworkResource {
    guid: String,
    name: Option<Box<str>>,
    connected: bool,
}

/// The samples of a range that `range()` read. It waits for the store: not on the thread of the web
/// server.
pub fn samples(app: &App, from: SystemTime, to: SystemTime) -> Result<StatsResource, String> {
    let (samples, first) = {
        let store = app.store.lock().unwrap();
        let store = store.as_ref().ok_or("XG is stopping")?;
        let seconds = |time: SystemTime| time.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
        let samples = store.snapshots(seconds(from), seconds(to));
        let first = store.first_snapshot_time().map_err(|error| describe(&error))?;
        (samples.map_err(|error| error.to_string())?, first)
    };
    let time = |seconds: i64| iso(UNIX_EPOCH + Duration::from_secs(seconds.max(0) as u64));
    let network = |network: Network| NetworkResource {
        guid: network.server.to_string(),
        name: network.name,
        connected: network.connected,
    };
    let sample = |sample: Snapshot| SampleResource {
        time: time(sample.time),
        bytes_received: sample.bytes_received,
        bots_online: sample.bots_online,
        packets: sample.packets,
        networks: sample.networks.into_iter().map(network).collect(),
    };
    Ok(StatsResource {
        from: iso(from),
        to: iso(to),
        interval_seconds: INTERVAL.as_secs(),
        first_sample: first.map(time),
        samples: samples.into_iter().map(sample).collect(),
    })
}

/// The range a page asks for: up to now when it does not say, from a day before.
pub fn range(from: &str, to: &str, now: SystemTime) -> Result<(SystemTime, SystemTime), String> {
    let wrong = |name: &str| format!("{name} must be unix seconds or an ISO 8601 date");
    let to = match to.trim() {
        "" => now,
        to => time(to).ok_or_else(|| wrong("to"))?,
    };
    let from = match from.trim() {
        "" => to.checked_sub(DAY).unwrap_or(UNIX_EPOCH),
        from => time(from).ok_or_else(|| wrong("from"))?,
    };
    match to.duration_since(from) {
        Err(_) => Err("from must not be after to".into()),
        Ok(range) if range > DAY * LONGEST_DAYS => {
            Err(format!("the range must not be longer than {LONGEST_DAYS} days"))
        }
        Ok(_) => Ok((from, to)),
    }
}

/// Seconds since 1970, or `2026-01-31T18:05:00.123+01:00`; without a zone it is UTC, without a time
/// midnight.
fn time(text: &str) -> Option<SystemTime> {
    static ISO: LazyLock<Regex> = LazyLock::new(|| {
        let time = r"(?:[Tt ]([0-9]{2}):([0-9]{2})(?::([0-9]{2})(?:[.,]([0-9]+))?)?)?";
        let zone = r"(?:[Zz]|([+-])([0-9]{1,2})(?::?([0-9]{2}))?)?";
        Regex::new(&format!("^([0-9]{{4}})-([0-9]{{2}})-([0-9]{{2}}){time}{zone}$")).unwrap()
    });
    if let Ok(seconds) = text.parse::<i64>() {
        let right = (0..=LAST_SECOND).contains(&seconds);
        return right.then(|| UNIX_EPOCH + Duration::from_secs(seconds as u64));
    }
    let parts = ISO.captures(text)?;
    let number = |group: usize| parts.get(group).map_or(0, |part| part.as_str().parse().unwrap_or(0));
    let [hours, minutes, seconds, zone_hours, zone_minutes] = [4, 5, 6, 9, 10].map(number);
    if hours > 23 || minutes > 59 || seconds > 59 || zone_minutes > 59 {
        return None;
    }
    let mut total = seconds_of(number(1), number(2), number(3))? + hours * 3600 + minutes * 60 + seconds;
    let zone = zone_hours * 3600 + zone_minutes * 60;
    if zone > 14 * 3600 {
        return None;
    }
    total -= if parts.get(8).is_some_and(|sign| sign.as_str() == "-") {
        -zone
    } else {
        zone
    };
    // rounded to seven digits
    let fraction = parts.get(7).map_or("0", |part| part.as_str());
    let ticks = (format!("0.{fraction}").parse::<f64>().ok()? * 1e7).round() as u64;
    // there are no samples before 1970
    let seconds = Duration::from_secs(u64::try_from(total).ok()?);
    Some(UNIX_EPOCH + seconds + Duration::from_nanos(ticks * 100))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::tests::server;
    use crate::settings::Settings;
    use crate::store::Store;
    use crate::store::tests::Folder;

    // 2026-12-20T12:00:00Z
    const NOON: u64 = 1_797_768_000;

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    #[test]
    fn samples_and_what_a_page_gets() {
        let folder = Folder::new();
        let store = Store::open(&folder.path("store")).unwrap();
        let mut model = Model {
            servers: vec![
                // a bot in two channels, and one that is offline
                server(
                    "irc.one",
                    true,
                    &[
                        &[("Bot-1", true, &[1, 2, 3]), ("Bot-2", false, &[1])],
                        &[("bot-1", true, &[1, 2]), ("Bot-3", true, &[1])],
                    ],
                ),
                server("irc.two", false, &[&[("Bot-1", false, &[1, 2, 3, 4])]]),
                // no row of its own, its packets count
                server("irc.off", false, &[&[("Bot-9", false, &[1, 2, 3, 4, 5])]]),
            ],
            ..Model::default()
        };
        model.servers[2].common.enabled = false;
        let app = App::new(Settings::load(&folder.path("")), store, model);

        app.received.fetch_add(1234, Ordering::Relaxed);
        sample(&app, at(NOON)).unwrap();
        app.received.fetch_add(1, Ordering::Relaxed);
        sample(&app, at(NOON + 300)).unwrap();
        app.model.lock().unwrap().servers[1].common.connected = true;
        sample(&app, at(NOON + 600)).unwrap();

        let guid = app.model.lock().unwrap().servers[0].common.guid.to_string();
        let stats = samples(&app, at(NOON), at(NOON + 300)).unwrap();
        let json = serde_json::to_string(&stats).unwrap();
        let start = format!(
            "{{\"from\":\"2026-12-20T12:00:00Z\",\"to\":\"2026-12-20T12:05:00Z\",\"intervalSeconds\":300,\
             \"firstSample\":\"2026-12-20T12:00:00Z\",\"samples\":[{{\"time\":\"2026-12-20T12:00:00Z\",\
             \"bytesReceived\":1234,\"botsOnline\":2,\"packets\":16,\"networks\":[{{\"guid\":\"{guid}\",\
             \"name\":\"irc.one\",\"connected\":true}},{{"
        );
        assert!(json.starts_with(&start), "{json}");
        let bytes: Vec<i64> = stats.samples.iter().map(|sample| sample.bytes_received).collect();
        assert_eq!(bytes, [1234, 1]);
        let last = samples(&app, at(NOON + 301), at(NOON + 900)).unwrap().samples;
        let connected: Vec<bool> = last[0].networks.iter().map(|network| network.connected).collect();
        assert_eq!(connected, [true, true]);

        // bytes that no sample could keep belong to the next one
        app.received.fetch_add(7, Ordering::Relaxed);
        let locked = rusqlite::Connection::open(folder.path("store")).unwrap();
        locked.execute_batch("DROP TABLE snapshot").unwrap();
        assert!(sample(&app, at(NOON)).is_err());
        assert_eq!(app.received.load(Ordering::Relaxed), 7);
        app.close_store();
        assert!(sample(&app, at(NOON)).is_err());
        assert_eq!(app.received.load(Ordering::Relaxed), 7);
    }

    #[test]
    fn ranges() {
        let day = 24 * 60 * 60;
        for (from, to, right) in [
            ("", " ", Some((NOON - day, NOON))),
            // 2026-12-13T12:00:00Z
            ("1797163200", "2026-12-20T12:00:00Z", Some((NOON - 7 * day, NOON))),
            (
                "2026-12-20T10:00:00",
                "2026-12-20T13:00:00+01:00",
                Some((NOON - 7200, NOON)),
            ),
            ("2026-12-20 09:00-02:30", "", Some((NOON - 1800, NOON))),
            ("2026-12-20T10:00:00+01", "", Some((NOON - 3 * 3600, NOON))),
            ("2026-12-20T10:00+1", "", Some((NOON - 3 * 3600, NOON))),
            ("2026-12-20T11:59:58,99999999Z", "", Some((NOON - 1, NOON))),
            ("2026-12-20T11:59:59.0000000001Z", "", Some((NOON - 1, NOON))),
            ("2026-12-19T22:00-14:00", "", Some((NOON, NOON))),
            ("2026-12-19T22:00-14:30", "", None),
            ("2026-12-20T10:00:00,Z", "", None),
            ("2026-12-20", "2026-12-20T12:00:00.000Z", Some((NOON - day / 2, NOON))),
            ("2026-11-15T12:00:00Z", "", Some((NOON - 35 * day, NOON))),
            ("2026-11-15T11:59:59Z", "", None),
            ("yesterday", "", None),
            ("May", "", None),
            ("", "-5", None),
            ("", "99999999999999", None),
            ("2026-13-40", "", None),
            ("2026-12-20T25:00", "", None),
            ("", "0001-01-01", None),
            ("0", "", None),
            ("2026-12-20T12:00:01Z", "2026-12-20T12:00:00Z", None),
        ] {
            let found = range(from, to, at(NOON));
            assert_eq!(found.ok(), right.map(|(from, to)| (at(from), at(to))), "{from} {to}");
        }
        assert_eq!(
            range("x", "", at(NOON)).unwrap_err(),
            "from must be unix seconds or an ISO 8601 date"
        );
        assert_eq!(range("5", "4", at(NOON)).unwrap_err(), "from must not be after to");
        assert_eq!(
            range("0", "", at(NOON)).unwrap_err(),
            "the range must not be longer than 35 days"
        );
    }
}
