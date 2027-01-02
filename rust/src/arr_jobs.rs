//! The jobs of the *arr apps: each is a download that an app asked for through the SABnzbd API, followed
//! until the app removes it. A job that gets nothing from its bot goes on with another one that has the
//! same file. The jobs' file is written with the store, in `App::save()` and every two seconds.

pub mod file;
pub mod folders;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use uuid::Uuid;

use tokio::runtime::Handle;
use tokio::task::spawn_blocking;

use crate::connect::{self, Connect, Kind};
use crate::downloads::{self, MIN_SHRUNK, is_same_name, offer, sent_by_another, why_it_stopped};
use crate::log::{Level, log};
use crate::model::{BotAt, BotId, BotState, Model, NetDate, Packet};
use crate::names::{file_name, lower};
use crate::parsers::bot_name;
use crate::scheduler::{self, Task};
use crate::store::Download;
use crate::{App, environment};
pub use file::{Job, State};
use folders::Folders;

/// Ended jobs that no app removes; the oldest go.
const MAX_ENDED: usize = 1000;
/// How long a bot may say nothing, unless `XG_COMPAT_SILENT_BOT_SECONDS` says so.
const SILENT_BOT: i64 = 15 * 60;

pub struct Jobs {
    list: Vec<Job>,
    unsaved: bool,
    /// a failed write is said once
    failed_writes: bool,
    pub folders: Folders,
    pub max_downloads: usize,
    /// where a failed job is told of
    connect: Option<Arc<Connect>>,
    /// in ticks: how long a bot may say nothing, and since when XG asks
    silent: i64,
    started: i64,
    /// the packets that jobs moved to: a part of another bot may be the start of another file
    moved: HashSet<Uuid>,
    /// from when on a bot, or a packet, has time to answer
    since: HashMap<Uuid, i64>,
    /// where the packets of jobs were last
    places: HashMap<Uuid, (BotAt, usize)>,
}

impl Default for Jobs {
    fn default() -> Jobs {
        Jobs {
            list: Vec::new(),
            unsaved: false,
            failed_writes: false,
            folders: Folders::default(),
            max_downloads: 0,
            connect: None,
            silent: SILENT_BOT * NetDate::PER_SECOND,
            started: 0,
            moved: HashSet::new(),
            since: HashMap::new(),
            places: HashMap::new(),
        }
    }
}

/// A packet and its bot.
pub type Wanted = (BotId, Uuid);

type Result<T> = std::result::Result<T, String>;

fn say(level: Level, message: &str) {
    log(level, "CompatJobTracker", message);
}

fn now() -> i64 {
    NetDate::now().ticks()
}

/// The same in any case of the letters.
fn is_same(a: &str, b: &str) -> bool {
    a.chars().map(lower).eq(b.chars().map(lower))
}

fn is_same_file(job: &Job, title: &str, size: i64) -> bool {
    is_one_file((job.title(), job.size), (title, size))
}

/// Whether two titles and sizes are those of one file. The sizes that bots announce are rounded, and some say
/// none.
pub fn is_one_file((a, a_size): (&str, i64), (b, b_size): (&str, i64)) -> bool {
    let is_near = || a_size.abs_diff(b_size) <= a_size.max(b_size) as u64 / 20;
    (a_size <= 0 || b_size <= 0 || is_near()) && offer::shrunk(b).len() >= MIN_SHRUNK && is_same_name(a, b)
}

fn with(guids: &Option<Vec<Uuid>>, guid: Uuid) -> Option<Vec<Uuid>> {
    let mut guids = guids.clone().unwrap_or_default();
    if !guids.contains(&guid) {
        guids.push(guid);
    }
    Some(guids)
}

fn has(guids: &Option<Vec<Uuid>>, guid: Uuid) -> bool {
    guids.as_ref().is_some_and(|guids| guids.contains(&guid))
}

impl Jobs {
    pub fn new(folders: Folders, max_downloads: usize, silent_seconds: Option<i32>, connect: Arc<Connect>) -> Jobs {
        let silent = silent_seconds
            .filter(|seconds| *seconds > 0)
            .map_or(SILENT_BOT, i64::from);
        Jobs {
            folders,
            max_downloads,
            connect: Some(connect),
            silent: silent * NetDate::PER_SECOND,
            started: now(),
            ..Jobs::default()
        }
    }

    /// The numbers of the active jobs, of one packet or of all.
    fn active(&self, packet: Option<Uuid>) -> Vec<usize> {
        let jobs = self.list.iter().enumerate();
        jobs.filter(|(_, job)| job.is_active() && packet.is_none_or(|packet| job.packet_guid == packet))
            .map(|(j, _)| j)
            .collect()
    }

    /// The packets of the active jobs, also those of the bots that a job can go on with.
    pub fn packets(&self) -> HashSet<Uuid> {
        let active = self.list.iter().filter(|job| job.is_active());
        let packets = active.flat_map(|job| job.other_packets.iter().flatten().chain([&job.packet_guid]));
        packets.copied().collect()
    }

    /// Whether an active job waits for a packet, or can go on with it. The packet may have another file by now.
    pub fn has(&self, packet: &Packet) -> bool {
        let guid = packet.common.guid;
        let is_same = |job: &Job| {
            let mut names = [packet.title(), packet.common.name()].into_iter();
            names.any(|name| is_same_name(job.title(), name))
        };
        let mut active = self.list.iter().filter(|job| job.is_active());
        active.any(|job| (job.packet_guid == guid || has(&job.other_packets, guid)) && is_same(job))
    }

    pub fn categories(&self) -> Vec<String> {
        let mut categories: Vec<String> = Vec::new();
        for category in self.list.iter().map(Job::category) {
            if !category.trim().is_empty() && !categories.iter().any(|known| known == category) {
                categories.push(category.into());
            }
        }
        categories
    }

    /// The jobs that ended, the last one first.
    pub fn history(&self, category: &str) -> Vec<Job> {
        let ended = self.list.iter().filter(|job| !job.is_active() && is_of(job, category));
        let mut ended: Vec<Job> = ended.cloned().collect();
        ended.sort_by_key(|job| std::cmp::Reverse(job.finished.map(NetDate::ticks)));
        ended
    }

    /// Whether the bot of a job that moved sends another file than the one before: once for each move.
    pub fn restarts_file(&mut self, packet: Uuid) -> bool {
        self.moved.remove(&packet) && !self.active(Some(packet)).is_empty()
    }

    /// Whether a job moved to this packet from another bot.
    pub fn is_moved(&self, packet: Uuid) -> bool {
        self.moved.contains(&packet) && !self.active(Some(packet)).is_empty()
    }

    /// The user stops a packet: its jobs fail with it.
    pub fn stopped_by_user(&mut self, packet: Uuid) {
        for j in self.active(Some(packet)) {
            self.list[j].other_packets = None;
            self.unsaved = true;
        }
    }

    /// Goes on with the next bot that had the same file, one that is there first. watch() asks it, when
    /// the transfer of the first one is closed.
    fn go_on(&mut self, j: usize, next: Uuid, bot: &str, why: &str) {
        let job = &mut self.list[j];
        say(
            Level::Warn,
            &format!("NextBot() {} goes on with {bot}: {why}", job.id()),
        );
        job.left_packets = with(&job.left_packets, job.packet_guid);
        job.packet_guid = next;
        job.other_packets
            .iter_mut()
            .for_each(|others| others.retain(|other| *other != next));
        self.moved.insert(next);
    }
}

fn is_of(job: &Job, category: &str) -> bool {
    category.trim().is_empty() || category == "*" || is_same(job.category(), category)
}

/// Asks a free bot. The first one stays for when that fails; one that `had_its_turn` is not free again.
fn move_to(job: &mut Job, (packet, bot): (Uuid, &str), why: &str, had_its_turn: bool) {
    say(
        Level::Info,
        &format!("MoveTo() {} asks the free bot {bot} instead: {why}", job.id()),
    );
    job.other_packets = with(&job.other_packets, job.packet_guid);
    job.other_packets
        .iter_mut()
        .for_each(|others| others.retain(|other| *other != packet));
    if had_its_turn {
        job.left_packets = with(&job.left_packets, job.packet_guid);
    }
    job.packet_guid = packet;
}

/// A job as the queue shows it.
pub struct Queued {
    pub job: Job,
    pub status: &'static str,
    pub size: i64,
    pub missing: i64,
    pub speed: i64,
    pub seconds_left: i64,
}

/// Why a packet has to wait for its bot, which sends one file at a time.
fn busy_with(model: &Model, bot: BotAt, packet: &Packet) -> Option<String> {
    let is_first = |other: &Packet| {
        !packet.common.enabled || other.common.enabled_time.ticks() < packet.common.enabled_time.ticks()
    };
    let is_held = |other: &Packet| model.space.is_held(other.common.guid);
    let others = model.bot(bot).packets.iter().filter(|other| {
        other.common.guid != packet.common.guid
            && (other.common.connected || other.common.enabled && !is_held(other) && is_first(other))
    });
    let other = others.max_by_key(|other| other.common.connected)?;
    Some(format!("the bot is busy with {}", other.title()))
}

impl Model {
    /// The packet with a GUID of any bot. Only one that moved, or is gone, takes a search.
    pub fn find(&mut self, guid: Uuid) -> Option<(BotAt, &Packet)> {
        let packets = |at: BotAt| Some(&self.servers.get(at.0)?.channels.get(at.1)?.bots.get(at.2)?.packets);
        let is_it = |packet: &Packet| packet.common.guid == guid;
        let is_there = |at: BotAt| Some((at, packets(at)?.iter().position(is_it)?));
        let last = self.jobs.places.get(&guid).copied();
        let unmoved = last.filter(|&(at, p)| packets(at).and_then(|packets| packets.get(p)).is_some_and(is_it));
        let known = unmoved.or_else(|| is_there(last?.0));
        let ((s, c, b), p) = known.or_else(|| {
            let bots = self.servers.iter().enumerate().flat_map(|(s, server)| {
                let channels = server.channels.iter().enumerate();
                channels.flat_map(move |(c, channel)| (0..channel.bots.len()).map(move |b| (s, c, b)))
            });
            bots.into_iter().find_map(is_there)
        })?;
        self.jobs.places.insert(guid, ((s, c, b), p));
        Some(((s, c, b), &self.servers[s].channels[c].bots[b].packets[p]))
    }

    /// The bot and the network of a packet, for the history.
    fn sender(&mut self, packet: Uuid) -> (Option<String>, Option<String>) {
        let Some((at, _)) = self.find(packet) else {
            return (None, None);
        };
        let name = |name: &str| Some(name.to_string());
        (name(self.bot(at).common.name()), name(self.servers[at.0].common.name()))
    }

    fn bot_name(&self, bot: BotAt) -> String {
        bot_name(self.bot(bot).common.name())
    }

    /// The same file from a bot that is there, does nothing for XG and is not known to be full.
    fn free_bot(&mut self, job: &Job) -> Option<(BotAt, Uuid)> {
        let running = self.files.iter().filter(|file| file.common.connected).count();
        let max = self.jobs.max_downloads;
        if job.keeps_bot || self.space.is_paused() || max > 0 && running >= max {
            return None;
        }
        let active = self.jobs.active(None).into_iter();
        let packets: Vec<Uuid> = active.map(|j| self.jobs.list[j].packet_guid).collect();
        // also those that XG has still to ask
        let asked: HashSet<BotAt> = packets
            .into_iter()
            .filter_map(|guid| Some(self.find(guid)?.0))
            .collect();
        let passive_dcc = self.passive_dcc;
        let is_right = |packet: &&Packet| {
            // the size first: there may be many packets
            is_same_file(job, packet.title(), packet.best_size())
                && packet.is_offered(passive_dcc)
                && packet.common.guid != job.packet_guid
                && !has(&job.left_packets, packet.common.guid)
        };
        for (s, server) in self.servers.iter().enumerate() {
            for (c, channel) in server.channels.iter().enumerate() {
                for (b, bot) in channel.bots.iter().enumerate() {
                    let is_free = bot.common.connected
                        && bot.state == BotState::Idle
                        && (bot.info_slot_total == 0 || bot.info_slot_current > 0)
                        && !asked.contains(&(s, c, b))
                        && !bot
                            .packets
                            .iter()
                            .any(|packet| packet.common.enabled || packet.common.connected);
                    if is_free && let Some(packet) = bot.packets.iter().find(is_right) {
                        return Some(((s, c, b), packet.common.guid));
                    }
                }
            }
        }
        None
    }

    /// Follows a packet for an app: the job, and the packet to ask for unless its file is there already.
    /// A file that a job gets from another bot is not asked for twice: it is the same job in the same
    /// category, and in another one a job that follows the same packet.
    pub fn add_job(
        &mut self,
        packet: Uuid,
        title: &str,
        category: &str,
        priority: i32,
        client: Option<String>,
    ) -> Result<(String, Option<Wanted>)> {
        let found = self.find(packet).filter(|(_, packet)| packet.is_indexed());
        let (mut at, packet) = found.ok_or(GONE)?;
        let (mut guid, mut keeps_bot) = (packet.common.guid, packet.common.enabled);
        let (name, size) = (packet.title().to_string(), packet.best_size());
        // bots use their numbers again
        if !title.is_empty() && !is_same(title, &name) {
            return Err(format!(
                "The XG packet changed since it was found, it now offers '{name}'"
            ));
        }
        let category = match category.trim() {
            "" => "*",
            category => category,
        };
        let mut others = None;
        let mut known = self.jobs.active(Some(guid)).first().copied();
        if known.is_none() {
            let mut same = self.jobs.active(None);
            same.retain(|j| is_same_file(&self.jobs.list[*j], &name, size));
            let is_here = |j: &&usize| is_same(self.jobs.list[**j].category(), category);
            let running = same.iter().find(is_here).or(same.first()).copied();
            let running = running.map(|j| (j, self.jobs.list[j].packet_guid));
            if let Some((j, running)) = running
                && let Some((bot, _)) = self.find(running)
            {
                let shown = self.bot_name(bot);
                others = with(&self.jobs.list[j].other_packets, guid);
                for other in same {
                    let job = &mut self.jobs.list[other];
                    if job.packet_guid == running {
                        job.other_packets = others.clone();
                    }
                }
                self.jobs.unsaved = true;
                let job = &self.jobs.list[j];
                let message = format!("packet {guid} is the file of {}, kept for when {shown} fails", job.id());
                say(Level::Info, &format!("Add() {message}"));
                (at, guid, keeps_bot) = (bot, running, job.keeps_bot);
                known = is_same(job.category(), category).then_some(j);
            }
        }
        if let Some(j) = known {
            let job = &self.jobs.list[j];
            say(
                Level::Info,
                &format!("Add() packet {guid} is already tracked by {}", job.id()),
            );
            return Ok((job.id().into(), (!job.finishing).then_some((self.bot_id(at), guid))));
        }

        let id = format!("XG_{}", Uuid::new_v4().simple());
        let mut job = Job {
            id: Some(id.clone()),
            packet_guid: guid,
            other_packets: others,
            keeps_bot,
            title: Some(name.clone()),
            category: Some(category.into()),
            client,
            priority,
            added: NetDate::ago(0),
            size,
            ..Job::default()
        };
        // episodes that are asked for together: each from a bot of its own, if there is one
        let (_, packet) = self.packet(self.bot_id(at), guid).ok_or(GONE)?;
        let busy = match packet.common.enabled {
            true => None,
            false => busy_with(self, at, packet),
        };
        if let Some(busy) = busy
            && let Some(free) = self.free_bot(&job)
        {
            (at, guid) = free;
            move_to(&mut job, (guid, &self.bot_name(at)), &busy, false);
        }
        self.jobs.moved.remove(&guid);
        self.jobs.list.push(job);
        self.jobs.unsaved = true;
        let message = format!("Add() {id} for packet {guid} '{name}' in category {category}");
        say(Level::Info, &message);
        Ok((id, Some((self.bot_id(at), guid))))
    }

    /// The active jobs, the oldest first.
    pub fn queue(&mut self, category: &str) -> Vec<Queued> {
        let jobs = self
            .jobs
            .list
            .iter()
            .filter(|job| job.is_active() && is_of(job, category));
        let mut jobs: Vec<Job> = jobs.cloned().collect();
        jobs.sort_by_key(|job| job.added.ticks());
        jobs.into_iter().map(|job| self.queued(job)).collect()
    }

    fn queued(&mut self, job: Job) -> Queued {
        let mut queued = Queued {
            status: "Queued",
            size: job.size,
            missing: job.size,
            speed: 0,
            seconds_left: 0,
            job,
        };
        if queued.job.finishing {
            (queued.status, queued.missing) = ("Moving", 0);
            return queued;
        }
        let packet = queued.job.packet_guid;
        let waits = self.space.is_paused() || self.space.is_held(packet);
        if let Some((_, packet)) = self.find(packet) {
            queued.status = match packet.common.connected {
                true => "Downloading",
                false if waits => "Paused",
                false => "Queued",
            };
        }
        if let Some(file) = self
            .files
            .iter()
            .find(|file| file.packet == Some(packet) && file.size > 0)
        {
            queued.size = file.size;
            queued.missing = (file.size - file.current_size).max(0);
            queued.speed = file.speed;
            queued.seconds_left = if file.speed > 0 { queued.missing / file.speed } else { 0 };
        }
        queued
    }

    /// Whether a transfer of the packet runs.
    pub fn is_sent(&self, packet: Uuid) -> bool {
        self.files.iter().any(|file| file.packet == Some(packet))
    }

    /// The first active job that follows a packet.
    pub fn job_of(&self, packet: Uuid) -> Option<&Job> {
        let mut jobs = self.jobs.list.iter();
        jobs.find(|job| job.is_active() && job.packet_guid == packet)
    }

    /// Removes active jobs: how many there were, and the packets that no other job wants.
    pub fn remove_from_queue(&mut self, ids: &[String]) -> (usize, Vec<Wanted>) {
        let mut stopped = Vec::new();
        let mut removed = self.take_jobs(ids, true);
        for job in &mut removed {
            folders::remove_empty(job);
            let packet = job.packet_guid;
            say(
                Level::Info,
                &format!("RemoveFromQueue() {} for packet {packet}", job.id()),
            );
            if !job.finishing && self.jobs.active(Some(packet)).is_empty() {
                // the bot may no longer have it, but still send it
                let sender = self.files.iter().find(|file| file.packet == Some(packet));
                let sender = sender.map(|file| file.bot);
                let at = self.find(packet).map(|(at, _)| at);
                let at = at.map(|at| self.bot_id(at)).or(sender);
                stopped.extend(at.map(|at| (at, packet)));
            }
        }
        (removed.len(), stopped)
    }

    /// Removes ended jobs. Their files stay.
    pub fn remove_from_history(&mut self, ids: &[String]) -> Vec<Job> {
        self.take_jobs(ids, false)
    }

    fn take_jobs(&mut self, ids: &[String], active: bool) -> Vec<Job> {
        let is_one = |job: &mut Job| job.is_active() == active && ids.iter().any(|id| id == job.id());
        let removed: Vec<Job> = self.jobs.list.extract_if(.., is_one).collect();
        self.jobs.unsaved |= !removed.is_empty();
        removed
    }

    /// Starts a failed job again: the packet to ask for.
    pub fn retry_job(&mut self, id: &str) -> Result<Wanted> {
        let j = self.jobs.list.iter().position(|job| job.id() == id);
        let j = j.ok_or("Unknown job")?;
        let job = self.jobs.list[j].clone();
        if job.state != State::Failed {
            return Err("Only failed jobs can be retried".into());
        }
        let packet = job.packet_guid;
        let (at, _) = self.find(packet).ok_or("The XG packet no longer exists")?;
        let is_same = |other: &Job| other.packet_guid == packet || is_same_file(other, job.title(), job.size);
        if self.jobs.list.iter().any(|other| other.is_active() && is_same(other)) {
            return Err("The XG packet is already being downloaded by another job".into());
        }
        let job = &mut self.jobs.list[j];
        (job.state, job.finishing) = (State::Active, false);
        (job.fail_message, job.left_packets, job.finished) = (None, None, None);
        job.added = NetDate::ago(0);
        say(Level::Info, &format!("Retry() {id} for packet {packet}"));
        self.jobs.moved.remove(&packet);
        self.jobs.unsaved = true;
        Ok((self.bot_id(at), packet))
    }

    /// XG gave a packet up. Its jobs go on with another bot, or fail too; false without a job.
    pub fn job_stopped(&mut self, bot: BotAt, packet: Uuid) -> bool {
        let jobs = self.jobs.active(Some(packet));
        let Some((_, found)) = self.packet(self.bot_id(bot), packet).filter(|_| !jobs.is_empty()) else {
            return !jobs.is_empty();
        };
        let another = sent_by_another(self, found);
        let asked = found.common.enabled_time.ticks();
        for j in jobs {
            let job = &mut self.jobs.list[j];
            if job.finishing {
                continue;
            }
            self.jobs.unsaved = true;
            // one that was started by hand
            if let Some(another) = another {
                let message = format!(
                    "{} follows packet {another}, which is downloading the same file",
                    job.id()
                );
                say(Level::Info, &format!("PacketEnabledChanged() {message}"));
                (job.packet_guid, job.keeps_bot) = (another, true);
                continue;
            }
            let asked = asked.max(job.added.ticks());
            let why = match self.packet(self.bot_id(bot), packet) {
                Some((_, packet)) => why_it_stopped(self, bot, packet, asked),
                None => return true,
            };
            self.next_bot_or_fail(j, &why, None);
        }
        true
    }

    /// The same for a packet that its bot no longer has; `was` says whose it was.
    pub fn job_lost(&mut self, packet: Uuid, was: &Download) -> bool {
        let jobs = self.jobs.active(Some(packet));
        for &j in jobs
            .iter()
            .filter(|&&j| !self.jobs.list[j].finishing)
            .collect::<Vec<_>>()
        {
            self.next_bot_or_fail(j, was.message.as_deref().unwrap_or_default(), Some(was));
        }
        !jobs.is_empty()
    }

    /// A packet that is gone: its jobs say what follows, or the history does.
    pub fn packet_lost(&mut self, packet: Uuid, was: Download) {
        if !self.job_lost(packet, &was) {
            self.ended.push(was);
        }
    }

    fn next_bot_or_fail(&mut self, j: usize, why: &str, was: Option<&Download>) {
        self.jobs.unsaved = true;
        let job = self.jobs.list[j].clone();
        let mut next: Option<(bool, Uuid, String)> = None;
        for guid in job
            .other_packets
            .iter()
            .flatten()
            .filter(|guid| **guid != job.packet_guid)
        {
            // it may have another file by now
            if let Some((at, packet)) = self.find(*guid)
                && is_same_file(&job, packet.title(), packet.best_size())
            {
                let online = self.bot(at).common.connected;
                if next.as_ref().is_none_or(|(before, ..)| online && !before) {
                    next = Some((online, *guid, self.bot_name(at)));
                }
            }
        }
        match next {
            Some((_, next, bot)) => self.jobs.go_on(j, next, &bot, why),
            None => self.fail_job(j, why, was),
        }
    }

    fn fail_job(&mut self, j: usize, why: &str, was: Option<&Download>) {
        let job = &mut self.jobs.list[j];
        let packet = job.packet_guid;
        say(Level::Warn, &format!("Fail() {} for packet {packet}: {why}", job.id()));
        (job.state, job.finishing) = (State::Failed, false);
        job.fail_message = Some(why.into());
        job.finished = Some(NetDate::ago(0));
        folders::remove_empty(job);
        if let Some(connect) = self.jobs.connect.clone() {
            let title = self.jobs.list[j].title().to_string();
            let at = self.find(packet).map(|(at, _)| at);
            let bot = at.map(|at| self.bot_id(at));
            let found = bot.and_then(|bot| self.packet(bot, packet));
            let event = match found {
                Some(((at, _), packet)) => {
                    let server = &self.servers[at.0];
                    connect::Event::of_packet(Kind::Failure, server, &server.channels[at.1], self.bot(at), packet)
                }
                None => connect::Event {
                    packet: Some(packet),
                    ..connect::Event::new(Kind::Failure, &title)
                },
            };
            connect.publish(connect::Event {
                message: Some(why.into()),
                ..event
            });
        }
        self.end_job(j, was);
    }

    fn complete_job(&mut self, j: usize, path: &Path, size: i64, was: Option<&Download>) {
        let job = &mut self.jobs.list[j];
        say(
            Level::Info,
            &format!("Complete() {} stored at {}", job.id(), path.display()),
        );
        if !folders::is_in_its_folder(job, path) {
            (job.job_folder, job.job_folder_real_path) = (None, None);
        }
        (job.state, job.finishing) = (State::Completed, false);
        job.storage_path = Some(path.to_string_lossy().into());
        job.file_name = path.file_name().map(|name| name.to_string_lossy().into());
        job.finished = Some(NetDate::ago(0));
        job.size = size;
        self.end_job(j, was);
    }

    fn end_job(&mut self, j: usize, was: Option<&Download>) {
        self.jobs.unsaved = true;
        let name = |name: &Option<Box<str>>| name.as_deref().map(String::from);
        let (bot, network) = match was {
            Some(was) if was.bot.is_some() => (name(&was.bot), name(&was.network)),
            _ => self.sender(self.jobs.list[j].packet_guid),
        };
        let job = &self.jobs.list[j];
        let text = |text: &Option<String>| text.as_deref().map(Into::into);
        let completed = job.state == State::Completed;
        self.ended.push(Download {
            nzo_id: text(&job.id),
            name: text(&job.title),
            manual: false,
            client: text(&job.client),
            category: text(&job.category),
            bot: bot.map(Into::into),
            network: network.map(Into::into),
            size: job.size,
            started: Some(job.added),
            finished: job.finished.unwrap_or_else(|| NetDate::ago(0)),
            completed,
            message: text(&job.fail_message).filter(|_| !completed),
            path: text(&job.storage_path).filter(|_| completed),
        });
    }

    /// The file of these packets is complete, before it is moved.
    pub fn job_finishing(&mut self, file: &str, size: i64, packets: &[Uuid]) {
        for job in &mut self.jobs.list {
            if job.is_active() && packets.contains(&job.packet_guid) {
                say(
                    Level::Info,
                    &format!("FileFinishing() {} downloaded, moving {file}", job.id()),
                );
                job.finishing = true;
                job.file_name = Some(file_name(file));
                job.size = size;
                self.jobs.unsaved = true;
            }
        }
    }

    /// The jobs of a complete file.
    pub fn jobs_of(&self, file: &str, size: i64) -> Vec<usize> {
        let jobs = self.jobs.list.iter().enumerate();
        jobs.filter(|(_, job)| is_file_of(job, file, size))
            .map(|(j, _)| j)
            .collect()
    }

    /// The file is where it goes, or stays in the Temporary Folder: false without a job. `was` says who sent it.
    pub fn job_moved(&mut self, file: &str, size: i64, path: Option<&Path>, was: &Download) -> bool {
        let jobs = self.jobs_of(file, size);
        for &j in &jobs {
            match path {
                Some(path) => self.complete_job(j, path, size, Some(was)),
                None => self.fail_job(
                    j,
                    "XG could not move the finished file into its download folder",
                    Some(was),
                ),
            }
        }
        !jobs.is_empty()
    }

    /// What to look for when XG does not know what happened to the file of a job: its names. None when the
    /// bot has still to send it.
    fn lost(&mut self, j: usize) -> Option<(Job, Vec<String>)> {
        let job = self.jobs.list[j].clone();
        let packet = self.find(job.packet_guid).map(|(_, packet)| packet);
        if packet.is_some_and(|packet| packet.common.enabled) && !job.finishing {
            return None;
        }
        let of_packet = packet.map(|packet| [packet.real_name.as_deref(), packet.common.name.as_deref()]);
        let of_packet = of_packet.into_iter().flatten().flatten();
        let of_packet = of_packet.filter(|name| !name.is_empty()).map(file_name);
        let names = job.file_name.iter().filter(|name| !name.is_empty()).cloned();
        let names = names.chain(of_packet).collect();
        Some((job, names))
    }

    fn settle(&mut self, j: usize, found: Option<(PathBuf, i64)>) {
        let packet = self.jobs.list[j].packet_guid;
        if let Some((path, size)) = found {
            self.complete_job(j, &path, size, None);
        } else if self.find(packet).is_some() {
            // XG was killed before the packet was stored as wanted: watch() asks for it
            self.jobs.list[j].finishing = false;
            self.jobs.unsaved = true;
        } else {
            self.fail_job(j, "The XG packet no longer exists", None);
        }
    }

    /// Whether the bot of a job has to be left, or asked: the packet to stop and the one to start.
    fn check_job(&mut self, j: usize, now: i64) -> (Option<Wanted>, Option<Wanted>) {
        let guid = self.jobs.list[j].packet_guid;
        if self.is_sent(guid) {
            // also one that the bot no longer has, or that has another name now
            self.jobs.since.insert(guid, now);
            return (None, None);
        }
        let Some((at, packet)) = self.find(guid) else {
            // it went before XG asked for it
            self.next_bot_or_fail(j, "The packet was removed from the bot", None);
            return (None, None);
        };
        let (is_wanted, is_connected) = (packet.common.enabled, packet.common.connected);
        let wanted = (self.bot_id(at), guid);
        if !is_wanted {
            self.jobs.since.insert(guid, now);
            return (None, Some(wanted));
        }
        let (_, packet) = self.packet(wanted.0, guid).expect("it was found");
        // XG asks no bot while it is paused, nor for a packet that is held: the time stands still
        let (is_paused, is_held) = (self.space.is_paused(), self.space.is_held(guid));
        if !is_connected
            && !is_paused
            && !is_held
            && let Some(busy) = busy_with(self, at, packet)
            && let Some(free) = self.move_to_free_bot(j, &busy, false, now)
        {
            return (Some(wanted), Some(free));
        }
        let bot = self.bot(at);
        let bot_guid = bot.common.guid;
        if is_paused || bot.packets.iter().any(|packet| packet.common.connected) {
            self.jobs.since.insert(bot_guid, now);
            return (None, None);
        }
        if is_held {
            self.jobs.since.insert(guid, now);
            return (None, None);
        }
        let jobs = &self.jobs;
        let times = [jobs.since.get(&bot_guid), jobs.since.get(&guid)];
        let since = times.into_iter().flatten().fold(jobs.started, |a, b| a.max(*b));
        let since = since.max(jobs.list[j].added.ticks());
        let minutes = |ticks: i64| (ticks as f64 / (60 * NetDate::PER_SECOND) as f64 * 10.0).round_ties_even() / 10.0;
        let (silent, for_free) = (jobs.silent, jobs.silent / 3);
        if now - since >= for_free {
            let does = match bot.state {
                BotState::Waiting => "keeps the request in its queue",
                _ => "did not send the file",
            };
            let why = format!("the bot {does} for {} minutes", minutes(for_free));
            if let Some(free) = self.move_to_free_bot(j, &why, true, now) {
                return (Some(wanted), Some(free));
            }
        }
        let bot = self.bot(at);
        if now - since < silent || bot.last_message_time.utc_ticks() > since {
            return (None, None);
        }
        let why = format!(
            "The bot {} did not answer XG's requests for {} minutes (it may be offline, overloaded or ignoring XG)",
            bot.common.name(),
            minutes(silent)
        );
        // also those of other categories
        for j in self.jobs.active(Some(guid)) {
            self.next_bot_or_fail(j, &why, None);
        }
        (Some(wanted), None)
    }

    /// Moves a job, with those of other categories that wait for the same packet.
    fn move_to_free_bot(&mut self, j: usize, why: &str, had_its_turn: bool, now: i64) -> Option<Wanted> {
        let jobs = self.jobs.active(Some(self.jobs.list[j].packet_guid));
        if jobs.iter().any(|j| self.jobs.list[*j].keeps_bot) {
            return None;
        }
        let job = self.jobs.list[j].clone();
        let (at, free) = self.free_bot(&job)?;
        let bot = self.bot_name(at);
        for j in jobs {
            move_to(&mut self.jobs.list[j], (free, &bot), why, had_its_turn);
        }
        self.jobs.moved.insert(free);
        self.jobs.since.insert(free, now);
        self.jobs.unsaved = true;
        Some((self.bot_id(at), free))
    }
}

pub const GONE: &str = "Unknown XG packet, it may have been removed from the bot";

/// A file on its way to the Download Folder does not know its packets any more.
fn is_file_of(job: &Job, file: &str, size: i64) -> bool {
    job.is_active()
        && job.finishing
        && job.size == size
        // cleaned again: XG 4.0 stored some characters that this one does not
        && job.file_name.as_ref().is_some_and(|name| file_name(name) == file_name(file))
}

/// The jobs of the last run. With a new history those that ended go into it.
pub fn load(app: &App, path: &Path, history_is_new: bool) {
    let mut model = app.model.lock().unwrap();
    model.jobs.list = file::load(path);
    if history_is_new {
        let ended = model.jobs.list.iter().enumerate().filter(|(_, job)| !job.is_active());
        let mut ended: Vec<(Option<i64>, usize)> =
            ended.map(|(j, job)| (job.finished.map(NetDate::ticks), j)).collect();
        ended.sort();
        for (_, j) in ended {
            model.end_job(j, None);
        }
    }
}

/// The folder that a complete file goes to. It is made without the lock: a disk may sleep, a share hang.
pub async fn folder_of(app: &App, file: &str, size: i64) -> Option<PathBuf> {
    let (folders, mut job) = {
        let model = app.model.lock().unwrap();
        let j = *model.jobs_of(file, size).first()?;
        (model.jobs.folders.clone(), model.jobs.list[j].clone())
    };
    let make = move || (folders.of_job(&mut job), job);
    let (folder, job) = spawn_blocking(make).await.ok()?;
    let jobs = &mut app.model.lock().unwrap().jobs;
    if let Some(known) = jobs.list.iter_mut().find(|known| known.id == job.id) {
        // a file that waits for space comes here at every look
        jobs.unsaved |= known.job_folder != job.job_folder || known.job_folder_real_path != job.job_folder_real_path;
        (known.job_folder, known.job_folder_real_path) = (job.job_folder, job.job_folder_real_path);
    }
    Some(folder)
}

/// A complete file is gone from the Temporary Folder: its jobs may have it already.
pub async fn file_missing(app: &App, file: &str, size: i64) {
    let (folders, lost) = {
        let mut model = app.model.lock().unwrap();
        let jobs = model.jobs_of(file, size);
        let lost: Vec<_> = jobs.into_iter().filter_map(|j| model.lost(j)).collect();
        (model.jobs.folders.clone(), lost)
    };
    let look = move || {
        let found = lost.into_iter().map(|(job, names)| (folders.find(&job, &names), job));
        found.collect::<Vec<_>>()
    };
    for (found, job) in spawn_blocking(look).await.unwrap_or_default() {
        let mut model = app.model.lock().unwrap();
        let mut jobs = model.jobs.list.iter();
        if let Some(j) = jobs.position(|known| known.is_active() && known.id == job.id) {
            model.settle(j, found);
        }
    }
}

/// Settles what happened to them, once the complete files are known.
pub fn start(app: &App) {
    let mut model = app.model.lock().unwrap();
    // without the right folders nobody knows what happened to them: they wait
    let unknown = app.downloads.wrong_folder.is_some();
    for j in model.jobs.active(None).into_iter().filter(|_| !unknown) {
        let is_moving = {
            let job = &model.jobs.list[j];
            model
                .files
                .iter()
                .any(|file| file.common.connected && is_file_of(job, file.common.name(), file.size))
        };
        if !is_moving && let Some((job, names)) = model.lost(j) {
            let found = model.jobs.folders.find(&job, &names);
            model.settle(j, found);
        }
    }
    let active = model.jobs.active(None).len();
    let ended = model.jobs.list.len() - active;
    say(
        Level::Info,
        &format!("Start() tracking {active} active and {ended} finished compatibility jobs"),
    );
}

/// Looks again and again whether the bots do what the jobs wait for.
pub fn watch(app: &Arc<App>) {
    let silent = app.model.lock().unwrap().jobs.silent / NetDate::PER_SECOND;
    let interval = Duration::from_secs((silent / 4).clamp(5, 60) as u64);
    let (watched, runtime) = (app.clone(), Handle::current());
    app.scheduler.add(scheduler::Job {
        class: "SilentBotCheck",
        name: "SilentBots",
        group: "WebserverPlugin",
        first: interval,
        interval,
        task: Some(Task {
            name: "CheckSilentBots",
            title: "Check Silent Bots",
            on_demand: true,
            schedule: None,
        }),
        work: Box::new(move |_| {
            runtime.block_on(check(&watched, now()));
            Ok(true)
        }),
    });
}

pub async fn check(app: &Arc<App>, now: i64) {
    let ids: Vec<String> = {
        let jobs = &app.model.lock().unwrap().jobs;
        jobs.active(None)
            .into_iter()
            .map(|j| jobs.list[j].id().into())
            .collect()
    };
    for id in ids {
        let (stop, start) = {
            let mut model = app.model.lock().unwrap();
            let mut jobs = model.jobs.list.iter();
            match jobs.position(|job| job.is_active() && !job.finishing && job.id() == id) {
                Some(j) => model.check_job(j, now),
                None => continue,
            }
        };
        if let Some((bot, packet)) = stop {
            downloads::withdraw(app, bot, packet);
        }
        if let Some((bot, packet)) = start {
            downloads::enable(app, bot, packet);
        }
        // it can take a while with many jobs
        tokio::task::yield_now().await;
    }
}

/// Writes the jobs if they changed. After a failure the next call tries again.
pub fn save(model: &Mutex<Model>, path: &Path) {
    let json = {
        let jobs = &mut model.lock().unwrap().jobs;
        if !jobs.unsaved {
            return;
        }
        let mut ended: Vec<i64> = jobs.list.iter().filter_map(|job| Some(job.finished?.ticks())).collect();
        if ended.len() > MAX_ENDED {
            ended.sort_unstable();
            let oldest = ended[ended.len() - MAX_ENDED];
            jobs.list
                .retain(|job| job.is_active() || job.finished.is_some_and(|finished| finished.ticks() >= oldest));
        }
        jobs.unsaved = false;
        file::to_json(&jobs.list)
    };
    let written = file::save(path, &json);
    let jobs = &mut model.lock().unwrap().jobs;
    if let Err(error) = &written {
        jobs.unsaved = true;
        if !jobs.failed_writes {
            let path = path.display();
            say(
                Level::Error,
                &format!("Save() can not persist compatibility jobs to {path}: {error}"),
            );
        }
    }
    jobs.failed_writes = written.is_err();
}

/// `XG_COMPAT_SILENT_BOT_SECONDS`
pub fn silent_seconds() -> Option<i32> {
    environment::variable("XG_COMPAT_SILENT_BOT_SECONDS")?
        .trim()
        .parse()
        .ok()
}
