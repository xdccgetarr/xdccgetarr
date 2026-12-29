//! The jobs from the request of an app to the end, over the API as the apps see them.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

use super::form::{Kind, client};
use super::*;
use crate::arr_jobs;
use crate::connect::Kind as Told;
use crate::downloads::passive::{Passive, Token};
use crate::downloads::tests::{Test, a_packet, bot, content};
use crate::downloads::{Event, Start};
use crate::environment::{self, Categories, PassiveDcc};
use crate::model::{Bot, BotId, BotState, Key};
use crate::space;
use crate::store::Download;

const KEY: &str = "2f0b6f5c-8d4c-4a57-9d3e-0d7f5c3a1b11";
const EPISODE: &str = "Some.Show.S02E05.720p.HDTV.x264-GRP.mkv";
const ALBUM: &str = "Some.Band-Some.Album-2021-WEB-FLAC.zip";
const MINUTE: i64 = 60 * NetDate::PER_SECOND;

type Wanted = (BotId, Uuid);

impl Test {
    /// A packet that a bot offers now, on a bot of its own.
    fn offer(&self, name: &str, size: usize) -> Wanted {
        let wanted = self.packet(name, size);
        let mut model = self.app.model.lock().unwrap();
        let (s, c, b) = model.find_bot(wanted.0).unwrap();
        let bot = &mut model.servers[s].channels[c].bots[b];
        bot.common.connected = true;
        bot.packets[0].common.enabled = false;
        bot.packets[0].last_mentioned = NetDate::now();
        model.added(Key::Packet(s, c, b, 0));
        wanted
    }

    async fn ask(&self, query: &str, upload: Option<Vec<u8>>) -> Value {
        let fields = server::fields(query);
        let parameter = |name: &str| {
            let value = fields.iter().find(|(known, _)| known == name);
            let key = if name == "apikey" { KEY } else { "" };
            value.map_or(key.to_string(), |(_, value)| value.clone())
        };
        let client = Some("Sonarr".into());
        let request = Request {
            parameter,
            upload,
            client,
        };
        let answered = answered(&self.app, request, |key| key == KEY).await;
        self.save();
        answered.unwrap_or_else(Value::String)
    }

    async fn grab(&self, (bot, packet): Wanted, category: &str) -> String {
        let title = {
            let model = self.app.model.lock().unwrap();
            model.packet(bot, packet).unwrap().1.title().to_string()
        };
        let answer = self
            .ask(&format!("mode=addfile&cat={category}"), Some(nzb(packet, &title)))
            .await;
        answer["nzo_ids"][0]
            .as_str()
            .unwrap_or_else(|| panic!("{answer}"))
            .into()
    }

    async fn slots(&self, of: &str) -> Vec<Value> {
        let answer = self.ask(&format!("mode={of}"), None).await;
        answer[of]["slots"].as_array().unwrap().clone()
    }

    async fn delete(&self, id: &str) {
        self.ask(&format!("mode=history&name=delete&value={id}&del_files=1"), None)
            .await;
    }

    /// The bot sends the file, and it is moved.
    async fn receive(&self, wanted: Wanted, name: &str, size: usize) {
        let address = bot(content(size), false).await;
        self.start(wanted, name, size, address, 0);
        self.all_done().await;
    }

    /// The bot refuses.
    fn stop(&self, (bot, packet): Wanted) {
        downloads::disable(&self.app, bot, packet);
    }

    /// Looks after the jobs, some minutes from now.
    async fn check(&self, minutes: i64) {
        arr_jobs::check(&self.app, NetDate::now().ticks() + minutes * MINUTE).await;
    }

    fn file(&self) -> PathBuf {
        self.folder.join("arr-jobs.json")
    }

    fn save(&self) {
        arr_jobs::save(&self.app.model, &self.file());
    }

    fn restart(&self, history_is_new: bool) {
        self.save();
        arr_jobs::load(&self.app, &self.file(), history_is_new);
        arr_jobs::start(&self.app);
    }

    fn with_bot(&self, (bot, _): Wanted, change: impl FnOnce(&mut Bot)) {
        let mut model = self.app.model.lock().unwrap();
        let (s, c, b) = model.find_bot(bot).unwrap();
        change(&mut model.servers[s].channels[c].bots[b]);
    }

    fn folders(&self, categories: &[(&str, &str)]) {
        let folders = categories
            .iter()
            .map(|(of, folder)| (of.to_string(), folder.to_string()));
        let categories = Categories {
            folders: folders.collect(),
            ..Categories::default()
        };
        self.app.model.lock().unwrap().jobs.folders.categories = categories;
    }

    fn dl(&self) -> PathBuf {
        self.folder.join("dl")
    }
}

fn nzb(packet: Uuid, title: &str) -> Vec<u8> {
    let title = title.replace('&', "&amp;").replace('<', "&lt;");
    let head = format!("<meta type=\"xg-packet-guid\">{packet}</meta><meta type=\"xg-title\">{title}</meta>");
    format!("<?xml version=\"1.0\"?><nzb xmlns=\"x\"><head>{head}</head><file/></nzb>").into_bytes()
}

fn status(slots: &[Value]) -> Vec<&str> {
    slots.iter().map(|slot| slot["status"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn keys_and_modes() {
    let test = Test::new();
    assert_eq!(
        test.ask("mode=version&apikey=", None).await,
        json!({ "version": "4.3.0" })
    );
    for (query, error) in [
        ("mode=queue&apikey=", "API Key Required"),
        ("mode=queue&apikey=wrong", "API Key Incorrect"),
        ("", "Missing mode"),
        ("mode=shutdown", NOT_SUPPORTED),
        ("mode=pause", NOT_SUPPORTED),
        ("mode=queue&name=pause", NOT_SUPPORTED),
        ("mode=history&name=x", NOT_SUPPORTED),
        ("mode=queue&name=delete", "Missing job id"),
        ("mode=history&name=delete&value=+", "Missing job id"),
        ("mode=retry", "Missing job id"),
        ("mode=retry&value=XG_x", "Unknown job"),
        ("mode=addfile", "No NZB file uploaded"),
    ] {
        assert_eq!(test.ask(query, None).await, error, "{query}");
    }
}

#[tokio::test]
async fn the_config() {
    let test = Test::new();
    test.folders(&[("anime", "Anime/Series"), ("tv", "ui")]);
    test.app.model.lock().unwrap().jobs.folders.ui = test.dl().join("ui");
    let packet = test.offer(EPISODE, 2000);
    test.grab(packet, "TV").await;
    let config = test.ask("mode=get_config", None).await["config"].clone();
    let dirs = config["categories"].as_array().unwrap().iter();
    let dirs: Vec<(&str, &str)> = dirs
        .map(|category| (category["name"].as_str().unwrap(), category["dir"].as_str().unwrap()))
        .collect();
    // never where anyone can read it
    let expected = ["*", "tv", "movies", "music", "xg", "prowlarr"].map(|name| (name, ""));
    assert_eq!(dirs, [&expected[..], &[("anime", "Anime/Series")]].concat());
    let complete_dir = test.dl().display().to_string();
    assert_eq!(config["misc"]["complete_dir"], complete_dir);
    assert_eq!(
        test.ask("mode=fullstatus", None).await["status"]["completedir"],
        complete_dir
    );
    let categories = test.ask("mode=get_cats", None).await;
    assert_eq!(categories["categories"].as_array().unwrap().len(), 6);
}

#[tokio::test]
async fn a_job_from_the_request_to_the_import() {
    let test = Test::new();
    let packet = test.offer(EPISODE, 2000);
    let movie = test.offer("Some.Movie.2024.1080p.mkv", 1000);
    let id = test.grab(packet, "tv").await;
    assert!(id.starts_with("XG_") && id.len() == 35 && test.is_wanted(packet));
    assert_eq!(test.grab(packet, "tv").await, id);
    test.grab(movie, "movies").await;

    let queue = test.ask("mode=queue&start=0&limit=0&category=TV", None).await["queue"].clone();
    let slot = json!({
        "status": "Queued", "index": 0, "timeleft": "0:00:00", "mb": "0.00", "mbleft": "0.00", "filename": EPISODE,
        "priority": "Normal", "cat": "tv", "percentage": 0, "nzo_id": id,
    });
    assert_eq!(
        queue,
        json!({ "status": "Idle", "paused": false, "kbpersec": "0.00", "noofslots": 1, "noofslots_total": 1, "slots": [slot] })
    );
    let page = test.ask("mode=queue&start=1&limit=1", None).await["queue"].clone();
    assert_eq!((&page["noofslots"], &page["noofslots_total"]), (&json!(1), &json!(2)));
    assert_eq!(
        (&page["slots"][0]["index"], &page["slots"][0]["cat"]),
        (&json!(1), &json!("movies"))
    );

    // half of it is there
    test.part(EPISODE, 2_000_000, &[0; 500_000]);
    {
        let mut model = test.app.model.lock().unwrap();
        (model.files[0].packet, model.files[0].speed) = (Some(packet.1), 100_000);
    }
    test.with_bot(packet, |bot| bot.packets[0].common.connected = true);
    let queue = test.ask("mode=queue", None).await["queue"].clone();
    assert_eq!(
        (&queue["status"], &queue["kbpersec"]),
        (&json!("Downloading"), &json!("97.66"))
    );
    let slot = &queue["slots"][0];
    let shown = ["timeleft", "mb", "mbleft", "percentage"].map(|name| slot[name].to_string());
    assert_eq!(shown, ["\"0:00:15\"", "\"1.91\"", "\"1.43\"", "25"]);
    test.with_bot(packet, |bot| bot.packets[0].common.connected = false);
    test.app.model.lock().unwrap().remove(Key::File(0));

    test.receive(packet, EPISODE, 1999).await;
    assert_eq!(status(&test.slots("queue").await), ["Queued"]);
    let answer = test.ask("mode=history&start=0&limit=60&category=tv", None).await;
    assert_eq!(answer["history"]["noofslots"], 1);
    let slot = &answer["history"]["slots"][0];
    let path = test.dl().join(EPISODE);
    assert_eq!((&slot["nzo_id"], &slot["status"]), (&json!(id), &json!("Completed")));
    assert_eq!((&slot["storage"], &slot["bytes"]), (&json!(path), &json!(1999)));
    assert_eq!(slot["nzb_name"], format!("{EPISODE}.nzb"));
    assert_eq!(
        test.ask("mode=history&category=x", None).await["history"]["noofslots"],
        0
    );

    // told once, with what the app asked for
    let records = test.records();
    let [record] = &records[..] else { panic!("{records:?}") };
    assert!(record.completed && !record.manual && record.message.is_none());
    let text = [
        &record.nzo_id,
        &record.name,
        &record.client,
        &record.category,
        &record.bot,
        &record.network,
    ];
    let expected = [&id, EPISODE, "Sonarr", "tv", "bot0", "irc.lab.test"].map(Some);
    assert_eq!(text.map(|text| text.as_deref()), expected);

    let answer = test
        .ask(&format!("mode=history&name=delete&value={id}&del_files=0"), None)
        .await;
    assert_eq!(answer, json!({ "status": true, "removed": 1 }));
    assert!(path.exists() && test.slots("history").await.is_empty());
}

#[tokio::test]
async fn a_job_that_fails_and_is_tried_again() {
    let test = Test::new();
    let packet = test.offer(EPISODE, 2000);
    // said before the request
    test.with_bot(packet, |bot| {
        bot.last_message = Some("** You already requested that pack".into());
        bot.last_message_time = NetDate::ago(3600);
    });
    let id = test.grab(packet, "tv").await;
    test.stop(packet);
    let slot = &test.slots("history").await[0];
    let why = "XG stopped the download (bot unavailable, request denied or disabled in XG)";
    assert_eq!((&slot["status"], &slot["storage"]), (&json!("Failed"), &json!("")));
    assert_eq!(slot["fail_message"], why);
    assert_eq!(test.records().len(), 1);

    assert_eq!(
        test.ask(&format!("mode=retry&value={id}"), None).await,
        json!({ "status": true, "nzo_id": id })
    );
    assert!(test.is_wanted(packet) && test.slots("history").await.is_empty());
    let again = test.ask(&format!("mode=retry&value={id}"), None).await;
    assert_eq!(again, "Only failed jobs can be retried");
    test.with_bot(packet, |bot| {
        bot.last_message = Some("Denied".into());
        bot.last_message_time = NetDate::now();
    });
    test.stop(packet);
    let slot = &test.slots("history").await[0];
    assert_eq!(slot["fail_message"], format!("{why}. Last bot message: Denied"));
    // another job has it now
    test.grab(packet, "tv").await;
    let again = test.ask(&format!("mode=retry&value={id}"), None).await;
    assert_eq!(again, "The XG packet is already being downloaded by another job");
}

#[tokio::test]
async fn removed_from_the_queue() {
    let test = Test::new();
    let packet = test.offer(EPISODE, 2000);
    let (id, other) = (test.grab(packet, "tv").await, test.offer("Some.Other.Show.mkv", 2000));
    let answer = test
        .ask(&format!("mode=queue&name=delete&value={id},+x&del_files=1"), None)
        .await;
    assert_eq!(answer, json!({ "status": true, "nzo_ids": [id, "x"], "removed": 1 }));
    assert!(!test.is_wanted(packet) && test.records().is_empty());
    assert!(test.slots("queue").await.is_empty() && test.slots("history").await.is_empty());

    // the bot no longer has it
    test.grab(other, "tv").await;
    let was = Download {
        bot: Some("bot1".into()),
        message: Some("The packet was removed from the bot".into()),
        ..Download::default()
    };
    assert!(test.app.model.lock().unwrap().job_lost(other.1, &was));
    assert_eq!(
        test.slots("history").await[0]["fail_message"],
        "The packet was removed from the bot"
    );
    assert_eq!(test.records()[0].bot.as_deref(), Some("bot1"));
}

#[tokio::test]
async fn nzbs_that_are_not_ours() {
    let guid = "5b3f7c0e-6a51-4e0c-9f5b-2c1d7a9e8b40";
    let packet = format!("<meta type=\"xg-packet-guid\"> {guid} </meta>");
    let bomb = "<!DOCTYPE nzb [<!ENTITY a \"aaaaaaaaaa\"><!ENTITY b \"&a;&a;&a;&a;\">]>";
    let external = "<!DOCTYPE nzb [<!ENTITY b SYSTEM \"file:///etc/passwd\">]>";
    let entity = format!("<nzb>{packet}<meta type=\"xg-title\">&b;</meta><file/></nzb>");
    for (nzb, why) in [
        ("not xml at all".into(), "malformed nzb: "),
        ("<nzb><broken".into(), "malformed nzb: "),
        (format!("<nzb><head>{packet}</head>"), "malformed nzb: "),
        ("<error code=\"100\"/>".into(), "root element is not nzb"),
        (format!("<nzb>{packet}</nzb>"), "nzb contains no file"),
        ("<nzb><file/></nzb>".into(), "nzb contains no XG packet guid"),
        (
            "<nzb><meta type=\"xg-packet-guid\"/><file/></nzb>".into(),
            "nzb contains no XG packet guid",
        ),
        (
            "<nzb><meta type=\"xg-packet-guid\">/etc/passwd</meta><file/></nzb>".into(),
            "nzb contains an invalid",
        ),
        (
            format!("<nzb><meta type=\"xg-packet-guid\">{}</meta><file/></nzb>", Uuid::nil()),
            "nzb contains an invalid",
        ),
        (bomb.to_string() + &entity, "malformed nzb: "),
        (external.to_string() + &entity, "malformed nzb: "),
        (entity, "malformed nzb: "),
        (
            format!("<nzb>{packet}{}<file/></nzb>", " ".repeat(MAX_NZB)),
            "nzb too large",
        ),
        ("<a>".repeat(MAX_NZB / 3), "malformed nzb: "),
    ] {
        let error = read_nzb(nzb.as_bytes()).unwrap_err();
        assert!(error.starts_with(why), "{error}: {}", &nzb[..nzb.len().min(200)]);
    }
    assert!(read_nzb(b"\xff\xfe<nzb/>").is_err());
    let title = "../../Tom & Jerry <S01E01> \u{1f3ac}.mkv";
    let read = read_nzb(&nzb(Uuid::try_parse(guid).unwrap(), title)).unwrap();
    assert_eq!((read.0.to_string().as_str(), read.1.as_str()), (guid, title));
    let long = nzb(read.0, &"\u{1f3ac}".repeat(MAX_TITLE));
    assert_eq!(read_nzb(&long).unwrap().1.encode_utf16().count(), MAX_TITLE);

    let test = Test::new();
    let packet = test.offer(EPISODE, 2000);
    let add = |nzb: Vec<u8>| test.ask("mode=addfile&cat=tv", Some(nzb));
    assert_eq!(add(b"<nzb/>".to_vec()).await, "Not an XG NZB: nzb contains no file");
    assert_eq!(add(nzb(Uuid::new_v4(), "x")).await, GONE);
    // the bot gave the number to another file, or somebody wrote a path in it
    let changed = format!("The XG packet changed since it was found, it now offers '{EPISODE}'");
    assert_eq!(add(nzb(packet.1, "../../x.mkv")).await, changed);
    assert!(!test.is_wanted(packet) && test.slots("queue").await.is_empty());
}

#[tokio::test]
async fn links_are_read_and_not_opened() {
    let test = Test::new();
    let packet = test.offer(EPISODE, 2000);
    let v = fingerprint(test.app.model.lock().unwrap().packet(packet.0, packet.1).unwrap().1);
    let add = async |url: String| {
        let url = url
            .replace('%', "%25")
            .replace('&', "%26")
            .replace('+', "%2B")
            .replace('#', "%23");
        test.ask(&format!("mode=addurl&cat=tv&name={url}"), None).await
    };
    let id = packet.1;
    let only = "Only XG Newznab download links are supported";
    for (url, error) in [
        (String::new(), "Missing or invalid url"),
        ("not a url".into(), "Missing or invalid url"),
        (format!("http://evil.test/download?t=get&id={id}"), only),
        (format!("http://evil.test/api?t=search&id={id}"), only),
        ("file:///etc/passwd".into(), only),
        ("/etc/passwd".into(), only),
        (
            "http://xg.test/newznab/api?t=get&id=nope".into(),
            "Invalid XG packet id",
        ),
        (format!("http://xg.test/newznab/api?t=get&id={}", Uuid::new_v4()), GONE),
        (
            format!("http://xg.test/api?t=get&id={id}&v=000000000000"),
            "The XG packet changed since it was found",
        ),
    ] {
        assert_eq!(add(url.clone()).await, error, "{url}");
    }
    assert!(!test.is_wanted(packet));
    let answer = add(format!(
        "http://xg.test:5556/below/newznab/API/?T=get&id={id}&v={v}&apikey=x#x"
    ))
    .await;
    assert_eq!(answer["status"], true, "{answer}");
    assert!(test.is_wanted(packet));
}

#[tokio::test]
async fn the_same_file_of_two_bots_is_one_job() {
    let test = Test::new();
    let first = test.offer(EPISODE, 2_000_000);
    let other = test.offer("Some Show S02E05 720p HDTV x264-GRP.mkv", 2_050_000);
    let bigger = test.offer(EPISODE, 2_200_000);
    let better = test.offer("Some.Show.S02E05.1080p.HDTV.x264-GRP.mkv", 2_000_000);
    let id = test.grab(first, "tv").await;
    assert_eq!(test.grab(other, "tv").await, id);
    // an app sees the jobs of its category only
    assert_ne!(test.grab(other, "xg").await, id);
    assert!(!test.is_wanted(other));
    assert_eq!(test.slots("queue").await.len(), 2);
    test.receive(first, EPISODE, 2_000_000).await;
    let slots = test.slots("history").await;
    assert_eq!(status(&slots), ["Completed", "Completed"]);
    assert!(!test.is_wanted(other) && test.records().len() == 2);

    // one of them removes its files: the other one's app has not imported them yet
    test.delete(&id).await;
    assert_eq!(test.ready().len(), 1);
    let left = test.slots("history").await[0]["nzo_id"].as_str().unwrap().to_string();
    test.delete(&left).await;
    assert!(test.ready().is_empty());

    assert_ne!(test.grab(other, "tv").await, id);
    assert!(test.is_wanted(other));
    test.grab(bigger, "tv").await;
    test.grab(better, "tv").await;
    assert_eq!(test.slots("queue").await.len(), 3);
}

#[tokio::test]
async fn the_next_bot_is_asked() {
    let test = Test::new();
    let (first, other) = (test.offer(EPISODE, 2000), test.offer(EPISODE, 2000));
    let id = test.grab(first, "tv").await;
    test.grab(other, "tv").await;
    // kept over a restart
    test.restart(false);
    test.stop(first);
    test.check(0).await;
    assert!(test.is_wanted(other) && !test.is_wanted(first));
    assert_eq!(test.slots("queue").await[0]["nzo_id"], id);
    // nobody left
    test.stop(other);
    test.check(0).await;
    assert_eq!(status(&test.slots("history").await), ["Failed"]);
    assert_eq!(test.records().len(), 1);
    assert!(!test.is_wanted(first) && !test.is_wanted(other));
}

#[tokio::test]
async fn a_silent_bot_is_left() {
    let test = Test::new();
    let (first, other) = (test.offer(EPISODE, 2000), test.offer(EPISODE, 2000));
    test.grab(first, "tv").await;
    test.grab(other, "tv").await;
    // no free one: only what comes after the whole time
    test.with_bot(other, |bot| bot.state = BotState::Waiting);
    test.check(14).await;
    assert!(test.is_wanted(first));
    test.check(16).await;
    assert!(!test.is_wanted(first));
    test.check(16).await;
    assert!(test.is_wanted(other));
    test.check(30).await;
    assert!(test.is_wanted(other), "it has its own time");
    test.check(32).await;
    let slot = &test.slots("history").await[0];
    let why = "The bot bot1 did not answer XG's requests for 15 minutes (it may be offline, overloaded or ignoring XG)";
    assert_eq!(slot["fail_message"], why);
    assert!(!test.is_wanted(other));
}

#[tokio::test]
async fn the_time_stands_still_without_space() {
    for held in [false, true] {
        let test = Test::new();
        let first = test.offer(EPISODE, 2000);
        test.grab(first, "tv").await;
        let disk = |free: u64, missing: u64| {
            let mut model = test.app.model.lock().unwrap();
            model.space.minimum = 100 * space::MB;
            space::check(&mut model, space::tests::disks(&[(free, 9999)]), 0);
            if missing > 0 {
                space::weigh(&mut model, first.0, first.1, missing, missing);
            }
        };
        match held {
            true => disk(200, 500 * space::MB),
            false => disk(50, 0),
        }
        assert_eq!(status(&test.slots("queue").await), ["Paused"]);
        let queue = &test.ask("mode=queue", None).await["queue"];
        let expected = if held { ("Idle", false) } else { ("Paused", true) };
        assert_eq!(
            (&queue["status"], &queue["paused"]),
            (&json!(expected.0), &json!(expected.1))
        );
        test.check(60).await;
        assert!(test.is_wanted(first));

        // its bot has the whole time again
        disk(9000, 0);
        assert_eq!(status(&test.slots("queue").await), ["Queued"]);
        test.check(74).await;
        assert!(test.is_wanted(first));
        test.check(76).await;
        assert!(!test.is_wanted(first));
    }
}

#[tokio::test]
async fn a_silent_bot_is_left_by_all_its_jobs() {
    let test = Test::new();
    let (first, other) = (test.offer(EPISODE, 2000), test.offer(EPISODE, 2000));
    test.grab(first, "tv").await;
    // so that nobody is free: both jobs follow the first bot
    test.with_bot(other, |bot| bot.state = BotState::Waiting);
    test.grab(other, "movies").await;
    test.check(16).await;
    assert!(!test.is_wanted(first), "no job asks for it again");
    test.check(16).await;
    assert!(test.is_wanted(other) && !test.is_wanted(first));
    assert_eq!(status(&test.slots("queue").await), ["Queued", "Queued"]);
    // and they fail together
    test.check(32).await;
    assert_eq!(status(&test.slots("history").await), ["Failed", "Failed"]);
    assert!(!test.is_wanted(first) && !test.is_wanted(other));
}

#[tokio::test]
async fn a_bot_that_talks_or_sends_is_not_silent() {
    let test = Test::new();
    let first = test.offer(EPISODE, 2000);
    test.grab(first, "tv").await;
    // another file first
    test.with_bot(first, |bot| {
        let mut sent = a_packet("Else.mkv");
        (sent.id, sent.common.connected) = (2, true);
        bot.packets.push(sent);
    });
    test.check(30).await;
    test.with_bot(first, |bot| bot.packets[1].common.connected = false);
    test.check(44).await;
    assert!(test.is_wanted(first));
    // a place in its queue
    test.with_bot(first, |bot| {
        bot.last_message_time = NetDate::utc(NetDate::now().ticks() + 40 * MINUTE);
    });
    test.check(300).await;
    assert!(test.is_wanted(first));
    test.with_bot(first, |bot| bot.last_message_time = NetDate::now());
    test.check(300).await;
    assert!(!test.is_wanted(first));
}

#[tokio::test]
async fn a_job_is_stored_before_an_app_sees_it() {
    let test = Test::new();
    let packet = test.offer(EPISODE, 2000);
    test.grab(packet, "tv").await;
    {
        let mut model = test.app.model.lock().unwrap();
        model.job_finishing(EPISODE, 2000, &[packet.1]);
        assert!(model.job_moved(EPISODE, 2000, Some(&test.dl().join(EPISODE)), &Download::default()));
    }
    let stored = || fs::read_to_string(test.file()).unwrap().contains("\"Completed\"");
    assert!(!stored());
    let answer = history(&test.app, &|_: &str| String::new()).await.unwrap();
    assert_eq!(answer["history"]["noofslots"], 1);
    assert!(stored());
}

/// The bot takes the packet out of its list while it sends it.
#[tokio::test]
async fn a_job_waits_for_the_transfer_of_a_packet_that_is_gone() {
    let data = content(2000);
    for (comes, others) in [(true, false), (false, false), (false, true)] {
        let test = Test::new();
        let first = test.offer(EPISODE, 2000);
        let id = test.grab(first, "tv").await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        test.start(first, EPISODE, 2000, listener.local_addr().unwrap(), 0);
        let (mut stream, _) = listener.accept().await.unwrap();
        stream.write_all(&data[..600]).await.unwrap();
        while test
            .app
            .model
            .lock()
            .unwrap()
            .files
            .iter()
            .all(|file| file.current_size < 600)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let other = others.then(|| test.offer(EPISODE, 2000));
        if let Some(other) = other {
            // known as the same file
            test.grab(other, "tv").await;
        }
        let record = Download {
            bot: Some("bot0".into()),
            message: Some("The packet was removed from the bot".into()),
            finished: NetDate::ago(0),
            ..Download::default()
        };
        test.with_bot(first, |bot| bot.packets.clear());
        downloads::act(&test.app, [Event::Disabled(first.1, Some(record.into()))]);
        test.check(60).await;
        assert!(test.records().is_empty(), "the job says itself how it ends");
        let slot = &test.slots("queue").await[0];
        assert_eq!(
            (&slot["nzo_id"], &slot["percentage"]),
            (&json!(id), &json!(30)),
            "it goes on"
        );
        let file = {
            let model = test.app.model.lock().unwrap();
            serde_json::to_value(crate::web::file(&model, &model.files[0])).unwrap()
        };
        assert_eq!(
            file["arrJob"],
            json!({ "nzoId": id, "category": "tv", "client": "Sonarr" })
        );
        if comes {
            stream.write_all(&data[600..]).await.unwrap();
        }
        drop(stream);
        test.all_done().await;
        if let Some(other) = other {
            test.check(60).await;
            assert!(test.is_wanted(other));
            continue;
        }
        let slot = &test.slots("history").await[0];
        assert_eq!(slot["status"], if comes { "Completed" } else { "Failed" });
        let why = if comes {
            ""
        } else {
            "The packet was removed from the bot"
        };
        assert_eq!(slot["fail_message"], why);
        assert_eq!(test.records().len(), 1);
    }
}

/// The interface stops a download, or takes the channel of its bot away.
#[tokio::test]
async fn what_the_user_stops() {
    for removed in [false, true] {
        let test = Test::new();
        let (first, other) = (test.offer(EPISODE, 2000), test.offer(EPISODE, 2000));
        test.grab(first, "tv").await;
        test.grab(other, "tv").await;
        test.app.connect.watch();
        if removed {
            crate::irc::remove_channel(&test.app, first.0.1);
        } else {
            downloads::cancel(&test.app, first.0, first.1);
        }
        test.check(1).await;
        let slot = &test.slots("history").await[0];
        assert_eq!(slot["status"], "Failed");
        assert_eq!(test.records().len(), 1, "only what the job says");
        assert!(removed || !test.is_wanted(other), "nobody else is asked");
        let told = test.app.connect.told();
        assert_eq!(told, [(Told::Failure, slot["fail_message"].as_str().unwrap().into())]);
    }
}

#[tokio::test]
async fn what_the_connections_hear() {
    let test = Test::new();
    test.app.connect.watch();
    let (first, other) = (test.offer(EPISODE, 2000), test.offer(EPISODE, 2000));
    test.grab(first, "tv").await;
    test.grab(other, "tv").await;
    assert_eq!(test.app.connect.told(), [(Told::Grab, String::new())]);
    // the next bot: the same grab
    test.stop(first);
    test.check(1).await;
    assert!(test.is_wanted(other));
    assert_eq!(test.app.connect.told(), []);
    test.receive(other, EPISODE, 2000).await;
    assert_eq!(test.app.connect.told(), [(Told::Download, String::new())]);

    // a move that fails is one failure, for the file and for its job
    let next = test.offer("Some.Show.S01E02.720p.mkv", 2000);
    test.grab(next, "tv").await;
    fs::remove_dir_all(test.dl()).unwrap();
    fs::write(test.dl(), "").unwrap();
    test.receive(next, "Some.Show.S01E02.720p.mkv", 2000).await;
    let why = "XG could not move the finished file into its download folder";
    assert_eq!(
        test.app.connect.told(),
        [(Told::Grab, String::new()), (Told::Failure, why.into())]
    );
}

#[tokio::test]
async fn a_job_hears_of_a_packet_that_is_gone_while_no_port_is_free() {
    let mut test = Test::new();
    Arc::get_mut(&mut test.app).unwrap().downloads.passive = Passive::new(PassiveDcc {
        ports: Vec::new(),
        ports_file: None,
        address: Some("203.0.113.7".parse().unwrap()),
        address_url: None,
        shown: Default::default(),
    });
    let first = test.offer(EPISODE, 2000);
    test.grab(first, "tv").await;
    let start = Start {
        bot: first.0,
        packet: first.1,
        name: EPISODE.into(),
        size: 2000,
        address: "127.0.0.1:0".parse().unwrap(),
        position: 0,
        resume: false,
        passive: Some(Token {
            token: "77".into(),
            name: EPISODE.into(),
        }),
    };
    let record = Download {
        message: Some("gone".into()),
        finished: NetDate::ago(0),
        ..Download::default()
    };
    test.with_bot(first, |bot| bot.packets[0].common.enabled = false);
    let gone = Event::Disabled(first.1, Some(record.into()));
    downloads::act(&test.app, [Event::Start(start), gone]);
    test.all_done().await;
    let slot = &test.slots("history").await[0];
    assert_eq!(
        (&slot["status"], &slot["fail_message"]),
        (&json!("Failed"), &json!("gone"))
    );
}

#[tokio::test]
async fn a_free_bot_is_asked_instead() {
    let test = Test::new();
    let (first, other) = (test.offer(EPISODE, 2000), test.offer(EPISODE, 2000));
    test.with_bot(other, |bot| bot.state = BotState::Active);
    test.grab(first, "tv").await;
    test.grab(other, "xg").await;
    test.check(4).await;
    test.with_bot(other, |bot| bot.state = BotState::Idle);
    test.check(4).await;
    assert!(test.is_wanted(first), "it has some time");
    // each of these is not free
    let six = "Some.Show.S02E06.720p.HDTV.x264-GRP.mkv";
    let changes: [fn(&mut Bot, bool); 4] = [
        |bot, free| bot.common.connected = free,
        |bot, free| bot.info_slot_total = if free { 0 } else { 3 },
        |bot, free| bot.packets[0].size = if free { 2000 } else { 2500 },
        |bot, free| bot.packets[0].common.enabled = !free,
    ];
    for change in changes {
        test.with_bot(other, |bot| change(bot, false));
        test.check(6).await;
        assert!(test.is_wanted(first), "it waits where it is");
        test.with_bot(other, |bot| change(bot, true));
    }
    test.with_bot(other, |bot| bot.packets[0].common.name = Some(six.into()));
    test.check(6).await;
    assert!(test.is_wanted(first));
    test.with_bot(other, |bot| bot.packets[0].common.name = Some(EPISODE.into()));
    test.check(6).await;
    assert!(test.is_wanted(other) && !test.is_wanted(first));
    assert!(test.records().is_empty(), "a move is no failure");
    assert_eq!(test.slots("queue").await.len(), 2);
    // not back to one that had its turn, but when the new one fails
    test.check(12).await;
    assert!(test.is_wanted(other));
    test.stop(other);
    test.check(12).await;
    assert!(test.is_wanted(first));
    test.stop(first);
    assert_eq!(status(&test.slots("history").await), ["Failed", "Failed"]);
}

#[tokio::test]
async fn two_episodes_come_from_two_bots() {
    let test = Test::new();
    let five = test.offer(EPISODE, 2000);
    let six = "Some.Show.S02E06.720p.HDTV.x264-GRP.mkv";
    // of the same bot
    let mut packet = None;
    test.with_bot(five, |bot| {
        let mut other = a_packet(six);
        (other.id, other.last_mentioned) = (2, NetDate::now());
        packet = Some((five.0, other.common.guid));
        bot.packets.push(other);
    });
    {
        let mut model = test.app.model.lock().unwrap();
        let (s, c, b) = model.find_bot(five.0).unwrap();
        model.added(Key::Packet(s, c, b, 1));
    }
    let (busy, free) = (packet.unwrap(), test.offer(six, 2050));
    test.grab(five, "tv").await;
    let id = test.grab(busy, "tv").await;
    assert!(test.is_wanted(five) && test.is_wanted(free) && !test.is_wanted(busy));
    test.receive(free, six, 2050).await;
    assert_eq!(test.slots("history").await[0]["nzo_id"], id);
    assert_eq!(test.records()[0].bot.as_deref(), Some("bot1"));
}

#[tokio::test]
async fn a_download_started_by_hand_stays_on_its_bot() {
    let test = Test::new();
    let (first, other) = (test.offer(EPISODE, 2000), test.offer(EPISODE, 2000));
    downloads::enable(&test.app, first.0, first.1);
    test.grab(first, "tv").await;
    test.check(6).await;
    assert!(test.is_wanted(first) && !test.is_wanted(other));

    // and a job follows it when its own bot gives up
    let test = Test::new();
    let (first, running) = (test.offer(EPISODE, 2000), test.offer(EPISODE, 2000));
    test.part(EPISODE, 2000, b"");
    {
        let mut model = test.app.model.lock().unwrap();
        (model.files[0].packet, model.files[0].common.connected) = (Some(running.1), true);
    }
    let id = test.grab(first, "tv").await;
    test.stop(first);
    let queue = test.slots("queue").await;
    assert_eq!((queue.len(), &queue[0]["nzo_id"]), (1, &json!(id)));
}

#[tokio::test]
async fn the_part_of_another_bot_is_not_mixed() {
    let test = Test::new();
    let (first, other) = (test.offer(EPISODE, 2_000_000), test.offer(EPISODE, 2_000_000));
    test.grab(first, "tv").await;
    test.part(EPISODE, 2_000_000, &[1; 1_500_000]);
    test.check(6).await;
    assert!(test.is_wanted(other));
    let sent = content(2_000_000);
    test.start(
        other,
        EPISODE,
        2_000_000,
        bot(sent[500_000..].to_vec(), false).await,
        500_000,
    );
    test.all_done().await;
    assert_eq!(test.parts(), 0);
    assert!(test.is_wanted(other), "asked again");
    assert_eq!(test.records().len(), 0);
    test.receive(other, EPISODE, 2_000_000).await;
    assert_eq!(test.ready()[EPISODE], sent);
}

#[tokio::test]
async fn what_a_stop_left() {
    let names = ["there", "moving", "wanted", "gone", "lost"].map(|name| format!("{name}.Show.S02E05.720p.mkv"));
    let test = Test::new();
    test.folders(&[("tv", "TV")]);
    let packets = names.each_ref().map(|name| test.offer(name, 2000));
    let mut ids = Vec::new();
    for packet in packets {
        ids.push(test.grab(packet, "tv").await);
    }
    // the file was moved, but no job knew
    let there = test.dl().join("TV").join(&names[0]);
    fs::create_dir_all(there.parent().unwrap()).unwrap();
    fs::write(&there, content(2000)).unwrap();
    // complete, and not moved yet
    test.part(&names[1], 2000, &content(2000));
    {
        let mut model = test.app.model.lock().unwrap();
        for (packet, name) in [(packets[1].1, &names[1]), (packets[4].1, &names[4])] {
            model.job_finishing(name, 2000, &[packet]);
        }
        for (bot, packet) in packets {
            let (at, _) = model.packet(bot, packet).unwrap();
            model.packet_mut(at).common.enabled = false;
        }
        let (_, _, b) = model.find_bot(packets[3].0).unwrap();
        model.servers[0].channels[0].bots[b].packets.clear();
    }
    test.save();
    arr_jobs::load(&test.app, &test.file(), false);
    downloads::start(&test.app);
    arr_jobs::start(&test.app);
    assert_eq!(status(&test.slots("queue").await), ["Moving", "Queued", "Queued"]);
    test.all_done().await;
    let history = test.slots("history").await;
    let of = |id: &str| history.iter().find(|slot| slot["nzo_id"] == id).unwrap();
    assert_eq!(of(&ids[0])["storage"], json!(there));
    assert_eq!(of(&ids[1])["storage"], json!(there.with_file_name(&names[1])));
    assert_eq!(of(&ids[3])["fail_message"], "The XG packet no longer exists");
    // these are asked for again
    test.check(0).await;
    assert!(test.is_wanted(packets[2]) && test.is_wanted(packets[4]));

    // a new history starts with the jobs that ended, the first one first
    let before = test.records().len();
    test.restart(false);
    assert_eq!(test.records().len(), before);
    test.restart(true);
    assert_eq!(test.records().len(), before + 3);
}

#[tokio::test]
async fn a_category_has_an_end() {
    let test = Test::new();
    let (_, packet) = test.offer(EPISODE, 2000);
    let add = async |category: String| {
        let query = format!("mode=addfile&cat={category}");
        test.ask(&query, Some(nzb(packet, EPISODE))).await
    };
    assert_eq!(
        add("é".repeat(101)).await,
        "The category must be at most 100 characters"
    );
    assert_eq!(test.slots("queue").await.len(), 0);
    assert_eq!(add("é".repeat(100)).await["status"], true);
}

/// A bot may offer a file with characters that show nothing, which its name in the list does not have.
#[tokio::test]
async fn a_name_with_invisible_characters() {
    const OFFERED: &str = "Some.Show\u{200b}.S02E05\u{202e}.720p.HDTV.x264-GRP.mkv";
    const STORED: &str = "Some.Show_.S02E05_.720p.HDTV.x264-GRP.mkv";
    let stored = |test: &Test| json!(test.dl().join(STORED));
    let test = Test::new();
    let packet = test.offer(EPISODE, 2000);
    test.grab(packet, "tv").await;
    test.receive(packet, OFFERED, 2000).await;
    let history = test.slots("history").await;
    assert_eq!(
        (&history[0]["status"], &history[0]["storage"]),
        (&json!("Completed"), &stored(&test))
    );

    // the job of XG 4.0 knows the file by the name as it came
    let test = Test::new();
    let (bot, packet) = test.offer(EPISODE, 2000);
    test.grab((bot, packet), "tv").await;
    test.part(OFFERED, 2000, &content(2000));
    {
        let mut model = test.app.model.lock().unwrap();
        model.job_finishing(OFFERED, 2000, &[packet]);
        let (at, _) = model.packet(bot, packet).unwrap();
        model.packet_mut(at).common.enabled = false;
    }
    test.save();
    let jobs = fs::read_to_string(test.file()).unwrap();
    assert!(jobs.contains(STORED));
    fs::write(test.file(), jobs.replace(STORED, OFFERED)).unwrap();
    arr_jobs::load(&test.app, &test.file(), false);
    downloads::start(&test.app);
    arr_jobs::start(&test.app);
    test.all_done().await;
    let history = test.slots("history").await;
    assert_eq!(
        (&history[0]["status"], &history[0]["storage"]),
        (&json!("Completed"), &stored(&test))
    );

    // the file is there, and only the packet says its name
    let test = Test::new();
    let (bot, packet) = test.offer(EPISODE, 2000);
    test.grab((bot, packet), "tv").await;
    fs::write(test.dl().join(STORED), content(2000)).unwrap();
    {
        let mut model = test.app.model.lock().unwrap();
        let (at, _) = model.packet(bot, packet).unwrap();
        let packet = model.packet_mut(at);
        packet.common.enabled = false;
        packet.real_name = Some(OFFERED.into());
    }
    test.restart(false);
    test.all_done().await;
    let history = test.slots("history").await;
    assert_eq!(
        (&history[0]["status"], &history[0]["storage"]),
        (&json!("Completed"), &stored(&test))
    );
}

#[tokio::test]
async fn a_broken_file_of_jobs() {
    let test = Test::new();
    let id = test.grab(test.offer(EPISODE, 2000), "tv").await;
    test.grab(test.offer("Some.Other.Show.S01E01.mkv", 2000), "tv").await;
    fs::write(test.file(), "{ this is not json").unwrap();
    // the one before it
    arr_jobs::load(&test.app, &test.file(), false);
    let queue = test.slots("queue").await;
    assert_eq!((queue.len(), &queue[0]["nzo_id"]), (1, &json!(id)));
    let files = fs::read_dir(&test.folder).unwrap();
    let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
    assert_eq!(names.filter(|name| name.contains("json.broken-")).count(), 1);
}

#[tokio::test]
async fn a_folder_for_each_album() {
    let test = Test::new();
    let album = test.offer(ALBUM, 5000);
    let mut ids = Vec::new();
    for folder in [
        "Some.Band-Some.Album-2021-WEB-FLAC",
        "Some.Band-Some.Album-2021-WEB-FLAC_(1)",
    ] {
        ids.push(test.grab(album, "music").await);
        test.receive(album, ALBUM, 5000).await;
        let folder = test.dl().join(folder);
        assert_eq!(fs::read(folder.join(ALBUM)).unwrap(), content(5000));
        assert_eq!(test.slots("history").await[0]["storage"], json!(folder));
    }
    // what Unpackerr unpacked goes too, and nothing else
    let folder = test.dl().join("Some.Band-Some.Album-2021-WEB-FLAC");
    fs::create_dir(folder.join("CD1")).unwrap();
    fs::write(folder.join("CD1/01.flac"), "x").unwrap();
    test.delete(&ids[0]).await;
    assert!(!folder.exists());
    assert_eq!(fs::read_dir(test.dl()).unwrap().count(), 1);

    // only this job knows the folder of its category
    test.app.model.lock().unwrap().jobs.folders.categories = Categories {
        all: true,
        ..Categories::default()
    };
    let id = test.grab(album, "Music").await;
    test.receive(album, ALBUM, 5000).await;
    let folder = PathBuf::from(test.slots("history").await[0]["storage"].as_str().unwrap());
    assert!(folder.starts_with(test.dl().join("Music")) && folder.join(ALBUM).exists());
    test.delete(&id).await;
    assert!(!folder.exists());

    // no empty folder stays: the move fails
    fs::remove_dir_all(test.dl()).unwrap();
    fs::create_dir(test.dl()).unwrap();
    test.folders(&[("music", "Songs/New")]);
    test.grab(album, "music").await;
    let model = || test.app.model.lock().unwrap();
    model().job_finishing(ALBUM, 5000, &[album.1]);
    let folder = arr_jobs::folder_of(&test.app, ALBUM, 5000).await.unwrap();
    let again = arr_jobs::folder_of(&test.app, ALBUM, 5000).await;
    assert_eq!(again.as_ref(), Some(&folder), "asked again: the same");
    assert!(folder.starts_with(test.dl().join("Songs/New")) && folder.is_dir());
    model().job_moved(ALBUM, 5000, None, &Download::default());
    while folder.exists() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let why = "XG could not move the finished file into its download folder";
    assert_eq!(test.slots("history").await[0]["fail_message"], why);
}

/// Changes the folder that the file has for a job: somebody else wrote it, or the disk changed.
async fn deleted_with(test: &Test, album: Wanted, change: impl FnOnce(&Path) -> PathBuf) -> PathBuf {
    let id = test.grab(album, "music").await;
    test.receive(album, ALBUM, 5000).await;
    let folder = PathBuf::from(test.slots("history").await[0]["storage"].as_str().unwrap());
    let target = change(&folder);
    let json = fs::read_to_string(test.file()).unwrap();
    let quoted = |path: &Path| format!("{}\"", path.display());
    fs::write(test.file(), json.replace(&quoted(&folder), &quoted(&target))).unwrap();
    arr_jobs::load(&test.app, &test.file(), false);
    test.delete(&id).await;
    target
}

#[tokio::test]
async fn a_wrong_download_folder_keeps_the_files_of_removed_jobs() {
    for is_wrong in [false, true] {
        let mut test = Test::new();
        let album = test.offer(ALBUM, 5000);
        let id = test.grab(album, "").await;
        test.receive(album, ALBUM, 5000).await;
        let file = PathBuf::from(test.slots("history").await[0]["storage"].as_str().unwrap());
        assert!(file.exists());
        if is_wrong {
            let mut settings = test.app.settings.lock().unwrap().clone();
            settings.set("ReadyPath", test.folder.display().to_string());
            let model = std::mem::take(&mut *test.app.model.lock().unwrap());
            test.app = std::sync::Arc::new(App::new(settings, None, model));
        }
        test.delete(&id).await;
        assert_eq!(file.exists(), is_wrong);
    }
}

#[tokio::test]
async fn only_the_folder_of_the_job_is_deleted() {
    let test = Test::new();
    test.folders(&[("tv", "tv"), ("anime", "media/anime")]);
    let album = test.offer(ALBUM, 5000);
    let (dl, outside) = (test.dl(), test.folder.join("outside"));
    let ui = dl.join("xg/ui");
    test.app.model.lock().unwrap().jobs.folders.ui = ui.clone();
    for folder in ["tv/Some Show", "music", "xg/ui", "media/anime", "Media/anime"] {
        fs::create_dir_all(dl.join(folder)).unwrap();
    }
    fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, dl.join("link")).unwrap();
    let mut targets = [
        "",
        "tv",
        "music",
        "link",
        "..",
        "xg",
        "xg/ui",
        "media",
        "Media",
        "media/anime",
    ]
    .map(|name| dl.join(name))
    .to_vec();
    targets.push(outside);
    for target in targets {
        let kept = deleted_with(&test, album, |_| target).await;
        assert!(kept.exists(), "{}", kept.display());
    }
    // a folder in one that is no category's any more
    test.folders(&[]);
    assert!(deleted_with(&test, album, |_| dl.join("tv/Some Show")).await.exists());

    // the folder of the category is a link to elsewhere now
    test.folders(&[("music", "Songs")]);
    let elsewhere = test.folder.join("elsewhere");
    let kept = deleted_with(&test, album, |folder| {
        fs::rename(dl.join("Songs"), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dl.join("Songs")).unwrap();
        folder.to_path_buf()
    });
    assert!(kept.await.join(ALBUM).exists());
}

#[tokio::test]
async fn a_file_outside_is_not_deleted() {
    let test = Test::new();
    let packet = test.offer(EPISODE, 2000);
    let outside = test.folder.join(EPISODE);
    fs::write(&outside, content(2000)).unwrap();
    for path in [outside.clone(), test.dl().join("..").join(EPISODE)] {
        let id = test.grab(packet, "tv").await;
        test.receive(packet, EPISODE, 2000).await;
        let stored = PathBuf::from(test.slots("history").await[0]["storage"].as_str().unwrap());
        let json = fs::read_to_string(test.file()).unwrap();
        let json = json.replace(&stored.display().to_string(), &path.display().to_string());
        fs::write(test.file(), json).unwrap();
        arr_jobs::load(&test.app, &test.file(), false);
        test.delete(&id).await;
        assert!(outside.exists());
    }
}

#[tokio::test]
async fn folders_that_can_not_be_made() {
    let test = Test::new();
    test.folders(&[("music", "music"), ("tv", "tv")]);
    fs::write(test.dl().join("tv"), "").unwrap();
    let (episode, album) = (test.offer(EPISODE, 2000), test.offer(ALBUM, 5000));
    test.app.model.lock().unwrap().jobs.folders.ui = test.dl().join("music");
    test.grab(episode, "tv").await;
    test.receive(episode, EPISODE, 2000).await;
    assert_eq!(
        test.slots("history").await[0]["storage"],
        json!(test.dl().join(EPISODE))
    );
    // nor one that anyone can read
    test.grab(album, "music").await;
    test.receive(album, ALBUM, 5000).await;
    let storage = &test.slots("history").await[0]["storage"];
    assert_eq!(storage, &json!(test.dl().join("Some.Band-Some.Album-2021-WEB-FLAC")));
    // the whole Download Folder is
    test.app.model.lock().unwrap().jobs.folders.ui = test.folder.clone();
    test.grab(album, "music").await;
    test.receive(album, ALBUM, 5000).await;
    assert_eq!(test.slots("history").await[0]["storage"], json!(test.dl().join(ALBUM)));
}

#[test]
fn names_of_folders() {
    use crate::arr_jobs::folders::folder_name;
    for (title, file, folder) in [
        (
            "Some.Band-Some.Album-2021-FLAC.zip",
            "x",
            "Some.Band-Some.Album-2021-FLAC",
        ),
        ("Some Band - Album (2021).ZIP", "x.zip", "Some_Band_-_Album_(2021)"),
        ("Some.Band.2021.WEB", "Some.Band.2021.WEB.rar", "Some.Band.2021.WEB"),
        ("Some.Band-Album.flac", "Some.Band-Album.wav", "Some.Band-Album"),
        ("Some.Band-Album.Live.mkv", "x.avi", "Some.Band-Album.Live.mkv"),
        ("...zip", "a.zip", "_.."),
        ("...rar", "...rar", "_.."),
        ("..rar", "a.rar", "_."),
        (".rar", ".rar", ".rar"),
        ("../", "a.zip", "_.."),
        ("Band - Al\u{200b}bum.zip", "a.zip", "Band_-_Al_bum"),
        ("\u{202e}bmuc.zip.zip", "a.zip", "_bmuc.zip"),
    ] {
        assert_eq!(folder_name(title, file), folder, "{title:?}");
    }
    assert_eq!(folder_name(&("a".repeat(300) + ".zip"), "a.zip").len(), 200);
    assert_eq!(folder_name(&("\u{97f3}".repeat(200) + ".zip"), "a.zip").len(), 198);
    assert!(environment::job_folders(&|_| None).folder("music").is_some());
}

#[test]
fn forms() {
    let kind = Kind::of("multipart/form-data; boundary=\"a;b\"").unwrap();
    let part = |head: &str, text: &str| format!("--a;b\r\nContent-Disposition: form-data; {head}\r\n\r\n{text}\r\n");
    let read = |parts: &[String]| kind.read((parts.concat() + "--a;b--\r\n").as_bytes()).unwrap();
    let field = part("name=\"mode\"", "add\r\nfile");
    let form = read(&[field.clone(), part("name=\"x\"; filename=\"a;1.nzb\"", "first")]);
    assert_eq!(form.fields, [("mode".into(), "add\r\nfile".into())]);
    assert_eq!(form.file.as_deref(), Some(&b"first"[..]));
    let other = part("name=\"x\"; filename=\"a\"", "first");
    for name in ["name", "nzbfile"] {
        let named = part(&format!("name={name}; filename=b"), "second");
        for parts in [[other.clone(), named.clone()], [named, other.clone()]] {
            assert_eq!(read(&parts).file.as_deref(), Some(&b"second"[..]));
        }
    }
    // a large one is kept up to a limit, a broken one not at all
    let large = part("name=\"name\"; filename=\"a\"", &"x".repeat(MAX_NZB * 5));
    let form = kind
        .read(&(field.clone() + &large).as_bytes()[..form::MAX_FORM])
        .unwrap();
    assert!(form.file.unwrap().len() > MAX_NZB && form.fields.len() == 1);
    for broken in ["", "x", "--a;b", "--a;b\r\n", "--a;b\r\nx\r\n\r\ntext", &field] {
        assert_eq!(kind.read(broken.as_bytes()), None, "{broken}");
    }
    let fields = Kind::of("Application/X-WWW-Form-Urlencoded; charset=utf-8").unwrap();
    assert_eq!(fields.read(b"a+b=%41").unwrap().fields, [("a b".into(), "A".into())]);
    // the first hundred count
    assert_eq!(fields.read("a=b&".repeat(5000).as_bytes()).unwrap().fields.len(), 100);
    assert_eq!(read(&vec![field.clone(); 1000]).fields.len(), 100);
    assert_eq!(read(&vec![field.clone(); 100]).fields.len(), 100);
    assert!(Kind::of("application/json").is_none() && Kind::of("").is_none());
    assert_eq!(Kind::of("multipart/form-data").unwrap().read(b"x"), None);

    let names = [
        ("Sonarr/4.0.11.2680 (ubuntu 22.04)", Some("Sonarr")),
        (" x<y>-1 ", Some("xy-1")),
        ("/1", None),
        ("", None),
    ];
    for (agent, name) in names {
        assert_eq!(client(agent).as_deref(), name, "{agent:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn the_time_that_a_watch_takes() {
    // every quarter of the time a bot may be silent, at most a minute
    let test = Test::new();
    let packet = test.offer(EPISODE, 2000);
    test.grab(packet, "tv").await;
    test.with_bot(packet, |bot| bot.packets[0].common.enabled = false);
    arr_jobs::watch(&test.app);
    tokio::time::sleep(Duration::from_secs(59)).await;
    assert!(!test.is_wanted(packet));
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(test.is_wanted(packet));
    test.app.scheduler.stop();
}
