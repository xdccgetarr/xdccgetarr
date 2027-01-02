//! Minimum Free Space: an offer is taken only when it fits, and one that does not holds its packet until
//! there is space. While a disk has less than the minimum, XG asks no bot for anything; what already runs
//! goes on. Looked at every few seconds, on a thread of its own: a share that is gone does not answer.

use std::ffi::CString;
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use tokio::time::Instant;
use uuid::Uuid;

use crate::events::News;
use crate::log::{Level, log};
use crate::model::{BotId, File, Model};

pub const LOOK_EVERY: Duration = Duration::from_secs(5);
pub const MB: u64 = 1 << 20;
/// How long an offer that was taken counts while nothing comes.
const RESERVED: Duration = Duration::from_secs(300);

#[derive(Default)]
pub struct Space {
    /// what stays free, in bytes
    pub minimum: u64,
    /// as last seen: that of the Temporary Folder, and that of the Download Folder when it is another one
    disks: Vec<Disk>,
    /// what XG wrote into the Temporary Folder since then
    pub written: u64,
    /// the packets whose offer did not fit, the oldest first
    held: Vec<Need>,
    /// the offers that were taken and whose transfer is not there yet
    reserved: Vec<Need>,
    /// the folder that is too full
    low: Option<String>,
    /// why XG must not download at all: only another start changes it
    pub wrong_folder: Option<String>,
    /// that XG pauses or goes on, to be told
    pub news: Option<News>,
}

struct Need {
    bot: BotId,
    packet: Uuid,
    /// still to come into the Temporary Folder
    missing: u64,
    size: u64,
    since: Instant,
}

pub struct Disk {
    pub folder: String,
    /// free for XG, and in all; an error when it does not tell
    pub bytes: io::Result<(u64, u64)>,
}

#[derive(Debug, PartialEq)]
pub enum Fit {
    Yes,
    /// it is held; true when it was not yet
    Later(String, bool),
    /// it is more than the whole disk
    Never(String),
}

/// The bytes free for XG on the disk of a folder, and all of them.
pub fn bytes(folder: &Path) -> io::Result<(u64, u64)> {
    let folder = CString::new(folder.as_os_str().as_bytes())?;
    let mut disk = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the path ends with a NUL, and `disk` is only read after the call filled it
    let disk = unsafe {
        if libc::statvfs(folder.as_ptr(), disk.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        disk.assume_init()
    };
    if disk.f_blocks == 0 {
        return Err(io::Error::other("it tells no size"));
    }
    // the types differ between systems
    #[allow(clippy::unnecessary_cast)]
    let bytes = |blocks| (blocks as u64).saturating_mul(disk.f_frsize as u64);
    Ok((bytes(disk.f_bavail), bytes(disk.f_blocks)))
}

pub fn look(temp: &Path, ready: &Path) -> Vec<Disk> {
    let device = |folder: &Path| folder.metadata().ok().map(|folder| folder.dev());
    let is_one = device(temp).is_some() && device(temp) == device(ready);
    let folders = [temp, ready].into_iter().take(if is_one { 1 } else { 2 });
    let disks = folders.map(|folder| Disk {
        folder: folder.display().to_string(),
        bytes: bytes(folder),
    });
    disks.collect()
}

fn say(level: Level, message: &str) {
    log(level, "FreeSpace", message);
}

impl Space {
    fn minimum_mb(&self) -> u64 {
        self.minimum / MB
    }

    pub fn is_paused(&self) -> bool {
        self.low.is_some() || self.wrong_folder.is_some()
    }

    /// For System › Status, while XG is paused.
    pub fn warning(&self) -> Option<String> {
        let folder = self.low.as_ref()?;
        Some(format!(
            "Downloads paused: less than {} MB free on {folder}",
            self.minimum_mb()
        ))
    }

    pub fn is_held(&self, packet: Uuid) -> bool {
        self.held.iter().any(|need| need.packet == packet)
    }

    /// A file was moved to the other disk.
    pub fn moved(&mut self, size: u64) {
        if let Some(Disk {
            bytes: Ok((free, _)), ..
        }) = self.disks.get_mut(1)
        {
            *free = free.saturating_sub(size);
        }
    }

    /// The transfer is there, so its file counts now, or it will not come.
    pub fn unreserve(&mut self, packet: Uuid) {
        self.reserved.retain(|need| need.packet != packet);
    }

    /// What the downloads still need on a disk. A whole file waits for its move to the other one.
    fn running(&self, files: &[File], is_other_disk: bool) -> u128 {
        let is_coming = |file: &&File| file.common.connected || is_other_disk && file.current_size >= file.size;
        let files = files.iter().filter(is_coming);
        let files = files.map(|file| {
            let there = if is_other_disk { 0 } else { file.current_size };
            file.size.saturating_sub(there).max(0) as u128
        });
        let reserved = self.reserved.iter();
        let reserved = reserved.map(|need| u128::from(if is_other_disk { need.size } else { need.missing }));
        files.chain(reserved).sum()
    }

    /// Why an offer does not fit now.
    fn does_not_fit(&self, files: &[File], missing: u64, size: u64) -> Option<String> {
        if self.wrong_folder.is_some() {
            return self.wrong_folder.clone();
        }
        self.disks.iter().enumerate().find_map(|(i, disk)| {
            let is_other_disk = i > 0;
            let (free, _) = *disk.bytes.as_ref().ok()?;
            let free = free.saturating_sub(if is_other_disk { 0 } else { self.written });
            let needed = if is_other_disk { size } else { missing };
            let running = self.running(files, is_other_disk);
            if u128::from(needed) + running + u128::from(self.minimum) <= u128::from(free) {
                return None;
            }
            let others = if is_other_disk {
                "downloads going there"
            } else {
                "running downloads"
            };
            Some(format!(
                "it needs {} MB, the {others} {} MB more and {} MB stay free (Minimum Free Space), but {} has {} MB free",
                needed / MB,
                running / u128::from(MB),
                self.minimum_mb(),
                disk.folder,
                free / MB
            ))
        })
    }

    fn never_fits(&self, missing: u64, size: u64) -> Option<String> {
        self.disks.iter().enumerate().find_map(|(i, disk)| {
            let (_, total) = *disk.bytes.as_ref().ok()?;
            let needed = if i > 0 { size } else { missing };
            (needed > total.saturating_sub(self.minimum)).then(|| {
                format!(
                    "the file needs {} MB, more than the whole disk of {} ({} MB) with {} MB kept free (Minimum Free Space)",
                    needed / MB,
                    disk.folder,
                    total / MB,
                    self.minimum_mb()
                )
            })
        })
    }

    fn seen(&mut self, disks: Vec<Disk>, written: u64) {
        for disk in &disks {
            let was_known = |old: &Disk| old.folder == disk.folder && old.bytes.is_err();
            if let Err(error) = &disk.bytes
                && !self.disks.iter().any(was_known)
            {
                let folder = &disk.folder;
                let message = format!(
                    "Available({folder}) can not read the free space ({error}), the downloads are not paused for it"
                );
                say(Level::Warn, &message);
            }
        }
        self.disks = disks;
        self.written = self.written.saturating_sub(written);

        let known = self.disks.iter();
        let known: Vec<(&str, u64)> = known
            .filter_map(|disk| Some((disk.folder.as_str(), disk.bytes.as_ref().ok()?.0)))
            .collect();
        let low = known.iter().find(|(_, free)| *free < self.minimum);
        match (low, &self.low) {
            (Some((folder, free)), None) => {
                let (minimum, free) = (self.minimum_mb(), free / MB);
                let why = format!("Less than {minimum} MB free on {folder}: {free} MB free");
                let message = format!(
                    "Check() downloads paused: {why}; running transfers finish, offers are taken only if they fit"
                );
                say(Level::Warn, &message);
                self.news = Some(News::new("downloadsPaused", Some(&why)));
            }
            (None, Some(_)) => {
                let folders = known
                    .iter()
                    .map(|(folder, free)| format!("{folder}: {} MB free", free / MB));
                let folders = folders.collect::<Vec<_>>().join(", ");
                let why = if folders.is_empty() {
                    "the free space can not be read"
                } else {
                    &folders
                };
                say(Level::Info, &format!("Check() downloads resumed: {why}"));
                self.news = Some(News::new("downloadsResumed", Some(why)));
            }
            _ => {}
        }
        self.low = low.map(|(folder, _)| folder.to_string());
    }
}

/// Takes an offer into account: `missing` bytes of a file of `size` are to come.
pub fn weigh(model: &mut Model, bot: BotId, packet: Uuid, missing: u64, size: u64) -> Fit {
    let (space, files) = (&mut model.space, &model.files);
    // it takes the place of the last one for this packet
    space.unreserve(packet);
    let held = space.held.iter().position(|need| need.packet == packet);
    let held = held.map(|at| space.held.remove(at));
    if space.wrong_folder.is_none()
        && let Some(why) = space.never_fits(missing, size)
    {
        return Fit::Never(why);
    }
    let need = Need {
        bot,
        packet,
        missing,
        size,
        since: Instant::now(),
    };
    let Some(why) = space.does_not_fit(files, missing, size) else {
        space.reserved.push(need);
        return Fit::Yes;
    };
    let is_new = held.is_none();
    let since = held.map_or(need.since, |held| held.since);
    let place = space.held.partition_point(|other| other.since <= since);
    space.held.insert(place, Need { since, ..need });
    Fit::Later(why, is_new)
}

/// Pauses or goes on, as the disks are now, when XG had written `written` bytes since the last time. Gives
/// the bot to ask for a packet that was held, one at a time: its offer must count before the next one does.
pub fn check(model: &mut Model, disks: Vec<Disk>, written: u64) -> Option<BotId> {
    let mut space = std::mem::take(&mut model.space);
    space.seen(disks, written);
    let is_wanted = |need: &Need| {
        let packet = model.packet(need.bot, need.packet);
        packet.is_some_and(|(_, packet)| packet.common.enabled)
    };
    space
        .reserved
        .retain(|need| need.since.elapsed() < RESERVED && is_wanted(need));
    space.held.retain(is_wanted);
    let mut held = space.held.iter();
    let next = held.position(|need| space.does_not_fit(&model.files, need.missing, need.size).is_none());
    let next = next.map(|at| space.held.remove(at));
    model.space = space;
    let Need { bot, packet, .. } = next?;
    if let Some((_, packet)) = model.packet(bot, packet) {
        let packet = crate::parsers::packet_name(packet);
        let message = format!("ReleaseHeld() there is space for {packet} now, asking for it again");
        say(Level::Info, &message);
    }
    Some(bot)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::model::{Bot, BotAt, Channel, Common, NetDate, Packet, Server};

    const BOT: BotAt = (0, 0, 0);

    fn id(model: &Model) -> BotId {
        model.bot_id(BOT)
    }

    /// The free space and the size of the Temporary Folder's disk, and of the other one, in MB.
    pub fn disks(sizes: &[(u64, u64)]) -> Vec<Disk> {
        let disk = |((free, total), folder): (&(u64, u64), &str)| Disk {
            folder: folder.into(),
            bytes: Ok((free * MB, total * MB)),
        };
        sizes.iter().zip(["/tmp/", "/dl/"]).map(disk).collect()
    }

    fn unknown() -> Vec<Disk> {
        vec![Disk {
            folder: "/tmp/".into(),
            bytes: Err(io::ErrorKind::TimedOut.into()),
        }]
    }

    /// A bot with wanted packets, and what is free.
    fn model(packets: usize, sizes: &[(u64, u64)]) -> (Model, Vec<Uuid>) {
        let mut model = Model::default();
        model.space.minimum = 100 * MB;
        let mut channel = Channel::new("#lab");
        let mut bot = Bot::new(Common::new("bot"));
        for id in 0..packets {
            let mut common = Common::new(&format!("{id}.mkv"));
            common.enable(true);
            bot.packets.push(Packet {
                common,
                id: id as i32,
                size: 0,
                real_size: 0,
                real_name: None,
                last_updated: NetDate::NEVER,
                last_mentioned: NetDate::NEVER,
                indexed: Default::default(),
            });
        }
        let guids = bot.packets.iter().map(|packet| packet.common.guid).collect();
        channel.bots.push(bot);
        model.servers.push(Server {
            common: Common::new("irc"),
            port: 6667,
            choice: None,
            error: None,
            channels: vec![channel],
        });
        assert_eq!(check(&mut model, disks(sizes), 0), None);
        (model, guids)
    }

    fn offer(model: &mut Model, packet: Uuid, missing: u64, size: u64) -> Fit {
        weigh(model, id(model), packet, missing * MB, size * MB)
    }

    fn file(size: u64, has: u64, connected: bool) -> File {
        let mut file = File::new("a.mkv", "", (size * MB) as i64);
        file.current_size = (has * MB) as i64;
        file.common.connected = connected;
        file
    }

    #[test]
    fn pauses_and_goes_on() {
        let (mut model, _) = model(0, &[(100, 9999)]);
        assert_eq!(model.space.warning(), None);
        for (disks, warning) in [
            (disks(&[(99, 9999)]), Some("/tmp/")),
            (disks(&[(2048, 9999)]), None),
            (disks(&[(2048, 9999), (10, 9999)]), Some("/dl/")),
            // one that does not tell never pauses
            (unknown(), None),
        ] {
            check(&mut model, disks, 0);
            let warning = warning.map(|folder| format!("Downloads paused: less than 100 MB free on {folder}"));
            assert_eq!(model.space.warning(), warning);
            // each time it changes
            let news = model.space.news.take().map(|news| news.kind);
            let told = if warning.is_some() {
                "downloadsPaused"
            } else {
                "downloadsResumed"
            };
            assert_eq!(news, Some(told));
        }
        check(&mut model, unknown(), 0);
        assert!(model.space.news.is_none());
        assert_eq!(offer(&mut model, Uuid::new_v4(), 1 << 40, 1 << 40), Fit::Yes);
    }

    #[test]
    fn a_wrong_folder_pauses_until_another_start() {
        let (mut model, packets) = model(1, &[(1000, 9999)]);
        model.space.wrong_folder = Some("wrong".into());
        for disks in [disks(&[(1000, 9999)]), unknown()] {
            assert_eq!(check(&mut model, disks, 0), None);
            assert!(model.space.is_paused());
            // also one that is too large: the packet waits
            for size in [1, 1 << 30] {
                assert!(matches!(offer(&mut model, packets[0], size, size), Fit::Later(why, _) if why == "wrong"));
            }
        }
    }

    #[test]
    fn what_runs_counts() {
        let (mut model, packets) = model(1, &[(1000, 9999)]);
        // the second does not run
        model.files = vec![file(400, 100, true), file(900, 0, false)];
        assert_eq!(offer(&mut model, packets[0], 600, 600), Fit::Yes);
        let why = "it needs 601 MB, the running downloads 300 MB more and 100 MB stay free (Minimum Free Space), but /tmp/ has 1000 MB free";
        assert_eq!(offer(&mut model, packets[0], 601, 601), Fit::Later(why.into(), true));
        // written since the disk was looked at
        model.space.written = 100 * MB;
        model.files[0].current_size += 100 * MB as i64;
        assert_eq!(offer(&mut model, packets[0], 600, 600), Fit::Yes);

        // the other disk gets whole files, also the one that waits for its move
        check(&mut model, disks(&[(1000, 9999), (1000, 9999)]), 100 * MB);
        assert_eq!(model.space.written, 0);
        model.files.push(file(200, 200, false));
        assert_eq!(offer(&mut model, packets[0], 10, 300), Fit::Yes);
        let why = "it needs 301 MB, the downloads going there 600 MB more and 100 MB stay free (Minimum Free Space), but /dl/ has 1000 MB free";
        assert_eq!(offer(&mut model, packets[0], 10, 301), Fit::Later(why.into(), true));
    }

    #[test]
    fn a_taken_offer_counts_until_its_transfer_is_there() {
        let (mut model, packets) = model(2, &[(1500, 9999)]);
        assert_eq!(offer(&mut model, packets[0], 930, 930), Fit::Yes);
        // the same one again takes its own place
        assert_eq!(offer(&mut model, packets[0], 930, 930), Fit::Yes);
        assert!(matches!(offer(&mut model, packets[1], 930, 930), Fit::Later(..)));
        assert_eq!(check(&mut model, disks(&[(1500, 9999)]), 0), None);
        model.space.unreserve(packets[0]);
        assert_eq!(offer(&mut model, packets[1], 930, 930), Fit::Yes);
        assert!(!model.space.is_held(packets[1]));
    }

    #[tokio::test(start_paused = true)]
    async fn a_taken_offer_that_never_starts() {
        let (mut model, packets) = model(2, &[(1500, 9999)]);
        let bot = id(&model);
        assert_eq!(offer(&mut model, packets[0], 930, 930), Fit::Yes);
        assert!(matches!(offer(&mut model, packets[1], 930, 930), Fit::Later(..)));
        tokio::time::advance(RESERVED).await;
        assert_eq!(check(&mut model, disks(&[(1500, 9999)]), 0), Some(bot));
    }

    #[test]
    fn one_held_packet_at_a_time() {
        let (mut model, packets) = model(3, &[(500, 9999)]);
        let bot = id(&model);
        assert!(matches!(offer(&mut model, packets[0], 600, 600), Fit::Later(_, true)));
        assert!(matches!(offer(&mut model, packets[0], 600, 600), Fit::Later(_, false)));
        assert!(matches!(offer(&mut model, packets[1], 550, 550), Fit::Later(_, true)));
        assert!(matches!(offer(&mut model, packets[2], 450, 450), Fit::Later(_, true)));
        let next = |model: &Model| model.next_packet(BOT).map(|packet| packet.common.guid);
        assert_eq!(next(&model), None);
        // one that is no longer wanted is forgotten
        model.bot_mut(BOT).packets[2].common.enable(false);
        assert_eq!(check(&mut model, disks(&[(649, 9999)]), 0), None);
        assert!(!model.space.is_held(packets[2]) && !model.space.is_paused());
        for packet in [packets[0], packets[1]] {
            assert_eq!(check(&mut model, disks(&[(700, 9999)]), 0), Some(bot));
            assert!(!model.space.is_held(packet));
        }
        assert_eq!(next(&model), Some(packets[0]));
        assert_eq!(check(&mut model, disks(&[(700, 9999)]), 0), None);
    }

    #[test]
    fn more_than_the_disk() {
        let (mut model, packets) = model(1, &[(500, 500), (9999, 9999)]);
        let bot = id(&model);
        let why = "the file needs 930 MB, more than the whole disk of /tmp/ (500 MB) with 100 MB kept free (Minimum Free Space)";
        assert_eq!(offer(&mut model, packets[0], 930, 930), Fit::Never(why.into()));
        assert!(!model.space.is_held(packets[0]));
        // most of it is there already
        assert_eq!(offer(&mut model, packets[0], 400, 930), Fit::Yes);
        for size in [u64::MAX, i64::MAX as u64] {
            assert!(matches!(weigh(&mut model, bot, packets[0], size, size), Fit::Never(_)));
        }
    }

    #[test]
    fn real_folders() {
        let folder = std::env::temp_dir();
        let (free, total) = bytes(&folder).unwrap();
        assert!(free > 0 && free <= total);
        assert_eq!(look(&folder, &folder).len(), 1);
        assert!(bytes(Path::new("/nowhere")).is_err());
        // it tells no size
        assert!(bytes(Path::new("/proc")).is_err());
        assert_eq!(look(&folder, Path::new("/proc")).len(), 2);
    }
}
