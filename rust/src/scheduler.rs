//! What XG does again and again, each at its interval, and System › Tasks: when a job ran and runs next,
//! a run on demand, and the last runs. A job never runs twice at once: a run that is due while one is
//! going is left out. One that fails is logged and runs again after its interval.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde::Serialize;
use serde_json::{Map, Value};
use tokio::sync::Notify;
use tokio::task::{AbortHandle, spawn_blocking};
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::log::{Level, log};
use crate::model::iso;

/// the runs that the page shows
const COMMANDS_KEPT: usize = 50;
/// a job that runs more often is not among them: it would push everything else out
const QUEUED_SHORTEST: Duration = Duration::from_secs(5 * 60);

pub struct Job {
    /// what is logged when it is added: the class, the name and the group
    pub class: &'static str,
    pub name: &'static str,
    pub group: &'static str,
    /// after this time it runs first
    pub first: Duration,
    pub interval: Duration,
    /// what System › Tasks says of it; none when it is not there
    pub task: Option<Task>,
    /// The work, on a thread of its own; true for a run on demand. False when there was nothing to do:
    /// that is no run then.
    pub work: Work,
}

pub type Work = Box<dyn Fn(bool) -> Result<bool, String> + Send + Sync>;

pub struct Task {
    /// what a run on demand asks for
    pub name: &'static str,
    pub title: &'static str,
    pub on_demand: bool,
    /// for a job that only looks whether the task is due: the interval of the task, and when it is due;
    /// none for the next look
    pub schedule: Option<Schedule>,
}

pub type Schedule = Box<dyn Fn() -> (Duration, Option<SystemTime>) + Send + Sync>;

#[derive(Default)]
pub struct Scheduler {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// in the order they were added, which numbers the tasks
    jobs: Vec<Entry>,
    commands: Vec<Command>,
    last_command: i32,
    stopped: bool,
}

struct Entry {
    job: Arc<Job>,
    timer: AbortHandle,
    /// starts the interval again
    again: Arc<Notify>,
    next: SystemTime,
    /// start and end of the last run that ended
    last: Option<(SystemTime, SystemTime)>,
    /// the command of the run that is going
    current: Option<i32>,
}

/// A run of a task.
#[derive(Clone)]
struct Command {
    id: i32,
    name: &'static str,
    title: &'static str,
    manual: bool,
    /// whether the page shows it
    shown: bool,
    queued: SystemTime,
    started: Option<SystemTime>,
    /// when it ended, and why it failed
    ended: Option<(SystemTime, Option<String>)>,
}

/// As /api/v1 has a task: the interval in minutes, the duration in seconds.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskResource {
    pub id: i32,
    pub name: &'static str,
    pub task_name: &'static str,
    interval: f64,
    last_execution: Option<String>,
    last_start_time: Option<String>,
    last_duration: Option<f64>,
    next_execution: String,
    can_run_now: bool,
    is_running: bool,
}

/// As /api/v1 has a run.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandResource {
    pub id: i32,
    /// that of the task
    pub name: &'static str,
    command_name: &'static str,
    message: Option<String>,
    body: Map<String, Value>,
    status: &'static str,
    trigger: &'static str,
    queued: String,
    started: Option<String>,
    ended: Option<String>,
    duration: Option<f64>,
}

/// The answer to a run on demand.
pub enum RunNow {
    Started(CommandResource),
    /// the run that is going: no second one is started
    Running(CommandResource),
    NotOnDemand,
    Unknown,
}

fn rounded(number: f64, digits: i32) -> f64 {
    let scale = 10f64.powi(digits);
    (number * scale).round() / scale
}

fn seconds((start, end): (SystemTime, SystemTime)) -> f64 {
    rounded(end.duration_since(start).unwrap_or_default().as_secs_f64(), 3)
}

impl Command {
    fn resource(&self) -> CommandResource {
        let status = match &self.ended {
            Some((_, None)) => "completed",
            Some((_, Some(_))) => "failed",
            None if self.started.is_some() => "started",
            None => "queued",
        };
        let ended = self.ended.as_ref().map(|(time, _)| *time);
        CommandResource {
            id: self.id,
            name: self.name,
            command_name: self.title,
            message: self
                .ended
                .as_ref()
                .map(|(_, error)| error.clone().unwrap_or_else(|| "Completed".into())),
            body: Map::new(),
            status,
            trigger: if self.manual { "manual" } else { "scheduled" },
            queued: iso(self.queued),
            started: self.started.map(iso),
            ended: ended.map(iso),
            duration: self.started.zip(ended).map(seconds),
        }
    }
}

impl State {
    /// Notes a run of a job and takes its number.
    fn begin(&mut self, index: usize, manual: bool) -> i32 {
        let now = SystemTime::now();
        self.last_command += 1;
        let entry = &mut self.jobs[index];
        entry.current = Some(self.last_command);
        let task = entry.job.task.as_ref();
        self.commands.push(Command {
            id: self.last_command,
            name: task.map_or("", |task| task.name),
            title: task.map_or("", |task| task.title),
            manual,
            shown: task.is_some() && (manual || entry.job.interval >= QUEUED_SHORTEST),
            queued: now,
            started: (!manual).then_some(now),
            ended: None,
        });
        self.last_command
    }

    fn end(&mut self, index: usize, id: i32, result: Result<bool, String>) {
        self.jobs[index].current = None;
        let Some(at) = self.commands.iter().position(|command| command.id == id) else {
            return;
        };
        let now = SystemTime::now();
        let command = &mut self.commands[at];
        let found_nothing = result == Ok(false);
        command.ended = Some((now, result.err()));
        if !found_nothing {
            self.jobs[index].last = Some((command.started.unwrap_or(now), now));
        }
        // a look that found nothing to do must push no run out
        if found_nothing || !command.shown {
            self.commands.remove(at);
        }
        self.trim();
    }

    /// The oldest runs that ended go.
    fn trim(&mut self) {
        while self.commands.iter().filter(|command| command.shown).count() > COMMANDS_KEPT
            && let Some(at) = self.commands.iter().position(|command| command.ended.is_some())
        {
            self.commands.remove(at);
        }
    }
}

impl Scheduler {
    /// Adds a job, which runs from now on.
    pub fn add(self: &Arc<Scheduler>, job: Job) {
        let mut state = self.state.lock().unwrap();
        let about = format!("AddJob({}, {}, {})", job.class, job.name, job.group);
        let same = |entry: &Entry| (entry.job.name, entry.job.group) == (job.name, job.group);
        if state.stopped {
            return;
        }
        if state.jobs.iter().any(same) {
            log(Level::Error, "AWorker", &format!("{about} already exists"));
            return;
        }
        log(Level::Info, "AWorker", &about);
        let (index, again) = (state.jobs.len(), Arc::new(Notify::new()));
        let timer = tokio::spawn(self.clone().tick(index, job.first, job.interval, again.clone()));
        state.jobs.push(Entry {
            next: SystemTime::now() + job.first,
            job: Arc::new(job),
            timer: timer.abort_handle(),
            again,
            last: None,
            current: None,
        });
    }

    async fn tick(self: Arc<Scheduler>, index: usize, first: Duration, interval: Duration, again: Arc<Notify>) {
        let mut timer = interval_at(Instant::now() + first, interval);
        // after a time asleep it runs once, not once for each interval
        timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = timer.tick() => {}
                () = again.notified() => {
                    timer.reset();
                    continue;
                }
            }
            let mut state = self.state.lock().unwrap();
            let entry = &mut state.jobs[index];
            entry.next = SystemTime::now() + interval;
            if entry.current.is_some() {
                let key = key(&entry.job);
                log(
                    Level::Debug,
                    "Scheduler",
                    &format!("Fire({key}) skipped: a run is going"),
                );
                continue;
            }
            let id = state.begin(index, false);
            tokio::spawn(self.clone().run(index, id, false));
        }
    }

    async fn run(self: Arc<Scheduler>, index: usize, id: i32, on_demand: bool) {
        let job = {
            let mut state = self.state.lock().unwrap();
            if let Some(command) = state.commands.iter_mut().find(|command| command.id == id) {
                command.started.get_or_insert_with(SystemTime::now);
            }
            state.jobs[index].job.clone()
        };
        let work = job.clone();
        let result = match spawn_blocking(move || (work.work)(on_demand)).await {
            // what was asked for ran, whatever it found
            Ok(result) => result.map(|executed| executed || on_demand),
            Err(error) => Err(error.to_string()),
        };
        let mut state = self.state.lock().unwrap();
        // a stop ends a backup in the middle
        if let Err(error) = &result
            && !state.stopped
        {
            log(Level::Error, "Scheduler", &format!("Run({}): {error}", key(&job)));
        }
        state.end(index, id, result);
        if on_demand {
            let entry = &mut state.jobs[index];
            entry.next = SystemTime::now() + job.interval;
            entry.again.notify_one();
        }
    }

    /// No job starts from now on; what runs ends on its own.
    pub fn stop(&self) {
        let mut state = self.state.lock().unwrap();
        state.stopped = true;
        for entry in &state.jobs {
            entry.timer.abort();
        }
    }

    /// The tasks by their title. It may ask the disk, so not on the thread of the web server.
    pub fn tasks(&self) -> Vec<TaskResource> {
        let mut tasks = Vec::new();
        {
            let state = self.state.lock().unwrap();
            if state.stopped {
                return Vec::new();
            }
            let listed = state.jobs.iter().filter(|entry| entry.job.task.is_some());
            for (id, entry) in (1..).zip(listed) {
                let running = entry
                    .current
                    .and_then(|id| state.commands.iter().find(|command| command.id == id));
                tasks.push((id, entry.job.clone(), entry.next, entry.last, running.is_some()));
            }
        }
        let mut tasks: Vec<TaskResource> = tasks
            .into_iter()
            .filter_map(|(id, job, mut next, last, running)| {
                let task = job.task.as_ref()?;
                let mut interval = job.interval;
                if let Some(schedule) = &task.schedule {
                    let due;
                    (interval, due) = schedule();
                    next = first_look(next, job.interval, due);
                }
                Some(TaskResource {
                    id,
                    name: task.title,
                    task_name: task.name,
                    interval: rounded(interval.as_secs_f64() / 60.0, 4),
                    last_execution: last.map(|(_, end)| iso(end)),
                    last_start_time: last.map(|(start, _)| iso(start)),
                    last_duration: last.map(seconds),
                    next_execution: iso(next),
                    can_run_now: task.on_demand,
                    is_running: running,
                })
            })
            .collect();
        tasks.sort_by_key(|task| task.name.to_uppercase());
        tasks
    }

    /// The runs that go, then those that wait, then those that ended, each the newest first.
    pub fn commands(&self) -> Vec<CommandResource> {
        let state = self.state.lock().unwrap();
        let mut shown: Vec<&Command> = state.commands.iter().filter(|command| command.shown).collect();
        shown.sort_by_key(|command| {
            let order = match command {
                Command { ended: Some(_), .. } => 2,
                Command { started: None, .. } => 1,
                _ => 0,
            };
            (order, std::cmp::Reverse(command.id))
        });
        shown.into_iter().map(Command::resource).collect()
    }

    /// Also one that runs and is not shown.
    pub fn command(&self, id: i32) -> Option<CommandResource> {
        let state = self.state.lock().unwrap();
        state
            .commands
            .iter()
            .find(|command| command.id == id)
            .map(Command::resource)
    }

    /// Runs the task of this name, in any case, now, and answers at once.
    pub fn run_now(self: &Arc<Scheduler>, name: &str) -> RunNow {
        let mut state = self.state.lock().unwrap();
        let named = |entry: &Entry| {
            let task = entry.job.task.as_ref();
            task.is_some_and(|task| task.name.eq_ignore_ascii_case(name))
        };
        let Some(index) = state.jobs.iter().position(named).filter(|_| !state.stopped) else {
            return RunNow::Unknown;
        };
        let entry = &state.jobs[index];
        if entry.job.task.as_ref().is_some_and(|task| !task.on_demand) {
            return RunNow::NotOnDemand;
        }
        let running = entry.current;
        if let Some(command) = state.commands.iter_mut().find(|command| Some(command.id) == running) {
            // asked for, it is shown now
            command.shown = true;
            let command = command.resource();
            state.trim();
            return RunNow::Running(command);
        }
        let id = state.begin(index, true);
        tokio::spawn(self.clone().run(index, id, true));
        drop(state);
        self.command(id).map_or(RunNow::Unknown, RunNow::Started)
    }
}

fn key(job: &Job) -> String {
    format!("{}.{}", job.group, job.name)
}

/// The first look at or after the time a task is due.
fn first_look(next: SystemTime, interval: Duration, due: Option<SystemTime>) -> SystemTime {
    let late = due.and_then(|due| due.duration_since(next).ok()).unwrap_or_default();
    let looks = late.as_nanos().div_ceil(interval.as_nanos().max(1));
    next + interval * u32::try_from(looks).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::sync::Condvar;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);
    const MINUTE: Duration = Duration::from_secs(60);

    /// What a job of a test does: it counts its runs and waits while it is shut.
    #[derive(Default)]
    struct Gate {
        shut: Mutex<bool>,
        opened: Condvar,
        runs: AtomicU32,
        on_demand: AtomicU32,
    }

    impl Gate {
        fn new(shut: bool) -> Arc<Gate> {
            let gate = Gate::default();
            *gate.shut.lock().unwrap() = shut;
            Arc::new(gate)
        }

        fn open(&self) {
            *self.shut.lock().unwrap() = false;
            self.opened.notify_all();
        }

        fn runs(&self) -> u32 {
            self.runs.load(Ordering::SeqCst)
        }
    }

    fn job(name: &'static str, first: Duration, interval: Duration, gate: &Arc<Gate>) -> Job {
        let gate = gate.clone();
        Job {
            class: "Test",
            name,
            group: "test",
            first,
            interval,
            task: Some(Task {
                name,
                title: name,
                on_demand: true,
                schedule: None,
            }),
            work: Box::new(move |on_demand| {
                gate.runs.fetch_add(1, Ordering::SeqCst);
                gate.on_demand.fetch_add(on_demand.into(), Ordering::SeqCst);
                let shut = gate.shut.lock().unwrap();
                drop(gate.opened.wait_while(shut, |shut| *shut).unwrap());
                Ok(true)
            }),
        }
    }

    async fn until(condition: impl Fn() -> bool) {
        for _ in 0..500 {
            if condition() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("it did not happen");
    }

    fn started(answer: RunNow) -> CommandResource {
        match answer {
            RunNow::Started(command) => command,
            _ => panic!("it did not start"),
        }
    }

    fn status(scheduler: &Scheduler, id: i32) -> &'static str {
        scheduler.command(id).map_or("gone", |command| command.status)
    }

    /// Runs a task to its end.
    async fn run(scheduler: &Arc<Scheduler>, name: &str) -> i32 {
        let id = started(scheduler.run_now(name)).id;
        until(|| !["queued", "started"].contains(&status(scheduler, id))).await;
        id
    }

    #[tokio::test]
    async fn the_tasks() {
        let (scheduler, gate) = (Arc::new(Scheduler::default()), Gate::new(false));
        scheduler.add(job("bravo", HOUR, MINUTE * 20, &gate));
        let mut unlisted = job("unlisted", HOUR, HOUR, &gate);
        unlisted.task = None;
        scheduler.add(unlisted);
        scheduler.add(job("Alpha", HOUR, MINUTE / 8, &gate));
        // it is there already
        scheduler.add(job("bravo", HOUR, HOUR, &gate));

        let tasks = scheduler.tasks();
        let about: Vec<_> = tasks.iter().map(|task| (task.id, task.name, task.interval)).collect();
        assert_eq!(about, [(2, "Alpha", 0.125), (1, "bravo", 20.0)]);
        assert!(tasks[0].last_execution.is_none() && tasks[0].last_duration.is_none());
        let next = &tasks[0].next_execution;
        assert!(*next > iso(SystemTime::now() + HOUR - MINUTE) && *next < iso(SystemTime::now() + HOUR));
        scheduler.stop();
        assert!(scheduler.tasks().is_empty());
        assert!(matches!(scheduler.run_now("bravo"), RunNow::Unknown));
    }

    #[tokio::test]
    async fn a_scheduled_run() {
        let (scheduler, gate) = (Arc::new(Scheduler::default()), Gate::new(true));
        scheduler.add(job("job", Duration::ZERO, HOUR, &gate));
        until(|| gate.runs() == 1).await;
        let task = || scheduler.tasks().remove(0);
        // the times are those of the last run that ended
        assert!(task().is_running && task().last_start_time.is_none());
        assert_eq!(scheduler.commands()[0].status, "started");
        gate.open();
        until(|| !task().is_running).await;
        let command = scheduler.commands().remove(0);
        assert_eq!((command.trigger, command.status), ("scheduled", "completed"));
        assert_eq!(command.message.as_deref(), Some("Completed"));
        assert_eq!(
            (task().last_start_time, task().last_execution),
            (command.started, command.ended)
        );
        assert!(Some(task().next_execution) > task().last_execution);
    }

    #[tokio::test]
    async fn a_run_on_demand_and_no_second_one() {
        let (scheduler, gate) = (Arc::new(Scheduler::default()), Gate::new(true));
        scheduler.add(job("Job", Duration::from_millis(100), Duration::from_millis(50), &gate));
        let first = started(scheduler.run_now("jOB"));
        assert_eq!((first.name, first.trigger, first.status), ("Job", "manual", "queued"));
        until(|| status(&scheduler, first.id) == "started").await;
        // those of its schedule come meanwhile
        tokio::time::sleep(Duration::from_millis(400)).await;
        let RunNow::Running(second) = scheduler.run_now("Job") else {
            panic!("a second run")
        };
        assert_eq!((second.id, gate.runs()), (first.id, 1));
        assert_eq!(scheduler.commands().len(), 1);
        gate.open();
        // and go on
        until(|| gate.runs() > 2).await;
        assert_eq!(gate.on_demand.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn the_next_run_is_an_interval_after_one_on_demand() {
        let (scheduler, gate) = (Arc::new(Scheduler::default()), Gate::new(false));
        scheduler.add(job("Job", MINUTE, HOUR, &gate));
        run(&scheduler, "Job").await;
        assert!(scheduler.tasks()[0].next_execution > iso(SystemTime::now() + HOUR - MINUTE));
        let newer = run(&scheduler, "Job").await;
        assert_eq!(scheduler.commands()[0].id, newer);
    }

    #[tokio::test]
    async fn what_may_not_run_now() {
        let (scheduler, gate) = (Arc::new(Scheduler::default()), Gate::new(false));
        let mut fixed = job("Fixed", HOUR, HOUR, &gate);
        fixed.task.as_mut().unwrap().on_demand = false;
        scheduler.add(fixed);
        assert!(matches!(scheduler.run_now("Fixed"), RunNow::NotOnDemand));
        assert!(matches!(scheduler.run_now("Other"), RunNow::Unknown));
        assert!(scheduler.commands().is_empty());
    }

    #[tokio::test]
    async fn a_failed_run_and_the_next_one() {
        let (scheduler, gate) = (Arc::new(Scheduler::default()), Gate::new(false));
        let mut failing = job("Failing", Duration::ZERO, Duration::from_millis(20), &gate);
        let runs = gate.clone();
        failing.work = Box::new(move |_| match runs.runs.fetch_add(1, Ordering::SeqCst) {
            0 => panic!("a job that breaks on purpose"),
            _ => Err("a job that fails on purpose".into()),
        });
        scheduler.add(failing);
        until(|| gate.runs() > 2).await;
        until(|| !scheduler.tasks()[0].is_running).await;
        let id = std::cell::Cell::new(0);
        until(|| match scheduler.run_now("Failing") {
            RunNow::Started(command) => {
                id.set(command.id);
                true
            }
            _ => false,
        })
        .await;
        let id = id.get();
        until(|| status(&scheduler, id) == "failed").await;
        let message = scheduler.command(id).unwrap().message;
        assert_eq!(message.as_deref(), Some("a job that fails on purpose"));
        assert!(scheduler.tasks()[0].last_execution.is_some());
    }

    #[tokio::test]
    async fn the_last_runs_are_kept() {
        let (scheduler, gate) = (Arc::new(Scheduler::default()), Gate::new(false));
        scheduler.add(job("Job", HOUR, HOUR, &gate));
        let mut last = 0;
        for _ in 0..COMMANDS_KEPT + 5 {
            last = run(&scheduler, "Job").await;
        }
        let ids = |commands: Vec<CommandResource>| commands.iter().map(|command| command.id).collect::<Vec<_>>();
        let shown = ids(scheduler.commands());
        assert_eq!((shown.len(), shown[0]), (COMMANDS_KEPT, last));
        assert!(scheduler.command(1).is_none());

        // a look that finds nothing to do is no run, and pushes none out; one on demand is
        let look = Gate::new(false);
        let (mut check, runs) = (job("Look", Duration::ZERO, HOUR, &look), look.clone());
        check.work = Box::new(move |_| {
            runs.runs.fetch_add(1, Ordering::SeqCst);
            Ok(false)
        });
        scheduler.add(check);
        until(|| look.runs() == 1 && !scheduler.tasks()[1].is_running).await;
        assert_eq!(ids(scheduler.commands()), shown);
        assert!(scheduler.tasks()[1].last_execution.is_none());
        let id = run(&scheduler, "Look").await;
        assert_eq!(scheduler.commands()[0].id, id);
        assert!(scheduler.tasks()[1].last_execution.is_some());
    }

    #[tokio::test]
    async fn a_run_of_a_frequent_job_is_shown_when_it_is_asked_for() {
        let (scheduler, gate) = (Arc::new(Scheduler::default()), Gate::new(true));
        scheduler.add(job("Job", Duration::ZERO, MINUTE * 4, &gate));
        until(|| gate.runs() == 1).await;
        assert!(scheduler.commands().is_empty());
        let RunNow::Running(going) = scheduler.run_now("Job") else {
            panic!("a second run")
        };
        assert_eq!((going.trigger, going.status), ("scheduled", "started"));
        assert_eq!(scheduler.commands()[0].id, going.id);
        gate.open();
        until(|| status(&scheduler, going.id) == "completed").await;
        assert_eq!(gate.runs(), 1);
    }

    #[test]
    fn a_task_with_its_own_schedule() {
        let now = SystemTime::now();
        let next = now + MINUTE;
        for (due, first) in [
            // the first hourly look at or after it
            (Some(now + HOUR * 11 / 2), next + HOUR * 6),
            (Some(next + HOUR), next + HOUR),
            (Some(now - HOUR * 24), next),
            (None, next),
        ] {
            assert_eq!(first_look(next, HOUR, due), first);
        }
    }
}
