//! What XG reads in the name of a packet, and the names it makes from it.
//!
//! UTF-16 units count one at a time: above U+FFFF (emoji, rare scripts) nothing is a letter or a digit.

use std::sync::LazyLock;

use fancy_regex::{Captures, Regex, RegexBuilder};
use unicode_normalization::UnicodeNormalization;
use unicode_properties::{GeneralCategory as Category, UnicodeGeneralCategory};
use uuid::Uuid;

use crate::model::NetDate;

fn category(c: char) -> Category {
    if c > '\u{FFFF}' {
        Category::Surrogate
    } else {
        c.general_category()
    }
}

/// `\p{L}`
fn is_letter(category: Category) -> bool {
    use Category::*;
    matches!(
        category,
        UppercaseLetter | LowercaseLetter | TitlecaseLetter | ModifierLetter | OtherLetter
    )
}

/// `char.IsLetterOrDigit`
pub fn is_letter_or_digit(c: char) -> bool {
    let category = category(c);
    is_letter(category) || category == Category::DecimalNumber
}

/// The kinds of files by the extension of their name.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Audio,
    Video,
    Archive,
    Other,
}

// Lidarr's audio files, then music it does not import
const AUDIO: &[&str] = &[
    ".mp2", ".mp3", ".m4a", ".m4b", ".m4p", ".ogg", ".oga", ".opus", ".wma", ".wav", ".wv", ".flac", ".ape", ".aif",
    ".aiff", ".aifc", ".aac", ".mka", ".alac", ".ac3", ".dsf", ".dff",
];
const VIDEO: &[&str] = &[
    ".mkv", ".avi", ".mp4", ".m4v", ".mov", ".wmv", ".mpg", ".mpeg", ".ts", ".m2ts", ".webm", ".flv", ".divx", ".ogm",
    ".iso", ".vob", ".rmvb", ".3gp",
];
const ARCHIVES: &[&str] = &[".zip", ".rar", ".7z", ".tar"];
/// next to the videos of a release: never an episode or a film
const SIDE_FILES: &[&str] = &[
    ".srt", ".sub", ".idx", ".ass", ".ssa", ".vtt", ".sup", ".nfo", ".sfv", ".md5", ".jpg", ".jpeg", ".png",
];
/// an episode of these is a comic or a book
const EBOOKS: &[&str] = &[".pdf", ".epub", ".mobi", ".azw3", ".cbr", ".cbz"];
/// ebooks too, but to the *arr apps an episode of these is one of a series
const MORE_EBOOKS: &[&str] = &[".azw", ".fb2", ".djvu", ".cb7", ".lit"];
/// an episode of these is a text or a program
const DOCUMENTS: &[&str] = &[".txt", ".doc", ".docx", ".exe", ".apk"];

/// The last extension of a name with its dot, empty without one.
fn extension(name: &str) -> &str {
    name.rfind('.').map_or("", |dot| name[dot..].trim())
}

fn ends_in(name: &str, extensions: &[&str]) -> bool {
    let extension = extension(name);
    extensions.iter().any(|e| e.eq_ignore_ascii_case(extension))
}

pub fn kind_of(name: &str) -> Kind {
    if ends_in(name, AUDIO) {
        Kind::Audio
    } else if ends_in(name, VIDEO) {
        Kind::Video
    } else if ends_in(name, ARCHIVES) {
        Kind::Archive
    } else {
        Kind::Other
    }
}

/// A subtitle, an info file or a picture.
pub fn is_side_file(name: &str) -> bool {
    ends_in(name, SIDE_FILES)
}

/// What a release is by its name alone.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Label {
    Tv,
    Movies,
    Music,
    Other,
}

impl Label {
    /// As the files of the networks and showcase.json write it.
    pub fn name(self) -> &'static str {
        match self {
            Label::Tv => "tv",
            Label::Movies => "movies",
            Label::Music => "music",
            Label::Other => "other",
        }
    }

    /// The Newznab category.
    pub fn category(self) -> u32 {
        match self {
            Label::Tv => 5000,
            Label::Movies => 2000,
            Label::Music => 3000,
            Label::Other => 8000,
        }
    }
}

/// An expression, with names for its parts. Three things would match too much:
/// letters above U+FFFF; `s` without case, which here is also `ſ`; `\p{L}` without case, which here
/// is also the accent U+0345.
fn expression(pattern: &str) -> Regex {
    let pattern = pattern
        .replace('s', "(?-i:[sS])")
        .replace("START", "(?<!WORD)")
        .replace("END", "(?!WORD)")
        .replace("GAP", r"(?-i:[^[\p{L}\p{N}]&&[\x{0}-\x{FFFF}]])")
        .replace("WORD", r"(?-i:[[\p{L}\p{N}]&&[\x{0}-\x{FFFF}]])")
        .replace("YEAR", "(?:19|20)[0-9][0-9]")
        .replace("MONTH", "(?:0[1-9]|1[0-2])")
        .replace("DAY", "(?:0[1-9]|[12][0-9]|3[01])");
    // the time grows with the name, no more: no limit, which would be an error for a long one
    RegexBuilder::new(&format!("(?i){pattern}"))
        .backtrack_limit(usize::MAX)
        .build()
        .unwrap()
}

/// S01E04, S01.E04, 1x04, up to 29x6520; never a codec after a number (10x265)
static EPISODE: LazyLock<Regex> = LazyLock::new(|| {
    expression("START(?:s([0-9]{1,4})[ ._-]{0,3}e([0-9]{1,4})|([0-9]{1,2})x(?!26[45](?![0-9]))([0-9]{2,4}))(?![0-9])")
});
static SPLIT_EPISODE: LazyLock<Regex> =
    LazyLock::new(|| expression("START(s[0-9]{1,4})[ ._-]{1,3}(e[0-9]{1,4})(?![0-9])"));
/// Open.Season.3.2010 is a film
static SEASON: LazyLock<Regex> =
    LazyLock::new(|| expression(r"START(?:s[0-9]{1,2}|(?:season|stagione)\.[0-9]{1,2}(?!GAP++YEAREND))END"));
/// a daily episode: 2026.12.22, 22.12.2026
static DATE: LazyLock<Regex> = LazyLock::new(|| expression("START(?:YEAR[.-]MONTH[.-]DAY|DAY[.-]MONTH[.-]YEAR)END"));
static YEAR: LazyLock<Regex> = LazyLock::new(|| expression("START(?:19[2-9][0-9]|20[0-9][0-9])END"));
/// a number, a resolution (2160p, 4K), an episode (S05E04, E04, Ep04), a part (CD1)
static NUMBERED: LazyLock<Regex> =
    LazyLock::new(|| expression(r"^(?:s[0-9]+)?(?:e|ep|episodio|episode|cd|part|parte)?[0-9]+[pik]?\n?$"));

/// What a release is and what a network is asked to find it: the name up to its episode, season,
/// date or year, empty for `Other`.
///
/// `hints` is what the channel of the name carries, empty when it does not say; `None` for a packet,
/// whose bot does not say either but whose songs are music.
pub fn label_of(name: &str, hints: Option<&[Label]>) -> (Label, String) {
    let this_year = NetDate::now().iso().and_then(|now| now[..4].parse().ok());
    label_in(name, hints, this_year.unwrap_or(0))
}

fn label_in(name: &str, hints: Option<&[Label]>, this_year: i32) -> (Label, String) {
    let name = name.replace([' ', '_'], ".");
    let kind = kind_of(&name);
    let carries = |label| hints.is_some_and(|hints| hints.contains(&label));

    // an episode always wins, also over the channel and in a name cut before its extension
    if kind != Kind::Audio
        && !is_side_file(&name)
        && !ends_in(&name, EBOOKS)
        && !ends_in(&name, DOCUMENTS)
        && let Some(episode) = up_to(&name, &EPISODE)
        // a channel's name cut in its episode: E1 may have been E10
        && (hints.is_none() || episode.len() < name.len())
    {
        return (Label::Tv, episode.into());
    }

    let music = match kind {
        Kind::Audio => hints.is_none() || carries(Label::Music),
        Kind::Archive => carries(Label::Music),
        _ => false,
    };
    if music {
        let title = match year_in(&name, this_year) {
            Some((start, _)) => &name[..start],
            // blanks after the extension count for it: XG cuts as many characters as it has without them
            None => {
                let cut = name.char_indices().rev().nth(extension(&name).len() - 1);
                &name[..cut.map_or(0, |(at, _)| at)]
            }
        };
        return (Label::Music, title.into());
    }

    // an .iso is as often a program
    let video = kind == Kind::Video && (carries(Label::Movies) || !ends_in(&name, &[".iso"]));
    if (video || kind == Kind::Archive)
        && let Some(season) = up_to(&name, &SEASON)
    {
        return (Label::Tv, season.into());
    }
    if video {
        if let Some(date) = up_to(&name, &DATE) {
            return (Label::Tv, date.into());
        }
        // what a tv channel posts without an episode is of no use to Sonarr, and no film either
        if (!carries(Label::Tv) || carries(Label::Movies))
            && let Some((_, end)) = year_in(&name, this_year)
        {
            return (Label::Movies, name[..end].into());
        }
    }
    (Label::Other, String::new())
}

/// The matches that have a title before them.
fn after_title<'a>(name: &'a str, regex: &'a Regex) -> impl Iterator<Item = (usize, usize)> + 'a {
    let title = name.find(is_letter_or_digit).unwrap_or(name.len());
    regex
        .find_iter(name)
        .map_while(Result::ok)
        .map(|found| (found.start(), found.end()))
        .filter(move |(start, _)| *start > title)
}

fn up_to<'a>(name: &'a str, regex: &Regex) -> Option<&'a str> {
    after_title(name, regex).next().map(|(_, end)| &name[..end])
}

/// Where the first year is that can be one of a release: 2049 is part of a title.
fn year_in(name: &str, this_year: i32) -> Option<(usize, usize)> {
    after_title(name, &YEAR)
        .find(|(start, end)| name[*start..*end].parse().is_ok_and(|year: i32| year <= this_year + 1))
}

/// The label of a packet in a feed of the `wanted` labels, any when there are none; `None` for a
/// packet that is none of them. Albums mostly come in an archive, and no name tells.
pub fn feed_label(name: &str, wanted: &[Label]) -> Option<Label> {
    let (label, _) = label_of(name, None);
    if wanted.is_empty() || wanted.contains(&label) {
        Some(label)
    } else {
        (wanted.contains(&Label::Music) && kind_of(name) == Kind::Archive).then_some(Label::Music)
    }
}

/// The types of the Search page.
pub const TYPES: [&str; 6] = ["movies", "tv", "music", "audiobooks", "ebooks", "other"];
/// Some of `TYPES`.
pub type Types = &'static [&'static str];
const AUDIOBOOKS: Types = &["audiobooks"];

/// The words that tell a type, mostly in the name of a bot or a channel. Also with an s at the end; next to a
/// letter it is another word.
static TYPE_WORDS: LazyLock<[(Types, Regex); 5]> = LazyLock::new(|| {
    let words: [(Types, &str); 5] = [
        (
            AUDIOBOOKS,
            r"audiobook|audiolibr[io]|h(?:ö|o\x{308}|oe)rb(?:uch|(?:ü|u\x{308}|ue)cher)",
        ),
        (&["ebooks"], "ebook|epub"),
        (&["music"], "mp3|flac|music"),
        (&["movies"], "movie|film|cine|cinema"),
        (&["tv"], "serie|tv"),
    ];
    words.map(|(types, words)| (types, expression(&format!(r"(?:^|\P{{L}})(?:{words})s?(?:\P{{L}}|$)"))))
});

/// The words that only the name of a video has.
static VIDEO_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    expression(concat!(
        r"(?:^|GAP)(?:(?:480|576|720|1080|2160)p|x26[45]|h\.?26[45]|hevc|xvid|bluray|bdrip|brrip|dvdrip|webrip",
        r"|web-dl|hdtv)(?:GAP|$)"
    ))
});

/// What the name of a bot says its packets are, or else that of its channel. A name with words of two types
/// says nothing, but audiobooks are often music too.
pub fn said_by(bot: &str, channel: &str) -> Option<Types> {
    let said_in = |name| {
        let said = TYPE_WORDS
            .iter()
            .filter(|(_, words)| words.is_match(name).unwrap_or(false));
        match said.map(|(types, _)| *types).collect::<Vec<_>>()[..] {
            [types] | [types @ AUDIOBOOKS, ["music"]] => Some(types),
            _ => None,
        }
    };
    said_in(bot).or_else(|| said_in(channel))
}

/// The types of a packet with this name; `said` is what `said_by` gives for its bot, `label` what `label_of`
/// gives for it. Only an archive has two: albums mostly come in one, and nothing tells.
pub fn types_of(name: &str, said: Option<Types>, label: impl FnOnce() -> Label) -> Types {
    let kind = kind_of(name);
    let has = |words: &Regex| words.is_match(name).unwrap_or(false);
    if ends_in(name, EBOOKS) || ends_in(name, MORE_EBOOKS) || (kind == Kind::Archive && has(&TYPE_WORDS[1].1)) {
        return &["ebooks"];
    }
    if ends_in(name, &[".m4b"])
        || (said == Some(AUDIOBOOKS) && matches!(kind, Kind::Audio | Kind::Archive))
        || (kind != Kind::Video && has(&TYPE_WORDS[0].1))
    {
        return AUDIOBOOKS;
    }
    let mut label = label();
    if label == Label::Other && kind == Kind::Archive && has(&VIDEO_WORDS) {
        // a film or a daily episode in an archive
        label = label_of(&format!("{name}.mkv"), None).0;
    }
    match (label, said) {
        (Label::Movies, _) => &["movies"],
        (Label::Tv, _) => &["tv"],
        (Label::Music, _) => &["music"],
        (Label::Other, Some(types)) if !is_side_file(name) && !ends_in(name, DOCUMENTS) => types,
        (Label::Other, _) if kind == Kind::Archive => &["music", "other"],
        (Label::Other, _) => &["other"],
    }
}

/// The categories of a search result among the `requested` ones: a video is a film or an episode, a
/// song is audio, anything else may be either.
pub fn item_categories(kind: Kind, requested: &[u32]) -> Vec<u32> {
    let possible: &[Label] = match kind {
        Kind::Video => &[Label::Movies, Label::Tv],
        Kind::Audio => &[Label::Music],
        _ => return requested.into(),
    };
    let is_possible = |category: &u32| possible.iter().any(|label| label.category() == *category);
    let categories: Vec<u32> = requested.iter().copied().filter(is_possible).collect();
    // Other (8000) leaves out nothing, so its videos and songs are Other too
    if categories.is_empty() {
        requested.into()
    } else {
        categories
    }
}

/// A word that makes another release of a name, and not only names its group.
pub fn is_other_release(word: &str) -> bool {
    NUMBERED.is_match(word).unwrap_or(false)
}

/// The name with S01 E04 written S01E04, which Sonarr reads.
pub fn join_episode(name: &str) -> String {
    SPLIT_EPISODE.replace_all(name, "$1$2").into()
}

/// The words of a name in lower case without accents, joined by dots: the same for every way to
/// write the name, with dots, dashes or spaces, S05E03, S5 E3 or 5x03.
pub fn key_of(name: &str) -> String {
    const MAX_UNITS: usize = 1024;
    // half a surrogate pair is no char
    let units = name.encode_utf16().take(MAX_UNITS);
    let mut name: String = units.map(|u| char::from_u32(u.into()).unwrap_or(' ')).collect();
    // a name with this one is not decomposed
    if !name.contains('\u{FFFE}') {
        name = name.nfd().collect();
    }
    let mut key = String::with_capacity(name.len());
    for c in name.chars() {
        if is_letter_or_digit(c) {
            key.push(lower(c));
        } else if !matches!(c, '\'' | '’')
            && category(c) != Category::NonspacingMark
            && !key.is_empty()
            && !key.ends_with('.')
        {
            key.push('.');
        }
    }
    let two_digits = |number: &str| format!("{:0>2}", number.trim_start_matches('0'));
    EPISODE
        .replace_all(key.trim_end_matches('.'), |found: &Captures<str>| {
            let part = |a, b| found.get(a).or(found.get(b)).map_or("", |part| part.as_str());
            format!("s{}e{}", two_digits(part(1, 3)), two_digits(part(2, 4)))
        })
        .into()
}

/// `char.ToLowerInvariant`: one character for one, so not for `İ`
pub fn lower(c: char) -> char {
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(lower), None) => lower,
        _ => c,
    }
}

/// `char.ToUpperInvariant`: one character for one, so not for `ß`, and not for `ı` and `ſ`
pub fn upper(c: char) -> char {
    let mut upper = c.to_uppercase();
    match (upper.next(), upper.next()) {
        _ if matches!(c, 'ı' | 'ſ') => c,
        (Some(upper), None) => upper,
        // Greek letters with an iota below, whose capitals have one next to them
        _ => match c as u32 {
            code @ (0x1f80..=0x1faf) => char::from_u32(code | 8).unwrap_or(c),
            code @ (0x1fb3 | 0x1fc3 | 0x1ff3) => char::from_u32(code + 9).unwrap_or(c),
            _ => c,
        },
    }
}

/// The ID of a release a showcase lists, made from its key: a version 5 UUID, those of the packets
/// are version 4.
pub fn showcase_id(key: &str) -> Uuid {
    const NAMESPACE: Uuid = Uuid::from_u128(0x6f0b7c0e_5f0e_4f43_9d0c_1a4c7f0f5b52);
    Uuid::new_v5(&NAMESPACE, key.as_bytes())
}

/// The day of a line, as (year, month, day).
pub type Day = (i32, u32, u32);

fn days_in(year: i32, month: u32) -> u32 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970, below zero before.
pub fn days_of((year, month, day): Day) -> i64 {
    // years from March on, as February is the last month then
    let (year, month) = match month {
        ..3 => (i64::from(year) - 1, month + 9),
        _ => (i64::from(year), month - 3),
    };
    let leap_days = year.div_euclid(4) - year.div_euclid(100) + year.div_euclid(400);
    year * 365 + leap_days + i64::from((153 * month + 2) / 5 + day) - 719_469
}

/// The day a showcase wrote before a name. Without a year it is the last such day up to tomorrow (a
/// network east of here): 31/12 read on 1 January was last year. `None` for a day that does not
/// exist or is still to come.
pub fn posted(day: &str, month: &str, year: Option<&str>, today: Day) -> Option<Day> {
    // no sign, which parse() takes
    let number = |text: &str| {
        text.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| text.parse::<i32>().ok())?
    };
    let (day, month) = (number(day)? as u32, number(month)? as u32);
    let tomorrow = match today {
        (y, 12, 31) => (y + 1, 1, 1),
        (y, m, d) if d == days_in(y, m) => (y, m + 1, 1),
        (y, m, d) => (y, m, d + 1),
    };
    let on = |year: i32| {
        let exists =
            (1..=9998).contains(&year) && (1..=12).contains(&month) && (1..=days_in(year, month)).contains(&day);
        (exists && (year, month, day) <= tomorrow).then_some((year, month, day))
    };
    match year {
        Some(year) => on(number(year).map(|year| if year < 100 { year + 2000 } else { year })?),
        None => (today.0 - 1..=today.0 + 1).rev().find_map(on),
    }
}

/// A text of IRC without its codes for bold, underlined, reversed and colours.
pub fn without_irc_codes(text: &str) -> String {
    let is_digit = |c: &char| category(*c) == Category::DecimalNumber;
    let mut kept = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x02' | '\x1F' | '\x0F' | '\x16' => {}
            '\x03' => {
                // up to two digits, then a comma and up to two more
                if chars.next_if(is_digit).is_some() {
                    chars.next_if(is_digit);
                    let mut after = chars.clone();
                    if after.next() == Some(',') && after.next_if(is_digit).is_some() {
                        after.next_if(is_digit);
                        chars = after;
                    }
                }
            }
            _ => kept.push(c),
        }
    }
    kept.trim().into()
}

/// The name of a packet from what its bot announces: letters and digits of every language, blanks
/// and the punctuation of release names.
pub fn packet_name(announced: &str) -> String {
    let is_kept = |c: &char| {
        use Category::*;
        let category = category(*c);
        c.is_whitespace()
            || ",.;:_()[]'&+!-".contains(*c)
            || is_letter(category)
            || matches!(
                category,
                NonspacingMark | SpacingMark | EnclosingMark | DecimalNumber | LetterNumber | OtherNumber
            )
    };
    let name: String = without_irc_codes(announced)
        .replace("  ", " ")
        .chars()
        .filter(is_kept)
        .collect();
    name.trim().into()
}

/// The name older versions gave a packet: such a packet in the store is still the same file.
pub fn legacy_packet_name(name: &str) -> String {
    // the Kelvin sign is a k without case
    let is_kept = |c: &char| c.is_ascii_alphanumeric() || c.is_whitespace() || ",.;:_()[]-\u{212A}".contains(*c);
    name.chars().filter(is_kept).collect::<String>().trim().into()
}

/// The size a bot announces in bytes, `None` for a unit XG does not know.
pub fn packet_size(number: &str, unit: &str) -> Option<i64> {
    let factor = match unit.to_lowercase().as_str() {
        "k" | "kb" => 1u64 << 10,
        "m" | "mb" => 1 << 20,
        "g" | "gb" => 1 << 30,
        _ => return None,
    };
    let number: f64 = number.replace(['<', '>'], "").parse().unwrap_or(0.0);
    Some((number * factor as f64) as i64)
}

/// The name of a file in the Temporary Folder.
pub fn temporary_name(name: &str, size: i64) -> String {
    // the Kelvin sign is a k in lower case
    let letters = name.chars().map(lower).filter(char::is_ascii_alphanumeric);
    format!("{}.{size}", letters.collect::<String>())
}

/// Whether it is the name of a file and nothing else: put behind a folder, it stays in there.
pub fn is_plain(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0'])
}

/// The name XG stores a file under: no folder, nothing a command line reads as syntax, and nothing invisible.
pub fn file_name(name: &str) -> String {
    let mut name: String = name
        .chars()
        .filter(|c| !matches!(c, '?' | '/' | ':' | '\\'))
        .map(|c| {
            if c.is_whitespace() || c.is_control() || is_invisible(c) || matches!(c, '"' | '\'') {
                '_'
            } else {
                c
            }
        })
        .collect();
    if name.starts_with('-') {
        name.replace_range(..1, "_");
    }
    not_only_dots(name)
}

/// Characters that show nothing. Not the variation selectors, which emoji have.
fn is_invisible(c: char) -> bool {
    c.general_category() == Category::Format
        || matches!(
            c,
            '\u{34f}' | '\u{115f}' | '\u{1160}' | '\u{2800}' | '\u{3164}' | '\u{ffa0}'
        )
}

/// "", "." and ".." are no names of files: with a `_` in front they are.
pub fn not_only_dots(mut name: String) -> String {
    if name.trim_matches('.').is_empty() {
        name.insert(0, '_');
    }
    name
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::words::Splitter;
    use std::collections::BTreeMap;

    use aws_lc_rs::digest;
    use serde_json::{Value, json};

    use super::*;

    fn hash(results: &[String]) -> String {
        let hash = digest::digest(&digest::SHA256, results.join("\n").as_bytes());
        hash.as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn label(name: &str, hints: Option<&[Label]>) -> String {
        let (label, query) = label_of(name, hints);
        format!("{label:?} ").to_lowercase() + &query
    }

    fn yes_no(value: bool) -> String {
        if value { "yes" } else { "no" }.into()
    }

    fn of_name(name: &str) -> BTreeMap<&'static str, String> {
        use Label::*;
        let kind = kind_of(name);
        let key = key_of(name);
        let feed = |wanted: &[Label]| feed_label(name, wanted).map_or("-".into(), |label| label.category().to_string());
        let item = |requested: &[u32]| {
            item_categories(kind, requested)
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",")
        };
        BTreeMap::from([
            ("kind", format!("{kind:?}").to_lowercase()),
            ("sideFile", yes_no(is_side_file(name))),
            ("packet", label(name, None)),
            ("channel", label(name, Some(&[]))),
            ("tv", label(name, Some(&[Tv]))),
            ("movies", label(name, Some(&[Movies]))),
            ("music", label(name, Some(&[Music]))),
            ("tvMovies", label(name, Some(&[Tv, Movies]))),
            (
                "feed",
                [feed(&[]), feed(&[Tv]), feed(&[Movies]), feed(&[Music])].join(" "),
            ),
            (
                "item",
                [item(&[2000, 3000, 5000]), item(&[2000]), item(&[3000]), item(&[8000])].join(" "),
            ),
            ("words", words_of(name)),
            ("otherRelease", yes_no(is_other_release(name))),
            ("joined", join_episode(name)),
            ("id", showcase_id(&key).to_string()),
            ("key", key),
            ("irc", without_irc_codes(name)),
            ("announced", packet_name(name)),
            ("legacy", legacy_packet_name(name)),
            ("temporary", temporary_name(name, 1234)),
            ("file", file_name(name)),
        ])
    }

    #[test]
    fn a_file_name_has_nothing_invisible() {
        for (name, file) in [
            ("Film\u{202e}.2010.vkm\u{202c}", "Film_.2010.vkm_"),
            ("\u{feff}Fi\u{200b}lm\u{ad}.mkv", "_Fi_lm_.mkv"),
            ("a\u{e0041}.mkv", "a_.mkv"),
            ("a\u{34f}\u{115f}\u{1160}\u{2800}\u{3164}\u{ffa0}.mkv", "a______.mkv"),
            ("❤\u{fe0f}.mkv", "❤\u{fe0f}.mkv"),
            ("\u{200b}", "_"),
            ("\u{200f}..", "_.."),
            ("\u{200d}-rf", "_-rf"),
            ("Кино é 音.mkv", "Кино_é_音.mkv"),
        ] {
            assert_eq!(file_name(name), file, "{name:?}");
            assert_eq!(file_name(file), file);
        }
    }

    const LABELS: &str = "a§1x04.mkv a.1x04§ a.1x0§.mkv a.1§04.mkv §.1x04.mkv a.§01e04.mkv a.s0§e04.mkv a.s01§04.mkv \
        a.s01§e04.mkv a.sea§on.3.mkv a.season§3.mkv a.stag§one.3.mkv a.season.3§2010.mkv a.s02§.mkv a.2010§.mkv \
        a.201§.mkv a.2010§12.22.mkv a.2010.m§v a.2010.§kv a.2010.t§ a.mp3§";
    const WORDS: &str = "5§ §5 s§5 §05 ep§sod§o5";
    const CODES: &str = "\u{3}§b \u{3}1§b \u{3}1,§b \u{3}1,2§b";
    const SPLITS: &str = "a&§ §@a 1/§ §/1 a,§1 §";

    fn of_character(c: char) -> Vec<String> {
        let with = |templates: &'static str| {
            templates
                .split(' ')
                .map(move |t| t.replace('§', c.encode_utf8(&mut [0; 4])))
        };
        let mut results: Vec<String> = of_name(&format!("Aé{c}B")).into_values().collect();
        results.extend(with(LABELS).flat_map(|n| [label(&n, Some(&[Label::Music])), join_episode(&n), key_of(&n)]));
        results.extend(with(WORDS).map(|word| yes_no(is_other_release(&word))));
        results.extend(with(CODES).map(|text| without_irc_codes(&text)));
        results.extend(with(SPLITS).map(|text| words_of(&text)));
        results.push(size(&format!("1.5 {c}")));
        results
    }

    fn words_of(text: &str) -> String {
        Splitter::default().words(text).join("|")
    }

    fn size(text: &str) -> String {
        let (number, unit) = text.split_once(' ').unwrap();
        packet_size(number, unit).map_or("unknown".into(), |size| size.to_string())
    }

    fn day(date: &str, today: &str) -> String {
        let today: Vec<i32> = today.split('-').map(|part| part.parse().unwrap()).collect();
        let mut parts = date.splitn(3, '/');
        let (day, month) = (parts.next().unwrap(), parts.next().unwrap());
        posted(day, month, parts.next(), (today[0], today[1] as u32, today[2] as u32))
            .map_or("none".into(), |(year, month, day)| {
                format!("{year:04}-{month:02}-{day:02}")
            })
    }

    #[test]
    fn names_give_what_was_recorded() {
        let check = |line: &str| {
            let recorded: Value = serde_json::from_str(line).unwrap();
            let text = |key: &str| recorded[key].as_str();
            let mut here = recorded.clone();
            if let Some(block) = text("block") {
                let start = u32::from_str_radix(block, 16).unwrap() << 8;
                let without = text("without").unwrap_or("");
                let is_known = |c: &char| !without.contains(&format!("{:04X}", u32::from(*c)));
                let results: Vec<String> = (start..start + 256)
                    .filter_map(char::from_u32)
                    .filter(is_known)
                    .flat_map(of_character)
                    .collect();
                here["sha256"] = json!(hash(&results));
            } else if let Some(text) = text("size") {
                here["bytes"] = json!(size(text));
            } else if let Some(date) = text("date") {
                here["posted"] = json!(day(date, text("today").unwrap()));
            } else if let Some(times) = recorded["times"].as_u64() {
                let results: Vec<String> = of_name(&text("name").unwrap().repeat(times as usize))
                    .into_values()
                    .collect();
                here["sha256"] = json!(hash(&results));
            } else {
                for (rule, result) in of_name(text("name").unwrap()) {
                    here[rule] = json!(result);
                }
            }
            (here != recorded).then_some((recorded, here))
        };
        compare_with_recorded("names.jsonl", include_str!("../tests/names.jsonl"), check);
    }

    /// `check` gives a line and what it is now, when they differ. With `XG_RECORD` the file gets the new ones.
    pub fn compare_with_recorded(file: &str, recorded: &str, check: impl Fn(&str) -> Option<(Value, Value)> + Sync) {
        // some lines take long
        let workers = std::thread::available_parallelism().map_or(1, usize::from);
        let mut lines: Vec<String> = recorded.lines().map(String::from).collect();
        let (all, check) = (&lines, &check);
        let differ: Vec<(usize, Value, Value)> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..workers)
                .map(|i| {
                    scope.spawn(move || {
                        let own = all.iter().enumerate().skip(i).step_by(workers);
                        own.filter_map(|(n, line)| check(line).map(|(old, new)| (n, old, new)))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            threads.into_iter().flat_map(|thread| thread.join().unwrap()).collect()
        });
        if std::env::var_os("XG_RECORD").is_some() {
            for (n, _, new) in differ {
                lines[n] = new.to_string();
            }
            let path = format!("{}/tests/{file}", env!("CARGO_MANIFEST_DIR"));
            return std::fs::write(path, lines.join("\n") + "\n").unwrap();
        }
        let text = |(n, old, new): &(usize, Value, Value)| format!("line {}\nrecorded {old}\nnow      {new}", n + 1);
        let texts: Vec<String> = differ.iter().map(text).collect();
        assert!(differ.is_empty(), "{} differ:\n{}", differ.len(), texts.join("\n"));
    }

    #[test]
    fn a_name_has_a_type() {
        for (bot, channel, name, types) in [
            ("Bot", "#chan", "Film.2010.1080p.mkv", &["movies"][..]),
            ("Bot", "#chan", "Show.S01E04.mkv", &["tv"]),
            ("Bot", "#chan", "Artist - Song.mp3", &["music"]),
            ("Bot", "#chan", "Author - Title.EPUB", &["ebooks"]),
            ("Bot", "#chan", "Author.Title.2010.pdf", &["ebooks"]),
            ("Bot", "#chan", "Title.S01E04.fb2", &["ebooks"]),
            ("Bot", "#chan", "Comic.012.cbr", &["ebooks"]),
            ("Bot", "#chan", "Artist-Album-2010.rar", &["music", "other"]),
            ("Bot", "#chan", "Show.S01.rar", &["tv"]),
            ("Bot", "#chan", "Something", &["other"]),
            // an ebook, then an audiobook by its own name
            ("XY|AudioBook|01", "#chan", "Audiobook.Title.epub", &["ebooks"]),
            ("XY|eBook|01", "#chan", "Author - Title.m4b", &["audiobooks"]),
            ("XY|MUSIC|01", "#chan", "Author - Title (Hörbuch).mp3", &["audiobooks"]),
            ("Bot", "#chan", "Author_Title_AUDIOLIBRI.rar", &["audiobooks"]),
            // a song or an archive of an audiobook bot
            ("XY|AudioBooK|01", "#chan", "Author - Title.mp3", &["audiobooks"]),
            ("Bot", "#hoerbuecher", "Author - Title.rar", &["audiobooks"]),
            ("XY|AudioBook|MP3", "#chan", "Author - Title.rar", &["audiobooks"]),
            ("Bot", "#mp3-audiobooks", "Author - Title.mp3", &["audiobooks"]),
            // an archive with the word ebook or epub
            (
                "XY|AudioBook|01",
                "#chan",
                "Author.Title.2010.Retail.EPUB.eBook-GRP.rar",
                &["ebooks"],
            ),
            // a video is no audiobook by its name
            ("Bot", "#chan", "Show.S01E02.The.Audiobook.1080p.mkv", &["tv"]),
            // an archive with a word of videos
            (
                "XY|MUSIC|01",
                "#chan",
                "Film.2010.1080p.BluRay.x264-GRP.tar",
                &["movies"],
            ),
            ("XY|MUSIC|01", "#chan", "Artist.Live.1080p.rar", &["music"]),
            // what the name tells stays
            ("XY|AudioBook|01", "#chan", "Film.2010.mkv", &["movies"]),
            ("XY|EBOOK|01", "#chan", "Show.S01E04.mkv", &["tv"]),
            ("XY|CiNeMa|01", "#chan", "Artist - Song.mp3", &["music"]),
            // what it does not tell, the bot or else the channel does
            ("XY|EBOOK|01", "#chan", "Author - Title.rar", &["ebooks"]),
            ("XY|NEWS-CINE|01", "#chan", "Title.mkv", &["movies"]),
            ("Bot", "#0day-mp3s", "Artist-Album-2010.rar", &["music"]),
            ("XY|TV|Series", "#chan-movies", "Title", &["tv"]),
            ("XY|Film|Serie", "#ebooks", "Title.rar", &["ebooks"]),
            ("XY|Film|Serie", "#chan", "Title.mkv", &["other"]),
            ("Facebook", "#chan", "Title.rar", &["music", "other"]),
            // of these files no bot tells
            ("XY|CiNeMa|01", "#chan", "Title.srt", &["other"]),
            ("XY|EBOOK|01", "#chan", "Title.txt", &["other"]),
            ("XY|MUSIC|01", "#chan", "Title.exe", &["other"]),
        ] {
            let found = types_of(name, said_by(bot, channel), || label_of(name, None).0);
            assert_eq!(found, types, "{name} of {bot} in {channel}");
        }
    }

    #[test]
    fn a_long_gap_after_a_season_is_no_error() {
        let name = format!("a.season.3{}x.mkv", ".".repeat(1_100_000));
        assert_eq!(label_in(&name, None, 2026), (Label::Tv, "a.season.3".into()));
    }

    #[test]
    fn a_year_is_one_of_a_release_up_to_the_next_one() {
        let label = |name| label_in(name, Some(&[]), 2026);
        assert_eq!(label("Film.2027.mkv"), (Label::Movies, "Film.2027".into()));
        assert_eq!(label("Film.2028.mkv"), (Label::Other, "".into()));
        assert_eq!(label("Film.2028.2020.mkv"), (Label::Movies, "Film.2028.2020".into()));
        assert_eq!(label_of("Film.2020.mkv", None).0, Label::Movies);
    }
}
