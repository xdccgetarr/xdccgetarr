//! What the Search page marks: which of the files it shows are in the download queue, and which the history
//! has as downloaded.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::arr_jobs::is_one_file;
use crate::body::Body;
use crate::downloads::offer::{is_named, shrunk};
use crate::downloads::{first_name, is_same_name};
use crate::login::internal_error;
use crate::model::{Model, NetDate, Packet};
use crate::newznab::guid;
use crate::server::Web;
use crate::store::{Download, Result, Store};
use crate::web::{Answer, blocking, history_of, list, places};
use crate::write::valid;

/// As many as the page shows at once: a search of the networks gives no more.
const MAX_SHOWN: usize = 100;

/// A row of the page. Its packet may be gone by now, or have another file.
struct Shown {
    guid: Uuid,
    title: String,
    size: i64,
}

#[derive(Debug, PartialEq)]
enum Mark {
    Queued,
    Downloaded(NetDate),
}

#[derive(Serialize)]
struct Marked {
    guid: String,
    state: &'static str,
    /// when it was
    #[serde(skip_serializing_if = "Option::is_none")]
    downloaded: Option<String>,
}

/// A file under one of its names.
struct Known {
    /// `shrunk()`, which they are sorted by
    letters: Box<str>,
    name: Box<str>,
    size: i64,
    finished: NetDate,
}

#[derive(Default)]
struct Files(Vec<Known>);

impl Files {
    fn of(files: impl IntoIterator<Item = (String, i64, NetDate)>) -> Files {
        let known = files.into_iter().map(|(name, size, finished)| Known {
            letters: shrunk(&name).into(),
            name: name.into(),
            size,
            finished,
        });
        let mut known: Vec<Known> = known.collect();
        known.sort_unstable_by(|a, b| a.letters.cmp(&b.letters));
        Files(known)
    }

    /// When a file was finished the last time, if that was not before `oldest`.
    fn finished(&self, name: &str, size: i64, oldest: NetDate) -> Option<NetDate> {
        let letters = shrunk(name);
        let first = self.0.partition_point(|known| *known.letters < *letters);
        let same = self.0[first..].iter().take_while(|known| *known.letters == *letters);
        let same = same.filter(|known| {
            known.finished.ticks() >= oldest.ticks()
                // a short name says too little for a size that is only near
                && (known.size == size && is_same_name(&known.name, name)
                    || is_one_file((&known.name, known.size), (name, size)))
        });
        same.map(|known| known.finished).max_by_key(|finished| finished.ticks())
    }
}

/// The names of a download. A job has the one that the bot announced, the file the one it was sent under; XG
/// puts a number behind one that was taken.
fn names_of(name: Option<&str>, path: Option<&str>) -> Vec<String> {
    let file = path.and_then(|path| Path::new(path).file_name()?.to_str());
    let mut names: Vec<String> = Vec::new();
    for name in [name, file, file.and_then(first_name).as_deref()].into_iter().flatten() {
        if !names.iter().any(|known| known == name) {
            names.push(name.into());
        }
    }
    names
}

/// The name that a packet was sent under, if any, and the one its bot announces.
fn names_in(packet: &Packet) -> [(String, i64); 2] {
    [
        (packet.title().into(), packet.best_size()),
        (packet.common.name().into(), packet.size),
    ]
}

/// Whether a packet has the file that a list showed with this title: bots use their numbers again.
pub fn is_still(packet: &Packet, title: &str) -> bool {
    let mut names = [packet.title(), packet.common.name()].into_iter();
    names.any(|name| !name.is_empty() && is_same_name(title, name))
}

/// Whether another packet sends the file of this one, or it is complete and waits for its move: asked for
/// now, it would come twice.
pub fn is_coming(model: &Model, packet: &Packet) -> bool {
    let row = Shown {
        guid: packet.common.guid,
        title: packet.title().into(),
        size: packet.best_size(),
    };
    let Now { rows, coming, .. } = Now::of(model, &[row]);
    let mut names = rows.iter().flat_map(|(_, names)| names);
    !packet.common.connected && names.any(|(name, size)| coming.finished(name, *size, NetDate(0)).is_some())
}

/// The finished downloads of the history, read again only when it changed.
#[derive(Default)]
pub struct History {
    version: [i64; 4],
    files: Files,
}

impl History {
    fn read(&mut self, store: &Store) -> Result<()> {
        let version = store.history_version()?;
        if version != self.version {
            self.files = Files::of(store.completed(|name, path, size, finished| {
                let names = names_of(name, path).into_iter();
                names.map(|name| (name, size, finished)).collect()
            })?);
            self.version = version;
        }
        Ok(())
    }
}

/// What the model knows of the rows, all in one moment. The history is read after it: a download is in one of
/// the two all the time.
struct Now {
    /// of each row: whether XG wants it, and its names with their sizes
    rows: Vec<(bool, Vec<(String, i64)>)>,
    /// sent by a bot, or complete but not in the Download Folder yet
    coming: Files,
    /// what XG wants of any bot
    wanted: Files,
    /// finished, but not in the history yet
    ended: Files,
}

impl Now {
    fn of(model: &Model, shown: &[Shown]) -> Now {
        let guids: HashSet<Uuid> = shown.iter().map(|row| row.guid).collect();
        let (mut packets, mut wanted, mut renamed) = (HashMap::new(), Vec::new(), HashMap::<_, Vec<&Packet>>::new());
        for packet in places(model).flat_map(|(.., bot)| &bot.packets) {
            if guids.contains(&packet.common.guid) {
                packets.insert(packet.common.guid, packet);
            }
            if packet.common.enabled {
                wanted.extend(names_in(packet));
            }
            // few have one; to read the names of all takes as long as all the rest
            if packet.real_name.as_deref().is_some_and(|name| !name.is_empty())
                && packet.title() != packet.common.name()
            {
                renamed.entry(shrunk(packet.common.name())).or_default().push(packet);
            }
        }
        let rows = shown.iter().map(|row| {
            let mut names = vec![(row.title.clone(), row.size)];
            // whatever its packet offers by now
            let is_sent = |name: &str| is_named(&row.title, &shrunk(name));
            let mut files = model.files.iter().filter(|file| file.packet == Some(row.guid));
            let mut is_queued = files.any(|file| is_sent(file.common.name()));
            if let Some(packet) = packets.get(&row.guid).filter(|packet| is_still(packet, &row.title)) {
                is_queued |= packet.common.enabled || model.jobs.has(packet);
                names.extend(names_in(packet));
            }
            // what a bot sent when it had announced this name
            let announced = names.iter().flat_map(|(name, size)| {
                let same = renamed.get(&shrunk(name)).into_iter().flatten();
                same.filter(|packet| is_one_file((packet.common.name(), packet.size), (name, *size)))
            });
            let sent: Vec<_> = announced
                .map(|packet| (packet.title().into(), packet.best_size()))
                .collect();
            names.extend(sent);
            (is_queued, names)
        });
        let coming = model.files.iter().filter(|file| file.common.connected);
        let now = NetDate::now();
        let completed = model.ended.iter().filter(|download| download.completed);
        let names = |download: &Download| {
            let names = names_of(download.name.as_deref(), download.path.as_deref()).into_iter();
            let (size, finished) = (download.size, download.finished);
            names.map(move |name| (name, size, finished))
        };
        Now {
            rows: rows.collect(),
            coming: Files::of(coming.map(|file| (file.common.name().into(), file.size, now))),
            wanted: Files::of(wanted.into_iter().map(|(name, size)| (name, size, now))),
            ended: Files::of(completed.flat_map(names)),
        }
    }

    fn marks(self, history: &History, oldest: NetDate) -> Vec<Option<Mark>> {
        let Now {
            rows,
            coming,
            wanted,
            ended,
        } = self;
        let mark = |(is_queued, names): (bool, Vec<(String, i64)>)| {
            let in_files = |files: &Files, oldest| {
                let finished = names
                    .iter()
                    .filter_map(|(name, size)| files.finished(name, *size, oldest));
                finished.max_by_key(|finished| finished.ticks())
            };
            if is_queued
                || [&coming, &wanted]
                    .into_iter()
                    .any(|files| in_files(files, NetDate(0)).is_some())
            {
                return Some(Mark::Queued);
            }
            in_files(&ended, NetDate(0))
                .or_else(|| in_files(&history.files, oldest))
                .map(Mark::Downloaded)
        };
        rows.into_iter().map(mark).collect()
    }
}

fn shown_in(rows: &Value) -> Option<Vec<Shown>> {
    let rows = rows.as_array().filter(|rows| rows.len() <= MAX_SHOWN)?;
    let shown = |row: &Value| {
        Some(Shown {
            guid: guid(row["guid"].as_str()?)?,
            title: row["title"].as_str()?.into(),
            size: row["size"].as_i64()?,
        })
    };
    rows.iter().map(shown).collect()
}

/// The marked ones of the packets that the page shows.
pub async fn answer(web: &Arc<Web>, mut body: Body) -> Answer {
    let shown = body.field("packets").as_ref().and_then(shown_in);
    if body.wrong.is_empty() && shown.is_none() {
        let what = format!("packets must be a list of at most {MAX_SHOWN} objects with guid, title and size");
        body.wrong.push(what);
    }
    valid(&body)?;
    let shown = shown.unwrap_or_default();
    let now = Now::of(&web.app.model.lock().unwrap(), &shown);
    let (path, oldest) = history_of(web);
    let mut history = web.history.clone().lock_owned().await;
    let marks = blocking(move || {
        history.read(&Store::read(&path)?)?;
        Ok(now.marks(&history, oldest))
    });
    let marks: Result<_> = marks.await?;
    let marks = marks.map_err(|error| Box::new(internal_error(&error.to_string())))?;
    let marked = shown.iter().zip(marks).filter_map(|(row, mark)| {
        let (state, downloaded) = match mark? {
            Mark::Queued => ("queued", None),
            Mark::Downloaded(finished) => ("downloaded", finished.iso()),
        };
        let guid = row.guid.to_string();
        Some(Marked {
            guid,
            state,
            downloaded,
        })
    });
    Ok(list(marked))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::File;
    use crate::model::tests::server;
    use crate::store::tests::Folder;

    const GB: f64 = (1 << 30) as f64;

    #[test]
    fn the_same_file() {
        // a real size that bots announce as 1.4G
        let real = 1_460_000_000;
        let announced = (1.4 * GB) as i64;
        let title = "Some Show S01E01 1080p.mkv";
        for (name, path, shown, size, same) in [
            (
                title,
                "/dl/Some_Show_S01E01_1080p.mkv",
                "Some.Show.S01E01.1080p.mkv",
                announced,
                true,
            ),
            (title, "/dl/x.mkv", "SOME_SHOW_S01E01_1080P.MKV", real, true),
            (title, "/dl/x.mkv", title, 0, true),
            (title, "/dl/x.mkv", title, GB as i64, false),
            (title, "/dl/x.mkv", "Some.Show.S01E02.1080p.mkv", announced, false),
            (title, "/dl/x.mkv", "Some.Show.S01E01.720p.mkv", announced, false),
            (title, "/dl/x.mkv", "Some.Show.S01E01.1080p", announced, false),
            (title, "/dl/x.mkv", "Some.Show.S01E01.1080p.avi", announced, false),
            // a job has the name that was announced, its file the one that was sent
            (
                title,
                "/dl/tv/[Group]_Some_Show_S01E01_1080p.mkv",
                "[Group] Some Show S01E01 1080p.mkv",
                real,
                true,
            ),
            // the name was taken
            (
                "Some.Show.S01E01_(2).mkv",
                "/dl/Some.Show.S01E01_(2).mkv",
                "Some.Show.S01E01.mkv",
                announced,
                true,
            ),
            (
                "Some_Songs_(Part_2).zip",
                "/dl/Some_Songs_(Part_2).zip",
                "Some Songs.zip",
                announced,
                false,
            ),
            // too short for a size that is only near
            ("a.mkv", "/dl/a.mkv", "a.mkv", announced, false),
            ("a.mkv", "/dl/a.mkv", "a.mkv", real, true),
            (
                "Кино.Один.2024.1080p.mkv",
                "/dl/x.mkv",
                "Кино Один 2024 1080p.mkv",
                announced,
                true,
            ),
            (
                "Кино.Один.2024.1080p.mkv",
                "/dl/x.mkv",
                "Кино Два 2024 1080p.mkv",
                announced,
                false,
            ),
        ] {
            let names = names_of(Some(name), Some(path)).into_iter();
            let files = Files::of(names.map(|name| (name, real, NetDate::utc(5))));
            let found = files.finished(shown, size, NetDate(0));
            assert_eq!(found.is_some(), same, "{name} {path} {shown} {size}");
            assert_eq!(files.finished(shown, size, NetDate::utc(6)), None);
        }
    }

    #[test]
    fn the_state_of_a_file() {
        let folder = Folder::new();
        let mut store = Store::open(&folder.path("store")).unwrap();
        let mut history = History::default();
        let mut model = Model {
            servers: vec![server("irc.test", true, &[&[("A", true, &[1, 2]), ("B", true, &[1])]])],
            ..Model::default()
        };
        let title = "Some.Show.S01E01.1080p.mkv";
        let bots = &mut model.servers[0].channels[0].bots;
        for (b, p, name) in [(0, 0, title), (0, 1, "Some.Show.S01E02.1080p.mkv"), (1, 0, title)] {
            let packet = &mut bots[b].packets[p];
            (packet.common.name, packet.size) = (Some(name.into()), 1000);
        }
        let packets = [&bots[0].packets[0], &bots[0].packets[1], &bots[1].packets[0]];
        let shown = packets.map(|packet| Shown {
            guid: packet.common.guid,
            title: packet.title().into(),
            size: packet.size,
        });
        let mut check = |model: &Model, store: &Store, expected: [Option<Mark>; 3], when: &str| {
            history.read(store).unwrap();
            assert_eq!(Now::of(model, &shown).marks(&history, NetDate(0)), expected, "{when}");
        };
        let queued = || Some(Mark::Queued);
        check(&model, &store, [None, None, None], "at the start");

        model.servers[0].channels[0].bots[0].packets[0].common.enable(true);
        check(
            &model,
            &store,
            [queued(), None, queued()],
            "queued, also from another bot",
        );

        // the bot has another file there, but still sends the one before
        let mut file = File::new(title, "part", 1010);
        (file.packet, file.common.connected) = (Some(shown[0].guid), true);
        model.files.push(file);
        let packet = &mut model.servers[0].channels[0].bots[0].packets[0].common;
        (packet.enabled, packet.name) = (false, Some("Another.Show.S01E01.mkv".into()));
        check(
            &model,
            &store,
            [queued(), None, queued()],
            "sent under a number that is used again",
        );
        model.servers[0].channels[0].bots[0].packets[0].common.enable(true);
        model.files[0].packet = None;
        check(&model, &store, [queued(), None, queued()], "waiting to be moved");
        model.files[0].common.connected = false;
        check(
            &model,
            &store,
            [None, None, None],
            "not moved, and the number wanted for the other file",
        );

        model.files.clear();
        let download = |completed, at| Download {
            name: Some(title.into()),
            size: 1010,
            finished: NetDate::utc(at),
            completed,
            ..Download::default()
        };
        model.ended.push(download(false, 7));
        check(&model, &store, [None, None, None], "failed");
        model.ended.push(download(true, 8));
        let downloaded = |at| Some(Mark::Downloaded(NetDate::utc(at)));
        check(
            &model,
            &store,
            [downloaded(8), None, downloaded(8)],
            "not in the history yet",
        );
        for download in model.ended.drain(..) {
            store.add_download(&download, NetDate(0)).unwrap();
        }
        check(&model, &store, [downloaded(8), None, downloaded(8)], "downloaded");

        model.servers[0].channels[0].bots[1].packets[0].common.enable(true);
        check(&model, &store, [queued(), None, queued()], "wanted once more");
        model.servers[0].channels[0].bots[1].packets[0].common.enable(false);
        check(&model, &store, [downloaded(8), None, downloaded(8)], "removed");
        store.clear_downloads().unwrap();
        check(&model, &store, [None, None, None], "the history is cleared");
        store.add_download(&download(true, 9), NetDate(0)).unwrap();
        store.add_download(&download(true, 8), NetDate(0)).unwrap();
        check(&model, &store, [downloaded(9), None, downloaded(9)], "twice");

        store.clear_downloads().unwrap();
        let packet = &mut model.servers[0].channels[0].bots[0].packets[0];
        (packet.common.name, packet.common.enabled) = (Some(title.into()), false);
        (packet.real_name, packet.real_size) = (Some("sent-as-this-0101.mkv".into()), 1010);
        let mut sent = download(true, 9);
        sent.name = Some("sent-as-this-0101.mkv".into());
        store.add_download(&sent, NetDate(0)).unwrap();
        check(
            &model,
            &store,
            [downloaded(9), None, downloaded(9)],
            "sent under another name",
        );
    }
}
