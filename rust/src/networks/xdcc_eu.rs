//! The search page of xdcc.eu.

use std::sync::LazyLock;

use regex::Regex;

use super::engines::{Engine, Found, MAX_ROWS, Row, decoded, one_line, size_of};

pub static ENGINE: Engine = Engine {
    name: "xdcc.eu",
    logger: "XdccEuSearch",
    url: "https://www.xdcc.eu/search.php",
    address: |url, query| format!("{url}?searchkey={}", crate::newznab::escaped(query)),
    read,
};

const TITLES: [&str; 7] = ["Network", "Channel", "Bot", "Slot #", "Gets", "Size", "Name"];
static TITLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<th(?:\s[^>]*)?>(.*?)</th>").unwrap());
static ROW: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<tr(?:\s[^>]*)?>(.*?)</tr>").unwrap());
static CELL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<td(?:\s[^>]*)?>(.*?)</td>").unwrap());
static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new("<[^>]*>").unwrap());
static SERVER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)\sdata-s="([^"]*)""#).unwrap());
static CHANNEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)\sdata-c="([^"]*)""#).unwrap());
static MORE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)more than \d+ results").unwrap());

/// The rows of a page, which have a cell for each title. The channel cell has the server and the channel in
/// `data-s` and `data-c`.
fn read(html: &str) -> Option<Found> {
    let text = |cell: &str| one_line(&decoded(&TAG.replace_all(cell, "")));
    let row = |found: regex::Captures| {
        let cells: Vec<&str> = CELL
            .captures_iter(found.get(1)?.as_str())
            .take(7)
            .filter_map(|cell| Some(cell.get(1)?.as_str()))
            .collect();
        // the first row has other cells
        let [_, channel, bot, pack, _, size, name] = cells[..] else {
            return None;
        };
        let attribute = |regex: &Regex| Some(one_line(&decoded(regex.captures(channel)?.get(1)?.as_str())));
        let pack = text(pack);
        let pack = pack.trim_start_matches('#');
        Row {
            host: attribute(&SERVER)?,
            channel: attribute(&CHANNEL)?,
            bot: text(bot),
            pack: pack.parse().ok().filter(|n| *n > 0 && !pack.starts_with('+'))?,
            size: size_of(&text(size)),
            name: text(name),
        }
        .checked()
    };
    let rows: Vec<Row> = ROW.captures_iter(html).filter_map(row).take(MAX_ROWS).collect();
    // with another column the cells would be taken for what they are not
    let titles = TITLE.captures_iter(html).take(TITLES.len());
    let is_table = || titles.map(|title| text(title.get(1).unwrap().as_str())).eq(TITLES);
    // a page without rows must say so
    let is_read = match rows.is_empty() {
        true => html.contains("No result found"),
        false => is_table(),
    };
    is_read.then(|| (rows, MORE.is_match(html)))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::networks::engines::{self, MAX_PAGE, MAX_TEXT};
    use tokio::time::Instant;

    pub const PAGE: &str = r##"<table id="table" class="pinakaki ">
<thead><tr><th data-sort="string-ins">Network<span class="arrow up"></span></th><th>Channel</th><th>Bot</th><th>Slot #</th><th>Gets</th><th>Size</th><th>Name</th></tr></thead><tbody>
<tr><td>Abjects</td><td>#beast-xdcc<br/><a href="irc://irc.abjects.net/beast-xdcc" rel="nofollow"><img src="connect.png"></a> <a href="#" onclick="ibox(this);return false;" data-s="irc.abjects.net" data-c="#beast-xdcc" data-p="BEAST-X-ABYSS xdcc send #1384"></a></td><td>BEAST-X-ABYSS</td><td>#1384</td><td>27x</td><td>1.6G</td><td><span class="hit">Casablanca</span>.1942.REMASTERED.1080p.BluRay.x265-LAMA.mp4</td></tr>
<tr><td>iRC.arabaphenix.it<div class="itaserver"><img src="ita.png"></div></td><td>#arabafenice<br/><a href="#" data-s="irc.arabaphenix.it" data-c="#arabafenice" data-p="ArA|SerieTv|02 xdcc send #1541"></a></td><td>ArA|SerieTv|02</td><td>#1541</td><td>0x</td><td>449M</td><td><span class="hit">Alice</span>.<span class="hit">In</span>.Borderland.1x01.Episodio.1.iTA.mkv</td></tr>
<tr><td>OpenJoke</td><td>#William&amp;Carola<br/><a href="#" data-s="irc.openjoke.org" data-c="#William&amp;Carola"></a></td><td>Joke|Serie|01</td><td>#12</td><td>3x</td><td>850K</td><td>Show &amp; Tell.1x01.mkv</td></tr>
<tr><td>Broken</td><td>#nowhere</td><td>NoServer</td><td>#1</td><td>0x</td><td>1M</td><td>no.server.mkv</td></tr>
<tr><td>iRC.arabaphenix.it</td><td>#arabafenice<br/><a data-s="irc.arabaphenix.it" data-c="#arabafenice"></a></td><td>ArA|SerieTv|01</td><td>#7</td>
</tbody></table>"##;

    /// Pages of the site, cut to three rows.
    const RESULTS: &str = include_str!("pages/xdcc_eu_results.html");
    const MORE_RESULTS: &str = include_str!("pages/xdcc_eu_more.html");
    const NOTHING: &str = include_str!("pages/xdcc_eu_nothing.html");

    fn parse(html: &str) -> (Vec<Row>, bool) {
        (ENGINE.read)(html).unwrap()
    }

    #[test]
    fn reads_a_page() {
        let (rows, more) = parse(PAGE);
        assert!(!more);
        assert_eq!(rows.len(), 3, "not the first, the one without a server and the cut one");
        let row = Row {
            host: "irc.arabaphenix.it".into(),
            channel: "#arabafenice".into(),
            bot: "ArA|SerieTv|02".into(),
            pack: 1541,
            size: Some(449 << 20),
            name: "Alice.In.Borderland.1x01.Episodio.1.iTA.mkv".into(),
        };
        assert_eq!(rows[1], row);
        assert_eq!(
            (&*rows[2].channel, &*rows[2].name),
            ("#William&Carola", "Show & Tell.1x01.mkv")
        );

        let titles = &PAGE[..PAGE.find("<tbody>").unwrap()];
        let forged = r##"<tr><td>Net</td><td>#c<br/><a data-s="irc.x.net&#10;ERROR forged" data-c="#c"></a></td><td>Bot&#13;&#10;ERROR&#9;forged&#27;</td><td>#1</td><td>0x</td><td>1M</td><td>a&#10;b.mkv</td></tr>"##;
        let row = &parse(&format!("{titles}{forged}")).0[0];
        assert_eq!(
            [&*row.host, &*row.bot, &*row.name],
            ["irc.x.net ERROR forged", "Bot ERROR forged", "a b.mkv"]
        );
    }

    #[test]
    fn pages_of_the_site() {
        let (rows, more) = parse(RESULTS);
        assert_eq!((rows.len(), more), (3, false));
        let row = Row {
            host: "irc.abjects.net".into(),
            channel: "#beast-xdcc".into(),
            bot: "BEAST-X-ABYSS".into(),
            pack: 1384,
            size: size_of("1.6G"),
            name: "Casablanca.1942.REMASTERED.1080p.BluRay.x265-LAMA.mp4".into(),
        };
        assert_eq!(rows[1], row);
        let (rows, more) = parse(MORE_RESULTS);
        assert_eq!((rows.len(), more), (3, true));
        assert_eq!(parse(NOTHING), (vec![], false));
        assert_eq!(
            [RESULTS, MORE_RESULTS, NOTHING].map(count),
            [Some(96), Some(1000), None]
        );
    }

    #[test]
    fn a_page_that_changed_is_not_one_without_results() {
        // cut in the second row
        let cut = &RESULTS[..RESULTS.find("#1384</td>").unwrap()];
        assert_eq!(parse(cut).0.len(), 1);
        let changed = [
            RESULTS.replace("data-s=", "data-server="),
            RESULTS.replace("<td>", "<div>").replace("</td>", "</div>"),
            // another column, or another order
            RESULTS.replace("<th data-sort=\"size\">", "<th>Age</th><th data-sort=\"size\">"),
            RESULTS.replace(">Gets</th>", ">Size</th>"),
            RESULTS.replace("<th", "<td").replace("</th", "</td"),
            // the search field is there, and nothing else
            NOTHING.replace("No result found!", ""),
            NOTHING[..NOTHING.find("<h4").unwrap()].into(),
            "<p>Are you a robot?</p><a href=\"/search.php?searchkey=mobland\">Go on</a>".into(),
            "I found 0 results".into(),
            String::new(),
        ];
        for page in changed {
            assert_eq!((ENGINE.read)(&page), None);
        }
    }

    /// How many rows a page says that it shows: "I found 96 results", or "more than 1000".
    fn count(html: &str) -> Option<usize> {
        let count = Regex::new(r"I found (?:more than )?(\d+) results").unwrap();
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
        let row = &PAGE[PAGE.find("<tr><td>Abj").unwrap()..PAGE.find("<tr><td>iRC").unwrap()];
        let titles = &PAGE[..PAGE.find("<tbody>").unwrap()];
        assert_eq!(
            parse(&format!("{titles}{}", row.repeat(MAX_ROWS + 10))).0.len(),
            MAX_ROWS
        );
        let began = Instant::now();
        for part in [
            "<tr>",
            "<tr ",
            "<td><",
            "<tr><td>",
            "&",
            "<tr></tr>",
            "<th>",
            "<th></th>",
        ] {
            assert_eq!((ENGINE.read)(&part.repeat(MAX_PAGE / 8 / part.len())), None);
        }
        let long = "x".repeat(MAX_TEXT + 1);
        let row = row.replace("BEAST-X-ABYSS</td>", &format!("{long}</td>"));
        assert_eq!((ENGINE.read)(&row), None);
        assert!(began.elapsed().as_secs() < 20);
    }
}
