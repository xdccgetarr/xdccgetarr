//! Bots that send well, badly or nothing, on real sockets and files.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::symlink;

use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

use super::*;
use crate::arr_jobs::{Jobs, folders::Folders};
use crate::environment::{self, Categories};
use crate::model::{Bot, Channel, Common, Server};
use crate::search::{Filter, Sort, search_typed};
use crate::store::{DOWNLOAD_FILTERS, Store};

const BOT: BotAt = (0, 0, 0);

pub struct Test {
    pub app: Arc<App>,
    pub folder: PathBuf,
}

impl Drop for Test {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.folder);
    }
}

impl Test {
    pub fn new() -> Test {
        Test::with(0, 0)
    }

    fn with(max_downloads: usize, bytes_per_second: u64) -> Test {
        let folder = std::env::temp_dir().join(format!("xg-downloads-{}", Uuid::new_v4()));
        let options = Options {
            temp: folder.join("tmp"),
            ready: folder.join("dl"),
            max_downloads,
            bytes_per_second,
            minimum_free: 0,
            handlers: Arc::default(),
        };
        fs::create_dir_all(&options.temp).unwrap();
        fs::create_dir_all(&options.ready).unwrap();
        let settings = Settings::load(&format!("{}/", folder.display()));
        let data = folder.join("data");
        fs::create_dir(&data).unwrap();
        let store = Store::open(&format!("{}/store", data.display())).unwrap();
        let mut model = Model::default();
        model.servers.push(Server {
            common: Common::new("irc.lab.test"),
            port: 6667,
            choice: None,
            error: None,
            channels: vec![Channel::new("#one")],
        });
        let mut app = App::new(settings, store, model);
        let folders = Folders::new(
            options.ready.clone(),
            folder.join("ui"),
            Categories::default(),
            environment::job_folders(&|_| None),
        );
        app.model.get_mut().unwrap().jobs = Jobs::new(folders, max_downloads, None, app.connect.clone());
        app.downloads.options = Mutex::new(options.into());
        Test {
            app: Arc::new(app),
            folder,
        }
    }

    pub fn set(&self, change: impl FnOnce(&mut Options)) {
        change(Arc::get_mut(&mut self.app.downloads.options.lock().unwrap()).unwrap());
    }

    /// The GUIDs of the server and of the channel.
    pub fn channel(&self) -> (Uuid, Uuid) {
        let server = &self.app.model.lock().unwrap().servers[0];
        (server.common.guid, server.channels[0].common.guid)
    }

    /// A bot of its own with one wanted packet.
    pub fn packet(&self, name: &str, size: usize) -> (BotId, Uuid) {
        self.packet_of(0, name, size)
    }

    fn packet_of(&self, s: usize, name: &str, size: usize) -> (BotId, Uuid) {
        let mut model = self.app.model.lock().unwrap();
        let bots = &mut model.servers[s].channels[0].bots;
        let mut bot = Bot::new(Common::new(&format!("bot{}", bots.len())));
        let mut packet = a_packet(name);
        packet.size = size as i64;
        packet.common.enable(true);
        let guid = packet.common.guid;
        bot.packets.push(packet);
        bots.push(bot);
        let b = bots.len() - 1;
        let id = model.bot_id((s, 0, b));
        // the store takes a packet only with all that is above it
        for key in model.keys() {
            model.added(key);
        }
        (id, guid)
    }

    /// An unfinished file of an earlier run.
    pub fn part(&self, name: &str, size: usize, data: &[u8]) -> PathBuf {
        let mut model = self.app.model.lock().unwrap();
        let used: Vec<_> = model.files.iter().filter_map(|file| file.tmp_name.clone()).collect();
        let tmp_name = free_name(&self.app.downloads.options().temp, &used, name, size as i64);
        model.files.push(File::new(name, &tmp_name, size as i64));
        let f = model.files.len() - 1;
        model.files[f].current_size = data.len() as i64;
        let path = self.temp(model.files[f].tmp_name.as_deref().unwrap());
        fs::write(&path, data).unwrap();
        path
    }

    fn temp(&self, name: &str) -> PathBuf {
        self.folder.join("tmp").join(name)
    }

    pub fn ready(&self) -> HashMap<String, Vec<u8>> {
        let files = fs::read_dir(self.folder.join("dl")).unwrap();
        let files = files.map(|file| file.unwrap());
        files
            // one that is renamed right now is not there
            .filter_map(|file| Some((file.file_name().into_string().unwrap(), fs::read(file.path()).ok()?)))
            .collect()
    }

    pub fn parts(&self) -> usize {
        fs::read_dir(self.folder.join("tmp")).unwrap().count()
    }

    pub fn start(&self, (bot, packet): (BotId, Uuid), name: &str, size: usize, address: SocketAddr, position: usize) {
        let start = Start {
            bot,
            packet,
            name: name.into(),
            size: size as u64,
            address,
            position: position as u64,
            resume: position > 0,
            passive: None,
        };
        act(&self.app, [Event::Start(start)]);
    }

    pub async fn all_done(&self) {
        loop {
            let task = self.app.downloads.running.lock().unwrap().tasks.pop();
            let Some(task) = task else { break };
            task.await.unwrap();
        }
    }

    /// The history, the oldest first.
    pub fn records(&self) -> Vec<Download> {
        self.app.save_store().unwrap();
        let store = self.app.store.lock().unwrap();
        let (all, by_id) = (DOWNLOAD_FILTERS[0].1, &["id"]);
        let found = store
            .as_ref()
            .unwrap()
            .downloads(NetDate(0), all, by_id, false, 0, i32::MAX);
        found.unwrap().0.into_iter().map(|(_, record)| record).collect()
    }

    pub fn is_wanted(&self, (bot, packet): (BotId, Uuid)) -> bool {
        self.app
            .model
            .lock()
            .unwrap()
            .packet(bot, packet)
            .unwrap()
            .1
            .common
            .enabled
    }
}

pub fn a_packet(name: &str) -> Packet {
    Packet {
        common: Common::new(name),
        id: 1,
        size: 0,
        real_size: 0,
        real_name: None,
        last_updated: NetDate::NEVER,
        last_mentioned: NetDate::NEVER,
        indexed: Default::default(),
    }
}

/// Bytes that differ everywhere, so that a wrong position shows.
pub fn content(size: usize) -> Vec<u8> {
    let mut state = 1u32;
    let next = |_| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 24) as u8
    };
    (0..size).map(next).collect()
}

/// Sends the bytes to whoever connects, then closes, or stays silent.
pub async fn bot(data: Vec<u8>, stays: bool) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let data = data.clone();
            tokio::spawn(async move {
                let _ = stream.write_all(&data).await;
                if stays {
                    std::future::pending::<()>().await;
                }
            });
        }
    });
    address
}

#[test]
fn a_file_waits_for_space_on_another_disk() {
    let other = Path::new("/dev/shm").join(format!("xg-{}", Uuid::new_v4()));
    if fs::create_dir(&other).is_err() {
        return;
    }
    let from = std::env::temp_dir().join(format!("xg-{}", Uuid::new_v4()));
    fs::write(&from, "data").unwrap();
    let moves = |minimum| finish::move_part(&from, 4, &other, "a.mkv", minimum, &AtomicBool::new(false)).unwrap();
    let on_one_disk = space::look(&std::env::temp_dir(), &other).len() == 1;
    if !on_one_disk {
        let Moved::NoSpace(why) = moves(1 << 60) else {
            panic!("moved")
        };
        assert!(why.ends_with("the file needs 0 MB and 1099511627776 MB stay free (Minimum Free Space)"));
        assert!(from.exists() && fs::read_dir(&other).unwrap().count() == 0);
    }
    assert_eq!(moves(0), Moved::To(other.join("a.mkv")));
    fs::remove_dir_all(other).unwrap();
}

/// The user's command runs on the file in its new place, and not on one that did not come.
#[tokio::test]
async fn a_command_for_a_finished_file() {
    let test = Test::new();
    let json =
        r#"[{"Regex": "\\.MKV$", "Process": {"Command": "mv", "Arguments": "%PATH% %FOLDER%/$(id).%EXTENSION%"}}]"#;
    test.set(|options| options.handlers = handlers::read(json).into());
    let data = content(1000);
    for name in ["a.mkv", "b.avi"] {
        let packet = test.packet(name, 1000);
        test.start(packet, name, 1000, bot(data.clone(), false).await, 0);
    }
    test.all_done().await;
    let expected = ["$(id).mkv", "b.avi"].map(|name| (name.to_string(), data.clone()));
    while test.ready() != HashMap::from(expected.clone()) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_whole_file() {
    let test = Test::new();
    let data = content(1_234_567);
    let packet = test.packet("Some Show S01E01.mkv", data.len());
    // the same file of another bot, with a rounded size, is no longer wanted either
    let copy = test.packet("Some.Show.S01E01.mkv", data.len() + 20_000);
    let other = test.packet("Some.Show.S01E02.mkv", data.len());
    // more than it said does not come in
    let address = bot([&data[..], b"more"].concat(), true).await;
    test.start(packet, "Some.Show.S01E01.mkv", data.len(), address, 0);
    test.all_done().await;

    assert_eq!(
        test.ready(),
        HashMap::from([("Some.Show.S01E01.mkv".into(), data.clone())])
    );
    assert_eq!(test.parts(), 0);
    assert_eq!(
        [packet, copy, other].map(|packet| test.is_wanted(packet)),
        [false, false, true]
    );
    assert!(test.app.model.lock().unwrap().files.is_empty());
    let records = test.records();
    let [record] = &records[..] else { panic!("{records:?}") };
    assert!(record.completed && record.manual && record.started.is_some());
    assert_eq!(record.name.as_deref(), Some("Some.Show.S01E01.mkv"));
    assert_eq!(record.size, data.len() as i64);
    assert_eq!(
        (record.bot.as_deref(), record.network.as_deref()),
        (Some("bot0"), Some("irc.lab.test"))
    );
    let path = test.folder.join("dl/Some.Show.S01E01.mkv");
    assert_eq!(record.path.as_deref(), path.to_str());
}

#[tokio::test]
async fn a_name_that_exists_is_kept() {
    let test = Test::new();
    fs::write(test.folder.join("dl/a_file.mkv"), "mine").unwrap();
    symlink("/nowhere", test.folder.join("dl/a_file_(1).mkv")).unwrap();
    let data = content(10);
    let packet = test.packet("a_file.mkv", 10);
    test.start(packet, "a_file.mkv", 10, bot(data.clone(), false).await, 0);
    test.all_done().await;
    assert_eq!(fs::read(test.folder.join("dl/a_file.mkv")).unwrap(), b"mine");
    assert_eq!(fs::read(test.folder.join("dl/a_file_(2).mkv")).unwrap(), data);
}

/// No name leads out of the two folders, or fails for its length.
#[tokio::test]
async fn names_of_strangers() {
    for name in [
        "../../../evil.sh",
        "/etc/passwd",
        "..",
        ".",
        "",
        "-rf",
        "a\u{0}b\u{7}c\rd.mkv",
        ".rar",
        "..rar",
        "...rar",
        &format!("{}rar", ".".repeat(5000)),
        &format!("{}{}", ".".repeat(5000), "x".repeat(200)),
        "C:\\con.mkv",
        &format!("{}.mkv", "é".repeat(5000)),
        &"x".repeat(5000),
        &format!("a.{}", "x".repeat(5000)),
    ] {
        let test = Test::new();
        let data = content(1000);
        let packet = test.packet(name, 1000);
        test.start(packet, name, 1000, bot(data.clone(), false).await, 0);
        test.all_done().await;
        let ready = test.ready();
        assert_eq!(ready.values().collect::<Vec<_>>(), [&data], "{name}");
        assert_eq!(fs::read_dir(&test.folder).unwrap().count(), 3, "{name}");
        assert_eq!(test.parts(), 0, "{name}");
        for name in ready.keys() {
            assert!(!name.starts_with(['-']) && !name.contains(char::is_control), "{name}");
            assert!(!name.trim_matches('.').is_empty(), "{name}");
        }
    }
}

/// Neither that of a category nor another one of XG.
#[tokio::test]
async fn a_handler_gets_no_folder_of_xg() {
    for (own, name) in [
        ("tv", "tv.rar"),
        ("incomplete", "Incomplete.rar"),
        ("incomplete", "link.rar"),
        ("web/ui", "web.rar"),
        ("other", "other2.rar"),
    ] {
        let test = Test::new();
        let ready = test.folder.join("dl");
        let rows = r#"[{"Regex": ".", "Process": {"Command": "mkdir", "Arguments": "%FOLDER%/%FILENAME%"}}]"#;
        test.set(|options| {
            options.handlers = handlers::read(rows).into();
            if own == "incomplete" {
                options.temp = ready.join(own);
            }
        });
        if own == "web/ui" {
            test.app.model.lock().unwrap().jobs.folders.ui = ready.join(own);
        }
        fs::create_dir_all(ready.join(own)).unwrap();
        if name == "link.rar" {
            std::os::unix::fs::symlink(ready.join(own), ready.join("link")).unwrap();
        }
        let before = fs::read_dir(&ready).unwrap().count();
        let packet = test.packet(name, 1000);
        test.start(packet, name, 1000, bot(content(1000), false).await, 0);
        test.all_done().await;
        for _ in 0..500 {
            if fs::read_dir(&ready).unwrap().count() == before + 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let stem = name.trim_end_matches(".rar");
        let given = if own == "other" {
            stem.into()
        } else {
            format!("_{stem}")
        };
        assert!(ready.join(given).is_dir(), "{name}");
    }
}

#[tokio::test]
async fn a_part_of_another_file_with_the_same_letters_is_not_mixed() {
    let test = Test::new();
    let (one, two) = (content(200_000), content(200_001)[1..].to_vec());
    let part = test.part("Кино 2020.mkv", one.len(), &one[..150_000]);
    let packet = test.packet("Дом 2020.mkv", two.len());
    test.start(packet, "Дом 2020.mkv", two.len(), bot(two.clone(), false).await, 0);
    test.all_done().await;
    assert_eq!(test.ready(), HashMap::from([("Дом_2020.mkv".into(), two)]));
    assert_eq!(fs::read(part).unwrap(), &one[..150_000]);
}

#[tokio::test]
async fn a_link_or_a_strange_file_in_the_temporary_folder_is_left_alone() {
    let test = Test::new();
    let outside = test.folder.join("outside");
    fs::write(&outside, "mine").unwrap();
    symlink(&outside, test.temp("amkv.1000")).unwrap();
    fs::write(test.temp("amkv.1000.1"), "mine").unwrap();
    let data = content(1000);
    let packet = test.packet("a.mkv", 1000);
    test.start(packet, "a.mkv", 1000, bot(data.clone(), false).await, 0);
    test.all_done().await;
    assert_eq!(test.ready()["a.mkv"], data);
    assert_eq!(fs::read(&outside).unwrap(), b"mine");
    assert_eq!(fs::read(test.temp("amkv.1000.1")).unwrap(), b"mine");

    // nor is one written through that took the place of a part
    let part = test.part("b.mkv", 1000, &data[..10]);
    fs::remove_file(&part).unwrap();
    symlink(&outside, &part).unwrap();
    let packet = test.packet("b.mkv", 1000);
    test.start(packet, "b.mkv", 1000, bot(data.clone(), false).await, 0);
    test.all_done().await;
    assert_eq!(test.ready()["b.mkv"], data);
    assert_eq!(fs::read(&outside).unwrap(), b"mine");
}

#[tokio::test]
async fn resumes_and_compares() {
    let data = content(2_000_000);
    const AT: usize = 1_000_000;
    const FROM: usize = AT - ROLLBACK as usize;
    const LATER: usize = AT - 102_400;
    // where the bot goes on, where the part differs, and whether it is this file all the same
    for (from, damaged, is_same) in [
        (FROM, None, true),
        (FROM, Some(AT - 1), true),
        (FROM, Some(AT - 102_400), true),
        (FROM, Some(AT - 102_401), false),
        (FROM, Some(FROM), false),
        (LATER, None, true),
        (LATER, Some(AT - 1), false),
    ] {
        let test = Test::new();
        let mut start = data[..AT].to_vec();
        if let Some(at) = damaged {
            start[at] ^= 1;
        }
        let part = test.part("a.mkv", data.len(), &start);
        let packet = test.packet("a.mkv", data.len());
        test.start(
            packet,
            "a.mkv",
            data.len(),
            bot(data[from..].to_vec(), false).await,
            from,
        );
        test.all_done().await;
        if is_same {
            assert!(test.ready()["a.mkv"] == data, "{damaged:?}");
        } else {
            assert!(fs::read(part).unwrap() == start, "{damaged:?}");
            assert!(test.ready().is_empty());
            assert_eq!(test.app.model.lock().unwrap().files[0].current_size, AT as i64);
            assert!(!test.is_wanted(packet));
            assert_eq!(test.records().len(), 1);
        }
    }
}

/// The part is known by its letters, whether it was stored with the characters that show nothing or without.
#[tokio::test]
async fn a_part_whose_name_has_invisible_characters_goes_on() {
    const OFFERED: &str = "Some\u{200b}.Film\u{202e}.mkv";
    const STORED: &str = "Some_.Film_.mkv";
    let data = content(2_000_000);
    let from = 1_000_000 - ROLLBACK as usize;
    for stored in [OFFERED, STORED] {
        let test = Test::new();
        test.part(stored, data.len(), &data[..1_000_000]);
        let packet = test.packet("Some.Film.mkv", data.len());
        let address = bot(data[from..].to_vec(), false).await;
        test.start(packet, OFFERED, data.len(), address, from);
        test.all_done().await;
        assert!(
            test.ready() == HashMap::from([(STORED.into(), data.clone())]),
            "{stored:?}"
        );
        assert_eq!(test.parts(), 0);
    }
}

/// Whatever comes of a resumed file, the part never has a wrong byte.
#[tokio::test]
async fn a_transfer_that_breaks_keeps_what_is_good() {
    let data = content(1_500_000);
    let (at, from) = (1_000_000, 488_000);
    for sent in [0, 1, 409_600, 512_000, 512_001, 614_399, 614_400, 900_000] {
        let test = Test::new();
        let part = test.part("a.mkv", data.len(), &data[..at]);
        let packet = test.packet("a.mkv", data.len());
        test.start(
            packet,
            "a.mkv",
            data.len(),
            bot(data[from..from + sent].to_vec(), false).await,
            from,
        );
        test.all_done().await;
        let there = fs::read(part).unwrap();
        assert_eq!(there.len(), at.max(from + sent));
        assert!(there == data[..there.len()]);
        assert!(test.is_wanted(packet));
        assert!(test.records().is_empty());
        let model = test.app.model.lock().unwrap();
        assert_eq!(model.files[0].current_size, there.len() as i64);
        assert!(!model.files[0].common.connected);
        // under 100 KB more than there was is next to nothing
        assert_eq!(model.bot(BOT).has_network_problems, sent < at - from + 102_400);
    }
}

/// A bot that starts again from 0 writes over the part only when something comes.
#[tokio::test]
async fn a_part_from_the_start() {
    let data = content(300_000);
    let test = Test::new();
    let part = test.part("a.mkv", data.len(), &[7; 200_000]);
    let packet = test.packet("a.mkv", data.len());
    test.start(packet, "a.mkv", data.len(), bot(Vec::new(), false).await, 0);
    test.all_done().await;
    assert_eq!(fs::read(part).unwrap(), [7; 200_000]);
    test.start(packet, "a.mkv", data.len(), bot(data.clone(), false).await, 0);
    test.all_done().await;
    assert!(test.ready()["a.mkv"] == data);
}

#[tokio::test(start_paused = true)]
async fn a_bot_that_brings_nothing_is_given_up() {
    let test = Test::new();
    let packet = test.packet("a.mkv", 1000);
    let silent = bot(Vec::new(), true).await;
    let closed = "127.0.0.1:1".parse().unwrap();
    for (address, wanted) in [(silent, true), (closed, true), (silent, false)] {
        test.start(packet, "a.mkv", 1000, address, 0);
        test.all_done().await;
        assert_eq!(test.is_wanted(packet), wanted);
        assert!(test.app.model.lock().unwrap().bot(BOT).has_network_problems);
    }
    let records = test.records();
    let [record] = &records[..] else { panic!("{records:?}") };
    assert!(!record.completed);
    let why = "XG could not open the file transfer from the bot (its DCC port refused the connection or sent no data)";
    assert_eq!(record.message.as_deref(), Some(why));
}

#[tokio::test(start_paused = true)]
async fn a_stall_keeps_the_part() {
    let test = Test::new();
    let data = content(1000);
    let packet = test.packet("a.mkv", 1000);
    test.start(packet, "a.mkv", 1000, bot(data[..600].to_vec(), true).await, 0);
    test.all_done().await;
    assert_eq!(fs::read(test.temp("amkv.1000")).unwrap(), &data[..600]);
    assert!(test.is_wanted(packet));
}

/// It would keep its place for ever.
#[tokio::test(start_paused = true)]
async fn a_bot_that_sends_next_to_nothing_is_given_up() {
    let test = Test::new();
    // a new part waits for the store, on a thread that this clock does not know
    test.part("a.mkv", 1_000_000, b"");
    let packet = test.packet("a.mkv", 1_000_000);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                while stream.write_all(b"x").await.is_ok() {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                }
            });
        }
    });
    for wanted in [true, true, false] {
        let started = tokio::time::Instant::now();
        test.start(packet, "a.mkv", 1_000_000, address, 0);
        test.all_done().await;
        let seconds = started.elapsed().as_secs();
        assert!((30..35).contains(&seconds), "{seconds}");
        assert_eq!(test.is_wanted(packet), wanted);
    }
}

/// Each time the bot sends a little and closes. One that sends more is asked for as long as it takes.
#[tokio::test]
async fn a_bot_that_breaks_after_next_to_nothing_is_given_up() {
    let data = content(3_000_000);
    for (step, rounds) in [(50_000, 3), (400_000, 7)] {
        let test = Test::new();
        let packet = test.packet("a.mkv", data.len());
        let mut has = 0;
        for round in 1..=rounds {
            assert!(test.is_wanted(packet), "{round} of {step}");
            let from = usize::saturating_sub(has, ROLLBACK as usize);
            // from 0 on it starts again
            has = if from == 0 { 0 } else { has };
            let to = (has + step).max(if round == 1 { step * 3 / 2 } else { 0 });
            let sends = data[from..to].to_vec();
            has = to;
            test.start(packet, "a.mkv", data.len(), bot(sends, false).await, from);
            test.all_done().await;
        }
        assert!(!test.is_wanted(packet));
        let is_done = test.ready() == HashMap::from([("a.mkv".into(), data.clone())]);
        assert_eq!(is_done, step == 400_000);
    }
}

/// The bot offers another name or size each time.
#[tokio::test]
async fn a_packet_has_one_part() {
    let test = Test::new();
    let data = content(500_000);
    let (packet, other) = (test.packet("a.mkv", 1_000_000), test.packet("b.mkv", 1_000_000));
    // sends so much, from the start
    let start = async |packet, name: &str, size, sent| {
        test.start(packet, name, size, bot(data[..sent].to_vec(), false).await, 0);
        test.all_done().await;
    };
    let names = || {
        let model = test.app.model.lock().unwrap();
        assert_eq!(test.parts(), model.files.len());
        let mut names: Vec<_> = model.files.iter().map(|file| file.common.name().to_string()).collect();
        names.sort();
        names
    };
    // one of an earlier run
    test.part("old.mkv", 1_000_000, &data);
    start(packet, "a.mkv", 1_000_000, 200_000).await;
    // the new one has to bring something first
    for sent in [0, 100_000] {
        start(packet, "b.mkv", 1_000_000, sent).await;
        assert_eq!(names(), ["a.mkv", "b.mkv", "old.mkv"]);
    }
    for (name, size) in [("b.mkv", 1_000_000), ("c.mkv", 1_000_000), ("c.mkv", 2_000_000)] {
        start(packet, name, size, 300_000).await;
        assert_eq!(names(), [name, "old.mkv"]);
    }
    // two that take turns: it is the part of the one that sent last
    for name in ["d.mkv", "e.mkv", "f.mkv"] {
        start(packet, name, 1_000_000, 200_000).await;
        // what the other one sent before is not this one's
        assert_eq!(names().len(), if name == "d.mkv" { 2 } else { 3 });
        start(other, name, 1_000_000, 400_000).await;
        assert_eq!(names(), [name, "old.mkv"]);
    }
    // the user wants it anew: it may be another file by now
    disable(&test.app, other.0, other.1);
    enable(&test.app, other.0, other.1);
    start(other, "g.mkv", 1_000_000, 200_000).await;
    assert_eq!(names(), ["f.mkv", "g.mkv", "old.mkv"]);
}

/// The part is shorter than what XG goes back, so each transfer starts again.
#[tokio::test]
async fn a_short_part_that_does_not_grow() {
    let test = Test::new();
    let data = content(1_000_000);
    let packet = test.packet("a.mkv", data.len());
    for is_wanted in [true, true, true, false] {
        test.start(
            packet,
            "a.mkv",
            data.len(),
            bot(data[..300_000].to_vec(), false).await,
            0,
        );
        test.all_done().await;
        assert_eq!(test.is_wanted(packet), is_wanted);
    }
}

/// Waits until the part has so many bytes.
pub async fn has(test: &Test, name: &str, size: u64) {
    while fs::metadata(test.temp(name)).map_or(0, |part| part.len()) < size {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn who_stops_a_transfer() {
    let data = content(1000);
    // the user
    let test = Test::new();
    let packet = test.packet("a.mkv", 1000);
    test.start(packet, "a.mkv", 1000, bot(data[..600].to_vec(), true).await, 0);
    has(&test, "amkv.1000", 600).await;
    disable(&test.app, packet.0, packet.1);
    test.all_done().await;
    assert_eq!(test.parts(), 0);
    assert!(test.app.model.lock().unwrap().files.is_empty());
    assert!(!test.app.model.lock().unwrap().bot(BOT).packets[0].common.connected);
    // XG
    let test = Test::new();
    let packet = test.packet("a.mkv", 1000);
    test.start(packet, "a.mkv", 1000, bot(data[..600].to_vec(), true).await, 0);
    has(&test, "amkv.1000", 600).await;
    stop(&test.app).await;
    assert_eq!(fs::read(test.temp("amkv.1000")).unwrap(), &data[..600]);
    assert!(test.is_wanted(packet));
    assert!(test.records().is_empty());
}

#[tokio::test]
async fn places_for_downloads() {
    let test = Test::with(1, 0);
    let data = content(1000);
    let silent = bot(Vec::new(), true).await;
    let (one, two) = (test.packet("a.mkv", 1000), test.packet("b.mkv", 1000));
    test.start(one, "a.mkv", 1000, silent, 0);
    while count_running(&test.app.model.lock().unwrap()) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    test.start(two, "b.mkv", 1000, silent, 0);
    assert_eq!(test.app.downloads.running.lock().unwrap().waiting, [two.0]);
    disable(&test.app, one.0, one.1);
    test.all_done().await;
    assert!(test.app.downloads.running.lock().unwrap().waiting.is_empty());
    test.start(two, "b.mkv", 1000, bot(data.clone(), false).await, 0);
    test.all_done().await;
    assert_eq!(test.ready()["b.mkv"], data);
}

#[tokio::test]
async fn one_file_comes_from_one_bot() {
    let test = Test::new();
    let data = content(1000);
    let (one, two) = (test.packet("a.mkv", 1000), test.packet("[x] a.mkv", 1000));
    // both in the same moment, before the first is connected
    test.start(one, "a.mkv", 1000, bot(data.clone(), false).await, 0);
    test.start(two, "a.mkv", 1000, bot(vec![0; 1000], false).await, 0);
    test.all_done().await;
    assert_eq!(test.ready(), HashMap::from([("a.mkv".into(), data)]));
}

/// The bots announce the same file, and the first sends it under another name.
#[tokio::test]
async fn a_file_under_another_name_is_not_asked_of_the_next_bot() {
    let test = Test::new();
    let data = content(1000);
    let name = "Some.Show.S01E01.mkv";
    let (one, two) = (test.packet(name, 1000), test.packet("Some_Show_S01E01.mkv", 1010));
    let others = [
        test.packet(name, 2000),
        test.packet("Some.Show.S01E02.mkv", 1000),
        test.packet(name, 1000),
    ];
    // what this bot offered has another size
    test.app.model.lock().unwrap().bot_mut((0, 0, 4)).packets[0].real_size = 999;
    test.start(one, "sent-as-this.mkv", 1000, bot(data.clone(), false).await, 0);
    test.all_done().await;
    assert_eq!(test.ready(), HashMap::from([("sent-as-this.mkv".into(), data)]));
    assert!(!test.is_wanted(one) && !test.is_wanted(two));
    assert!(others.into_iter().all(|other| test.is_wanted(other)));
    let records = test.records();
    assert!(records.len() == 1 && records[0].completed);
}

#[tokio::test]
async fn the_speed_limit() {
    let test = Test::with(0, 1_000_000);
    let data = content(500_000);
    let packet = test.packet("a.mkv", data.len());
    let started = std::time::Instant::now();
    test.start(packet, "a.mkv", data.len(), bot(data, false).await, 0);
    test.all_done().await;
    let seconds = started.elapsed().as_secs_f64();
    assert!((0.45..1.5).contains(&seconds), "{seconds}");
}

/// A whole file whose part is gone, as it can be after hours of waiting for space.
#[tokio::test]
async fn a_finished_file_that_is_lost() {
    // one that the user removes is told also when it is of an earlier run
    for (is_new, by_user) in [(true, false), (false, false), (false, true)] {
        let test = Test::new();
        let packet = test.packet("a.mkv", 1000);
        let part = test.part("a.mkv", 1000, &content(1000));
        let file = test.app.model.lock().unwrap().files[0].common.guid;
        let moving = test.app.downloads.moving.lock().await;
        finish(&test.app, file, is_new.then_some(packet), None);
        // the move begins, and waits
        tokio::task::yield_now().await;
        if by_user {
            remove(&test.app, file).await;
        } else {
            fs::remove_file(part).unwrap();
        }
        drop(moving);
        test.all_done().await;
        assert!(test.app.model.lock().unwrap().files.is_empty());
        let records = test.records();
        assert_eq!(records.len(), usize::from(is_new || by_user));
        for record in records {
            assert_eq!((record.completed, record.name.as_deref()), (false, Some("a.mkv")));
            assert_eq!(record.message.as_deref(), Some(NOT_MOVED));
        }
    }
}

/// System › Status says that XG is paused.
#[tokio::test]
async fn the_health_without_space() {
    let test = Test::new();
    let app = &test.app;
    let policy = crate::policy::Policy::new(&app.settings.lock().unwrap(), &Default::default());
    let said = || {
        let problems = crate::health::check(app, &policy, &|_| None);
        let last = problems.into_iter().next_back().unwrap();
        (last.source, last.message)
    };
    assert_ne!(said().0, "FreeSpaceCheck");
    app.model.lock().unwrap().space.minimum = 200 * space::MB;
    space::check(&mut app.model.lock().unwrap(), space::tests::disks(&[(150, 9999)]), 0);
    let message = "Downloads paused: less than 200 MB free on /tmp/";
    assert_eq!(said(), ("FreeSpaceCheck", message.into()));
}

/// XG was killed: what the store and the folders have then, and what the next start makes of it.
#[tokio::test]
async fn starts_after_any_stop() {
    let data = content(1000);
    let ready = HashMap::from([("a.mkv".to_string(), data.clone())]);
    let with = |stage: &dyn Fn(&Test, &Path)| {
        let test = Test::new();
        let part = test.part("a.mkv", 1000, &data);
        // the store is some seconds behind
        test.app.model.lock().unwrap().files[0].current_size = 10;
        stage(&test, &part);
        test
    };
    let complete = |test: &Test| test.app.model.lock().unwrap().files[0].current_size = 1000;
    let copy = |test: &Test| test.folder.join("dl/.amkv.1000.part");
    for (what, test) in [
        ("complete", with(&|_, _| {})),
        (
            "half copied to another disk",
            with(&|test, _| fs::write(copy(test), &data[..500]).unwrap()),
        ),
        (
            "copied",
            with(&|test, part| {
                complete(test);
                fs::rename(part, copy(test)).unwrap();
            }),
        ),
        (
            "moved",
            with(&|test, part| {
                complete(test);
                fs::rename(part, test.folder.join("dl/a.mkv")).unwrap();
            }),
        ),
    ] {
        let packet = test.packet("a.mkv", 1000);
        start(&test.app);
        test.all_done().await;
        assert!(test.ready() == ready, "{what}");
        assert_eq!(test.parts(), 0, "{what}");
        assert!(!test.is_wanted(packet), "{what}");
        assert!(test.app.model.lock().unwrap().files.is_empty(), "{what}");
        let records = test.records();
        assert!(records.len() == 1 && records[0].completed, "{what}");
    }
}

#[tokio::test]
async fn starts_with_unfinished_parts() {
    let test = Test::new();
    let data = content(1000);
    let half = test.part("half.mkv", 1000, &data[..500]);
    let missing = test.part("missing.mkv", 1000, &data[..500]);
    fs::remove_file(missing).unwrap();
    let longer = test.part("longer.mkv", 500, &data);
    fs::write(test.temp("mine"), "mine").unwrap();
    test.app.model.lock().unwrap().files[0].current_size = 900;
    start(&test.app);
    test.all_done().await;
    let model = test.app.model.lock().unwrap();
    let files: Vec<_> = model
        .files
        .iter()
        .map(|file| (file.common.name(), file.current_size))
        .collect();
    assert_eq!(files, [("half.mkv", 500)]);
    assert!(half.exists() && !longer.exists() && test.temp("mine").exists());
}

#[tokio::test]
async fn nothing_goes_into_the_folders_of_xg() {
    for (setting, below, is_wrong) in [
        ("TempPath", "", true),
        ("ReadyPath", "networks/", true),
        ("ReadyPath", "dl/", false),
        // beside the folders of the backups
        ("BackupFolder", "", false),
    ] {
        let mut test = Test::new();
        let data = content(1000);
        let part = test.part("a.mkv", 1000, &data);
        // more than the file: it would be deleted
        let longer = test.part("longer.mkv", 500, &data);
        let packet = test.packet("new.mkv", data.len());
        let folder = format!("{}/", test.folder.display());
        fs::create_dir(test.folder.join("networks")).unwrap();
        let mut settings = Settings::load(&folder);
        settings.set("TempPath", format!("{folder}tmp/"));
        settings.set("ReadyPath", format!("{folder}dl/"));
        settings.set(setting, format!("{folder}{below}"));
        for part in [&part, &longer] {
            let _ = fs::copy(part, test.folder.join(part.file_name().unwrap()));
        }
        let model = std::mem::take(&mut *test.app.model.lock().unwrap());
        test.app = Arc::new(App::new(settings, None, model));
        let before = fs::read_dir(&test.folder).unwrap().count();

        start(&test.app);
        test.start(packet, "new.mkv", data.len(), bot(data.clone(), false).await, 0);
        test.all_done().await;
        let model = test.app.model.lock().unwrap();
        assert_eq!(model.space.is_paused(), is_wrong, "{setting} {below}");
        assert_eq!(test.app.downloads.wrong_folder.is_some(), is_wrong);
        assert_eq!(model.files.len(), if is_wrong { 2 } else { 0 });
        assert_eq!((part.exists(), longer.exists()), (is_wrong, is_wrong));
        assert_eq!(test.ready().len(), if is_wrong { 0 } else { 2 });
        assert_eq!(fs::read_dir(&test.folder).unwrap().count(), before);
        assert_eq!(fs::read_dir(test.folder.join("networks")).unwrap().count(), 0);
    }
}

/// The folder is a file here, because root may write everywhere.
#[tokio::test]
async fn a_move_that_fails_loses_nothing() {
    let test = Test::new();
    let data = content(1000);
    let folder = test.folder.join("dl");
    fs::remove_dir(&folder).unwrap();
    fs::write(&folder, "").unwrap();
    let packet = test.packet("a.mkv", 1000);
    test.start(packet, "a.mkv", 1000, bot(data.clone(), false).await, 0);
    test.all_done().await;
    assert_eq!(fs::read(test.temp("amkv.1000")).unwrap(), data);
    let records = test.records();
    assert_eq!((records.len(), records[0].completed), (1, false));
    let why = "XG could not move the finished file into its download folder";
    assert_eq!(records[0].message.as_deref(), Some(why));
    // the next start
    fs::remove_file(&folder).unwrap();
    start(&test.app);
    test.all_done().await;
    assert_eq!(test.ready()["a.mkv"], data);
    assert_eq!(test.records().len(), 2);
}

#[tokio::test]
async fn a_file_that_came_after_its_bot_gave_it_up_has_not_failed() {
    // killed before the store knew; when a packet still wants the file the failure is an older one
    for wanted in [false, true] {
        let test = Test::new();
        let packet = test.packet("a.mkv", 1000);
        let given_up = Download {
            name: Some("a.mkv".into()),
            size: 1000,
            message: Some("gone".into()),
            finished: NetDate::ago(0),
            ..Download::default()
        };
        let of_a_job = Download {
            nzo_id: Some("XG_1".into()),
            ..given_up.clone()
        };
        {
            let mut model = test.app.model.lock().unwrap();
            let (at, _) = model.packet(packet.0, packet.1).unwrap();
            model.packet_mut(at).common.enable(wanted);
            model.ended.extend([given_up, of_a_job]);
        }
        assert_eq!(test.records().len(), 2);
        test.part("a.mkv", 1000, &content(1000));
        start(&test.app);
        test.all_done().await;
        let records = test.records();
        assert_eq!(records.len(), if wanted { 3 } else { 2 });
        assert!(records.last().unwrap().completed);
    }
}

/// /dev/shm is another file system than the folder of the tests, on most computers.
#[test]
fn to_another_disk() {
    let other = Path::new("/dev/shm").join(format!("xg-{}", Uuid::new_v4()));
    if fs::create_dir(&other).is_err() {
        return;
    }
    let from = std::env::temp_dir().join(format!("xg-{}", Uuid::new_v4()));
    let data = content(3_000_000);
    fs::write(&from, &data).unwrap();
    fs::write(other.join("a.mkv"), "mine").unwrap();
    // XG stops: the part is whole
    let stopping = AtomicBool::new(true);
    if finish::move_part(&from, data.len() as u64, &other, "a.mkv", 0, &stopping).is_err() {
        assert!(fs::read(&from).unwrap() == data);
        assert_eq!(fs::read_dir(&other).unwrap().count(), 1);
        stopping.store(false, Ordering::Relaxed);
        let path = finish::move_part(&from, data.len() as u64, &other, "a.mkv", 0, &stopping).unwrap();
        assert_eq!(path, Moved::To(other.join("a_(1).mkv")));
    }
    assert!(!from.exists());
    assert!(fs::read(other.join("a_(1).mkv")).unwrap() == data);
    assert_eq!(fs::read_dir(&other).unwrap().count(), 2);
    fs::remove_dir_all(other).unwrap();
}

/// Which packets a finished file is.
#[test]
fn packets_that_are_the_file() {
    let is = |name: &str, size, real: Option<(&str, i64)>, file: &str, file_size: i64| {
        let mut packet = a_packet(name);
        packet.size = size;
        if let Some((name, size)) = real {
            (packet.real_name, packet.real_size) = (Some(name.into()), size);
        }
        is_file(&packet, &File::new(file, "", file_size))
    };
    const MB: i64 = 1 << 20;
    let real = "Some.Show.S01E01.mkv";
    assert!(is("other", 5, Some((real, 10)), real, 10));
    assert!(is("Some_Show_S01E01.mkv", 10, None, real, 10));
    assert!(is(real, 350 * MB, None, real, 350 * MB + 1000));
    assert!(!is(real, 400 * MB, None, real, 350 * MB));
    // its bot offered another file under this name
    assert!(!is(real, 350 * MB, Some((real, 9)), real, 350 * MB + 1000));
    // too few letters to tell them apart
    assert!(!is("進撃の巨人 - 01.mkv", 100, None, "進撃の巨人 - 01.mkv", 101));
    assert!(is(
        "x",
        1,
        Some(("進撃の巨人 - 01.mkv", 101)),
        "進撃の巨人 - 01.mkv",
        101
    ));
    assert!(!is("ワンピース - 01.mkv", 101, None, "進撃の巨人 - 01.mkv", 101));
}

#[test]
fn a_folder_with_dots_in_its_path() {
    for (path, is) in [
        ("/x/../data/./dl/", "/data/dl/"),
        ("/../dl", "/dl"),
        ("../dl", "../dl"),
        ("", ""),
    ] {
        assert_eq!(full(path).to_str(), Some(is));
    }
}

/// The bot makes another offer before the first one is connected.
#[tokio::test]
async fn a_file_under_another_name_than_the_last_offer_comes_once() {
    let test = Test::new();
    let data = content(1000);
    let packet = test.packet("listed.mkv", 1000);
    test.start(packet, "Quite.Different.mkv", 1000, bot(data.clone(), false).await, 0);
    {
        let mut model = test.app.model.lock().unwrap();
        let packet = &mut model.bot_mut(BOT).packets[0];
        (packet.real_name, packet.real_size) = (Some("Other.Thing.mkv".into()), 7);
    }
    test.all_done().await;
    assert_eq!(test.ready(), HashMap::from([("Quite.Different.mkv".into(), data)]));
    assert!(!test.is_wanted(packet));
    assert_eq!(test.records().len(), 1);
}

/// The bot changes its list while it sends: the file still comes, or its part stays.
#[tokio::test]
async fn a_packet_that_becomes_another_file_during_its_transfer() {
    let data = content(1000);
    // whether the rest comes, and whether the user wants the new file
    for (comes, again) in [(true, false), (true, true), (false, false)] {
        let test = Test::new();
        let packet = test.packet("a.mkv", 1000);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        test.start(packet, "a.mkv", 1000, address, 0);
        let (mut stream, _) = listener.accept().await.unwrap();
        stream.write_all(&data[..600]).await.unwrap();
        has(&test, "amkv.1000", 600).await;
        {
            let mut model = test.app.model.lock().unwrap();
            let packet = &mut model.bot_mut(BOT).packets[0];
            (packet.real_name, packet.real_size) = (Some("a.mkv".into()), 1000);
            packet.common.name = Some("b.mkv".into());
            packet.common.enable(again);
        }
        let record = Download {
            name: Some("a.mkv".into()),
            message: Some("gone".into()),
            finished: NetDate::ago(0),
            ..Download::default()
        };
        act(&test.app, [Event::Disabled(packet.1, Some(record.into()))]);
        // as XG would find it after a kill
        let stored = || {
            test.app.save_store().unwrap();
            let store = test.app.store.lock().unwrap();
            let (rows, _) = store
                .as_ref()
                .unwrap()
                .downloads(NetDate::NEVER, "", &[], false, 0, 9)
                .unwrap();
            rows.into_iter().map(|(_, row)| row).collect::<Vec<_>>()
        };
        assert_eq!(stored().len(), 1);
        assert!(!stored()[0].completed);
        if comes {
            stream.write_all(&data[600..]).await.unwrap();
        }
        drop(stream);
        test.all_done().await;
        let records = stored();
        assert_eq!(records.len(), 1);
        assert_eq!((records[0].completed, records[0].message.is_none()), (comes, comes));
        if comes {
            assert_eq!(test.ready(), HashMap::from([("a.mkv".into(), data.clone())]));
        } else {
            assert_eq!(fs::read(test.temp("amkv.1000")).unwrap(), &data[..600]);
        }
        assert_eq!(test.is_wanted(packet), again);
        assert_eq!(test.app.model.lock().unwrap().bot(BOT).packets[0].title(), "b.mkv");
        let every = Filter {
            offline: true,
            ..Filter::default()
        };
        let by_name = (Sort::Name, false);
        let found = search_typed(&test.app, "b", &every, by_name, (0, 9)).await;
        assert_eq!(found.unwrap().0, 1);
    }
}

/// The longest list of packets that XG reads, while it does something else.
#[tokio::test]
async fn a_long_list_lets_the_rest_go_on() {
    let test = Test::new();
    let mut list = String::new();
    for id in 1.. {
        if list.len() as u64 > MAX_LIST {
            break;
        }
        list += &format!("#{id} 1x [1M] {id}\n");
    }
    let size = list.len() as u64;
    let address = bot(list.into_bytes(), false).await;
    let longest = Arc::new(Mutex::new(Duration::ZERO));
    let other = longest.clone();
    let others = tokio::spawn(async move {
        loop {
            let asked = std::time::Instant::now();
            tokio::time::sleep(Duration::from_millis(1)).await;
            let mut longest = other.lock().unwrap();
            *longest = asked.elapsed().max(*longest);
        }
    });
    let began = std::time::Instant::now();
    read_list(&test.app, test.channel(), "bot", address, size, &ListEnd::default())
        .await
        .unwrap();
    others.abort();
    let (took, longest) = (began.elapsed(), *longest.lock().unwrap());
    println!("read in {took:?}, the longest wait {longest:?}");
    assert!(took < Duration::from_secs(60) && longest < Duration::from_secs(2));
    let model = test.app.model.lock().unwrap();
    assert_eq!(model.bot((0, 0, 0)).packets.len(), 100_000);
}

/// Bots that send nothing: the others wait for them.
#[tokio::test]
async fn four_lists_at_once() {
    let test = Test::new();
    let (server, channel) = test.channel();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let list = |nick: usize| Event::List {
        server,
        channel,
        nick: format!("bot{nick}"),
        address,
        size: 100,
        end: ListEnd::default(),
    };
    act(&test.app, (0..6).map(list));
    let mut open = Vec::new();
    while let Ok(stream) = timeout(Duration::from_millis(500), listener.accept()).await {
        open.push(stream.unwrap());
    }
    assert_eq!(open.len(), MAX_LISTS);
    // two of them end
    open.drain(..2);
    for _ in 0..2 {
        open.push(timeout(TIMEOUT, listener.accept()).await.unwrap().unwrap());
    }
    drop(open);
}

/// A line now and then is not enough.
#[tokio::test(start_paused = true)]
async fn a_list_ends_in_time() {
    let test = Test::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        for id in 1..100 {
            let _ = stream.write_all(format!("#{id} 1x [1M] {id}\n").as_bytes()).await;
            tokio::time::sleep(TIMEOUT / 2).await;
        }
    });
    let began = Instant::now();
    let is_read = ListEnd::default();
    let read = read_list(&test.app, test.channel(), "bot", address, 100_000, &is_read).await;
    assert_eq!(is_read.get(), Some(&true));
    assert_eq!(read.unwrap_err().kind(), io::ErrorKind::TimedOut);
    assert!(began.elapsed() < LIST_TIME + Duration::from_secs(1));
    // what came is kept
    assert!(test.app.model.lock().unwrap().bot((0, 0, 0)).packets.len() > 5);
}

/// Eight bots send a line now and then, or 7 KB a second. The next one's list comes nevertheless.
#[tokio::test(start_paused = true)]
async fn slow_lists_give_their_place() {
    for (lines, longest) in [(1, 40), (10_000, 80)] {
        let test = Test::new();
        let (server, channel) = test.channel();
        let slow = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = slow.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = slow.accept().await {
                tokio::spawn(async move {
                    while stream.write_all(&b"a line\n".repeat(lines)).await.is_ok() {
                        tokio::time::sleep(Duration::from_secs(9)).await;
                    }
                });
            }
        });
        let list = |nick: &str, address| Event::List {
            server,
            channel,
            nick: nick.into(),
            address,
            size: MAX_LIST,
            end: ListEnd::default(),
        };
        act(&test.app, (0..8).map(|nick| list(&format!("slow{nick}"), address)));
        let good = bot(b"#1 1x [1M] a.mkv\n".to_vec(), false).await;
        act(&test.app, [list("good", good)]);
        let began = Instant::now();
        while test.app.model.lock().unwrap().servers[0].channels[0].bots.is_empty() {
            assert!(began.elapsed() < Duration::from_secs(longest), "{lines}");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

/// The scheduler removes bots that are away for long, and those after them move up.
#[tokio::test]
async fn bots_that_go_during_a_transfer() {
    for gone in [0, 1] {
        let test = Test::with(0, 100_000);
        let data = content(150_000);
        test.packet("other.mkv", 5);
        let packet = test.packet("a.mkv", data.len());
        test.packet("next.mkv", 5);
        test.start(packet, "a.mkv", data.len(), bot(data.clone(), false).await, 0);
        has(&test, "amkv.150000", 50_000).await;
        let bots = |change: &dyn Fn(&mut Vec<Bot>)| {
            change(&mut test.app.model.lock().unwrap().servers[0].channels[0].bots);
        };
        bots(&|bots| drop(bots.remove(gone)));
        test.all_done().await;
        assert!(test.ready()["a.mkv"] == data);
        assert!(test.records()[0].completed);
        assert_eq!(test.app.received.load(Ordering::Relaxed), 150_000);
        bots(&|bots| {
            for bot in bots.iter() {
                assert_eq!((bot.state, bot.speed), (BotState::Idle, 0));
                // only the packet that came is no longer wanted
                assert_eq!(bot.packets[0].common.enabled, bot.packets[0].common.name() != "a.mkv");
            }
        });
    }
}

/// A network goes and its bot sends to the end. A channel, or a packet that the user stops, takes the part along.
#[tokio::test]
async fn what_the_user_removes_during_a_transfer() {
    for (removed, records, files) in [("server", 1, 1), ("channel", 1, 0), ("packet", 0, 0), ("nothing", 1, 1)] {
        let test = Test::new();
        let data = content(100_000);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        // another one before it: what is behind moves up
        let first = crate::irc::add_server(&test.app, "first.lab.test", 6667, Default::default(), &[]).unwrap();
        test.app.model.lock().unwrap().servers.reverse();
        let mut orders = test.app.irc.orders(first);
        while orders.try_recv().is_ok() {}
        let (server, channel) = {
            let model = test.app.model.lock().unwrap();
            (model.servers[1].common.guid, model.servers[1].channels[0].common.guid)
        };
        let packet = test.packet_of(1, "a.mkv", data.len());
        test.start(packet, "a.mkv", data.len(), address, 0);
        let (mut stream, _) = listener.accept().await.unwrap();
        stream.write_all(&data[..50_000]).await.unwrap();
        has(&test, "amkv.100000", 50_000).await;

        crate::irc::remove_server(&test.app, first);
        match removed {
            "server" => crate::irc::remove_server(&test.app, server),
            "channel" => crate::irc::remove_channel(&test.app, channel),
            "packet" => cancel(&test.app, packet.0, packet.1),
            _ => {}
        }
        let _ = stream.write_all(&data[50_000..]).await;
        drop(stream);
        test.all_done().await;
        let found = test.records();
        // the failure that was noted at once is taken back when the store writes
        let failed = &test.app.model.lock().unwrap().not_failed;
        let left = found
            .iter()
            .filter(|record| !failed.iter().any(|not| not.message == record.message));
        assert_eq!((left.count(), test.ready().len()), (records, files), "{removed}");
        assert_eq!(test.parts(), 0, "{removed}");
        if let Some(record) = found.last() {
            let bot = (record.bot.as_deref(), record.network.as_deref(), record.completed);
            assert_eq!(bot, (Some("bot0"), Some("irc.lab.test"), files == 1), "{removed}");
        }
    }
}

/// The file is there and in the history, although the list of files no longer has it.
#[tokio::test]
async fn the_user_removes_a_file_that_moves() {
    for (is_moved, has_job) in [(true, false), (false, false), (true, true), (false, true)] {
        let test = Test::new();
        let data = content(1000);
        let packet = test.packet("a.mkv", 1000);
        if has_job {
            let mut model = test.app.model.lock().unwrap();
            model.add_job(packet.1, "", "tv", 0, None).unwrap();
        }
        let moving = test.app.downloads.moving.lock().await;
        test.start(packet, "a.mkv", 1000, bot(data, false).await, 0);
        let file = loop {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let model = test.app.model.lock().unwrap();
            let file = model
                .files
                .iter()
                .find(|file| file.current_size == 1000 && file.packet.is_none());
            if let Some(file) = file {
                break file.common.guid;
            }
        };
        if is_moved {
            let mut model = test.app.model.lock().unwrap();
            let f = model.file(file).unwrap();
            model.remove(Key::File(f));
        } else {
            // an older one, which is not the file that was removed
            fs::write(test.folder.join("dl/a.mkv"), content(1000)).unwrap();
            let part = fs::read_dir(test.folder.join("tmp")).unwrap().next().unwrap().unwrap();
            remove(&test.app, file).await;
            // the packet was started again at once
            fs::write(part.path(), "new").unwrap();
        }
        drop(moving);
        test.all_done().await;
        let records = test.records();
        assert_eq!((records.len(), records[0].completed), (1, is_moved));
        assert_eq!(test.parts(), usize::from(!is_moved));
        assert_eq!(records[0].nzo_id.is_some(), has_job);
        assert!(
            test.app.model.lock().unwrap().job_of(packet.1).is_none(),
            "it has ended"
        );
        assert_eq!(test.ready().len(), 1);
        assert_eq!(test.app.model.lock().unwrap().files.len(), 0);
    }
}

#[tokio::test]
async fn settings_count_at_once() {
    let test = Test::new();
    let mut orders = test.app.irc.orders(test.channel().0);
    let mut settings = Settings::load(&format!("{}/", test.folder.display()));
    for (name, value) in [
        ("MaxDownloads", "2"),
        ("MaxDownloadSpeedInKB", "3"),
        ("MinimumFreeSpace", "150"),
        ("TempPath", "/elsewhere/"),
        ("IrcNick", "other"),
    ] {
        settings.set(name, value);
    }
    test.app.settings_changed(&settings);
    let options = test.app.downloads.options();
    assert_eq!((options.max_downloads, options.bytes_per_second), (2, 3000));
    assert_eq!(test.app.model.lock().unwrap().space.minimum, options.minimum_free);
    assert_eq!(options.minimum_free, 150 << 20);
    // the parts are in the old one until the next start
    assert_eq!(options.temp, test.folder.join("tmp"));
    let Ok(Order::Identity(identity)) = orders.try_recv() else {
        panic!("not told")
    };
    assert_eq!(identity.nick, "other");
}
