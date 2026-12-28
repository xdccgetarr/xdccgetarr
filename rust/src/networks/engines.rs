//! What the search engines have in common: XG asks a site for the packs of a title, one request at a time
//! and not too often. The answer comes from a stranger, so every request has a limit of time and size.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::header::{CONTENT_ENCODING, HOST, USER_AGENT};
use axum::http::{Request, StatusCode, Uri};
use hyper_util::rt::TokioIo;
use regex::Regex;
use tokio::io::AsyncReadExt;
use tokio::time::{Instant, sleep, timeout, timeout_at};

use crate::log::{Level, local_time_in, log};
use crate::{App, irc};

const CACHE: Duration = Duration::from_secs(6 * 3600);
const INTERVAL: Duration = Duration::from_secs(5);
const DAY: Duration = Duration::from_secs(24 * 3600);
const MAX_PER_DAY: usize = 300;
/// for a request as a whole
const TIMEOUT: Duration = Duration::from_secs(30);
/// 1000 rows of xdcc.eu are about 800 KB
pub const MAX_PAGE: usize = 4 << 20;
pub const MAX_ROWS: usize = 5000;
/// Of a name, a nick, a host or a channel: no real one is as long.
pub const MAX_TEXT: usize = 1024;

/// The rows of an answer, and whether the engine found more than it shows.
pub type Found = (Vec<Row>, bool);

/// What only one engine has: its request, and how its answer is read.
pub struct Engine {
    /// for the log and System › Status
    pub name: &'static str,
    /// who speaks in the log
    pub logger: &'static str,
    /// where its search is
    pub url: &'static str,
    /// where the packs of a title are, from the address of the search and the words
    pub address: fn(&str, &str) -> String,
    /// None when XG can not read the answer, which is not the same as no rows.
    pub read: fn(&str) -> Option<Found>,
}

/// A pack of a bot in a channel of a server.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub host: String,
    pub channel: String,
    pub bot: String,
    pub pack: i32,
    pub size: Option<i64>,
    pub name: String,
}

static SIZE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^([0-9]+(?:\.[0-9]+)?)\s*([KMGT]?)i?B?$").unwrap());
/// what is above U+FFFF, such as emojis, counts as blank too
static BLANK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s\p{C}\x{10000}-\x{10FFFF}]+").unwrap());

impl Row {
    /// The row, when its texts can be those of a pack.
    pub fn checked(self) -> Option<Row> {
        let is_text = |text: &String| !text.is_empty() && text.len() <= MAX_TEXT;
        let texts = [&self.host, &self.channel, &self.bot, &self.name];
        let is_whole = texts.into_iter().all(is_text);
        is_whole.then_some(self)
    }
}

/// 449M, 7.7G or 850K in bytes.
pub fn size_of(text: &str) -> Option<i64> {
    let parts = SIZE.captures(text)?;
    let number: f64 = parts[1].parse().ok()?;
    let unit = parts[2].to_ascii_uppercase();
    let power = "KMGT".find(&unit).filter(|_| !unit.is_empty()).map_or(0, |at| at + 1);
    Some((number * 1024f64.powi(power as i32)).round_ties_even() as i64)
}

/// As a browser shows it. The log, which names hosts and bots, gets no line of the page's own.
pub fn one_line(text: &str) -> String {
    BLANK.replace_all(text, " ").trim().into()
}

/// A text of a page, with its entities as characters.
pub fn decoded(html: &str) -> String {
    let mut text = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(at) = rest.find('&') {
        text.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let end = rest.find([';', '&']).filter(|end| rest[*end..].starts_with(';'));
        match end.and_then(|end| Some((end, entity(&rest[..end])?))) {
            Some((end, c)) => {
                text.push(c);
                rest = &rest[end + 1..];
            }
            None => text.push('&'),
        }
    }
    text + rest
}

fn entity(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let number = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16),
            None => number.parse(),
        };
        return char::from_u32(number.ok()?);
    }
    if let Some(at) = LATIN.split(' ').position(|latin| latin == name) {
        return char::from_u32(160 + at as u32);
    }
    let mut others = OTHERS.split(' ');
    others.find(|other| *other == name)?;
    char::from_u32(others.next()?.parse().ok()?)
}

/// The names of HTML 4, from U+00A0 to U+00FF and with the number of the others.
const LATIN: &str = "\
    nbsp iexcl cent pound curren yen brvbar sect uml copy ordf laquo not shy reg macr deg plusmn sup2 sup3 \
    acute micro para middot cedil sup1 ordm raquo frac14 frac12 frac34 iquest Agrave Aacute Acirc Atilde \
    Auml Aring AElig Ccedil Egrave Eacute Ecirc Euml Igrave Iacute Icirc Iuml ETH Ntilde Ograve Oacute Ocirc \
    Otilde Ouml times Oslash Ugrave Uacute Ucirc Uuml Yacute THORN szlig agrave aacute acirc atilde auml \
    aring aelig ccedil egrave eacute ecirc euml igrave iacute icirc iuml eth ntilde ograve oacute ocirc \
    otilde ouml divide oslash ugrave uacute ucirc uuml yacute thorn yuml";
const OTHERS: &str = "\
    quot 34 amp 38 lt 60 gt 62 OElig 338 oelig 339 Scaron 352 scaron 353 Yuml 376 fnof 402 circ 710 tilde \
    732 Alpha 913 Beta 914 Gamma 915 Delta 916 Epsilon 917 Zeta 918 Eta 919 Theta 920 Iota 921 Kappa 922 \
    Lambda 923 Mu 924 Nu 925 Xi 926 Omicron 927 Pi 928 Rho 929 Sigma 931 Tau 932 Upsilon 933 Phi 934 Chi 935 \
    Psi 936 Omega 937 alpha 945 beta 946 gamma 947 delta 948 epsilon 949 zeta 950 eta 951 theta 952 iota 953 \
    kappa 954 lambda 955 mu 956 nu 957 xi 958 omicron 959 pi 960 rho 961 sigmaf 962 sigma 963 tau 964 \
    upsilon 965 phi 966 chi 967 psi 968 omega 969 thetasym 977 upsih 978 piv 982 ensp 8194 emsp 8195 thinsp \
    8201 zwnj 8204 zwj 8205 lrm 8206 rlm 8207 ndash 8211 mdash 8212 lsquo 8216 rsquo 8217 sbquo 8218 ldquo \
    8220 rdquo 8221 bdquo 8222 dagger 8224 Dagger 8225 bull 8226 hellip 8230 permil 8240 prime 8242 Prime \
    8243 lsaquo 8249 rsaquo 8250 oline 8254 frasl 8260 euro 8364 image 8465 weierp 8472 real 8476 trade 8482 \
    alefsym 8501 larr 8592 uarr 8593 rarr 8594 darr 8595 harr 8596 crarr 8629 lArr 8656 uArr 8657 rArr 8658 \
    dArr 8659 hArr 8660 forall 8704 part 8706 exist 8707 empty 8709 nabla 8711 isin 8712 notin 8713 ni 8715 \
    prod 8719 sum 8721 minus 8722 lowast 8727 radic 8730 prop 8733 infin 8734 ang 8736 and 8743 or 8744 cap \
    8745 cup 8746 int 8747 there4 8756 sim 8764 cong 8773 asymp 8776 ne 8800 equiv 8801 le 8804 ge 8805 sub \
    8834 sup 8835 nsub 8836 sube 8838 supe 8839 oplus 8853 otimes 8855 perp 8869 sdot 8901 lceil 8968 rceil \
    8969 lfloor 8970 rfloor 8971 lang 9001 rang 9002 loz 9674 spades 9824 clubs 9827 hearts 9829 diams 9830 \
    apos 39";

#[derive(Default)]
struct State {
    /// when a query was answered, and the time as the log shows it
    answered: HashMap<String, (Instant, String)>,
    /// the requests of the last 24 hours; true for a grab
    sent: VecDeque<(Instant, bool)>,
}

/// An engine and what was asked there. The limits are for the one site, whoever asks.
pub struct Site {
    pub engine: &'static Engine,
    state: tokio::sync::Mutex<State>,
    unreadable: AtomicBool,
    /// the log says once that no proxy is used
    pub is_used: AtomicBool,
}

impl Site {
    pub fn new(engine: &'static Engine) -> Site {
        Site {
            engine,
            state: Default::default(),
            unreadable: AtomicBool::new(false),
            is_used: AtomicBool::new(false),
        }
    }

    /// Whether XG could not read the last answer: the engine may have changed its page.
    pub fn is_unreadable(&self) -> bool {
        self.unreadable.load(Ordering::Relaxed)
    }

    /// The rows for a query. None when the engine was not asked: it answered the query lately, a limit is
    /// reached, or the turn would come after `deadline`. None too when the request failed, or XG can not
    /// read the answer. The packets XG knows are the answer then. Grabs of showcase items get a third of
    /// the day's requests.
    pub async fn search<F: Future<Output = Result<String, String>>>(
        &self,
        url: &str,
        query: &str,
        deadline: Instant,
        for_grab: bool,
        fetch: impl FnOnce(String) -> F,
    ) -> Option<Vec<Row>> {
        let name = self.engine.name;
        let say = |level, what: String| log(level, self.engine.logger, &format!("{name} '{query}' {what}"));
        let left = || deadline.saturating_duration_since(Instant::now());
        let state = match left().is_zero() {
            true => None,
            false => timeout_at(deadline, self.state.lock()).await.ok(),
        };
        let Some(mut state) = state else {
            say(Level::Info, "not asked, another request took all the time".into());
            return None;
        };
        let url = (self.engine.address)(url, query);
        state.answered.retain(|_, (at, _)| at.elapsed() < CACHE);
        if let Some((_, time)) = state.answered.get(&url) {
            say(Level::Info, format!("not asked, answered at {time}"));
            return None;
        }
        while state.sent.front().is_some_and(|(at, _)| at.elapsed() >= DAY) {
            state.sent.pop_front();
        }
        let grabs = state.sent.iter().filter(|(_, grab)| *grab).count();
        if state.sent.len() >= MAX_PER_DAY {
            let limit = format!("not asked, limit of {MAX_PER_DAY} requests in 24 hours");
            say(Level::Warn, limit);
            return None;
        }
        if for_grab && grabs >= MAX_PER_DAY / 3 {
            let limit = MAX_PER_DAY / 3;
            let limit = format!("not asked, limit of {limit} requests in 24 hours for grabs of showcase items");
            say(Level::Warn, limit);
            return None;
        }
        if let Some((last, _)) = state.sent.back() {
            let wait = INTERVAL.saturating_sub(last.elapsed());
            if !wait.is_zero() && wait >= left() {
                say(Level::Info, "not asked, its turn comes too late".into());
                return None;
            }
            sleep(wait).await;
        }
        state.sent.push_back((Instant::now(), for_grab));

        let limit = left().clamp(Duration::from_secs(1), TIMEOUT);
        let page = timeout(limit, fetch(url.clone())).await;
        let page = page.unwrap_or_else(|_| Err(format!("no whole answer after {} s", limit.as_secs())));
        let page = match page {
            Ok(page) => page,
            Err(error) => {
                say(Level::Warn, format!("failed: {error}"));
                return None;
            }
        };
        // a large page takes a while
        let read = self.engine.read;
        let answer = tokio::task::spawn_blocking(move || read(&page)).await.ok()?;
        let time = local_time_in(Duration::ZERO)[11..16].to_string();
        state.answered.insert(url, (Instant::now(), time));
        self.unreadable.store(answer.is_none(), Ordering::Relaxed);
        let Some((rows, more)) = answer else {
            let what = "gave a page that XG can not read, maybe because it changed";
            say(Level::Warn, what.into());
            return None;
        };
        if more {
            let message = format!(
                "{name} found more for '{query}' than it shows, a season in the network definition narrows it down"
            );
            log(Level::Warn, self.engine.logger, &message);
        }
        Some(rows)
    }
}

/// The page at an address. XG follows no redirect, which could lead to a service next to it, and asks for
/// no compression, so a page is as large as what is sent.
pub async fn fetch(app: Arc<App>, name: &str, url: String) -> Result<String, String> {
    let get = async {
        let uri: Uri = url.parse()?;
        let host = uri.host().ok_or("the address has no host")?;
        let tls = uri.scheme_str() == Some("https");
        let port = uri.port_u16().unwrap_or(if tls { 443 } else { 80 });
        let (stream, _) = irc::open(&app, host, port.into(), tls, &Mutex::default()).await?;
        // Also what is no text of the page: more headers, the sizes of its parts. Twice as much, as a page
        // that ends here would count as a whole one.
        let (reader, writer) = tokio::io::split(stream);
        let stream = tokio::io::join(reader.take(2 * MAX_PAGE as u64), writer);
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        let request = Request::get(uri.path_and_query().map_or("/", |path| path.as_str()))
            .header(HOST, uri.port().map_or(host.into(), |port| format!("{host}:{port}")))
            .header(USER_AGENT, "Mozilla/5.0 (compatible; XG)")
            .body(Body::empty())?;
        let answer = async {
            let response = sender.send_request(request).await?;
            if response.status() != StatusCode::OK {
                return Err(format!("{name} answered {}", response.status()).into());
            }
            if response.headers().contains_key(CONTENT_ENCODING) {
                return Err("the page is compressed, which XG did not ask for".into());
            }
            let page = to_bytes(Body::new(response.into_body()), MAX_PAGE).await?;
            Ok(String::from_utf8_lossy(&page).into_owned())
        };
        tokio::pin!(connection, answer);
        // an answer that is there counts, also when the connection ends with it
        tokio::select! {
            biased;
            answer = &mut answer => answer,
            _ = &mut connection => answer.await,
        }
    };
    get.await
        .map_err(|error: Box<dyn std::error::Error + Send + Sync>| error.to_string())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::networks::xdcc_eu::{self, tests::PAGE};
    use tokio::io::AsyncWriteExt;

    /// What is wrong with the rows for a word, when the page says that it shows `count`. A few may be odd.
    fn wrong(rows: &[Row], query: &str, count: usize) -> Option<String> {
        let is_whole = |row: &&Row| {
            let has_word = row.name.to_lowercase().contains(query);
            has_word && row.host.contains('.') && row.channel.starts_with('#') && row.size.is_some()
        };
        let whole = rows.iter().filter(is_whole).count();
        let is_right = whole > 0 && rows.len() <= count && whole * 10 >= count * 9;
        (!is_right).then(|| format!("{count} announced, {} rows, {whole} whole", rows.len()))
    }

    /// Two searches on the real site: one must give rows with all their fields, as many as `count` finds in
    /// the page, the other no results. Nothing that the site wrote is printed as it is.
    pub async fn check(engine: &Engine, query: &str, count: fn(&str) -> Option<usize>) {
        let (model, networks) = crate::networks::tests::load(&[]);
        let app = Arc::new(App::for_test(model, networks));
        let ask = async |query| {
            let page = timeout(
                TIMEOUT,
                fetch(app.clone(), engine.name, (engine.address)(engine.url, query)),
            )
            .await;
            match page.expect("no whole answer in time") {
                Ok(page) => page,
                Err(error) => panic!("{} failed: {error:?}", engine.name),
            }
        };
        let page = ask(query).await;
        let rows = (engine.read)(&page).expect("a page that XG can not read").0;
        let count = count(&page).expect("a page that does not say how many it shows");
        assert_eq!(wrong(&rows, query, count), None);
        println!("{}: {} rows", engine.name, rows.len());
        sleep(INTERVAL).await;
        let nothing = (engine.read)(&ask("qzxvkwjqh").await).expect("a page without results that XG can not read");
        assert_eq!(nothing.0.len(), 0, "rows for a word that no name has");
    }

    #[test]
    fn the_weekly_check_sees_wrong_rows() {
        let row = |n: i32| Row {
            host: "irc.x.net".into(),
            channel: "#x".into(),
            bot: "Bot".into(),
            pack: n,
            size: Some(1),
            name: format!("Some.Windows.{n}.iso"),
        };
        let rows: Vec<Row> = (1..=20).map(row).collect();
        assert_eq!(wrong(&rows, "windows", 20), None);
        // another column in the place of the name, rows that XG did not read, more than there are, none
        let ages: Vec<Row> = (1..=20)
            .map(|n| Row {
                name: "3 days".into(),
                ..row(n)
            })
            .collect();
        for (rows, count) in [(&ages[..], 20), (&rows[..], 40), (&rows[..], 10), (&[], 0)] {
            assert!(wrong(rows, "windows", count).is_some());
        }
    }

    /// Asks a server that sends `start`, then `more` for ever. How much it could send.
    async fn sent_by(start: &str, more: &str) -> usize {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let (start, more) = (start.to_string(), more.repeat(5000));
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.read_buf(&mut Vec::with_capacity(4096)).await.unwrap();
            stream.write_all(start.as_bytes()).await.unwrap();
            let mut sent = 0;
            while stream.write_all(more.as_bytes()).await.is_ok() {
                sent += more.len();
            }
            sent
        });
        let (model, networks) = crate::networks::tests::load(&[]);
        let app = Arc::new(App::for_test(model, networks));
        // it ends by what is sent, not by the time: a slow machine takes long for a million parts
        let answer = timeout(10 * TIMEOUT, fetch(app, "x", url))
            .await
            .expect("it does not end");
        assert!(answer.is_err());
        server.await.unwrap()
    }

    #[tokio::test]
    async fn all_that_is_sent_has_a_limit() {
        // what the system keeps for the connection comes on top
        let most = 2 * MAX_PAGE + (16 << 20);
        let sent = sent_by("", "HTTP/1.1 100 Continue\r\n\r\n").await;
        assert!(sent < most, "{sent} of answers before the answer");
        let parts = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        let sent = sent_by(parts, "1\r\nx\r\n").await;
        assert!(sent < most, "{sent} of a page in parts of one byte");
    }

    #[test]
    fn sizes_and_entities() {
        for (text, size) in [
            ("7.7G", Some(8_267_812_045)),
            ("745M", Some(745 << 20)),
            ("123", Some(123)),
            ("2 GB", Some(2 << 30)),
            ("1TiB", Some(1 << 40)),
            ("", None),
            ("big", None),
            ("-1M", None),
        ] {
            assert_eq!(size_of(text), size, "{text}");
        }
        for (html, text) in [
            (
                "a &lt;b&gt; &quot;&apos;&nbsp;&Eacute;&yuml;&euro;&Omega;",
                "a <b> \"'\u{A0}Éÿ€Ω",
            ),
            ("&#65;&#x42;&#xD800;&#1114112;", "AB&#xD800;&#1114112;"),
            ("a&b;c&amp", "a&b;c&amp"),
            ("&&amp;&", "&&&"),
            ("&amp;lt;", "&lt;"),
        ] {
            assert_eq!(decoded(html), text);
        }
    }

    const URL: &str = "https://www.xdcc.eu/search.php";

    async fn ask(site: &Site, query: &str, for_grab: bool) -> Option<usize> {
        let deadline = Instant::now() + Duration::from_secs(60);
        let fetch = async |_: String| Ok(PAGE.to_string());
        let rows = site.search(URL, query, deadline, for_grab, fetch).await;
        rows.map(|rows| rows.len())
    }

    #[tokio::test(start_paused = true)]
    async fn a_query_is_asked_once_in_six_hours() {
        let (site, urls) = (Site::new(&xdcc_eu::ENGINE), Mutex::new(Vec::new()));
        let ask = async || {
            let fetch = async |url: String| {
                urls.lock().unwrap().push(url);
                Ok(PAGE.to_string())
            };
            let deadline = Instant::now() + Duration::from_secs(60);
            let rows = site
                .search("https://x/s.php", "alice in 3x", deadline, false, fetch)
                .await;
            rows.is_some()
        };
        assert!(ask().await);
        assert_eq!(*urls.lock().unwrap(), ["https://x/s.php?searchkey=alice%20in%203x"]);
        tokio::time::advance(CACHE - Duration::from_secs(1)).await;
        assert!(!ask().await);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(ask().await);
        assert_eq!(urls.lock().unwrap().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn requests_keep_their_distance() {
        let (site, began) = (Site::new(&xdcc_eu::ENGINE), Instant::now());
        assert!(ask(&site, "gomorra 1x", false).await.is_some());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(ask(&site, "gomorra 2x", false).await.is_some());
        assert_eq!(began.elapsed(), INTERVAL);
        // a turn after the wait is not taken
        let fetch = async |_: String| unreachable!();
        let deadline = Instant::now() + Duration::from_secs(2);
        assert!(site.search("u", "gomorra 3x", deadline, false, fetch).await.is_none());
        assert_eq!(began.elapsed(), INTERVAL);
    }

    #[tokio::test(start_paused = true)]
    async fn grabs_use_a_third_of_the_day() {
        let site = Site::new(&xdcc_eu::ENGINE);
        for n in 0..MAX_PER_DAY / 3 {
            assert!(ask(&site, &format!("grab {n}"), true).await.is_some());
        }
        assert!(ask(&site, "one more", true).await.is_none());
        for n in MAX_PER_DAY / 3..MAX_PER_DAY {
            assert!(ask(&site, &format!("own {n}"), false).await.is_some());
        }
        assert!(ask(&site, "one more", false).await.is_none());
        tokio::time::advance(DAY).await;
        assert!(ask(&site, "one more", true).await.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_is_asked_again() {
        let site = Site::new(&xdcc_eu::ENGINE);
        let deadline = || Instant::now() + Duration::from_secs(60);
        let fails = async |_: String| Err("503".into());
        assert!(site.search("u", "mobland", deadline(), false, fails).await.is_none());
        // one that never ends
        let endless = async |_: String| std::future::pending().await;
        let began = Instant::now();
        assert!(site.search("u", "mobland", deadline(), false, endless).await.is_none());
        assert_eq!(began.elapsed(), INTERVAL + TIMEOUT);
        assert!(ask(&site, "mobland", false).await.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_that_can_not_be_read_is_no_answer() {
        let site = Site::new(&xdcc_eu::ENGINE);
        let deadline = || Instant::now() + Duration::from_secs(60);
        let changed = async |_: String| Ok("<html>new</html>".into());
        assert!(site.search(URL, "mobland", deadline(), false, changed).await.is_none());
        assert!(site.is_unreadable());
        // the site answered: the same is not asked again
        assert!(ask(&site, "mobland", false).await.is_none());
        assert!(site.is_unreadable());
        // a failure says nothing about the page
        let fails = async |_: String| Err("503".into());
        assert!(site.search(URL, "gomorra", deadline(), false, fails).await.is_none());
        assert!(site.is_unreadable());
        assert!(ask(&site, "gomorra", false).await.is_some());
        assert!(!site.is_unreadable());
    }
}
