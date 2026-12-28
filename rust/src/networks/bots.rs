//! The search of a network whose bots keep their lists to themselves and only answer `xdcc search`. It asks
//! one bot at a time, seldom, and each title once in some hours.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use fancy_regex::Regex;
use tokio::sync::watch;
use tokio::time::Instant;

use super::definition::{Category, Definition, Search, compile, same};
use crate::log::{Level, local_time_in, log};
use crate::names::{Label, is_letter_or_digit, lower};

/// in UTF-16 units
const MAX_QUERY: usize = 100;
const DAY: Duration = Duration::from_secs(24 * 3600);

/// The end of a request: none until then, then whether a bot answered, also that it has nothing.
pub type Answer = watch::Receiver<Option<bool>>;

/// A question for a group of bots, shared by all who ask the same.
struct Request {
    group: usize,
    query: String,
    /// the bots that were asked, in lower case
    asked: HashSet<String>,
    /// only grabs from showcases wait for it, which get a third of the day's messages
    for_grab: bool,
    done: watch::Sender<Option<bool>>,
}

/// The bot that was asked last, and what it said so far.
struct Asked {
    bot: String,
    at: Instant,
    last_line: Instant,
    lines: usize,
    found: usize,
}

struct Group {
    name: String,
    nick: Regex,
    categories: Vec<Category>,
}

pub struct BotSearch {
    id: String,
    settings: Search,
    result: Regex,
    no_result: Option<Regex>,
    groups: Vec<Group>,
    /// the searches, then the grabs
    waiting: Vec<Request>,
    running: Option<(Request, Asked)>,
    /// when a group answered a query, and the time as the log shows it
    answered: HashMap<(usize, String), (Instant, String)>,
    /// the messages of the last 24 hours; true for a grab
    sent: VecDeque<(Instant, bool)>,
    next_send: Instant,
}

/// What a line of a bot is.
pub enum Said {
    /// a pack: its number and its name
    Pack(i32, String),
    /// a line of the answer that says nothing more
    Nothing,
    /// something else
    Other,
}

/// A title as it is sent: its words in lower case. Names drop apostrophes, all other signs separate words.
pub fn format_query(title: &str, separator: &str) -> String {
    let title: String = title.chars().filter(|c| !matches!(c, '\'' | '’')).map(lower).collect();
    let mut query = String::new();
    let units = |text: &str| text.encode_utf16().count();
    for word in title.split(|c| !is_letter_or_digit(c)).filter(|word| !word.is_empty()) {
        let separator = if query.is_empty() { "" } else { separator };
        if units(&query) + units(separator) + units(word) > MAX_QUERY {
            break;
        }
        query += separator;
        query += word;
    }
    query
}

fn seconds(seconds: i32) -> Duration {
    Duration::from_secs(seconds.unsigned_abs().into())
}

/// From 0 up to and without `end`.
fn random(end: usize) -> usize {
    (uuid::Uuid::new_v4().as_u128() % end as u128) as usize
}

impl BotSearch {
    /// None when the bots of the network are not asked.
    pub fn new(definition: &Definition) -> Option<BotSearch> {
        let settings = definition.search.clone()?;
        let groups = definition.bot_groups.iter();
        Some(BotSearch {
            id: definition.id.clone(),
            result: compile(&settings.result).ok()?,
            no_result: settings.no_result.as_ref().and_then(|pattern| compile(pattern).ok()),
            groups: groups
                .map(|group| {
                    Some(Group {
                        name: group.name.clone(),
                        nick: compile(&group.nick).ok()?,
                        categories: group.categories.clone(),
                    })
                })
                .collect::<Option<_>>()?,
            settings,
            waiting: Vec::new(),
            running: None,
            answered: HashMap::new(),
            sent: VecDeque::new(),
            next_send: Instant::now(),
        })
    }

    /// Asks the groups of the categories, all without any, for a title. What was answered lately or is over
    /// a limit is left out: the packets XG knows are the answer then.
    pub fn request(&mut self, title: &str, categories: &[Label], for_grab: bool) -> Vec<(String, Answer)> {
        let query = format_query(title, &self.settings.separator);
        if query.is_empty() {
            return Vec::new();
        }
        let mut answers = Vec::new();
        for group in 0..self.groups.len() {
            let mut offered = self.groups[group]
                .categories
                .iter()
                .map(|category| Label::from(*category));
            if !categories.is_empty() && !offered.any(|label| categories.contains(&label)) {
                continue;
            }
            let name = self.groups[group].name.clone();
            match self.enqueue(group, &query, for_grab) {
                Ok(answer) => answers.push((format!("{name}: {query}"), answer)),
                Err(reason) => {
                    let message = format!("search {} {name} '{query}' not sent: {reason}", self.id);
                    log(Level::Info, "BotSearch", &message);
                }
            }
        }
        answers
    }

    fn enqueue(&mut self, group: usize, query: &str, for_grab: bool) -> Result<Answer, String> {
        let is_same = |request: &Request| request.group == group && request.query == query;
        if let Some((request, _)) = self.running.as_mut().filter(|(request, _)| is_same(request)) {
            request.for_grab &= for_grab;
            return Ok(request.done.subscribe());
        }
        if let Some(at) = self.waiting.iter().position(is_same) {
            let answer = self.waiting[at].done.subscribe();
            if self.waiting[at].for_grab && !for_grab {
                let request = self.waiting.remove(at);
                self.insert(Request {
                    for_grab: false,
                    ..request
                });
            }
            return Ok(answer);
        }
        let cached = Duration::from_secs_f64(self.settings.cache_hours * 3600.0);
        self.answered.retain(|_, (at, _)| at.elapsed() < cached);
        if let Some((_, time)) = self.answered.get(&(group, query.into())) {
            return Err(format!("asked at {time}, the packets found then are used"));
        }
        let (all, grabs) = (self.settings.max_per_day, self.settings.max_per_day / 3);
        if self.sent_today(false) >= all {
            return Err(format!("the limit of {all} searches in 24 hours is reached"));
        }
        if for_grab && self.sent_today(true) >= grabs {
            return Err(format!(
                "the limit of {grabs} searches in 24 hours for grabs of showcase items is reached"
            ));
        }
        // grabs come by themselves and many at once: no search waits for them or is refused for them
        let ahead = self.waiting.iter().filter(|r| for_grab || !r.for_grab).count();
        if ahead as i64 >= self.settings.queue_limit.into() {
            return Err(format!("{ahead} searches are already waiting"));
        }
        let (done, answer) = watch::channel(None);
        self.insert(Request {
            group,
            query: query.into(),
            asked: HashSet::new(),
            for_grab,
            done,
        });
        Ok(answer)
    }

    /// Behind the others of its kind.
    fn insert(&mut self, request: Request) {
        let searches = self.waiting.iter().filter(|waiting| !waiting.for_grab).count();
        let at = if request.for_grab { self.waiting.len() } else { searches };
        self.waiting.insert(at, request);
    }

    fn sent_today(&mut self, for_grabs: bool) -> i32 {
        while self.sent.front().is_some_and(|(at, _)| at.elapsed() >= DAY) {
            self.sent.pop_front();
        }
        self.sent.iter().filter(|(_, grab)| *grab || !for_grabs).count() as i32
    }

    /// Ends the answer that is complete, and says whom to ask what when it is time. `users` gives the nicks
    /// in the channels of the network.
    pub fn tick(&mut self, users: impl Fn() -> Vec<String>) -> Option<(String, String)> {
        self.check_answer(&users);
        if self.running.is_some() || self.waiting.is_empty() || Instant::now() < self.next_send {
            return None;
        }
        // nobody waits for what is not sent today
        let all = self.sent_today(false) >= self.settings.max_per_day;
        let grabs = self.sent_today(true) >= self.settings.max_per_day / 3;
        self.waiting.retain(|request| !all && !(grabs && request.for_grab));
        if self.waiting.is_empty() {
            return None;
        }
        let mut request = self.waiting.remove(0);
        let mut candidates = self.candidates(&request, users());
        if candidates.is_empty() {
            let why = if request.asked.is_empty() {
                "is online"
            } else {
                "left to ask"
            };
            let (group, query) = (&self.groups[request.group].name, &request.query);
            let message = format!("search {} {group}: {query}: no bot of the group {why}", self.id);
            log(Level::Info, "BotSearch", &message);
            self.finish(request, false);
            return None;
        }
        let bot = candidates.swap_remove(random(candidates.len()));
        let command = self.settings.command.replace("{query}", &request.query);
        log(
            Level::Info,
            "BotSearch",
            &format!("search {} asked {bot}: {command}", self.id),
        );
        request.asked.insert(bot.to_lowercase());
        let now = Instant::now();
        self.sent.push_back((now, request.for_grab));
        let jitter = random(self.settings.jitter_seconds as usize + 1);
        self.next_send = now + seconds(self.settings.min_interval_seconds) + Duration::from_secs(jitter as u64);
        let asked = Asked {
            bot: bot.clone(),
            at: now,
            last_line: now,
            lines: 0,
            found: 0,
        };
        self.running = Some((request, asked));
        Some((bot, command))
    }

    fn check_answer(&mut self, users: impl Fn() -> Vec<String>) {
        let Some((request, asked)) = self.running.take() else {
            return;
        };
        let silent = asked.lines == 0;
        if asked.at.elapsed() >= seconds(self.settings.max_seconds) {
            self.answered(request, &asked, !silent);
        } else if silent && asked.at.elapsed() >= seconds(self.settings.reply_seconds) {
            let message = format!("search {} {} did not answer '{}'", self.id, asked.bot, request.query);
            log(Level::Warn, "BotSearch", &message);
            if self.candidates(&request, users()).is_empty() {
                self.finish(request, false);
            } else {
                // first again, for another bot; a grab after the searches
                let searches = self.waiting.iter().filter(|waiting| !waiting.for_grab).count();
                self.waiting
                    .insert(if request.for_grab { searches } else { 0 }, request);
            }
        } else if !silent && asked.last_line.elapsed() >= seconds(self.settings.quiet_seconds) {
            self.answered(request, &asked, true);
        } else {
            self.running = Some((request, asked));
        }
    }

    /// What somebody told XG alone, without colours.
    pub fn heard(&mut self, nick: &str, text: &str) -> Said {
        let Some((_, asked)) = self.running.as_mut().filter(|(_, asked)| same(&asked.bot, nick)) else {
            return Said::Other;
        };
        asked.lines += 1;
        asked.last_line = Instant::now();
        if let Ok(Some(found)) = self.result.captures(text) {
            let part = |name| found.name(name).map_or("", |part| part.as_str());
            let (id, name) = (part("id").parse().unwrap_or(0), part("name").trim());
            if id <= 0 || name.is_empty() {
                return Said::Nothing;
            }
            asked.found += 1;
            return Said::Pack(id, name.into());
        }
        let is_nothing = |regex: &Regex| regex.is_match(text).unwrap_or(false);
        if self.no_result.as_ref().is_some_and(is_nothing)
            && let Some((request, asked)) = self.running.take()
        {
            self.answered(request, &asked, true);
            return Said::Nothing;
        }
        Said::Other
    }

    fn answered(&mut self, request: Request, asked: &Asked, answered: bool) {
        let Asked { bot, lines, found, .. } = asked;
        let (id, query) = (&self.id, &request.query);
        let message = format!("search {id} {bot} answered '{query}': {found} packets in {lines} lines");
        log(Level::Info, "BotSearch", &message);
        self.finish(request, answered);
    }

    /// Only what was answered is not asked again: the bot may just not have been there.
    fn finish(&mut self, request: Request, answered: bool) {
        request.done.send_replace(Some(answered));
        if answered {
            let time = local_time_in(Duration::ZERO)[11..16].to_string();
            self.answered
                .insert((request.group, request.query), (Instant::now(), time));
        }
    }

    /// Nobody waits any more.
    pub fn clear(&mut self) {
        self.waiting.clear();
        self.running = None;
    }

    /// The bots of the group that were not asked yet.
    fn candidates(&self, request: &Request, users: Vec<String>) -> Vec<String> {
        let nick = &self.groups[request.group].nick;
        let mut seen = request.asked.clone();
        let is_new = |user: &String| nick.is_match(user).unwrap_or(false) && seen.insert(user.to_lowercase());
        users.into_iter().filter(is_new).collect()
    }
}

/// Waits for an answer until `deadline`: none when it is not there by then, false when nobody answers.
pub async fn wait(mut answer: Answer, deadline: Instant) -> Option<bool> {
    let done = tokio::time::timeout_at(deadline, answer.wait_for(Option::is_some));
    // the request was given up when the other end is gone
    done.await.ok().map(|done| done.is_ok_and(|done| *done == Some(true)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A search of the definition of a lab, with its users and what was sent.
    struct Lab {
        search: BotSearch,
        users: Vec<String>,
        sent: Vec<(String, String)>,
    }

    fn lab(settings: &str) -> Lab {
        let json = format!(
            r##"{{"id": "lab", "server": {{"host": "irc.lab"}}, "channels": ["#lab"],
            "search": {{"noResult": "non ho trovato nulla", "jitterSeconds": 0 {settings}}},
            "botGroups": [{{"name": "serie", "nick": "^LAB\\|Serie\\|\\d+$", "categories": ["tv"]}},
                {{"name": "film", "nick": "^LAB\\|Film\\|\\d+$", "categories": ["movies"]}}]}}"##
        );
        let users = ["xg", "someone", "LAB|Serie|01", "LAB|Serie|02", "LAB|Film|01"];
        Lab {
            search: BotSearch::new(&Definition::read(&json).unwrap().unwrap()).unwrap(),
            users: users.map(Into::into).into(),
            sent: Vec::new(),
        }
    }

    impl Lab {
        fn ask(&mut self, title: &str) -> Option<Answer> {
            self.search
                .request(title, &[Label::Tv], false)
                .pop()
                .map(|(_, answer)| answer)
        }

        fn grab(&mut self, title: &str) -> Option<Answer> {
            self.search
                .request(title, &[Label::Tv], true)
                .pop()
                .map(|(_, answer)| answer)
        }

        async fn wait(&mut self, seconds: u64) {
            tokio::time::advance(Duration::from_secs(seconds)).await;
            self.sent.extend(self.search.tick(|| self.users.clone()));
        }

        /// What the bot is asked next, in the time of an interval; it has nothing.
        async fn next(&mut self) -> Option<String> {
            let before = self.sent.len();
            self.wait(60).await;
            let (bot, command) = self.sent.get(before)?.clone();
            assert!(matches!(
                self.search.heard(&bot, "Mi spiace, non ho trovato nulla"),
                Said::Nothing
            ));
            Some(command.replace("xdcc search ", ""))
        }
    }

    fn end(answer: &Answer) -> Option<bool> {
        *answer.borrow()
    }

    #[test]
    fn titles() {
        assert_eq!(format_query("MobLand", " "), "mobland");
        let shield = "Marvel's Agents of S.H.I.E.L.D.";
        assert_eq!(format_query(shield, " "), "marvels agents of s h i e l d");
        assert_eq!(format_query("  Morbius   2022 ", "."), "morbius.2022");
        assert_eq!(format_query("!!", " "), "");
        let long = format_query(&["abcdefghi"; 20].join(" "), " ");
        assert_eq!(long, ["abcdefghi"; 10].join(" "));
    }

    #[tokio::test(start_paused = true)]
    async fn one_bot_of_a_group_is_asked() {
        let mut lab = lab("");
        let mut groups = |labels: &[Label]| -> Vec<String> {
            let asked = lab.search.request("Morbius 2022", labels, false);
            asked.into_iter().map(|(name, _)| name).collect()
        };
        assert_eq!(groups(&[Label::Movies]), ["film: morbius 2022"]);
        assert_eq!(groups(&[]), ["serie: morbius 2022", "film: morbius 2022"]);
        lab.search.clear();
        let answer = lab.ask("MobLand").unwrap();
        lab.wait(0).await;
        let bot = lab.sent[0].0.clone();
        assert!(bot.starts_with("LAB|Serie|"));
        assert_eq!(lab.sent[0].1, "xdcc search mobland");
        lab.wait(5).await;
        assert_eq!(lab.sent.len(), 1);

        // the header keeps the answer open, and is for the parsers
        let header = "Sto cercando per \"mobland\"...";
        assert!(matches!(lab.search.heard(&bot, header), Said::Other));
        let pack = " - Pack #3281 matches, \"MobLand.1x01.ITA.mkv\"";
        match lab.search.heard(&bot.to_lowercase(), pack) {
            Said::Pack(id, name) => assert_eq!((id, &*name), (3281, "MobLand.1x01.ITA.mkv")),
            _ => panic!(),
        }
        assert!(matches!(lab.search.heard("LAB|Serie|03", pack), Said::Other));
        lab.wait(10).await;
        assert_eq!(end(&answer), None);
        lab.wait(5).await;
        assert_eq!(end(&answer), Some(true));
        assert!(matches!(lab.search.heard(&bot, pack), Said::Other), "too late");
        // its packets are known
        assert!(lab.ask("mobland").is_none());
        lab.wait(6 * 3600).await;
        assert_eq!(lab.sent.len(), 1);
        assert!(lab.ask("mobland").is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_bot() {
        let mut lab = lab("");
        let answer = lab.ask("MobLand").unwrap();
        lab.wait(0).await;
        // the other one, once the interval passed
        lab.wait(30).await;
        assert_eq!((end(&answer), lab.sent.len()), (None, 1));
        lab.wait(30).await;
        assert_eq!(lab.sent.len(), 2);
        assert_ne!(lab.sent[0].0, lab.sent[1].0);
        assert!(lab.sent[1].0.starts_with("LAB|Serie|"));
        // nobody is left, and the title may be asked again
        lab.wait(30).await;
        assert_eq!(end(&answer), Some(false));
        let answer = lab.ask("MobLand").unwrap();
        lab.users.retain(|user| !user.starts_with("LAB|Serie"));
        lab.wait(60).await;
        assert_eq!((end(&answer), lab.sent.len()), (Some(false), 2));
    }

    #[tokio::test(start_paused = true)]
    async fn the_same_is_asked_once() {
        let mut lab = lab("");
        let (first, second) = (lab.ask("One").unwrap(), lab.ask("ONE").unwrap());
        lab.ask("Two").unwrap();
        assert_eq!(lab.search.waiting.len(), 2);
        lab.wait(0).await;
        let third = lab.ask("one").unwrap();
        assert_eq!(lab.search.waiting.len(), 1);
        let bot = lab.sent[0].0.clone();
        lab.search.heard(&bot, "non ho trovato nulla");
        assert_eq!(
            [&first, &second, &third].map(end),
            [Some(true); 3],
            "nothing is an answer"
        );
        // the interval between two messages
        lab.wait(59).await;
        assert_eq!(lab.sent.len(), 1);
        lab.wait(1).await;
        assert_eq!(lab.sent.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn the_limits() {
        let mut lab = lab(r#", "maxPerDay": 3, "queueLimit": 4"#);
        for title in ["One", "Two", "Three", "Four"] {
            assert!(lab.ask(title).is_some());
        }
        assert!(lab.ask("Five").is_none(), "too many wait");
        let last = lab.ask("Four").unwrap();
        for title in ["one", "two", "three"] {
            assert_eq!(lab.next().await.as_deref(), Some(title));
        }
        assert_eq!(lab.next().await, None);
        assert_eq!(
            wait(last, Instant::now()).await,
            Some(false),
            "nobody waits for tomorrow"
        );
        assert!(lab.ask("Five").is_none(), "three a day");
        lab.wait(24 * 3600).await;
        assert!(lab.ask("Five").is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn grabs_come_after_searches_and_get_a_third() {
        let mut lab = lab(r#", "maxPerDay": 9, "queueLimit": 2"#);
        let grab = lab.grab("Grab 1").unwrap();
        lab.grab("Grab 2").unwrap();
        assert!(lab.grab("Grab 3").is_none(), "the queue is full for grabs");
        assert!(lab.ask("One").is_some() && lab.ask("Two").is_some());
        assert!(lab.ask("Three").is_none());
        // one that a search waits for too is a search
        lab.ask("Grab 2").unwrap();
        for title in ["one", "two", "grab 2", "grab 1"] {
            assert_eq!(lab.next().await.as_deref(), Some(title));
        }
        assert_eq!(end(&grab), Some(true));

        // a silent bot does not put a grab before a search either
        lab.grab("Grab 4").unwrap();
        lab.wait(60).await;
        lab.ask("Four").unwrap();
        lab.wait(30).await;
        assert_eq!(lab.next().await.as_deref(), Some("four"));
        assert_eq!(lab.next().await.as_deref(), Some("grab 4"));
        // three messages were for grabs
        assert!(lab.grab("Grab 5").is_none());
        assert_eq!(lab.search.sent_today(false), 7);
        assert!(lab.ask("Five").is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_ends_the_waiting() {
        let mut lab = lab("");
        let (first, second) = (lab.ask("One").unwrap(), lab.ask("Two").unwrap());
        lab.wait(0).await;
        lab.search.clear();
        let later = Instant::now() + Duration::from_secs(60);
        assert_eq!(wait(first, later).await, Some(false));
        assert_eq!(wait(second, later).await, Some(false));
    }

    #[tokio::test(start_paused = true)]
    async fn what_does_not_end_is_not_waited_for() {
        let mut lab = lab("");
        let answer = lab.ask("One").unwrap();
        let began = Instant::now();
        assert_eq!(wait(answer, began + Duration::from_secs(60)).await, None);
        assert_eq!(began.elapsed(), Duration::from_secs(60));
    }
}
