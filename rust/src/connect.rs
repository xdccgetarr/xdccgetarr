//! Tells Discord and webhooks what happens: downloads and the health of XG. Each connection of the settings
//! says of what. One message at a time, none is sent twice.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::Request;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, HOST};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use http_body_util::Full;
use hyper::client::conn::http1;
use hyper::ext::ReasonPhrase;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::time::{Instant, timeout};
use tokio_rustls::rustls::pki_types::ServerName;
use url::{Host, Position, Url};
use uuid::Uuid;

use crate::log::{Level, log, set_secrets};
use crate::model::{Bot, Channel, NetDate, Packet, Server};
use crate::settings::Settings;
use crate::tls::Certificates;
use crate::web::json_text;

/// for a whole message, from the name of the host to the status of the answer
const PATIENCE: Duration = Duration::from_secs(10);
/// what waits to be sent
const QUEUE: usize = 500;
/// the same packet fails in more than one place of XG: it is told once
const SAME_FAILURE: Duration = Duration::from_secs(600);
/// all that is read of a server, also of answers before the real one; the body is never read
const MAX_ANSWER: usize = 64 * 1024;
/// what is said of the reason that a server gives, in characters
const MAX_REASON: usize = 100;

/// What a message is about. The name is that of Sonarr's webhooks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Test,
    Grab,
    Download,
    Failure,
    Health,
    HealthRestored,
}

#[derive(Clone, Debug)]
pub struct Event {
    pub kind: Kind,
    pub title: Option<String>,
    pub size: i64,
    pub bot: Option<String>,
    pub channel: Option<String>,
    pub network: Option<String>,
    /// where the finished file is
    pub path: Option<String>,
    /// why it failed, or what is wrong with XG
    pub message: Option<String>,
    /// of the health: `warning` or `error`
    pub level: Option<&'static str>,
    pub packet: Option<Uuid>,
    pub time: NetDate,
}

impl Event {
    pub fn new(kind: Kind, title: &str) -> Event {
        Event {
            kind,
            title: Some(title.into()),
            size: 0,
            bot: None,
            channel: None,
            network: None,
            path: None,
            message: None,
            level: None,
            packet: None,
            time: NetDate::now(),
        }
    }

    pub fn of_packet(kind: Kind, server: &Server, channel: &Channel, bot: &Bot, packet: &Packet) -> Event {
        let name = |name: &Option<Box<str>>| name.as_deref().map(String::from);
        let real = name(&packet.real_name).filter(|name| !name.is_empty());
        Event {
            title: real.or_else(|| name(&packet.common.name)),
            size: packet.best_size(),
            bot: name(&bot.common.name),
            channel: name(&channel.common.name),
            network: name(&server.common.name),
            packet: Some(packet.common.guid),
            ..Event::new(kind, "")
        }
    }

    /// Of its file, which is finished now.
    pub fn of_file(self, kind: Kind, title: &str, size: i64) -> Event {
        Event {
            kind,
            title: Some(title.into()),
            size,
            time: NetDate::now(),
            ..self
        }
    }
}

/// As xg.config has it.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct Connection {
    pub id: i32,
    pub name: String,
    /// `Discord` or `Webhook`
    pub implementation: String,
    pub on_grab: bool,
    pub on_download: bool,
    pub on_failure: bool,
    pub on_health_issue: bool,
    pub on_health_restored: bool,
    pub include_health_warnings: bool,
    pub fields: Map<String, Value>,
}

impl Connection {
    pub fn field(&self, name: &str) -> &str {
        self.fields.get(name).and_then(Value::as_str).unwrap_or_default()
    }

    fn wants(&self, event: &Event) -> bool {
        let serious = event.level != Some("warning") || self.include_health_warnings;
        match event.kind {
            Kind::Test => true,
            Kind::Grab => self.on_grab,
            Kind::Download => self.on_download,
            Kind::Failure => self.on_failure,
            Kind::Health => self.on_health_issue && serious,
            Kind::HealthRestored => self.on_health_restored && serious,
        }
    }

    /// Where it sends to.
    fn url(&self) -> &str {
        self.field(if self.implementation == "Discord" {
            "webHookUrl"
        } else {
            "url"
        })
    }

    /// What the log hides.
    fn secrets(&self) -> Vec<String> {
        let url = Url::parse(self.url()).ok();
        let path = url.as_ref().filter(|_| self.implementation == "Discord").map(Url::path);
        let query = url.as_ref().and_then(Url::query);
        let parts = [
            path.map(|path| path.trim_start_matches('/')),
            query,
            Some(self.field("password")),
        ];
        parts.into_iter().flatten().map(String::from).collect()
    }

    /// `text` without what gives access to the server: the path of the webhook, its query, the password. Also
    /// without a part of them, as a server may repeat only the token.
    fn redacted(&self, text: String) -> String {
        let mut secrets = vec![self.field("password").to_string(), self.login()];
        if let Ok(url) = Url::parse(self.url()) {
            let path = url.path().trim_matches('/');
            let query = url.query().unwrap_or_default();
            secrets.extend([path, path.rsplit('/').next().unwrap_or_default(), query].map(String::from));
            secrets.extend(query.split('&').filter_map(|part| Some(part.split_once('=')?.1.into())));
            secrets.extend(url.query_pairs().map(|(_, value)| value.into_owned()));
        }
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        // a shorter one would hide ordinary words
        let secrets = secrets.iter().filter(|secret| secret.len() >= 4);
        secrets.fold(text, |text, secret| text.replace(secret, "[redacted]"))
    }

    /// The user name and the password as a header has them, empty for neither.
    fn login(&self) -> String {
        match (self.field("username"), self.field("password")) {
            _ if self.implementation == "Discord" => String::new(),
            ("", "") => String::new(),
            (user, password) => BASE64_STANDARD.encode(format!("{user}:{password}")),
        }
    }
}

/// None for what is no http(s) URL with a host.
pub fn http_url(text: &str) -> Option<Url> {
    let (scheme, _) = text.trim().split_once("://")?;
    let is_http = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
    Url::parse(text).ok().filter(|_| is_http)
}

/// What the messages say of XG, and how it connects.
#[derive(Clone)]
struct Context {
    instance: String,
    /// the address of XG for its user, empty when it is not set
    application_url: String,
    certificates: Arc<Certificates>,
}

impl Context {
    fn new(settings: &Settings) -> Context {
        let application_url = crate::change::application_url(settings.text("ApplicationUrl"));
        Context {
            instance: settings.text("InstanceName").into(),
            application_url: application_url.unwrap_or_default(),
            certificates: Certificates::new(settings),
        }
    }

    /// The page of XG that a message is about.
    fn link(&self, kind: Kind) -> Option<String> {
        let url = http_url(&self.application_url)?;
        let page = match kind {
            Kind::Grab => "/activity/queue",
            Kind::Download | Kind::Failure => "/activity/history",
            Kind::Health | Kind::HealthRestored => "/system/status",
            Kind::Test => "/",
        };
        Some(url[..Position::AfterPath].trim_end_matches('/').to_string() + page)
    }
}

/// The name and the level of a check of the health, and what it says.
type Problems = BTreeMap<String, (&'static str, String)>;

pub struct Connect {
    context: Mutex<Context>,
    connections: Mutex<Vec<Connection>>,
    queue: Sender<(Connection, Event)>,
    waiting: tokio::sync::Mutex<Receiver<(Connection, Event)>>,
    failures: Mutex<HashMap<Uuid, Instant>>,
    health: Mutex<Option<Problems>>,
}

fn warn(message: String) {
    log(Level::Warn, "ConnectService", &message);
}

impl Connect {
    /// What waits to be sent, once `watch` has made a connection that wants it.
    #[cfg(test)]
    pub fn told(&self) -> Vec<(Kind, String)> {
        let mut waiting = self.waiting.try_lock().unwrap();
        let next = || waiting.try_recv().ok();
        let told = std::iter::from_fn(next).map(|(_, event)| (event.kind, event.message.unwrap_or_default()));
        told.collect()
    }

    #[cfg(test)]
    pub fn watch(&self) {
        self.set_connections(vec![Connection {
            on_grab: true,
            on_download: true,
            on_failure: true,
            ..Connection::default()
        }]);
    }

    pub fn new(settings: &Settings) -> Connect {
        let (queue, waiting) = channel(QUEUE);
        let connections = settings.text("Connections");
        let connections: Vec<Option<Connection>> = serde_json::from_str(connections).unwrap_or_else(|error| {
            if !connections.trim().is_empty() {
                let message = format!("Connections in xg.config is no list of connections, none is used: {error}");
                log(Level::Error, "ConnectService", &message);
            }
            Vec::new()
        });
        let connect = Connect {
            context: Mutex::new(Context::new(settings)),
            connections: Mutex::default(),
            queue,
            waiting: waiting.into(),
            failures: Mutex::default(),
            health: Mutex::default(),
        };
        connect.set_connections(connections.into_iter().flatten().collect());
        connect
    }

    /// The settings that it uses may have changed.
    pub fn settings_changed(&self, settings: &Settings) {
        *self.context.lock().unwrap() = Context::new(settings);
    }

    pub fn connections(&self) -> Vec<Connection> {
        self.connections.lock().unwrap().clone()
    }

    pub fn set_connections(&self, connections: Vec<Connection>) {
        set_secrets("connect", connections.iter().flat_map(Connection::secrets));
        *self.connections.lock().unwrap() = connections;
    }

    /// Sends it to each connection that wants it, later.
    pub fn publish(&self, event: Event) {
        if let (Kind::Failure, Some(packet)) = (event.kind, event.packet) {
            let mut failures = self.failures.lock().unwrap();
            failures.retain(|_, told| told.elapsed() < SAME_FAILURE);
            if failures.contains_key(&packet) {
                return;
            }
            failures.insert(packet, Instant::now());
        }
        for connection in self
            .connections
            .lock()
            .unwrap()
            .iter()
            .filter(|known| known.wants(&event))
        {
            if self.queue.try_send((connection.clone(), event.clone())).is_err() {
                warn(format!(
                    "Publish() {:?} not sent to '{}': too many messages waiting",
                    event.kind, connection.name
                ));
            }
        }
    }

    /// Tells what is new since the last check. The first one only says how it is.
    pub fn health(&self, problems: Problems) {
        let Some(before) = self.health.lock().unwrap().replace(problems.clone()) else {
            return;
        };
        let tell = |kind, (name, (level, message)): (&String, &(&'static str, String))| {
            self.publish(Event {
                level: Some(level),
                message: Some(message.clone()),
                ..Event::new(kind, name)
            });
        };
        let same = |name: &String, message: &String| before.get(name).is_some_and(|known| known.1 == *message);
        problems
            .iter()
            .filter(|(name, problem)| !same(name, &problem.1))
            .for_each(|problem| tell(Kind::Health, problem));
        before
            .iter()
            .filter(|(name, _)| !problems.contains_key(*name))
            .for_each(|problem| tell(Kind::HealthRestored, problem));
    }

    /// Sends a message now. An error says why it did not arrive, and names the server only by its host.
    pub async fn send(&self, connection: &Connection, event: &Event) -> Result<(), String> {
        let context = self.context.lock().unwrap().clone();
        let sent = match http_url(connection.url()) {
            Some(url) => timeout(PATIENCE, exchange(&context, connection, event, &url)).await,
            None => Ok(Err(
                "Could not reach the server: its address is no http or https URL".into()
            )),
        };
        sent.unwrap_or_else(|_| Err(format!("No answer within {} seconds", PATIENCE.as_secs())))
    }
}

/// Sends what waits, until XG stops.
pub async fn run(app: Arc<crate::App>) {
    let mut waiting = app.connect.waiting.lock().await;
    while let Some((connection, event)) = waiting.recv().await {
        if let Err(error) = app.connect.send(&connection, &event).await {
            // the name and not the address, which may let anyone write there
            warn(format!(
                "Send() {:?} to '{}' failed: {error}",
                event.kind, connection.name
            ));
        }
    }
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// What the system says, without its number.
fn said(error: &io::Error) -> String {
    let text = error.to_string();
    let text = text.split(" (os error ").next().unwrap_or_default();
    text.trim_start_matches("failed to lookup address information: ").into()
}

async fn exchange(context: &Context, connection: &Connection, event: &Event, url: &Url) -> Result<(), String> {
    let unreachable = |why: String| format!("Could not reach the server: {why}");
    let stream = open(context, url).await?;
    let (read, write) = tokio::io::split(stream);
    let stream = tokio::io::join(read.take(MAX_ANSWER as u64), write);
    let (mut sender, transfer) = http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|error| unreachable(error.to_string()))?;
    // it ends with `sender` and the answer
    tokio::spawn(transfer);
    let request = request(context, connection, event, url).map_err(unreachable)?;
    let answer = sender.send_request(request).await;
    let answer = answer.map_err(|error| unreachable(error.to_string()))?;
    let status = answer.status();
    if status.is_success() {
        return Ok(());
    }
    // a redirect is none that XG follows: it would send the message to another server
    let reason = answer.extensions().get::<ReasonPhrase>().map(|reason| {
        let reason = String::from_utf8_lossy(reason.as_bytes());
        // a secret that is cut would not be found any more
        let reason = connection.redacted(reason.chars().filter(|c| !c.is_control()).collect());
        reason.chars().take(MAX_REASON).collect::<String>()
    });
    let reason = reason.unwrap_or_else(|| status.canonical_reason().unwrap_or_default().into());
    Err(format!("The server answered {} {reason}", status.as_u16()))
}

async fn open(context: &Context, url: &Url) -> Result<Box<dyn Stream>, String> {
    let (host, port) = (
        url.host_str().unwrap_or_default(),
        url.port_or_known_default().unwrap_or(80),
    );
    let unreachable = |error: io::Error| format!("Could not reach the server: {} ({host}:{port})", said(&error));
    let (name, server) = match url.host() {
        Some(Host::Ipv4(address)) => (address.to_string(), ServerName::from(std::net::IpAddr::from(address))),
        Some(Host::Ipv6(address)) => (address.to_string(), ServerName::from(std::net::IpAddr::from(address))),
        _ => {
            let server = ServerName::try_from(host.to_string());
            let wrong = |_| unreachable(io::Error::from(io::ErrorKind::InvalidInput));
            (host.to_string(), server.map_err(wrong)?)
        }
    };
    let stream = TcpStream::connect((name.as_str(), port)).await.map_err(unreachable)?;
    if url.scheme() != "https" {
        return Ok(Box::new(stream));
    }
    let address = stream.peer_addr().map_err(unreachable)?.ip();
    let tls = context.certificates.connector(&name, address);
    let tls = tls.map_err(|error| format!("Could not reach the server: {error}"))?;
    match tls.connect(server, stream).await {
        Ok(stream) => Ok(Box::new(stream)),
        Err(error) => Err(format!(
            "The certificate of {host} is not valid (Settings › General › Security › Certificate Validation): {error}"
        )),
    }
}

fn request(
    context: &Context,
    connection: &Connection,
    event: &Event,
    url: &Url,
) -> Result<Request<Full<Bytes>>, String> {
    let discord = connection.implementation == "Discord";
    let body = if discord {
        embed(context, connection, event)
    } else {
        payload(context, event)
    };
    let method = if !discord && connection.field("method") == "PUT" {
        "PUT"
    } else {
        "POST"
    };
    let mut request = Request::builder()
        .method(method)
        .uri(&url[Position::BeforePath..Position::AfterQuery])
        .header(HOST, &url[Position::BeforeHost..Position::AfterPort])
        .header(CONTENT_TYPE, "application/json; charset=utf-8");
    let login = connection.login();
    if !login.is_empty() {
        request = request.header(AUTHORIZATION, format!("Basic {login}"));
    }
    request
        .body(Full::new(json_text(&body).into()))
        .map_err(|error| error.to_string())
}

/// What a webhook gets: the names of Sonarr's, with what XG knows of a release.
fn payload(context: &Context, event: &Event) -> Value {
    let mut body = json!({ "eventType": format!("{:?}", event.kind), "instanceName": context.instance });
    if !matches!(event.kind, Kind::Health | Kind::HealthRestored) {
        body["applicationUrl"] = json!(context.application_url);
    }
    match event.kind {
        Kind::Test => body["message"] = json!(format!("This is a test message from {}", context.instance)),
        Kind::Health | Kind::HealthRestored => {
            body["level"] = json!(event.level);
            body["message"] = json!(event.message);
            body["type"] = json!(event.title);
        }
        Kind::Grab | Kind::Download | Kind::Failure => {
            body["release"] = json!({
                "name": event.title,
                "size": event.size,
                "bot": event.bot,
                "channel": event.channel,
                "network": event.network,
            });
            if event.kind == Kind::Download {
                body["file"] = json!({ "name": event.title, "path": event.path, "size": event.size });
            }
            if event.kind == Kind::Failure {
                body["message"] = json!(event.message);
            }
        }
    }
    body
}

/// What Discord gets, within its limits.
fn embed(context: &Context, connection: &Connection, event: &Event) -> Value {
    const DANGER: u32 = 15_749_200;
    const SUCCESS: u32 = 2_605_644;
    const WARNING: u32 = 16_753_920;
    const STANDARD: u32 = 16_761_392;
    const TITLE: usize = 256;
    const DESCRIPTION: usize = 4096;
    const FIELD: usize = 1024;

    let text = |text: &Option<String>| text.clone().unwrap_or_default();
    let title = event.title.as_ref().map(|title| plain(title, TITLE));
    let author = Some(connection.field("author")).filter(|author| !author.is_empty());
    let mut embed = json!({
        "author": { "name": author.unwrap_or(&context.instance) },
        "timestamp": event.time.utc_text(),
    });
    let mut say = |title: Option<String>, description: String, color: u32| {
        embed["title"] = json!(title);
        embed["description"] = json!(description);
        embed["color"] = json!(color);
    };
    match event.kind {
        Kind::Test => {
            let description = format!("This is a test message from {}", context.instance);
            say(Some("Test message".into()), description, STANDARD);
        }
        Kind::Grab => say(title, "Download Started".into(), STANDARD),
        Kind::Download => say(title, "Download Completed".into(), SUCCESS),
        Kind::Failure => say(title, "Download Failed".into(), DANGER),
        Kind::Health => {
            let color = if event.level == Some("warning") {
                WARNING
            } else {
                DANGER
            };
            say(title, plain(&text(&event.message), DESCRIPTION), color);
        }
        Kind::HealthRestored => {
            let title = format!("Health Issue Resolved: {}", text(&event.title));
            let description = format!("The following issue is now resolved: {}", text(&event.message));
            say(Some(plain(&title, TITLE)), plain(&description, DESCRIPTION), SUCCESS);
        }
    }
    if matches!(event.kind, Kind::Grab | Kind::Download | Kind::Failure) {
        let reason = event.message.clone().filter(|_| event.kind == Kind::Failure);
        let fields = [
            ("Reason", reason, false),
            ("Size", Some(size(event.size)), true),
            ("Bot", event.bot.clone(), true),
            ("Network", event.network.clone(), true),
            ("Channel", event.channel.clone(), true),
            ("Path", event.path.clone(), false),
        ];
        let fields = fields.into_iter().filter_map(|(name, value, inline)| {
            let value = value.filter(|value| !value.is_empty())?;
            Some(json!({ "name": name, "value": plain(&value, FIELD), "inline": inline }))
        });
        let fields: Vec<Value> = fields.collect();
        if !fields.is_empty() {
            embed["fields"] = json!(fields);
        }
    }
    if let Some(link) = context.link(event.kind) {
        embed["url"] = json!(link);
    }
    // the name of a file calls nobody
    let mut body = json!({ "embeds": [embed], "allowed_mentions": { "parse": [] } });
    for (name, field) in [("username", "username"), ("avatar_url", "avatar")] {
        let value = connection.field(field);
        if !value.is_empty() {
            body[name] = json!(value);
        }
    }
    body
}

/// A text that Discord shows as it is: a backslash before each sign of its markdown. At most `max` UTF-16
/// units with them, the last ones three dots when it is cut.
fn plain(text: &str, max: usize) -> String {
    let (mut plain, mut units) = (String::new(), 0);
    // where to cut it when it is too long
    let mut cut = 0;
    for c in text.chars() {
        let is_sign = r"\*_~`|<>[]()#-:@".contains(c);
        units += c.len_utf16() + usize::from(is_sign);
        if units > max {
            plain.truncate(cut);
            return plain + "...";
        }
        if is_sign {
            plain.push('\\');
        }
        plain.push(c);
        if units <= max - 3 {
            cut = plain.len();
        }
    }
    plain
}

/// `3.0 MiB`, empty for none.
fn size(bytes: i64) -> String {
    let (mut value, mut unit) = (bytes as f64, 0);
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    while value >= 1024.0 && unit < units.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    match unit {
        0 if bytes <= 0 => String::new(),
        0 => format!("{bytes} B"),
        // a half goes up
        _ => format!("{:.1} {}", (value * 10.0).round() / 10.0, units[unit]),
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    // what a server gets is also in tools/lab/check-writes.py

    fn context(application_url: &str) -> Context {
        let mut settings = Settings::load("/nonexistent/");
        settings.set("InstanceName", "Den");
        settings.set("ApplicationUrl", application_url);
        Context::new(&settings)
    }

    fn connection(implementation: &str, fields: Value) -> Connection {
        let Value::Object(fields) = fields else { panic!() };
        Connection {
            name: implementation.into(),
            implementation: implementation.into(),
            on_grab: true,
            on_download: true,
            on_failure: true,
            on_health_issue: true,
            on_health_restored: true,
            fields,
            ..Connection::default()
        }
    }

    fn discord() -> Connection {
        connection(
            "Discord",
            json!({ "webHookUrl": "https://discord.example/api/webhooks/123/secret-token", "username": "XG" }),
        )
    }

    fn event(kind: Kind) -> Event {
        Event {
            size: 3_145_728,
            bot: Some("LAB-GOOD".into()),
            path: Some("/dl/Good.mkv".into()),
            message: Some("why".into()),
            level: Some("error"),
            ..Event::new(kind, "Good.mkv")
        }
    }

    #[test]
    fn discord_gets_an_embed() {
        use Kind::*;
        let context = context("https://xg.example.com:5556/xg/");
        for (kind, title, description, color, page) in [
            (Test, "Test message", "This is a test message from Den", 16_761_392, "/"),
            (Grab, "Good.mkv", "Download Started", 16_761_392, "/activity/queue"),
            (
                Download,
                "Good.mkv",
                "Download Completed",
                2_605_644,
                "/activity/history",
            ),
            (Failure, "Good.mkv", "Download Failed", 15_749_200, "/activity/history"),
            (Health, "Good.mkv", "why", 15_749_200, "/system/status"),
            (
                HealthRestored,
                "Health Issue Resolved\\: Good.mkv",
                "The following issue is now resolved\\: why",
                2_605_644,
                "/system/status",
            ),
        ] {
            let body = embed(&context, &discord(), &event(kind));
            let embed = &body["embeds"][0];
            assert_eq!(embed["title"], title);
            assert_eq!(embed["description"], description);
            assert_eq!(embed["color"], color);
            assert_eq!(embed["url"], format!("https://xg.example.com:5556/xg{page}"));
            assert_eq!(embed["author"]["name"], "Den");
            assert_eq!((&body["username"], &body["avatar_url"]), (&json!("XG"), &Value::Null));
            let fields = embed["fields"].as_array().map_or(0, Vec::len);
            let count = match kind {
                Grab | Download => 3,
                Failure => 4,
                _ => 0,
            };
            assert_eq!(fields, count, "{kind:?}");
        }
        let warning = Event {
            level: Some("warning"),
            ..event(Health)
        };
        assert_eq!(embed(&context, &discord(), &warning)["embeds"][0]["color"], 16_753_920);
    }

    #[test]
    fn discord_keeps_to_its_limits_and_calls_nobody() {
        let long = Event {
            message: Some("é".repeat(5000)),
            ..Event::new(Kind::Failure, &("x".repeat(300) + "@everyone"))
        };
        let body = embed(&context(""), &discord(), &long);
        assert_eq!(body["allowed_mentions"], json!({ "parse": [] }));
        let embed = &body["embeds"][0];
        assert_eq!(embed["title"], "x".repeat(253) + "...");
        assert_eq!(embed["fields"][0]["value"], "é".repeat(1021) + "...");
        assert!(embed.get("url").is_none());
    }

    /// The texts are those of others: Discord shows them as they are.
    #[test]
    fn discord_reads_no_markdown() {
        let text = "[a](https://b.example) <@1> *_~`|# - 1";
        let shown = r"\[a\]\(https\://b.example\) \<\@1\> \*\_\~\`\|\# \- 1";
        assert_eq!(plain(text, 256), shown);
        assert_eq!(plain(r"\*", 256), r"\\\*");
        let all = |kind| Event {
            title: Some(text.into()),
            bot: Some(text.into()),
            channel: Some(text.into()),
            network: Some(text.into()),
            path: Some(text.into()),
            message: Some(text.into()),
            ..event(kind)
        };
        for kind in [
            Kind::Grab,
            Kind::Download,
            Kind::Failure,
            Kind::Health,
            Kind::HealthRestored,
        ] {
            let body = embed(&context(""), &discord(), &all(kind)).to_string();
            assert!(!body.contains("https://b") && !body.contains("[a]"), "{body}");
        }
        // the limits count the backslashes, and none is cut from its sign
        for (long, max, short) in [
            ("**********", 20, r"\*".repeat(10)),
            ("***********", 20, r"\*".repeat(8) + "..."),
            ("a**********", 20, "a".to_string() + &r"\*".repeat(8) + "..."),
            ("😀😀😀😀😀", 9, "😀😀😀...".into()),
            ("aaaaaa", 5, "aa...".into()),
            ("aaaaa", 5, "aaaaa".into()),
        ] {
            assert_eq!(plain(long, max), short, "{long}");
        }
    }

    #[test]
    fn a_webhook_gets_the_payload_of_sonarr() {
        let context = context("https://xg.example.com/xg/");
        let of = |kind| payload(&context, &event(kind)).to_string();
        let start = |kind| {
            format!(r#"{{"eventType":"{kind}","instanceName":"Den","applicationUrl":"https://xg.example.com/xg/","#)
        };
        let release = r#""release":{"name":"Good.mkv","size":3145728,"bot":"LAB-GOOD","channel":null,"network":null}"#;
        assert_eq!(
            of(Kind::Test),
            start("Test") + r#""message":"This is a test message from Den"}"#
        );
        assert_eq!(of(Kind::Grab), start("Grab") + release + "}");
        let file = r#","file":{"name":"Good.mkv","path":"/dl/Good.mkv","size":3145728}}"#;
        assert_eq!(of(Kind::Download), start("Download") + release + file);
        assert_eq!(of(Kind::Failure), start("Failure") + release + r#","message":"why"}"#);
        for kind in [Kind::Health, Kind::HealthRestored] {
            let text = r#""instanceName":"Den","level":"error","message":"why","type":"Good.mkv"}"#;
            assert_eq!(of(kind), format!(r#"{{"eventType":"{kind:?}",{text}"#));
        }
    }

    #[test]
    fn the_page_of_xg() {
        for (url, link) in [
            ("https://xg.example.com", Some("https://xg.example.com/activity/queue")),
            (" http://xg:5556/xg/ ", Some("http://xg:5556/xg/activity/queue")),
            (
                "https://exämple.com/xg",
                Some("https://xn--exmple-cua.com/xg/activity/queue"),
            ),
            ("xg.example.com", None),
            ("", None),
        ] {
            assert_eq!(context(url).link(Kind::Grab).as_deref(), link, "{url}");
        }
        assert_eq!(context("xg.example.com").application_url, "");
    }

    #[test]
    fn sizes() {
        for (bytes, text) in [
            (-1, ""),
            (0, ""),
            (1023, "1023 B"),
            (1024, "1.0 KiB"),
            (3_145_728, "3.0 MiB"),
            (5 << 50, "5120.0 TiB"),
        ] {
            assert_eq!(size(bytes), text);
        }
    }

    /// What waits after `act`: to whom, what, and its title.
    fn queued(connections: Vec<Connection>, act: impl FnOnce(&Connect)) -> Vec<(Kind, String)> {
        let mut connect = Connect::new(&Settings::load("/nonexistent/"));
        connect.set_connections(connections);
        act(&connect);
        let next = || connect.waiting.get_mut().try_recv().ok();
        let queued = std::iter::from_fn(next).map(|(_, event)| (event.kind, event.title.unwrap()));
        queued.collect()
    }

    #[test]
    fn only_what_a_connection_wants_and_a_failure_once() {
        let only_downloads = Connection {
            on_grab: false,
            ..discord()
        };
        let sent = queued(vec![only_downloads], |connect| {
            connect.publish(event(Kind::Grab));
            connect.publish(event(Kind::Download));
        });
        assert_eq!(sent, [(Kind::Download, "Good.mkv".into())]);

        let sent = queued(vec![discord()], |connect| {
            let [one, other] = [1, 2].map(|guid| Some(Uuid::from_u128(guid)));
            for (title, packet) in [("a", one), ("b", one), ("c", other), ("d", None), ("e", None)] {
                connect.publish(Event {
                    packet,
                    ..Event::new(Kind::Failure, title)
                });
            }
        });
        let titles: Vec<&str> = sent.iter().map(|sent| sent.1.as_str()).collect();
        assert_eq!(titles, ["a", "c", "d", "e"]);
    }

    /// Nobody waits for a server that hangs.
    #[test]
    fn too_many_messages() {
        let sent = queued(vec![discord()], |connect| {
            (0..QUEUE + 5).for_each(|_| connect.publish(event(Kind::Grab)));
        });
        assert_eq!(sent.len(), QUEUE);
    }

    #[test]
    fn health_issues_come_and_go() {
        let health = |connect: &Connect, problems: &[(&str, &'static str, &str)]| {
            let problems = problems.iter();
            connect.health(
                problems
                    .map(|&(name, level, text)| (name.to_string(), (level, text.to_string())))
                    .collect(),
            );
        };
        let folder = ("FolderCheck", "error", "no folder");
        let server = ("ServerCheck", "error", "no server");
        let channel = ("ChannelCheck", "warning", "refused");
        let act = |connect: &Connect| {
            // the first one only says how it is
            health(connect, &[folder]);
            health(connect, &[folder, server]);
            health(connect, &[server, channel]);
            health(connect, &[("ServerCheck", "error", "another text"), channel]);
            health(connect, &[]);
        };
        use Kind::{Health, HealthRestored};
        let sent = |include| {
            let connection = Connection {
                include_health_warnings: include,
                ..discord()
            };
            queued(vec![connection], act)
        };
        let named = |kind, name: &str| (kind, name.to_string());
        let mut all = vec![
            named(Health, "ServerCheck"),
            named(Health, "ChannelCheck"),
            named(HealthRestored, "FolderCheck"),
            named(Health, "ServerCheck"),
            named(HealthRestored, "ChannelCheck"),
            named(HealthRestored, "ServerCheck"),
        ];
        assert_eq!(sent(true), all);
        all.retain(|(_, name)| name != "ChannelCheck");
        assert_eq!(sent(false), all);
    }

    #[test]
    fn an_error_has_no_secret() {
        let hook = connection(
            "Webhook",
            json!({ "url": "http://hook.example/in?token=abc123", "password": "p4ss" }),
        );
        let text = "http://hook.example/in?token=abc123 p4ss /api/webhooks/123/secret-token";
        assert_eq!(
            hook.redacted(text.into()),
            "http://hook.example/in?[redacted] [redacted] /api/webhooks/123/secret-token"
        );
        assert!(discord().redacted(text.into()).ends_with("p4ss /[redacted]"));
        // a part of them
        assert_eq!(discord().redacted("no secret-token".into()), "no [redacted]");
        assert_eq!(hook.redacted("no abc123, OnA0c3M=".into()), "no [redacted], [redacted]");
    }

    /// The answer of a server that says `answer`, and how often it was asked.
    async fn told(answer: &'static [u8]) -> (Result<(), String>, usize) {
        told_to(answer, |url| connection("Webhook", json!({ "url": url }))).await
    }

    async fn told_to(answer: &'static [u8], connection: fn(String) -> Connection) -> (Result<(), String>, usize) {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let connection = connection(format!("http://{}/", server.local_addr().unwrap()));
        let count = Arc::new(Mutex::new(0));
        let counted = count.clone();
        tokio::spawn(async move {
            while let Ok((mut client, _)) = server.accept().await {
                *counted.lock().unwrap() += 1;
                let mut request = [0; 4096];
                let _ = client.read(&mut request).await;
                let _ = client.write_all(answer).await;
            }
        });
        let connect = Connect::new(&Settings::load("/nonexistent/"));
        let sent = connect.send(&connection, &event(Kind::Grab)).await;
        let count = *count.lock().unwrap();
        (sent, count)
    }

    /// Its last part is a word that XG says too.
    #[tokio::test]
    async fn a_word_of_the_address_that_xg_says_too() {
        let hook = connection("Webhook", json!({ "url": "http://127.0.0.1:1/server" }));
        let connect = Connect::new(&Settings::load("/nonexistent/"));
        let sent = connect.send(&hook, &event(Kind::Grab)).await;
        let said = "Could not reach the server: Connection refused (127.0.0.1:1)";
        assert_eq!(sent, Err(said.into()));
    }

    /// A server may repeat the address, also over the place where its reason is cut.
    #[tokio::test]
    async fn a_reason_with_the_address() {
        const ANSWER: &[u8] = b"HTTP/1.1 404 No such hook as the one that was asked for: /api/webhooks/1234567890/\
            aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa in this place\r\n\r\n";
        let (sent, _) = told_to(ANSWER, |url| {
            let token = "a".repeat(72);
            connection(
                "Discord",
                json!({ "webHookUrl": format!("{url}api/webhooks/1234567890/{token}") }),
            )
        })
        .await;
        let said = "The server answered 404 No such hook as the one that was asked for: /[redacted] in this place";
        assert_eq!(sent, Err(said.into()));
    }

    /// Answers before the real one count too: the message ends at once, not after `PATIENCE`.
    #[tokio::test]
    async fn answers_without_end() {
        let answer = b"HTTP/1.1 100 Continue\r\n\r\n".repeat(100_000).leak();
        let began = Instant::now();
        let (sent, _) = told(answer).await;
        assert!(sent.is_err_and(|error| error.starts_with("Could not reach the server: ")));
        assert!(began.elapsed() < PATIENCE / 2);
    }

    #[tokio::test]
    async fn answers_of_a_server() {
        const ENDLESS: &[u8] = &[b'a'; 200_000];
        for (answer, error) in [
            (&b"HTTP/1.1 204 No Content\r\n\r\n"[..], None),
            (
                b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\n\r\n",
                Some("The server answered 302 Found"),
            ),
            (
                b"HTTP/1.1 500 Oh no\r\nContent-Length: 0\r\n\r\n",
                Some("The server answered 500 Oh no"),
            ),
            (b"", Some("Could not reach the server: ")),
            (ENDLESS, Some("Could not reach the server: ")),
        ] {
            let (sent, count) = told(answer).await;
            assert_eq!(count, 1);
            match (sent, error) {
                (Ok(()), None) => {}
                (Err(said), Some(error)) => assert!(said.starts_with(error), "{said}"),
                (sent, _) => panic!("{sent:?}, not {error:?}"),
            }
        }
    }
}
