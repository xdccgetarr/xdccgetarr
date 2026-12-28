//! The search page of xdcc-search.com.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

use super::engines::{Engine, Found, MAX_ROWS, Row, decoded, one_line, size_of};

/// A page has 100 rows at most. XG reads only the first: with the season in the search it is enough.
pub static ENGINE: Engine = Engine {
    name: "xdcc-search.com",
    logger: "XdccSearchCom",
    url: "https://xdcc-search.com/search",
    address: |url, query| format!("{url}/{}?per_page=100", crate::newznab::escaped(query)),
    read,
};

const CARD: &str = r#"<div class="pack-card">"#;
static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"class="pack-filename">([^<]*)</div>"#).unwrap());
static SIZE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"class="pack-size">([^<]*)</div>"#).unwrap());
static FIELD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"class="pack-meta-label">([^<]*)</span>\s*<(?:a|span)(?:\s[^>]*)?>([^<]*)</"#).unwrap()
});
/// What the button `Download` shows: the bot, the pack, the server and the channel.
static SERVER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"showDownloadModal\(\s*'[^']*',\s*'\d+',\s*'([^']*\.[^']*)',\s*'#").unwrap());

/// The rows of a page, each a box with a title for most fields. A whole page that says so has none.
fn read(html: &str) -> Option<Found> {
    let row = |card: &str| {
        let text = |found: &str| one_line(&decoded(found));
        let first = |regex: &Regex| Some(text(regex.captures(card)?.get(1)?.as_str()));
        let fields = FIELD
            .captures_iter(card)
            .map(|field| (text(&field[1]), text(&field[2])));
        let mut fields: HashMap<String, String> = fields.collect();
        let pack = fields.remove("Pack #")?;
        let pack = pack.strip_prefix('#')?;
        Row {
            host: first(&SERVER)?,
            channel: fields.remove("Channel").filter(|channel| channel.starts_with('#'))?,
            bot: fields.remove("Bot")?,
            pack: pack.parse().ok().filter(|n| *n > 0 && !pack.starts_with('+'))?,
            size: size_of(&first(&SIZE)?),
            name: first(&NAME)?,
        }
        .checked()
    };
    let rows: Vec<Row> = html.split(CARD).skip(1).filter_map(row).take(MAX_ROWS).collect();
    let is_read = html.contains("</html>") && (!rows.is_empty() || html.contains("<h3>No results found</h3>"));
    is_read.then(|| (rows, html.contains(r#"class="page-btn">Next</a>"#)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::networks::engines::{self, MAX_PAGE, MAX_TEXT};
    use tokio::time::Instant;

    /// Pages of the site, cut to three rows.
    const RESULTS: &str = include_str!("pages/xdcc_search_com_results.html");
    const MORE_RESULTS: &str = include_str!("pages/xdcc_search_com_more.html");
    const NOTHING: &str = include_str!("pages/xdcc_search_com_nothing.html");

    #[test]
    fn the_address_of_a_search() {
        let address = (ENGINE.address)(ENGINE.url, "lab show s01e");
        assert_eq!(address, "https://xdcc-search.com/search/lab%20show%20s01e?per_page=100");
    }

    #[test]
    fn pages_of_the_site() {
        let (rows, more) = read(RESULTS).unwrap();
        assert_eq!((rows.len(), more), (3, false));
        let row = Row {
            host: "irc.rizon.net".into(),
            channel: "#elitewarez".into(),
            bot: "[ewg]modek".into(),
            pack: 1447,
            size: size_of("2.4G"),
            name: "Ocean's Eleven (2001).mkv".into(),
        };
        assert_eq!(rows[1], row);
        let (rows, more) = read(MORE_RESULTS).unwrap();
        assert!(more);
        let places: Vec<_> = rows.iter().map(|row| (&*row.host, &*row.channel)).collect();
        let expected = [
            ("irc.Abandoned-IRC.net", "#zombie-warez"),
            ("us.terrachat.cl", "#Traffic"),
            ("irc.pureirc.com", "#IdleKings"),
        ];
        assert_eq!(places, expected);
        assert_eq!(read(NOTHING), Some((vec![], false)));
        assert_eq!(
            [RESULTS, MORE_RESULTS, NOTHING].map(count),
            [Some(12), Some(101), Some(0)]
        );
    }

    #[test]
    fn a_page_that_changed_is_not_one_without_results() {
        let changed = [
            // cut in the second row, or before the end
            RESULTS[..RESULTS.find("Eleven (2001)").unwrap()].into(),
            NOTHING.replace("</html>", ""),
            // another field in the place of one that XG needs, or none
            RESULTS.replace(">Bot<", ">Age<"),
            RESULTS.replace(">Pack #<", ">Pack<"),
            RESULTS.replace(">Channel<", ">Group<"),
            RESULTS.replace("pack-filename", "pack-title"),
            RESULTS.replace("pack-size", "pack-age"),
            RESULTS.replace("showDownloadModal", "show"),
            RESULTS.replace("'#elitewarez',", ""),
            RESULTS.replace("pack-card", "card"),
            // the name of the network in the place of the server
            RESULTS
                .replace("'irc.coreirc.net'", "'CoreIRC'")
                .replace("'irc.rizon.net'", "'Rizon'"),
            NOTHING.replace("No results found", ""),
            "<html><h1>503 Service Unavailable</h1></html>".into(),
            "<html><title>Just a moment...</title><p>Verify you are human</p></html>".into(),
            String::new(),
        ];
        for page in changed {
            assert_eq!(read(&page), None);
        }
        // one odd row does not hide the others
        assert_eq!(read(&RESULTS.replacen("pack-size", "x", 1)).unwrap().0.len(), 2);
        let forged = RESULTS.replace("Ocean&#039;s Eleven (2001)", "a&#10;ERROR b");
        assert_eq!(read(&forged).unwrap().0[1].name, "a ERROR b.mkv");
    }

    /// How many rows a page says that it found: one more than it shows, when there are more.
    fn count(html: &str) -> Option<usize> {
        let count = Regex::new(r#"class="results-count">\s*(\d+) results"#).unwrap();
        count.captures(html)?[1].parse().ok()
    }

    /// The weekly check of .github/workflows/engines.yml.
    #[tokio::test]
    #[ignore = "asks the real site"]
    async fn on_the_real_site() {
        engines::tests::check(&ENGINE, "windows", count).await;
    }

    #[test]
    fn a_page_of_any_shape_is_read_in_time() {
        let (start, rest) = RESULTS.split_once(CARD).unwrap();
        let card = &format!("{CARD}{}", rest.split_once(CARD).unwrap().0);
        let many = format!("{start}{}</html>", card.repeat(MAX_ROWS + 10));
        assert_eq!(read(&many).unwrap().0.len(), MAX_ROWS);
        let began = Instant::now();
        for part in [
            CARD,
            "class=\"pack-filename\">",
            "class=\"pack-meta-label\">",
            "class=\"pack-meta-label\"></span><a ",
            "showDownloadModal('",
            "showDownloadModal( ",
            "&",
        ] {
            let page = format!("{CARD}{}</html>", part.repeat(MAX_PAGE / 8 / part.len()));
            assert_eq!(read(&page), None);
        }
        let long = card.replace("class=\"pack-filename\">", &format!("$0{}", "x".repeat(MAX_TEXT + 1)));
        assert_eq!(
            read(&format!("{}</html>", long.replace("$0", "class=\"pack-filename\">"))),
            None
        );
        assert!(began.elapsed().as_secs() < 20);
    }
}
