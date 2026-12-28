//! One network, read from a JSON file of the folder `networks`: where it is, which channels to join, and
//! how a title is searched there. Nothing in it is secret.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::Uri;
use fancy_regex::{Regex, RegexBuilder};
use serde::Deserialize;

use super::engines::Engine;
use super::{xdcc_eu, xdcc_search_com};
use crate::irc::is_channel_name;
use crate::model::Choice;
use crate::names::{Label, is_letter_or_digit};

const SEASON_PLAIN: &str = "{season}";
const SEASON_PADDED: &str = "{season:2}";
pub const WRONG_SEASON: &str = "season must contain {season} or {season:2}, otherwise only letters and digits";
/// The keys of the search engines.
pub const ENGINES: [&str; 2] = ["xdccEu", "xdccSearchCom"];
/// Strangers write what the expressions read: one that goes back more often than this does not match.
/// It stands for .NET's limits of 0.1 and 1 second.
const BACKTRACKS: usize = 100_000;
/// Set by the lab only: its pages are its own.
pub static ANY_PAGE: AtomicBool = AtomicBool::new(false);

/// A name that is not here is an error: with a typing mistake XG would take the default.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct Definition {
    pub id: String,
    pub name: Option<String>,
    enabled: bool,
    pub server: Server,
    pub channels: Vec<String>,
    /// how the bots are asked
    pub search: Option<Search>,
    pub bot_groups: Vec<BotGroup>,
    /// searched on xdcc.eu, and no bot is asked
    pub xdcc_eu: Option<Page>,
    /// the same on xdcc-search.com
    pub xdcc_search_com: Option<Page>,
    /// how the names write a season: `{season}x` for 3x01, `s{season:2}e` for S03E01
    season: Option<String>,
    /// the bots that list the new releases
    pub showcases: Vec<Showcase>,
}

impl Default for Definition {
    fn default() -> Definition {
        Definition {
            id: String::new(),
            name: None,
            enabled: true,
            server: Server::default(),
            channels: Vec::new(),
            search: None,
            bot_groups: Vec::new(),
            xdcc_eu: None,
            xdcc_search_com: None,
            season: None,
            showcases: Vec::new(),
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Server {
    pub host: String,
    pub port: i32,
}

impl Default for Server {
    fn default() -> Server {
        Server {
            host: String::new(),
            port: 6667,
        }
    }
}

/// Where a search engine is asked.
#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Page {
    /// only the lab sets it, to a page of its own; else that of the engine
    pub url: Option<String>,
}

/// How a bot is asked and how it answers. The defaults are those of iroffer-dinoex, and low: a person does
/// not search more often. docs/networks.md says what each is.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct Search {
    pub command: String,
    pub separator: String,
    pub result: String,
    pub no_result: Option<String>,
    pub warmup_seconds: i32,
    pub min_interval_seconds: i32,
    pub jitter_seconds: i32,
    pub max_per_day: i32,
    pub queue_limit: i32,
    pub cache_hours: f64,
    pub reply_seconds: i32,
    pub quiet_seconds: i32,
    pub max_seconds: i32,
}

impl Default for Search {
    fn default() -> Search {
        Search {
            command: "xdcc search {query}".into(),
            separator: " ".into(),
            result: r#"^\s*-?\s*Pack #(?<id>\d+) matches, "(?<name>.+)"\s*$"#.into(),
            no_result: None,
            warmup_seconds: 120,
            min_interval_seconds: 60,
            jitter_seconds: 30,
            max_per_day: 100,
            queue_limit: 5,
            cache_hours: 6.0,
            reply_seconds: 30,
            quiet_seconds: 15,
            max_seconds: 120,
        }
    }
}

/// Bots with the same files: one of them is asked.
#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BotGroup {
    pub name: String,
    pub nick: String,
    pub categories: Vec<Category>,
}

/// A bot that lists the new releases in a channel, one a line.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct Showcase {
    pub channel: String,
    pub nick: String,
    pub line: String,
    pub categories: Vec<Category>,
    pub exclude: Option<String>,
    pub section: String,
    pub skip_sections: Option<String>,
}

impl Default for Showcase {
    fn default() -> Showcase {
        Showcase {
            channel: String::new(),
            nick: String::new(),
            line: r"^\[(?<day>\d{1,2})/(?<month>\d{1,2})\]\s+(?<name>\S.*\S)$".into(),
            categories: Vec::new(),
            exclude: None,
            section: r"^\[#?\S+\s+[^\]]+\]$".into(),
            skip_sections: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    Tv,
    Movies,
    Music,
}

impl From<Category> for Label {
    fn from(category: Category) -> Label {
        match category {
            Category::Tv => Label::Tv,
            Category::Movies => Label::Movies,
            Category::Music => Label::Music,
        }
    }
}

impl Definition {
    /// None when it is switched off, else an error says all that is wrong.
    pub fn read(json: &str) -> Result<Option<Definition>, String> {
        let json = json.trim_start_matches('\u{FEFF}');
        let definition: Definition = serde_json::from_str(json).map_err(|error| format!("can not be read: {error}"))?;
        let errors = definition.errors();
        if !errors.is_empty() {
            return Err(format!("is not used: {}", errors.join("; ")));
        }
        Ok(definition.enabled.then_some(definition))
    }

    /// Of a server that the user set up by hand. Its channels are those it has.
    pub fn by_hand(name: &str, port: i32, choice: &Choice) -> Definition {
        let page = |key| (choice.engine.as_deref() == Some(key)).then(Page::default);
        Definition {
            id: name.to_lowercase(),
            server: Server {
                host: name.into(),
                port,
            },
            xdcc_eu: page(ENGINES[0]),
            xdcc_search_com: page(ENGINES[1]),
            season: choice.season.as_deref().map(Into::into),
            ..Definition::default()
        }
    }

    /// The name of the server in XG.
    pub fn host(&self) -> String {
        self.server.host.trim().to_lowercase()
    }

    /// The search engine that is asked for the network, and the address of its search.
    pub fn engine(&self) -> Option<(&'static Engine, &str)> {
        self.engines().next().map(|(_, engine, url)| (engine, url))
    }

    /// Those that the file names, with their keys: one, or it is not used.
    fn engines(&self) -> impl Iterator<Item = (&'static str, &'static Engine, &str)> {
        let all = [
            (ENGINES[0], &xdcc_eu::ENGINE, &self.xdcc_eu),
            (ENGINES[1], &xdcc_search_com::ENGINE, &self.xdcc_search_com),
        ];
        all.into_iter().filter_map(|(key, engine, page)| {
            let url = page.as_ref()?.url.as_deref();
            Some((key, engine, url.unwrap_or(engine.url)))
        })
    }

    fn errors(&self) -> Vec<String> {
        let mut errors = Vec::new();
        let mut check = |ok: bool, error: &str| {
            if !ok {
                errors.push(error.to_string());
            }
        };
        let is_id = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
        check(
            self.id.starts_with(is_id)
                && self.id.len() <= 64
                && self.id.chars().all(|c| is_id(c) || matches!(c, '-' | '_')),
            "id must be lower case letters, digits, - or _",
        );
        let host = self.server.host.trim();
        check(
            !host.is_empty() && !host.contains(char::is_whitespace),
            "server.host is missing",
        );
        check(
            (1..=65535).contains(&self.server.port),
            "server.port must be between 1 and 65535",
        );
        check(!self.channels.is_empty(), "channels is empty");
        check(
            self.channels.iter().all(|c| c.starts_with('#') && is_channel_name(c)),
            "every channel must start with # and have no spaces, commas or control characters",
        );
        check(
            self.engines().count() < 2,
            "xdccEu and xdccSearchCom exclude each other",
        );
        for (key, engine, url) in self.engines() {
            check(self.search.is_none(), &format!("search and {key} exclude each other"));
            let host = |url: &str| url.parse::<Uri>().ok()?.host().map(str::to_lowercase);
            let is_right = url.parse::<Uri>().is_ok_and(|url| {
                matches!(url.scheme_str(), Some("http" | "https")) && url.host().is_some() && url.query().is_none()
            });
            let is_engine = host(url) == host(engine.url) || ANY_PAGE.load(Ordering::Relaxed);
            let host = host(engine.url).unwrap_or_default();
            check(
                is_right && is_engine,
                &format!("{key}.url must be an http or https address of {host} without a query"),
            );
        }
        if let Some(season) = &self.season {
            check(is_season(season), WRONG_SEASON);
        }
        check(
            self.search.is_none() || !self.bot_groups.is_empty(),
            "search needs at least one entry in botGroups",
        );
        let names: HashSet<String> = self.bot_groups.iter().map(|group| group.name.to_lowercase()).collect();
        check(names.len() == self.bot_groups.len(), "botGroups names must be unique");
        if let Some(search) = &self.search {
            search.errors(&mut errors);
        }
        for group in &self.bot_groups {
            if group.name.trim().is_empty() {
                errors.push("every bot group needs a name".into());
            }
            let of = format!("bot group {}", group.name);
            pattern_error(&format!("{of} nick"), &group.nick, &mut errors);
            if group.categories.is_empty() {
                errors.push(format!("{of} categories must be tv, movies or music"));
            }
        }
        for showcase in &self.showcases {
            showcase.errors(&self.channels, &mut errors);
        }
        errors
    }

    /// The title, and the season as the names of the network write it, when a search has one.
    pub fn search_title(&self, title: &str, season: Option<i32>) -> String {
        match (&self.season, season) {
            (Some(form), Some(season)) => {
                let form = form.replace(SEASON_PADDED, &format!("{season:02}"));
                format!("{title} {}", form.replace(SEASON_PLAIN, &season.to_string()))
            }
            _ => title.into(),
        }
    }
}

impl Search {
    fn errors(&self, errors: &mut Vec<String>) {
        // a line break would start a command of its own
        if !self.command.contains("{query}") || self.command.contains(char::is_control) {
            errors.push("search.command must contain {query} and no control characters".into());
        }
        if self.separator.chars().count() != 1 || self.separator.contains(char::is_control) {
            errors.push("search.separator must be one character".into());
        }
        if let Some(groups) = pattern_error("search.result", &self.result, errors)
            && !(groups.contains("id") && groups.contains("name"))
        {
            errors.push("search.result needs the groups (?<id>...) and (?<name>...)".into());
        }
        if let Some(no_result) = &self.no_result {
            pattern_error("search.noResult", no_result, errors);
        }
        if self.warmup_seconds < 0
            || self.min_interval_seconds < 1
            || self.jitter_seconds < 0
            // a century is as good as for ever, and still a time
            || !(0.0..=876_600.0).contains(&self.cache_hours)
        {
            let error = "search: warmupSeconds, jitterSeconds and cacheHours must not be negative, cacheHours at most 876600, minIntervalSeconds at least 1";
            errors.push(error.into());
        }
        if self.max_per_day < 1 || self.queue_limit < 1 {
            errors.push("search: maxPerDay and queueLimit must be at least 1".into());
        }
        if self.reply_seconds < 1 || self.quiet_seconds < 1 || self.max_seconds < self.quiet_seconds {
            let error = "search: replySeconds and quietSeconds must be at least 1, maxSeconds at least quietSeconds";
            errors.push(error.into());
        }
    }
}

impl Showcase {
    fn errors(&self, channels: &[String], errors: &mut Vec<String>) {
        let name = format!("showcase {}", self.channel);
        if !channels.iter().any(|c| same(c, &self.channel)) {
            errors.push(format!("{name}: channel must be one of channels"));
        }
        pattern_error(&format!("{name} nick"), &self.nick, errors);
        pattern_error(&format!("{name} section"), &self.section, errors);
        if let Some(exclude) = &self.exclude {
            pattern_error(&format!("{name} exclude"), exclude, errors);
        }
        if let Some(skip_sections) = &self.skip_sections {
            pattern_error(&format!("{name} skipSections"), skip_sections, errors);
        }
        if let Some(groups) = pattern_error(&format!("{name} line"), &self.line, errors)
            && (!groups.contains("name") || groups.contains("day") != groups.contains("month"))
        {
            let needs = "needs the group (?<name>...), and (?<day>...) and (?<month>...) or neither";
            errors.push(format!("{name} line {needs}"));
        }
    }
}

/// Whether it says how names write a season.
pub fn is_season(text: &str) -> bool {
    let rest = text.replace(SEASON_PADDED, "").replace(SEASON_PLAIN, "");
    rest != text && rest.chars().count() <= 8 && rest.chars().all(is_letter_or_digit)
}

/// The host in the name of a server, which may start with `ircs://`.
pub fn bare(name: &str) -> &str {
    match name.get(..7) {
        Some(start) if start.eq_ignore_ascii_case("ircs://") => &name[7..],
        _ => name,
    }
}

/// `StringComparison.OrdinalIgnoreCase`, near enough for the names of IRC
pub fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// The names of its groups, or none after an error.
fn pattern_error(field: &str, pattern: &str, errors: &mut Vec<String>) -> Option<HashSet<String>> {
    if pattern.is_empty() {
        errors.push(format!("{field} is missing"));
        return None;
    }
    match compile(pattern) {
        Ok(regex) => Some(regex.capture_names().flatten().map(str::to_string).collect()),
        Err(error) => {
            errors.push(format!("{field} is not a valid regular expression: {error}"));
            None
        }
    }
}

/// An expression that a user wrote for .NET.
pub fn compile(pattern: &str) -> Result<Regex, String> {
    RegexBuilder::new(&with_dotnet_classes(pattern))
        .case_insensitive(true)
        .backtrack_limit(BACKTRACKS)
        .delegate_dfa_size_limit(64 << 10)
        .build()
        .map_err(|error| error.to_string())
}

/// In .NET `[`, `&&`, `~~` and `--` mean nothing between brackets, and `-[…]` at the end takes away.
fn with_dotnet_classes(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    let (mut depth, mut first) = (0, false);
    while let Some(c) = chars.next() {
        let starts = std::mem::take(&mut first);
        match c {
            '\\' => {
                out.push(c);
                out.extend(chars.next());
            }
            '[' if depth == 0 => {
                (depth, first) = (1, true);
                out.push(c);
            }
            '^' if starts => {
                first = true;
                out.push(c);
            }
            // the first one is a character
            ']' if starts => out.push_str(r"\]"),
            ']' if depth > 0 => {
                depth -= 1;
                out.push(c);
            }
            '-' if depth > 0 && !starts && chars.peek() == Some(&'[') => {
                chars.next();
                (depth, first) = (depth + 1, true);
                out.push_str("--[");
            }
            '[' | '&' | '~' if depth > 0 => out.extend(['\\', c]),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOTS: &str = r##"{"id": "ara", "server": {"host": " IRC.Example.net "}, "channels": ["#ara"],
        "search": {"noResult": "nothing"}, "botGroups": [{"name": "tv", "nick": "^ArA\\|", "categories": ["tv"]}]"##;

    fn errors(json: &str) -> String {
        Definition::read(json).err().unwrap_or_default()
    }

    #[test]
    fn a_group_can_have_its_name_in_quotes() {
        let groups = pattern_error("x", r"(?'id'\d+) (?<name>.+)", &mut Vec::new()).unwrap();
        assert!(groups.contains("id") && groups.contains("name"));
    }

    #[test]
    fn the_defaults() {
        let definition = Definition::read(&format!("{BOTS}}}")).ok().flatten().unwrap();
        assert_eq!(definition.host(), "irc.example.net");
        assert_eq!(definition.server.port, 6667);
        let search = definition.search.unwrap();
        assert_eq!(
            (search.warmup_seconds, search.max_per_day, search.queue_limit),
            (120, 100, 5)
        );
        let line = "  - Pack #12 matches, \"Some.Show.1x02.mkv\" ";
        let found = compile(&search.result).unwrap().captures(line).unwrap().unwrap();
        assert_eq!((&found["id"], &found["name"]), ("12", "Some.Show.1x02.mkv"));
        assert!(Definition::read(&format!(r#"{BOTS}, "enabled": false}}"#)).is_ok_and(|d| d.is_none()));
        let xdcc_eu = r##"{"id": "x", "server": {"host": "h"}, "channels": ["#x"], "xdccEu": {}}"##;
        let xdcc_eu = Definition::read(xdcc_eu).ok().flatten().unwrap();
        let (engine, url) = xdcc_eu.engine().unwrap();
        assert_eq!((engine.name, url), ("xdcc.eu", "https://www.xdcc.eu/search.php"));
        let other = r##"{"id": "x", "server": {"host": "h"}, "channels": ["#x"], "xdccSearchCom": {}}"##;
        let other = Definition::read(other).ok().flatten().unwrap();
        let (engine, url) = other.engine().unwrap();
        assert_eq!(
            (engine.name, url),
            ("xdcc-search.com", "https://xdcc-search.com/search")
        );
        let other =
            r##"{"id": "x", "server": {"host": "h"}, "channels": ["#x"], "xdccEu": {"url": "http://WWW.xdcc.eu/x"}}"##;
        assert!(Definition::read(other).is_ok());
    }

    #[test]
    fn what_is_wrong() {
        for (more, error) in [
            (r##""ID": "x""##, "unknown field `ID`"),
            (r##""serach": {}"##, "unknown field `serach`"),
            (r##""season": "season""##, "season must contain"),
            (r##""season": "{season} x""##, "season must contain"),
            (r##""xdccEu": {}"##, "exclude each other"),
            (
                r##""xdccSearchCom": {}"##,
                "search and xdccSearchCom exclude each other",
            ),
            (
                r##""xdccEu": {}, "xdccSearchCom": {}"##,
                "xdccEu and xdccSearchCom exclude each other",
            ),
            (
                r##""xdccSearchCom": {"url": "https://www.xdcc.eu/search.php"}"##,
                "xdccSearchCom.url must be an http or https address of xdcc-search.com",
            ),
            (r##""xdccEu": {"url": "ftp://x/"}"##, "xdccEu.url must be"),
            (
                r##""xdccEu": {"url": "https://www.xdcc.eu/?a=b"}"##,
                "xdccEu.url must be",
            ),
            (r##""xdccEu": {"url": "http://192.168.1.1/"}"##, "of www.xdcc.eu"),
            (r##""xdccEu": {"url": "https://www.xdcc.eu.x/"}"##, "of www.xdcc.eu"),
            (r##""xdccEu": {"url": "https://www.xdcc.eu@x/"}"##, "of www.xdcc.eu"),
            (
                r##""showcases": [{"channel": "#other", "nick": "x"}]"##,
                "must be one of channels",
            ),
            (
                r##""showcases": [{"channel": "#ARA"}]"##,
                "showcase #ARA nick is missing",
            ),
            (
                r##""showcases": [{"channel": "#ara", "nick": "(x"}]"##,
                "not a valid regular expression",
            ),
            (
                r##""showcases": [{"channel": "#ara", "nick": "x", "line": "(?<name>x)(?<day>1)"}]"##,
                "or neither",
            ),
            (
                r##""showcases": [{"channel": "#ara", "nick": "x", "categories": ["books"]}]"##,
                "unknown variant `books`",
            ),
        ] {
            let found = errors(&format!("{BOTS}, {more}}}"));
            assert!(found.contains(error), "{more}: {found}");
        }
        for (from, to, error) in [
            ("\"ara\"", "\"Ar a\"", "id must be"),
            (" IRC.Example.net ", "a b", "server.host is missing"),
            ("\"#ara\"", "\"ara\"", "every channel must start with #"),
            ("\"#ara\"", "\"#ara,0\"", "no spaces, commas or control"),
            ("\"#ara\"", "\"#a ra\"", "no spaces, commas or control"),
            ("\"#ara\"", "\"#ara\\u0007\"", "no spaces, commas or control"),
            ("\"#ara\"", "", "channels is empty"),
            (
                "\"noResult\"",
                "\"command\": \"x\\n{query}\", \"noResult\"",
                "no control characters",
            ),
            (
                "\"noResult\"",
                "\"command\": \"x\", \"noResult\"",
                "must contain {query}",
            ),
            ("\"noResult\"", "\"separator\": \"..\", \"noResult\"", "one character"),
            (
                "\"noResult\"",
                "\"result\": \"(?<id>1)\", \"noResult\"",
                "needs the groups",
            ),
            (
                "\"noResult\"",
                "\"minIntervalSeconds\": 0, \"noResult\"",
                "minIntervalSeconds at least 1",
            ),
            (
                "\"noResult\"",
                "\"queueLimit\": 0, \"noResult\"",
                "queueLimit must be at least 1",
            ),
            (
                "\"noResult\"",
                "\"maxSeconds\": 5, \"noResult\"",
                "maxSeconds at least quietSeconds",
            ),
            ("\"noResult\"", "\"noresults\"", "unknown field `noresults`"),
            ("[\"tv\"]", "[]", "categories must be"),
            (
                "\"botGroups\": [",
                "\"botGroups\": [{\"name\": \"TV\", \"nick\": \"x\", \"categories\": [\"tv\"]}, ",
                "unique",
            ),
        ] {
            let found = errors(&format!("{}}}", BOTS.replace(from, to)));
            assert!(found.contains(error), "{to}: {found}");
        }
    }

    #[test]
    fn a_season_as_the_network_writes_it() {
        for (form, expected) in [
            ("{season}x", "Lab Show 3x"),
            ("s{season:2}e", "Lab Show s03e"),
            ("{season:2}x", "Lab Show 03x"),
        ] {
            let json = format!(r#"{BOTS}, "season": "{form}"}}"#);
            let definition = Definition::read(&json).ok().flatten().unwrap();
            assert_eq!(definition.search_title("Lab Show", Some(3)), expected);
            assert_eq!(definition.search_title("Lab Show", None), "Lab Show");
        }
    }

    #[test]
    fn expressions_mean_what_they_mean_in_dotnet() {
        for (pattern, text, matches) in [
            ("^lab\\|vetrine$", "LAB|Vetrine", true),
            ("^[[a]+$", "[a", true),
            ("^[a-z-[aeiou]]+$", "xyz", true),
            ("^[a-z-[aeiou]]+$", "xaz", false),
            ("^[]a]+$", "]a", true),
            ("^[^]a]$", "]", false),
            ("^[a&&b]+$", "a&b", true),
            (r"^[\[\]]+$", "[]", true),
            ("(?<!x)1x02", "1x02", true),
        ] {
            assert_eq!(
                compile(pattern).unwrap().is_match(text).unwrap(),
                matches,
                "{pattern} {text}"
            );
        }
        // does not take for ever
        assert!(
            compile("^(?:(a+)(?!x))+$")
                .unwrap()
                .is_match(&("a".repeat(400) + "b"))
                .is_err()
        );
    }
}
