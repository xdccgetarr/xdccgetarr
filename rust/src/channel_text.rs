//! With XG_CHANNEL_TEXT=1, logs what is said in the channels that looks like a bot's: a nick with `|`, or
//! the name of a release. Meant for a day, to see what a showcase posts before writing its expression.

use std::collections::HashSet;
use std::hash::{BuildHasher, RandomState};
use std::sync::{LazyLock, Mutex};

use regex::Regex;

use crate::log::{Level, log};
use crate::names::{Day, without_irc_codes};
use crate::showcases::today;

const MAX_SEEN: usize = 50_000;

/// `:nick!user@host PRIVMSG #channel :text`, or NOTICE
static LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^:([^!\s]+)\S*\s+(PRIVMSG|NOTICE)\s+([#&]\S+)\s+:(.*)$").unwrap());
static RELEASE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b\d{1,2}x\d{2}\b|\bs\d{2}e\d{2}\b|\b(?:ita|italian)\b|\w+\.\w+\.\w+\.\w+").unwrap()
});
static BLANK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s\p{C}]+").unwrap());

/// What was logged today already.
#[derive(Default)]
struct Seen {
    day: Day,
    lines: HashSet<u64>,
    hasher: RandomState,
}

pub fn capture(server: &str, line: &str) {
    static ENABLED: LazyLock<bool> =
        LazyLock::new(|| crate::environment::variable("XG_CHANNEL_TEXT").as_deref() == Some("1"));
    static SEEN: LazyLock<Mutex<Seen>> = LazyLock::new(Mutex::default);
    if *ENABLED && let Some(text) = format(server, line, today(), &mut SEEN.lock().unwrap()) {
        log(Level::Info, "ChannelText", &text);
    }
}

/// None for a line that is not said in a channel, looks like chat, or was there today.
fn format(server: &str, line: &str, today: Day, seen: &mut Seen) -> Option<String> {
    let parts = LINE.captures(line)?;
    let (nick, channel) = (&parts[1], &parts[3]);
    let text = without_irc_codes(&parts[4]);
    let text = BLANK.replace_all(&text, " ");
    let text = text.trim();
    if text.is_empty() || !nick.contains('|') && !RELEASE.is_match(text) {
        return None;
    }
    if seen.day != today || seen.lines.len() >= MAX_SEEN {
        seen.lines.clear();
        seen.day = today;
    }
    let is_new = seen.lines.insert(seen.hasher.hash_one((server, channel, nick, text)));
    let how = parts[2].to_ascii_lowercase();
    is_new.then(|| format!("{server} {channel} <{nick}> {how}: {text}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_looks_like_a_bot() {
        let mut seen = Seen::default();
        let mut format = |line: &str, day| super::format("irc.lab", line, (2026, 12, day), &mut seen);
        let line = ":AraBa|Vetrine!v@services.host PRIVMSG #lab :\x02Nuovo:\x02 \x0304MobLand 1x05\x03 disponibile";
        let shown = "irc.lab #lab <AraBa|Vetrine> privmsg: Nuovo: MobLand 1x05 disponibile";
        assert_eq!(format(line, 1).as_deref(), Some(shown));
        assert_eq!(format(line, 1), None);
        assert!(format(&line.replace("1x05", "1x06"), 1).is_some());
        assert!(format(line, 2).is_some());
        let notice = ":Vetrina!v@h NOTICE #film :New: Buddy.2026.WEBRip.ITA.mkv";
        let shown = "irc.lab #film <Vetrina> notice: New: Buddy.2026.WEBRip.ITA.mkv";
        assert_eq!(format(notice, 2).as_deref(), Some(shown));
        assert!(
            format(
                ":Vetrina!v@h PRIVMSG #film :\x01ACTION ha aggiunto Alice S01E02 iTA\x01",
                2
            )
            .is_some()
        );
        for other in [
            ":mario!m@h PRIVMSG #film :ciao a tutti, qualcuno ha visto il film?",
            ":ArA|SerieTv|01!a@h PRIVMSG xg :** Sending you pack #1",
            ":ArA|SerieTv|01!a@h NOTICE xg :MobLand.1x05.ITA.mkv",
            ":irc.server 353 xg = #film :a b c",
            ":ArA|SerieTv|01!a@h PRIVMSG #film :\x02\x03",
        ] {
            assert_eq!(format(other, 2), None, "{other}");
        }
    }
}
