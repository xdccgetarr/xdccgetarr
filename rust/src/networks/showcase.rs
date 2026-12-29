//! Reads the lines of a bot that lists the new releases in its channel. Anybody can take its nick, so
//! whatever a line says has a limit: its length, the work for each expression, the characters of the name.

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

use fancy_regex::Regex;

use super::definition::{Showcase as Definition, compile, same};
use crate::names::{Day, Label, join_episode, label_of, posted};

/// In UTF-16 units. A line of IRC has at most 512 bytes.
const MAX_TEXT: usize = 512;
const MAX_NICK: usize = 64;
/// In bytes, as the name of a file.
const MAX_NAME: usize = 255;
const MAX_NICKS: usize = 1000;

/// for .NET the halves of what is above U+FFFF are no text either
static UNPRINTABLE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"[\p{C}\x{10000}-\x{10FFFF}--\s]").unwrap());

#[derive(Debug, PartialEq)]
pub struct Release {
    pub title: String,
    pub label: Label,
    /// what a bot is asked for it
    pub query: String,
    /// none when the line has no date
    pub posted: Option<Day>,
}

pub struct Showcase {
    pub channel: String,
    /// the nick of the definition, an expression
    pub pattern: String,
    nick: Regex,
    line: Regex,
    exclude: Option<Regex>,
    section: Regex,
    skip_sections: Option<Regex>,
    hints: Vec<Label>,
    /// the nicks, in lower case, whose last header is a section to skip
    skipping: Mutex<HashSet<String>>,
}

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

impl Showcase {
    pub fn new(definition: &Definition) -> Result<Showcase, String> {
        let optional = |pattern: &Option<String>| pattern.as_deref().map(compile).transpose();
        Ok(Showcase {
            channel: definition.channel.clone(),
            pattern: definition.nick.clone(),
            nick: compile(&definition.nick)?,
            line: compile(&definition.line)?,
            exclude: optional(&definition.exclude)?,
            section: compile(&definition.section)?,
            skip_sections: optional(&definition.skip_sections)?,
            hints: definition
                .categories
                .iter()
                .map(|category| (*category).into())
                .collect(),
            skipping: Mutex::default(),
        })
    }

    pub fn is_from(&self, channel: &str, nick: &str) -> bool {
        units(nick) <= MAX_NICK && same(channel, &self.channel) && self.nick.is_match(nick).unwrap_or(false)
    }

    /// None for a line that is not of the showcase; else its release, if it has one to offer.
    pub fn read(&self, nick: &str, text: &str, today: Day) -> Option<Option<Release>> {
        if units(text) > MAX_TEXT {
            return None;
        }
        let text = UNPRINTABLE.replace_all(text, "");
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let Ok(Some(line)) = self.line.captures(&text) else {
            return self.read_section(nick, &text).then_some(None);
        };
        let part = |name| line.name(name).map(|part| part.as_str());
        let heard = part("name").unwrap_or_default().trim();
        let words: Vec<&str> = heard.split([' ', '.']).filter(|word| !word.is_empty()).collect();
        let name = words.join(".");
        // one that takes too long to tell may be one to leave out
        let is_excluded = |exclude: &Regex| exclude.is_match(heard).unwrap_or(true);
        if self.skipping.lock().unwrap().contains(&nick.to_lowercase())
            || name.len() > MAX_NAME
            || self.exclude.as_ref().is_some_and(is_excluded)
        {
            return Some(None);
        }
        let posted = match part("day") {
            None => None,
            Some(day) => match posted(day, part("month").unwrap_or_default(), part("year"), today) {
                None => return Some(None),
                posted => posted,
            },
        };
        let (label, query) = label_of(&name, Some(&self.hints));
        Some((label != Label::Other).then(|| Release {
            title: join_episode(&name),
            label,
            query,
            posted,
        }))
    }

    /// Whether it is the header of a section.
    fn read_section(&self, nick: &str, text: &str) -> bool {
        let Some(skip) = &self.skip_sections else { return false };
        if !self.section.is_match(text).unwrap_or(false) {
            return false;
        }
        let mut skipping = self.skipping.lock().unwrap();
        if skipping.len() >= MAX_NICKS {
            skipping.clear();
        }
        if skip.is_match(text).unwrap_or(false) {
            skipping.insert(nick.to_lowercase());
        } else {
            skipping.remove(&nick.to_lowercase());
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::networks::definition::Category;

    const TODAY: Day = (2026, 12, 22);

    fn showcase(change: impl FnOnce(&mut Definition)) -> Showcase {
        let mut definition = Definition {
            channel: "#lab".into(),
            nick: "^Vetrina$".into(),
            ..Definition::default()
        };
        change(&mut definition);
        Showcase::new(&definition).unwrap()
    }

    fn read(showcase: &Showcase, text: &str) -> Option<Release> {
        showcase.read("Vetrina", text, TODAY).flatten()
    }

    #[test]
    fn lines() {
        use Category::*;
        for (text, hints, expected) in [
            (
                "[21/12] Von Fock S01 E04 Episodio 4 ITA WeB DLMux x264 ARH mkv",
                &[][..],
                Some((Label::Tv, "Von.Fock.S01E04.Episodio.4.ITA.WeB.DLMux.x264.ARH.mkv")),
            ),
            (
                "[21/12] Ray Gunn 2026 WebRip 1080x264 ITA AC3 Sub Ita Silvan mkv",
                &[],
                Some((
                    Label::Movies,
                    "Ray.Gunn.2026.WebRip.1080x264.ITA.AC3.Sub.Ita.Silvan.mkv",
                )),
            ),
            (
                "[22/12] Von Fock 1x04 Episodio 4 ITA RAI WEB DLRip x264 UBi mkv",
                &[Movies],
                Some((Label::Tv, "Von.Fock.1x04.Episodio.4.ITA.RAI.WEB.DLRip.x264.UBi.mkv")),
            ),
            ("[22/12] la Regione 22 Dicembre 2026 pdf", &[], None),
            ("[22/12] la Regione 22 Dicembre 2026 pdf", &[Movies], None),
            (
                "[20/12] Viaggio nell isola misteriosa ITALIAN BDRIP NST avi",
                &[Movies],
                None,
            ),
            (
                "[22/12] Some Band Some Album 2020 zip",
                &[Music],
                Some((Label::Music, "Some.Band.Some.Album.2020.zip")),
            ),
            (
                "[22/12]   Some.Show.1x04.ITA..WEB-DLRip.x264-UBi.mkv.. ",
                &[],
                Some((Label::Tv, "Some.Show.1x04.ITA.WEB-DLRip.x264-UBi.mkv")),
            ),
            (
                "[22/12] Some\u{1d} Show\t1x04 I\u{200b}TA\u{202e} mkv",
                &[],
                Some((Label::Tv, "Some.Show.1x04.ITA.mkv")),
            ),
        ] {
            let showcase = showcase(|d| d.categories = hints.into());
            let found = showcase.read("Vetrina", text, TODAY).expect(text);
            let found = found.as_ref().map(|release| (release.label, &*release.title));
            assert_eq!(found, expected, "{text}");
        }
        // the file of the bot has two words
        let release = read(&showcase(|_| ()), "[21/12] Von Fock S01 E04 Episodio 4 ITA mkv").unwrap();
        assert_eq!(
            (&*release.query, release.posted),
            ("Von.Fock.S01.E04", Some((2026, 12, 21)))
        );
    }

    #[test]
    fn other_lines_go_on() {
        let showcase = showcase(|_| ());
        let long = format!("[22/12] Some Show 1x04 {} mkv", "a".repeat(500));
        for text in [
            "[XDCCManage PerlBot v1.1]",
            "[#LAB Novità Serie TV]",
            "#3281  267x [684M] MobLand.1x01.mkv",
            &long,
        ] {
            assert_eq!(showcase.read("Vetrina", text, TODAY), None, "{text}");
        }
        let long = format!("[22/12] Some Show 1x04 {} mkv", "a".repeat(250));
        assert_eq!(showcase.read("Vetrina", &long, TODAY), Some(None));
        // short enough to read, too long for a file: 300 bytes
        let long = format!("[22/12] Some Show 1x04 {} mkv", "가".repeat(100));
        assert_eq!(showcase.read("Vetrina", &long, TODAY), Some(None));
    }

    #[test]
    fn a_line_of_its_own() {
        let own = r"^\[Richieste\]\s+(?<year>\d{4})-(?<month>\d{2})-(?<day>\d{2})\.\d{2}-\d{2}\.#\.(?<name>.+?)\.*$";
        let showcase_ = showcase(|d| d.line = own.into());
        let release = read(&showcase_, "[Richieste] 2026-12-20.21-30.#.Some.Show.1x04.ITA.mkv...").unwrap();
        assert_eq!(
            (&*release.title, release.posted),
            ("Some.Show.1x04.ITA.mkv", Some((2026, 12, 20)))
        );
        let to_come = "[Richieste] 2026-12-24.21-30.#.Some.Show.1x04.ITA.mkv";
        assert_eq!(showcase_.read("Vetrina", to_come, TODAY), Some(None));
        let showcase = showcase(|d| d.line = "^NEW (?<name>.+)$".into());
        assert_eq!(read(&showcase, "NEW Some Show 1x04 mkv").unwrap().posted, None);
    }

    #[test]
    fn what_is_left_out() {
        let excluding = showcase(|d| d.exclude = Some(r"\b(x86|portable)\b".into()));
        assert!(read(&excluding, "[22/12] Some Tool S01 2026 Portable zip").is_none());
        assert!(read(&excluding, "[22/12] Some Show 1x04 mkv").is_some());

        let skipping = showcase(|d| d.skip_sections = Some("edicola|software".into()));
        let line = "[22/12] Some Show 1x04 mkv";
        assert!(read(&skipping, line).is_some());
        assert_eq!(skipping.read("Vetrina", "[#LAB Novità Edicola]", TODAY), Some(None));
        assert!(read(&skipping, line).is_none());
        // the sections of another nick
        assert!(skipping.read("Vetrina2", line, TODAY).unwrap().is_some());
        assert_eq!(skipping.read("vetrina", "[#LAB Novità Serie TV]", TODAY), Some(None));
        assert!(read(&skipping, line).is_some());
    }

    #[test]
    fn an_expression_that_takes_too_long() {
        // the look-ahead keeps it from the engine that is always fast
        let slow = showcase(|d| d.line = "^(?<name>(?:(a+)(?!b))+)$".into());
        let began = std::time::Instant::now();
        let text = "a".repeat(400) + "!";
        assert_eq!(slow.read("Vetrina", &text, TODAY), None);
        let slow = showcase(|d| d.exclude = Some("^(?:(a+)(?!b))+$".into()));
        assert_eq!(
            slow.read("Vetrina", &format!("[22/12] {text} 1x04 mkv"), TODAY),
            Some(None)
        );
        assert!(began.elapsed().as_millis() < 900);
    }

    #[test]
    fn who_speaks() {
        let showcase_ = showcase(|_| ());
        assert!(showcase_.is_from("#LAB", "vetrina"));
        assert!(!showcase_.is_from("#lab", "Vetrina2"));
        assert!(!showcase_.is_from("#other", "Vetrina"));
        assert!(!showcase(|d| d.nick = "a".into()).is_from("#lab", &"a".repeat(65)));
    }
}
