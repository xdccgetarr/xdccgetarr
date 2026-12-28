//! The ports and addresses, and strangers at the open port.

use std::fs;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpSocket;
use tokio::sync::mpsc::UnboundedReceiver;
use uuid::Uuid;

use super::*;
use crate::downloads::tests::{Test, bot, content};
use crate::downloads::{Event, act};
use crate::model::{BotId, NetDate};
use crate::store::Download;

const ADDRESS: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 7);

/// One that no other test gets: the system gives those from 32768 on to anybody who connects.
fn free_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(21000);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A command that another test starts has XG's sockets too, for the moment until it runs.
async fn soon<T, F: Future<Output = Option<T>>>(mut is_so: impl FnMut() -> F) -> T {
    let wait = async {
        loop {
            if let Some(so) = is_so().await {
                return so;
            }
            sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(Duration::from_secs(5), wait).await.expect("not soon")
}

fn settings(ports: &[(u16, u16)]) -> PassiveDcc {
    PassiveDcc {
        ports: ports.into(),
        ports_file: None,
        address: Some(ADDRESS),
        address_url: None,
        shown: Default::default(),
    }
}

fn test_with(settings: PassiveDcc) -> (Test, UnboundedReceiver<Order>) {
    let mut test = Test::new();
    let orders = test.app.irc.orders(test.channel().0);
    Arc::get_mut(&mut test.app).unwrap().downloads.passive = Passive::new(settings);
    test.app.model.lock().unwrap().passive_dcc = true;
    (test, orders)
}

/// The bot is at 127.0.0.1.
fn offer(test: &Test, (bot, packet): (BotId, Uuid), size: usize) {
    let start = Start {
        bot,
        packet,
        name: "a b.mkv".into(),
        size: size as u64,
        address: "127.0.0.1:0".parse().unwrap(),
        position: 0,
        resume: false,
        passive: Some(Token {
            token: "77".into(),
            name: "\"a b.mkv\"".into(),
        }),
    };
    act(&test.app, [Event::Start(start)]);
}

async fn answer(orders: &mut UnboundedReceiver<Order>) -> String {
    loop {
        if let Order::Answer(line) = orders.recv().await.unwrap() {
            return line;
        }
    }
}

async fn connect_from(address: &str, port: u16) -> io::Result<TcpStream> {
    let socket = TcpSocket::new_v4()?;
    socket.bind(SocketAddr::new(address.parse().unwrap(), 0))?;
    socket.connect(([127, 0, 0, 1], port).into()).await
}

#[tokio::test]
async fn only_the_bot_gets_in() {
    let port = free_port();
    let (test, mut orders) = test_with(settings(&[(port, 61234)]));
    let data = content(300_000);
    let packet = test.packet("a b.mkv", data.len());
    offer(&test, packet, data.len());
    let expected = "PRIVMSG bot0 :\x01DCC SEND \"a b.mkv\" 3405803783 61234 300000 77\x01";
    assert_eq!(answer(&mut orders).await, expected);

    // the first of them sends as much as the bot would
    let mut strangers = Vec::new();
    for _ in 0..200 {
        let mut stranger = connect_from("127.0.0.2", port).await.unwrap();
        let _ = stranger.try_write(&vec![1; data.len()]);
        strangers.push(tokio::spawn(async move { stranger.read(&mut [0; 9]).await }));
    }
    for stranger in strangers {
        assert!(matches!(stranger.await.unwrap(), Ok(0) | Err(_)), "it stays open");
    }

    let mut bot = connect_from("127.0.0.1", port).await.unwrap();
    bot.write_all(&data[..100_000]).await.unwrap();
    while test.app.model.lock().unwrap().files.is_empty() {
        sleep(Duration::from_millis(5)).await;
    }
    // the port is closed now, and no other transfer gets it
    for address in ["127.0.0.1", "127.0.0.2"] {
        let is_refused = |error: &io::Error| error.kind() == ErrorKind::ConnectionRefused;
        soon(|| async { connect_from(address, port).await.err().filter(is_refused) }).await;
    }
    assert!(test.app.downloads.passive.listen().await.is_none());
    bot.write_all(&data[100_000..]).await.unwrap();
    test.all_done().await;
    assert_eq!(test.ready().into_values().collect::<Vec<_>>(), [data]);
    soon(|| test.app.downloads.passive.listen()).await;
}

/// All ports are in use: the bot is asked again when a download ends.
#[tokio::test]
async fn no_port_is_free() {
    let port = free_port();
    let (test, mut orders) = test_with(settings(&[(port, port)]));
    let taken = test.app.downloads.passive.listen().await.unwrap();
    let packet = test.packet("a b.mkv", 10);
    offer(&test, packet, 10);
    let later = orders.recv().await.unwrap();
    assert!(matches!(later, Order::AskLater(..)));
    test.all_done().await;
    assert!(test.is_wanted(packet));
    let running = || test.app.downloads.running.lock().unwrap().transfers.len();
    assert_eq!(running(), 0);
    // what its bot gave up meanwhile is in the history once
    offer(&test, packet, 10);
    let record = Download {
        finished: NetDate::ago(0),
        ..Download::default()
    };
    super::super::act(&test.app, [Event::Disabled(packet.1, Some(record.into()))]);
    test.all_done().await;
    assert_eq!((running(), test.records().len()), (0, 1));
    while orders.try_recv().is_ok() {}
    drop(taken);
    // as in soon()
    loop {
        offer(&test, packet, 10);
        if let Some(Order::Answer(_)) = orders.recv().await {
            break;
        }
    }
    assert_eq!(running(), 1);
}

/// Bots that never connect keep no place from the others.
#[tokio::test]
async fn silent_bots_and_the_limit() {
    let ports: Vec<_> = (0..5).map(|_| free_port()).map(|port| (port, port)).collect();
    let (test, mut orders) = test_with(settings(&ports));
    test.set(|options| options.max_downloads = 5);
    for n in 0..5 {
        offer(&test, test.packet(&format!("{n}.mkv"), 10 + n), 10 + n);
        answer(&mut orders).await;
    }
    let data = content(1000);
    let packet = test.packet("normal.mkv", data.len());
    test.start(packet, "normal.mkv", data.len(), bot(data.clone(), false).await, 0);
    let there = async {
        while test.ready().get("normal.mkv") != Some(&data) {
            sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(Duration::from_secs(10), there)
        .await
        .expect("it waits for them");
}

#[tokio::test(start_paused = true)]
async fn the_bot_does_not_come() {
    let port = free_port();
    let (test, mut orders) = test_with(settings(&[(port, port)]));
    let packet = test.packet("a b.mkv", 10);
    test.app.model.lock().unwrap().bot_mut((0, 0, 0)).passive_dcc_time = NetDate::now();
    let started = Instant::now();
    offer(&test, packet, 10);
    answer(&mut orders).await;
    test.all_done().await;
    assert_eq!(started.elapsed().as_secs(), 90);
    let mut model = test.app.model.lock().unwrap();
    assert!(model.bot((0, 0, 0)).has_network_problems && model.files.is_empty());
    let record = crate::downloads::take_off(&mut model, packet.0, packet.1, false);
    let record = record.flatten().unwrap();
    let why = "The bot did not connect to XG's passive DCC port (check that the passive DCC ports are forwarded to XG)";
    assert_eq!(record.message.as_deref(), Some(why));
    assert_eq!(test.app.downloads.passive.in_use.lock().unwrap().len(), 0);
}

/// What an address service at 127.0.0.1 answers to each request.
async fn service(answer: impl Into<String>) -> (String, Arc<Mutex<Vec<String>>>) {
    let answer = answer.into();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let kept = requests.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (answer, kept) = (answer.clone(), kept.clone());
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let length = stream.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..length]).into_owned();
                kept.lock().unwrap().push(request);
                let _ = stream.write_all(answer.as_bytes()).await;
                // the client ends it
                std::future::pending::<()>().await;
            });
        }
    });
    (url, requests)
}

fn ok(body: &str) -> String {
    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len())
}

#[tokio::test]
async fn the_address_service() {
    let (elsewhere, not_asked) = service(ok("203.0.113.8")).await;
    let long = " ".repeat(100) + "203.0.113.7";
    let headers = format!(
        "HTTP/1.1 200 OK\r\nX: {}\r\nContent-Length: 11\r\n\r\n203.0.113.7",
        "x".repeat(100_000)
    );
    for (answer, address) in [
        (ok("203.0.113.7\n"), Some(ADDRESS)),
        (ok("1234"), None),
        (ok("::1"), None),
        (ok("010.0.0.1"), None),
        (ok("<html>203.0.113.7</html>"), None),
        (ok(&long), None),
        (headers, None),
        ("nonsense\r\n\r\n".into(), None),
        ("HTTP/1.1 500 No\r\nContent-Length: 11\r\n\r\n203.0.113.7".into(), None),
        (
            format!("HTTP/1.1 302 Found\r\nLocation: {elsewhere}\r\nContent-Length: 0\r\n\r\n"),
            None,
        ),
    ] {
        let (url, requests) = service(answer.clone()).await;
        let (test, _) = test_with(PassiveDcc {
            address: None,
            address_url: Some(format!("{url}/my ip?a=\"b\"#c")),
            ..settings(&[(free_port(), 1)])
        });
        let (passive, certificates) = (&test.app.downloads.passive, &test.app.irc.certificates());
        // two at once: one request, and none after it
        let found = tokio::join!(passive.address(certificates), passive.address(certificates));
        assert_eq!(found, (address, address), "{answer:.200}");
        assert_eq!(passive.address(certificates).await, address);
        assert_eq!(passive.found_address(), address);
        let requests = std::mem::take(&mut *requests.lock().unwrap());
        assert_eq!(requests.len(), 1, "{answer:.200}");
        assert!(
            requests[0].starts_with("GET /my%20ip?a=%22b%22 HTTP/1.1\r\n"),
            "{requests:?}"
        );
        // nothing about XG
        assert_eq!(requests[0].lines().count(), 3, "{requests:?}");
        if address.is_none() {
            let packet = test.packet("a b.mkv", 10);
            offer(&test, packet, 10);
            test.all_done().await;
            assert!(!test.is_wanted(packet));
            let why = "XG could not answer the bot's passive DCC offer, its public address is unknown \
                       (set the Public Address in Settings › Downloads, or XG_PASSIVE_DCC_IP)";
            assert_eq!(test.records()[0].message.as_deref(), Some(why));
        }
    }
    assert!(not_asked.lock().unwrap().is_empty());
    // only one that the user chose can be in the user's network
    let (test, _) = test_with(settings(&[]));
    let certificates = &test.app.irc.certificates();
    assert!(ask(&elsewhere, certificates, false).await.is_err());
    assert!(not_asked.lock().unwrap().is_empty());
    assert_eq!(ask(&elsewhere, certificates, true).await.unwrap(), "203.0.113.8");
    // the log gets no part of an answer
    let (error, _) = service("HTTP/1.1 418 x\r\nContent-Length: 1\r\n\r\nx").await;
    assert_eq!(ask(&error, certificates, true).await.unwrap(), "");
}

#[tokio::test(start_paused = true)]
async fn an_address_service_that_does_not_answer() {
    let (url, _) = service("").await;
    let (test, _) = test_with(PassiveDcc {
        address: None,
        address_url: Some(url),
        ..settings(&[(1, 1)])
    });
    let started = Instant::now();
    assert_eq!(
        test.app.downloads.passive.address(&test.app.irc.certificates()).await,
        None
    );
    assert_eq!(started.elapsed(), PATIENCE);
}

#[tokio::test]
async fn the_ports_file() {
    let (test, _) = test_with(settings(&[]));
    let file = test.folder.join("ports");
    let read = || read_ports(file.to_str().unwrap().into());
    assert_eq!(read().await, []);
    fs::write(&file, "50000:61234, 50001\n").unwrap();
    assert_eq!(read().await, [(50000, 61234), (50001, 50001)]);
    fs::write(&file, "\u{feff}50000\r\n").unwrap();
    assert_eq!(read().await, [(50000, 50000)]);
    fs::write(&file, "root:secret:19000:0:99999:7:::\n").unwrap();
    assert_eq!(read().await, []);
    fs::remove_file(&file).unwrap();
    // a pipe that nobody writes to
    let pipe = std::process::Command::new("mkfifo").arg(&file).status().unwrap();
    assert!(pipe.success());
    assert_eq!(read().await, []);
    assert_eq!(read_ports("/dev/zero".into()).await, []);
}
