//! Passive DCC: the bot asks XG to listen, XG opens a port and says where, and the bot connects. A port is
//! open only until that bot is there, and nobody else gets in.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{Request, Uri, header};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream, lookup_host};
use tokio::task::spawn_blocking;
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tokio_rustls::rustls::pki_types::ServerName;

#[cfg(test)]
mod tests;

use super::Start;
use super::offer::is_allowed;
use super::transfer::End;
use crate::App;
use crate::environment::{self, PassiveDcc};
use crate::irc::Order;
use crate::log::{Level, log};
use crate::tls::Certificates;

/// How long the bot has to connect.
const ACCEPT: Duration = Duration::from_secs(90);
/// A known address is looked up again after a while; so is one that could not be found.
const KNOWN: Duration = Duration::from_secs(30 * 60);
const UNKNOWN: Duration = Duration::from_secs(60);
/// For one address service, and for the ports file.
const PATIENCE: Duration = Duration::from_secs(5);
const SERVICES: [&str; 3] = [
    "https://api.ipify.org",
    "https://checkip.amazonaws.com",
    "https://icanhazip.com",
];
/// More than an address, and more than any list of ports.
const MAX_ANSWER: usize = 64;
const MAX_PORTS_FILE: u64 = 4096;
/// Strangers at one port that the log names.
const MAX_NAMED: usize = 3;

/// What a bot needs to know its own offer again.
#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub token: String,
    /// the name as the bot said it, in quotes when it has blanks
    pub name: String,
}

pub struct Passive {
    settings: Mutex<Arc<PassiveDcc>>,
    /// as an address service said, and when one was asked last
    found: Mutex<(Option<Ipv4Addr>, Option<Instant>)>,
    asking: tokio::sync::Mutex<()>,
    in_use: Mutex<HashSet<u16>>,
}

/// A port that no other transfer uses meanwhile.
pub struct Port<'a> {
    passive: &'a Passive,
    listen: u16,
}

impl Drop for Port<'_> {
    fn drop(&mut self) {
        self.passive.in_use.lock().unwrap().remove(&self.listen);
    }
}

fn say(level: Level, message: &str) {
    log(level, "PassiveDcc", message);
}

impl Passive {
    pub fn new(settings: PassiveDcc) -> Passive {
        Passive {
            settings: Mutex::new(settings.into()),
            found: Mutex::default(),
            asking: tokio::sync::Mutex::default(),
            in_use: Mutex::default(),
        }
    }

    pub fn is_enabled(&self) -> bool {
        let settings = self.settings();
        !settings.ports.is_empty() || settings.ports_file.is_some()
    }

    fn settings(&self) -> Arc<PassiveDcc> {
        self.settings.lock().unwrap().clone()
    }

    /// What an address service said, if one was asked.
    pub fn found_address(&self) -> Option<Ipv4Addr> {
        self.found.lock().unwrap().0
    }

    /// The address that bots connect to, looked up when it is not known.
    async fn address(&self, certificates: &Arc<Certificates>) -> Option<Ipv4Addr> {
        let settings = self.settings();
        if settings.address.is_some() {
            return settings.address;
        }
        let known = || {
            let (address, asked) = *self.found.lock().unwrap();
            let lasts = if address.is_some() { KNOWN } else { UNKNOWN };
            (address, asked.is_some_and(|asked| asked.elapsed() < lasts))
        };
        // one at a time: the others get what it finds
        let _asking = self.asking.lock().await;
        if let (address, true) = known() {
            return address;
        }
        let own = settings.address_url.as_deref();
        let services = own.as_ref().map_or(&SERVICES[..], std::slice::from_ref);
        let mut found = None;
        for url in services {
            let answer = timeout(PATIENCE, ask(url, certificates, own.is_some()));
            let answer = answer.await.unwrap_or_else(|late| Err(late.into()));
            match answer.map(|text| text.trim().parse().ok()) {
                Ok(Some(address)) => {
                    found = Some(address);
                    break;
                }
                Ok(None) => say(
                    Level::Warn,
                    &format!("DetectAddress() {url} did not return an IPv4 address"),
                ),
                Err(error) => say(Level::Warn, &format!("DetectAddress() {url} failed: {error}")),
            }
        }
        let (address, asked) = &mut *self.found.lock().unwrap();
        *asked = Some(Instant::now());
        match found {
            Some(new) if *address != found => say(Level::Info, &format!("DetectAddress() public address is {new}")),
            None if address.is_none() => say(
                Level::Error,
                "DetectAddress() the public address is unknown, set the Public Address in Settings › Downloads \
                 (or XG_PASSIVE_DCC_IP) to receive passive DCC transfers",
            ),
            _ => {}
        }
        // the old one is better than none
        *address = found.or(*address);
        *address
    }

    /// Opens the first port that is free; None when there is none.
    async fn listen(&self) -> Option<(TcpListener, Port<'_>, u16)> {
        let settings = self.settings();
        let ports = match &settings.ports_file {
            Some(file) => read_ports(file.clone()).await,
            None => settings.ports.clone(),
        };
        for (listen, public) in ports {
            if !self.in_use.lock().unwrap().insert(listen) {
                continue;
            }
            let port = Port { passive: self, listen };
            match TcpListener::bind((Ipv4Addr::UNSPECIFIED, listen)).await {
                Ok(listener) => {
                    say(Level::Info, &format!("Reserve() listening on port {listen}"));
                    return Some((listener, port, public));
                }
                Err(error) => say(
                    Level::Warn,
                    &format!("Reserve() port {listen} is not available: {error}"),
                ),
            }
        }
        say(Level::Error, "Reserve() no passive DCC port is free");
        None
    }
}

/// Other settings, from the next offer on. The address is looked up anew.
pub fn change(app: &Arc<App>, settings: PassiveDcc) {
    let passive = &app.downloads.passive;
    *passive.settings.lock().unwrap() = settings.into();
    *passive.found.lock().unwrap() = Default::default();
    app.model.lock().unwrap().passive_dcc = passive.is_enabled();
    prepare(app);
}

/// Looks the address up before the first bot needs it.
pub fn prepare(app: &Arc<App>) {
    if app.downloads.passive.is_enabled() {
        let app = app.clone();
        tokio::spawn(async move { app.downloads.passive.address(&app.irc.certificates()).await });
    }
}

/// The ports file, which a VPN may write again at any time. What is in it is never logged: it can be any file.
async fn read_ports(file: String) -> Vec<(u16, u16)> {
    let path = file.clone();
    let reading = spawn_blocking(move || {
        let mut text = Vec::new();
        // a pipe that nobody writes to does not stop it
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        file.take(MAX_PORTS_FILE).read_to_end(&mut text)?;
        Ok::<_, io::Error>(text)
    });
    let text = match timeout(PATIENCE, reading).await {
        Ok(Ok(Ok(text))) => text,
        failed => {
            let error = match failed {
                Ok(Ok(Err(error))) => error.to_string(),
                _ => "it does not answer".into(),
            };
            let message = format!("Ports() can not read passive DCC ports from {file}: {error}");
            say(Level::Error, &message);
            return Vec::new();
        }
    };
    let text = String::from_utf8_lossy(&text);
    // some programs of Windows start a file with it
    environment::ports(text.trim_start_matches('\u{feff}')).unwrap_or_else(|_| {
        let message = format!(
            "Ports() {file} holds no passive DCC ports: it should hold ports like 50000, 50000-50004 or 50000:61234"
        );
        say(Level::Error, &message);
        Vec::new()
    })
}

type Failure = Box<dyn std::error::Error + Send + Sync>;

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// The URL with what may not be in one written as %20.
fn escaped(url: &str) -> String {
    let mut escaped = String::new();
    for byte in url.bytes() {
        match byte {
            b'!'..=b'~' if !b"\"<>\\^`{|}".contains(&byte) => escaped.push(byte as char),
            _ => escaped += &format!("%{byte:02X}"),
        }
    }
    escaped
}

/// What an address service answers. A redirect is not followed. Only a service that the user chose can be in
/// the user's own network.
async fn ask(url: &str, certificates: &Arc<Certificates>, may_be_local: bool) -> Result<String, Failure> {
    let url: Uri = escaped(url).parse()?;
    let name = url.host().ok_or("no host")?;
    let host = name.trim_matches(['[', ']']);
    let is_https = url.scheme_str() == Some("https");
    let port = url.port_u16().unwrap_or(if is_https { 443 } else { 80 });
    let mut addresses: Vec<_> = lookup_host((host, port)).await?.collect();
    addresses.retain(|address| may_be_local || is_allowed(address.ip().to_canonical(), false));
    // over IPv6 it would see the wrong address
    addresses.sort_by_key(|address| address.is_ipv6());
    if addresses.is_empty() {
        return Err("it has no address on the internet".into());
    }
    let stream = TcpStream::connect(&addresses[..]).await?;
    let stream: Box<dyn Stream> = if is_https {
        let connector = certificates.connector(host, stream.peer_addr()?.ip())?;
        Box::new(
            connector
                .connect(ServerName::try_from(host.to_string())?, stream)
                .await?,
        )
    } else {
        Box::new(stream)
    };
    let (mut sender, connection) = http1::Builder::new()
        .max_buf_size(16 * 1024)
        .handshake(TokioIo::new(stream))
        .await?;
    let request = Request::get(url.path_and_query().map_or("/", |path| path.as_str()))
        .header(header::HOST, url.authority().map_or(host, |server| server.as_str()))
        .body(String::new())?;
    let asking = async move {
        let answer = sender.send_request(request).await?;
        if !answer.status().is_success() {
            // no address either, and the log says no more of an answer
            return Ok(String::new());
        }
        let body = axum::body::to_bytes(axum::body::Body::new(answer.into_body()), MAX_ANSWER).await?;
        Ok::<_, Failure>(String::from_utf8_lossy(&body).into_owned())
    };
    // the connection ends when the answer is read
    tokio::join!(asking, connection).0
}

/// Opens a port, tells the bot, and waits until it connects.
pub async fn connect<'a>(app: &'a App, start: &Start, token: &Token) -> Result<(TcpStream, Port<'a>), End> {
    let passive = &app.downloads.passive;
    let Some(address) = passive.address(&app.irc.certificates()).await else {
        return Err(End::NoAddress);
    };
    let Some((listener, port, public)) = passive.listen().await else {
        return Err(End::NoPort);
    };
    let Token { token, name } = token;
    let nick = {
        let model = app.model.lock().unwrap();
        let bot = model.find_bot(start.bot).map(|at| model.bot(at));
        bot.map(|bot| bot.common.name().to_string())
    };
    let Some(nick) = nick else {
        return Err(End::Nothing("the bot is gone".into()));
    };
    let (address, size) = (u32::from(address), start.size);
    let line = format!("PRIVMSG {nick} :\x01DCC SEND {name} {address} {public} {size} {token}\x01");
    app.irc.order(start.bot.0, Order::Answer(line));
    match accept(&listener, start.address.ip()).await {
        Some(stream) => Ok((stream, port)),
        None => Err(End::Nothing(format!(
            "the bot did not connect to port {} (is the port forwarded to XG?)",
            port.listen
        ))),
    }
}

/// The connection of the bot; anybody else's is closed.
async fn accept(listener: &TcpListener, bot: IpAddr) -> Option<TcpStream> {
    let until = Instant::now() + ACCEPT;
    let mut strangers = 0;
    loop {
        match timeout_at(until, listener.accept()).await.ok()? {
            Ok((stream, from)) if from.ip().to_canonical() == bot => {
                log(Level::Info, "BotDownload", &format!("AcceptFromBot() {bot} connected"));
                return Some(stream);
            }
            Ok((_, from)) => {
                strangers += 1;
                if strangers <= MAX_NAMED {
                    let message = format!(
                        "AcceptFromBot() refusing a connection from {}, waiting for {bot}",
                        from.ip()
                    );
                    log(Level::Warn, "BotDownload", &message);
                }
            }
            // one that is gone already, or no more files can be open: the bot may still come
            Err(error) => {
                log(Level::Warn, "BotDownload", &format!("AcceptFromBot() {error}"));
                sleep(Duration::from_secs(1)).await;
            }
        }
    }
}
