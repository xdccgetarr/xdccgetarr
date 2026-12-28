//! The messages hub: what changed in XG goes to every client, as ASP.NET Core's SignalR says it, over a
//! WebSocket or long polling. `server.rs` has checked the login of each request.
//! <https://github.com/dotnet/aspnetcore/blob/main/src/SignalR/docs/specs/HubProtocol.md>

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::pending;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::FromRequestParts;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, EXPIRES, PRAGMA, UPGRADE};
use axum::http::{HeaderValue, Method, StatusCode, request::Parts};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast};
use tokio::time::{Instant, MissedTickBehavior, interval, sleep, sleep_until, timeout};
use uuid::Uuid;

use crate::App;
use crate::login::{header, random};
use crate::model::{Key, Model};
use crate::web::{api_key, api_key_id, bot, channel, file, json_text, packet_resource, search, server};

/// how many messages wait for the slowest client: one that is further behind is closed
const BACKLOG: usize = 1024;
/// how often XG looks for changes
const LOOK: Duration = Duration::from_millis(200);
/// the updates of one object are at least this far apart
const UPDATES: Duration = Duration::from_secs(1);
/// what the clients get to take many messages at once, before the next ones
const PATIENCE: Duration = Duration::from_secs(1);

// SignalR's own times and sizes
const KEEP_ALIVE: Duration = Duration::from_secs(15);
const CLIENT_TIMEOUT: Duration = Duration::from_secs(30);
/// for the first poll, the next one, and the handshake
const GONE: Duration = Duration::from_secs(15);
/// one that is there polls again at once
const NEXT_POLL: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_secs(90);
const MAX_MESSAGE: usize = 32 * 1024;
/// what waits for the next poll of a client, without the messages
const MAX_REPLIES: usize = 32 * 1024;
const MAX_CONNECTIONS: usize = 256;
/// of one answer to a poll
const MAX_ANSWER: usize = 64 * 1024;

const END: char = '\u{1e}';
const PING: &str = "{\"type\":6}\u{1e}";

pub struct Hub {
    messages: broadcast::Sender<Arc<str>>,
    connections: Mutex<HashMap<String, Connection>>,
    /// a poll has something to look at
    news: Notify,
}

/// Of a client that asked for an ID, by that ID.
struct Connection {
    session: Session,
    /// what it is told before any message
    replies: String,
    transport: Transport,
    began: Instant,
}

enum Transport {
    /// it only has its ID yet
    None,
    WebSocket,
    Polling {
        /// from the handshake on
        messages: Option<broadcast::Receiver<Arc<str>>>,
        /// the number of the last poll: a new one ends the one before
        poll: u64,
        /// when the last poll ended, none while it waits
        left: Option<Instant>,
        ended: bool,
    },
}

/// What a client says, whatever carries it.
#[derive(Default)]
struct Session {
    /// after the handshake
    greeted: bool,
    /// the start of a message whose end is not here yet
    rest: Vec<u8>,
}

impl Session {
    /// What to answer, and whether the connection ends with it.
    fn hear(&mut self, data: &[u8]) -> (String, bool) {
        let mut said = std::mem::take(&mut self.rest);
        said.extend_from_slice(data);
        let mut replies = String::new();
        let mut messages = said.split(|&byte| byte == END as u8);
        self.rest = messages.next_back().unwrap_or_default().to_vec();
        for message in messages {
            let message = Some(message).filter(|message| message.len() <= MAX_MESSAGE);
            let message = message.and_then(|message| serde_json::from_slice(message).ok());
            let (reply, ends) = self.answer(message.unwrap_or_default());
            if let Some(reply) = reply {
                replies.push_str(&reply.to_string());
                replies.push(END);
            }
            if ends {
                return (replies, true);
            }
        }
        if self.rest.len() > MAX_MESSAGE {
            let (reply, _) = self.answer(Value::Null);
            replies.push_str(&reply.unwrap_or_default().to_string());
            replies.push(END);
            return (replies, true);
        }
        (replies, false)
    }

    /// The hub has no methods: a call fails, and all else only shows that the client is there.
    fn answer(&mut self, message: Value) -> (Option<Value>, bool) {
        if !self.greeted {
            let protocol = message["protocol"].as_str();
            let is_json = protocol.is_some_and(|protocol| protocol.eq_ignore_ascii_case("json"));
            let error = match (protocol, message["version"].as_i64()) {
                (Some(_), Some(..=2)) if is_json => {
                    self.greeted = true;
                    return (Some(json!({})), false);
                }
                (Some(protocol), Some(version)) if is_json => {
                    format!("The server does not support version {version} of the '{protocol}' protocol.")
                }
                (Some(protocol), Some(_)) => format!("The protocol '{protocol}' is not supported."),
                _ => "An unexpected error occurred during connection handshake.".into(),
            };
            return (Some(json!({ "error": error })), true);
        }
        let id = &message["invocationId"];
        let is_call = message["target"].is_string()
            && message["arguments"].is_array()
            && (id.is_string() || message.get("invocationId").is_none());
        match message["type"]
            .as_i64()
            .filter(|kind| is_call || !matches!(kind, 1 | 4))
        {
            Some(1 | 4) => {
                let target = message["target"].as_str().unwrap_or_default();
                let error = format!(
                    "Failed to invoke '{target}' due to an error on the server. HubException: Method does not exist."
                );
                (
                    id.as_str()
                        .map(|id| json!({ "type": 3, "invocationId": id, "error": error })),
                    false,
                )
            }
            Some(7) => (Some(json!({ "type": 7 })), true),
            Some(_) => (None, false),
            None => {
                let error = "Connection closed with an error.";
                (Some(json!({ "type": 7, "error": error, "allowReconnect": true })), true)
            }
        }
    }
}

fn id() -> String {
    BASE64_URL_SAFE_NO_PAD.encode(random::<16>())
}

impl Hub {
    pub fn new() -> Hub {
        Hub {
            messages: broadcast::channel(BACKLOG).0,
            connections: Mutex::default(),
            news: Notify::new(),
        }
    }

    /// Sends one message to every client.
    pub fn send(&self, name: &str, action: &str, resource: impl Serialize) {
        if self.messages.send(text(name, action, resource).into()).is_ok() {
            self.news.notify_waiters();
        }
    }

    /// Ends every poll: none keeps XG from stopping.
    pub fn stop(&self) {
        self.connections.lock().unwrap().clear();
        self.news.notify_waiters();
    }

    fn negotiate(&self, version: Option<&str>) -> Response {
        let transports = json!([
            { "transport": "WebSockets", "transferFormats": ["Text", "Binary"] },
            { "transport": "LongPolling", "transferFormats": ["Text", "Binary"] }
        ]);
        let (secret, answer) = match version.map_or(Ok(0), |version| version.trim().parse::<i32>()) {
            Err(_) => return negotiated(&json!({ "error": "The client requested a non-integer protocol version." })),
            Ok(version @ ..0) => {
                let error =
                    format!("The client requested version '{version}', but the server does not support this version.");
                return negotiated(&json!({ "error": error }));
            }
            Ok(0) => {
                let id = id();
                let answer = json!({ "negotiateVersion": 0, "connectionId": id, "availableTransports": transports });
                (id, answer)
            }
            Ok(_) => {
                let secret = id();
                let answer = json!({
                    "negotiateVersion": 1,
                    "connectionId": id(),
                    "connectionToken": secret,
                    "availableTransports": transports
                });
                (secret, answer)
            }
        };
        match self.admit(secret, Transport::None) {
            true => negotiated(&answer),
            false => plain(StatusCode::SERVICE_UNAVAILABLE, ""),
        }
    }

    /// One more connection. When there are too many it takes the place of the one unused for the longest
    /// time: first of those that stopped to poll, then of those that never did, then of those between two
    /// polls. False when all are in use.
    fn admit(&self, id: String, transport: Transport) -> bool {
        let mut connections = self.connections.lock().unwrap();
        if connections.len() >= MAX_CONNECTIONS {
            let unused = connections
                .iter()
                .filter_map(|(id, connection)| match connection.transport {
                    Transport::None => Some((1, connection.began, id)),
                    Transport::Polling { left, .. } => {
                        left.map(|left| (if left.elapsed() > NEXT_POLL { 0 } else { 2 }, left, id))
                    }
                    Transport::WebSocket => None,
                });
            let Some(unused) = unused.min().map(|(_, _, id)| id.clone()) else {
                return false;
            };
            connections.remove(&unused);
        }
        let connection = Connection {
            session: Session::default(),
            replies: String::new(),
            transport,
            began: Instant::now(),
        };
        connections.insert(id, connection);
        true
    }

    /// Forgets the clients that went away without a word.
    fn sweep(&self) {
        let mut connections = self.connections.lock().unwrap();
        let before = connections.len();
        connections.retain(|_, connection| match connection.transport {
            Transport::WebSocket => true,
            Transport::None => connection.began.elapsed() < GONE,
            Transport::Polling { left, .. } => {
                left.is_none_or(|left| left.elapsed() < GONE)
                    && (connection.session.greeted || connection.began.elapsed() < GONE)
            }
        });
        if connections.len() < before {
            self.news.notify_waiters();
        }
    }

    /// Something a client says between its polls.
    fn said(&self, id: &str, body: &[u8]) -> Response {
        let mut connections = self.connections.lock().unwrap();
        let Some(connection) = connections.get_mut(id) else {
            return unknown();
        };
        if let Transport::WebSocket = connection.transport {
            let message = "POST requests are not allowed for WebSocket connections.";
            return plain(StatusCode::METHOD_NOT_ALLOWED, message);
        }
        let (replies, ends) = connection.session.hear(body);
        connection.replies.push_str(&replies);
        // it never asks for the answers
        if connection.replies.len() > MAX_REPLIES {
            connections.remove(id);
            self.news.notify_waiters();
            return unknown();
        }
        if let Transport::Polling { messages, ended, .. } = &mut connection.transport {
            *ended |= ends;
            if connection.session.greeted && messages.is_none() {
                *messages = Some(self.messages.subscribe());
            }
        }
        self.news.notify_waiters();
        plain(StatusCode::OK, "")
    }

    fn leave(&self, id: &str) -> Response {
        let mut connections = self.connections.lock().unwrap();
        match connections.get(id).map(|connection| &connection.transport) {
            None => unknown(),
            Some(Transport::Polling { .. }) => {
                connections.remove(id);
                self.news.notify_waiters();
                plain(StatusCode::ACCEPTED, "")
            }
            Some(_) => {
                let message = "Cannot terminate this connection using the DELETE endpoint.";
                plain(StatusCode::BAD_REQUEST, message)
            }
        }
    }

    /// Answers when there is something to say, after 90 seconds in any case. The first one at once.
    async fn poll(&self, id: &str, logged_in: impl Fn() -> bool) -> Response {
        let mine = {
            let mut connections = self.connections.lock().unwrap();
            let Some(connection) = connections.get_mut(id) else {
                return unknown();
            };
            match &mut connection.transport {
                Transport::WebSocket => {
                    return plain(StatusCode::BAD_REQUEST, "Cannot change transports mid-connection");
                }
                Transport::None => {
                    let greeted = connection.session.greeted;
                    connection.transport = Transport::Polling {
                        messages: greeted.then(|| self.messages.subscribe()),
                        poll: 0,
                        left: Some(Instant::now()),
                        ended: false,
                    };
                    return polled(String::new());
                }
                Transport::Polling { poll, left, .. } => {
                    *poll += 1;
                    *left = None;
                    *poll
                }
            }
        };
        self.news.notify_waiters();
        // also when the client goes away and nobody asks this one any more
        let _waits = Waits(self, id, mine);
        let until = Instant::now() + POLL;
        loop {
            let news = self.news.notified();
            if let Some(answer) = self.look(id, mine, &logged_in, Instant::now() >= until) {
                return answer;
            }
            tokio::select! {
                _ = news => {}
                // the login may have ended
                _ = sleep(KEEP_ALIVE) => {}
                _ = sleep_until(until) => {}
            }
        }
    }

    /// The answer of a poll, none while it has to wait.
    fn look(&self, id: &str, mine: u64, logged_in: &impl Fn() -> bool, over: bool) -> Option<Response> {
        let over_here = || Some(plain(StatusCode::NO_CONTENT, ""));
        let mut connections = self.connections.lock().unwrap();
        let Some(connection) = connections.get_mut(id) else {
            return over_here();
        };
        let Transport::Polling {
            messages, poll, ended, ..
        } = &mut connection.transport
        else {
            return over_here();
        };
        if *poll != mine {
            return over_here();
        }
        let mut answer = std::mem::take(&mut connection.replies);
        let mut goes_on = !*ended && logged_in();
        while let (true, Some(messages)) = (goes_on && answer.len() < MAX_ANSWER, messages.as_mut()) {
            match messages.try_recv() {
                Ok(message) => answer.push_str(&message),
                Err(broadcast::error::TryRecvError::Empty) => break,
                // too slow: it connects again and reads the state anew
                Err(_) => goes_on = false,
            }
        }
        if !goes_on && answer.is_empty() {
            connections.remove(id);
            return over_here();
        }
        if answer.is_empty() && !over {
            return None;
        }
        Some(polled(answer))
    }
}

/// A poll that waits, by its ID and number.
struct Waits<'a>(&'a Hub, &'a str, u64);

impl Drop for Waits<'_> {
    fn drop(&mut self) {
        let mut connections = self.0.connections.lock().unwrap();
        if let Some(connection) = connections.get_mut(self.1)
            && let Transport::Polling { poll, left, .. } = &mut connection.transport
            && *poll == self.2
        {
            *left = Some(Instant::now());
        }
    }
}

fn negotiated(answer: &Value) -> Response {
    ([(CONTENT_TYPE, "application/json")], answer.to_string()).into_response()
}

fn plain(status: StatusCode, text: &'static str) -> Response {
    (status, [(CONTENT_TYPE, "text/plain")], text).into_response()
}

fn unknown() -> Response {
    plain(StatusCode::NOT_FOUND, "No Connection with that ID")
}

fn polled(answer: String) -> Response {
    ([(CONTENT_TYPE, "application/octet-stream")], answer).into_response()
}

/// `POST /signalr/messages/negotiate`; the others are of `/signalr/messages`.
pub fn negotiate(app: &App, method: &Method, version: Option<&str>) -> Response {
    match *method {
        Method::POST => app.hub.negotiate(version),
        _ => plain(StatusCode::METHOD_NOT_ALLOWED, ""),
    }
}

/// `id` is empty without one; `logged_in` tells whether the client may still read what the hub sends.
pub async fn connect(
    app: &Arc<App>,
    parts: &mut Parts,
    id: String,
    body: &[u8],
    logged_in: impl Fn() -> bool + Send + 'static,
) -> Response {
    let web_socket = header(&parts.headers, UPGRADE.as_str()).eq_ignore_ascii_case("websocket");
    let mut response = match parts.method {
        Method::GET if web_socket => match WebSocketUpgrade::from_request_parts(parts, &()).await {
            Ok(upgrade) => return open(app, upgrade, id, logged_in),
            Err(error) => return error.into_response(),
        },
        Method::GET | Method::POST | Method::DELETE if id.is_empty() => {
            plain(StatusCode::BAD_REQUEST, "Connection ID required")
        }
        Method::GET => app.hub.poll(&id, logged_in).await,
        Method::POST => return app.hub.said(&id, body),
        Method::DELETE => return app.hub.leave(&id),
        _ => return plain(StatusCode::METHOD_NOT_ALLOWED, ""),
    };
    if parts.method == Method::GET {
        let headers = response.headers_mut();
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache, no-store"));
        headers.insert(PRAGMA, HeaderValue::from_static("no-cache"));
        headers.insert(EXPIRES, HeaderValue::from_static("Thu, 01 Jan 1970 00:00:00 GMT"));
    }
    response
}

/// A client may leave out the ID.
fn open(
    app: &Arc<App>,
    upgrade: WebSocketUpgrade,
    mut id: String,
    logged_in: impl Fn() -> bool + Send + 'static,
) -> Response {
    let mut begun = (Session::default(), String::new());
    if id.is_empty() {
        id = self::id();
        if !app.hub.admit(id.clone(), Transport::WebSocket) {
            return plain(StatusCode::SERVICE_UNAVAILABLE, "");
        }
    } else {
        let mut connections = app.hub.connections.lock().unwrap();
        match connections.get_mut(&id) {
            None => return unknown(),
            Some(connection) if matches!(connection.transport, Transport::None) => {
                connection.transport = Transport::WebSocket;
                begun = (
                    std::mem::take(&mut connection.session),
                    std::mem::take(&mut connection.replies),
                );
            }
            Some(_) => return plain(StatusCode::CONFLICT, ""),
        }
    }
    let open = Open(app.clone(), id);
    upgrade
        // the messages are small: a client keeps 8 KB and not 256
        .read_buffer_size(4 * 1024)
        .write_buffer_size(4 * 1024)
        .max_message_size(2 * MAX_MESSAGE)
        .on_upgrade(|socket| async move {
            // it ends when the client goes away: nothing to do about it
            let _ = serve(socket, &open.0.hub, begun, logged_in).await;
        })
}

/// A WebSocket: its ID goes with it, also when the client never comes to use it.
struct Open(Arc<App>, String);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.hub.connections.lock().unwrap().remove(&self.1);
    }
}

/// A client that takes nothing for 30 seconds is gone.
async fn say(socket: &mut WebSocket, text: &str) -> Result<(), axum::Error> {
    let sent = timeout(CLIENT_TIMEOUT, socket.send(Message::Text(text.into())));
    sent.await.unwrap_or_else(|late| Err(axum::Error::new(late)))
}

async fn serve(
    mut socket: WebSocket,
    hub: &Hub,
    (mut session, replies): (Session, String),
    logged_in: impl Fn() -> bool,
) -> Result<(), axum::Error> {
    let mut messages = session.greeted.then(|| hub.messages.subscribe());
    let mut quiet = Instant::now() + KEEP_ALIVE;
    // for the handshake; after it a client has to go on only when it said something
    let mut silent = (!session.greeted).then(|| Instant::now() + GONE);
    if !replies.is_empty() {
        say(&mut socket, &replies).await?;
    }
    loop {
        let next = async {
            match &mut messages {
                Some(messages) => messages.recv().await,
                None => pending().await,
            }
        };
        tokio::select! {
            message = next => match message {
                Ok(message) if logged_in() => say(&mut socket, &message).await?,
                // its login ended, or it is too slow: it connects again and reads the state anew
                _ => return Ok(()),
            },
            _ = sleep_until(quiet), if session.greeted => {
                if !logged_in() {
                    return Ok(());
                }
                say(&mut socket, PING).await?;
            }
            received = socket.recv() => {
                let data: Bytes = match received {
                    Some(Ok(Message::Text(data))) => data.into(),
                    Some(Ok(Message::Binary(data))) => data,
                    Some(Ok(_)) => continue,
                    _ => return Ok(()),
                };
                let (replies, ends) = session.hear(&data);
                if !replies.is_empty() {
                    say(&mut socket, &replies).await?;
                }
                if ends {
                    let normal = CloseFrame { code: 1000, reason: "".into() };
                    return socket.send(Message::Close(Some(normal))).await;
                }
                if session.greeted {
                    silent = messages.is_some().then(|| Instant::now() + CLIENT_TIMEOUT);
                    messages.get_or_insert_with(|| hub.messages.subscribe());
                }
                if replies.is_empty() {
                    continue;
                }
            }
            _ = sleep_until(silent.unwrap_or(quiet)), if silent.is_some() => {
                if !session.greeted {
                    say(&mut socket, "{\"error\":\"Handshake was canceled.\"}\u{1e}").await?;
                }
                return Ok(());
            }
        }
        quiet = Instant::now() + KEEP_ALIVE;
    }
}

/// When each object was last sent, and whether it changed since.
#[derive(Default)]
struct Throttle(BTreeMap<Key, (Instant, bool)>);

impl Throttle {
    /// What to send now, true for a new object: an update at once, the next ones of the same object
    /// together a second later.
    fn due(&mut self, changed: Vec<(Key, bool)>, now: Instant) -> Vec<(Key, bool)> {
        let mut due = Vec::new();
        for (key, added) in changed {
            match self.0.get_mut(&key) {
                _ if added => due.push((key, true)),
                Some((sent, again)) if now < *sent + UPDATES => *again = true,
                _ => {
                    self.0.insert(key, (now, false));
                    due.push((key, false));
                }
            }
        }
        self.0.retain(|key, (sent, again)| {
            if now < *sent + UPDATES {
                return true;
            }
            if *again {
                due.push((*key, false));
                *sent = now;
            }
            std::mem::take(again)
        });
        due
    }
}

/// Sends what changes, until XG stops.
pub async fn run(app: Arc<App>) {
    let hub = &app.hub;
    let mut throttle = Throttle::default();
    let mut due: Vec<(Key, bool)> = Vec::new();
    let mut farewells: Vec<String> = Vec::new();
    let mut look = interval(LOOK);
    look.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // none while nobody listens
    let mut followed = None;
    loop {
        if due.is_empty() && farewells.is_empty() {
            look.tick().await;
            hub.sweep();
        }
        // a whole network can go offline at once: more than fits
        let until = Instant::now() + PATIENCE;
        while hub.messages.len() > BACKLOG / 2 && Instant::now() < until {
            sleep(Duration::from_millis(5)).await;
        }
        let mut model = app.model.lock().unwrap();
        let gone = std::mem::take(&mut model.gone);
        if !gone.is_empty() {
            let now = |key: Key| gone.iter().try_fold(key, |key, (gone, _)| key.without(*gone));
            let throttled = std::mem::take(&mut throttle.0).into_iter();
            throttle.0 = throttled.filter_map(|(key, sent)| Some((now(key)?, sent))).collect();
            due = due
                .into_iter()
                .filter_map(|(key, added)| Some((now(key)?, added)))
                .collect();
            farewells.extend(gone.iter().map(|(key, guid)| deleted(*key, *guid)));
        }
        if due.is_empty() {
            due = throttle.due(std::mem::take(&mut model.changed), Instant::now());
        }
        if hub.messages.receiver_count() == 0 {
            throttle.0.clear();
            due.clear();
            farewells.clear();
            followed = None;
            continue;
        }
        let followed = followed.get_or_insert_with(|| wanted(&model));
        let gone: Vec<String> = farewells.drain(..farewells.len().min(BACKLOG / 2)).collect();
        let rest = due.split_off(due.len().min(BACKLOG / 2 - gone.len()));
        let messages = due
            .drain(..)
            .filter_map(|(key, added)| message(&model, key, added, followed));
        let mut sent = false;
        for message in gone.into_iter().chain(messages) {
            // nobody may listen any more
            let _ = hub.messages.send(message.into());
            sent = true;
        }
        due = rest;
        drop(model);
        if sent {
            hub.news.notify_waiters();
        }
    }
}

/// The packets whose changes the clients get: bots change the others all the time.
fn wanted(model: &Model) -> HashSet<Uuid> {
    let bots = model
        .servers
        .iter()
        .flat_map(|server| &server.channels)
        .flat_map(|channel| &channel.bots);
    let packets = bots.flat_map(|bot| &bot.packets);
    packets
        .filter(|packet| packet.common.enabled)
        .map(|packet| packet.common.guid)
        .collect()
}

fn text(name: &str, action: &str, resource: impl Serialize) -> String {
    #[derive(Serialize)]
    struct Body<'a, T> {
        action: &'a str,
        resource: T,
    }
    let body = json_text(&Body { action, resource });
    format!("{{\"type\":1,\"target\":\"receiveMessage\",\"arguments\":[{{\"name\":\"{name}\",\"body\":{body}}}]}}{END}")
}

fn deleted(key: Key, guid: Uuid) -> String {
    let name = match key {
        Key::Server(..) => "server",
        Key::Channel(..) => "channel",
        Key::Bot(..) => "bot",
        Key::Packet(..) => "packet",
        Key::File(_) => "file",
        Key::Search(_) => "search",
        // the GUID is the key itself
        Key::ApiKey(_) => return text("apikey", "deleted", json!({ "id": api_key_id(guid) })),
    };
    text(name, "deleted", json!({ "guid": guid.to_string() }))
}

/// None for a packet that nobody follows, and for what is gone since it changed. `followed` keeps the packets
/// that are wanted or downloading, so the end of that is told too.
fn message(model: &Model, key: Key, added: bool, followed: &mut HashSet<Uuid>) -> Option<String> {
    let action = if added { "added" } else { "updated" };
    Some(match key {
        Key::Server(s) => text("server", action, server(&model.servers[s])),
        Key::Channel(s, c) => {
            let parent = &model.servers[s];
            text("channel", action, channel(parent, &parent.channels[c]))
        }
        Key::Bot(s, c, b) => {
            let parent = &model.servers[s].channels[c];
            text("bot", action, bot(parent, &parent.bots[b]))
        }
        Key::Packet(s, c, b, p) => {
            let server = &model.servers[s];
            let channel = &server.channels[c];
            let bot = channel.bots.get(b)?;
            let packet = bot.packets.get(p)?;
            let guid = packet.common.guid;
            if packet.common.enabled || packet.common.connected {
                followed.insert(guid);
            } else if !followed.remove(&guid) {
                return None;
            }
            let resource = packet_resource(model, server, channel, bot, packet);
            text("packet", "updated", resource)
        }
        Key::File(f) => {
            let found = model.files.get(f)?;
            let mut messages = text("file", action, file(model, found));
            // the progress of its packet
            if let Some((((s, c, b), p), _)) = found.packet.and_then(|packet| model.packet(found.bot, packet)) {
                messages += &message(model, Key::Packet(s, c, b, p), false, followed)?;
            }
            messages
        }
        Key::Search(s) => text("search", action, search(&model.searches[s])),
        Key::ApiKey(k) => text("apikey", action, api_key(&model.api_keys[k])),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Bot, Channel, Common, File, NetDate, Packet, Server};

    /// The hub knows it by a place that no bot has any more.
    #[tokio::test(start_paused = true)]
    async fn a_bot_that_goes_is_said() {
        let folder = crate::store::tests::Folder::new();
        let store = crate::store::Store::open(&folder.path("store")).unwrap();
        let mut model = Model::default();
        model.servers.push(crate::model::tests::server(
            "irc",
            true,
            &[&[("a", false, &[1]), ("b", false, &[2])]],
        ));
        let app = Arc::new(App::new(
            crate::settings::Settings::load(&folder.path("")),
            store,
            model,
        ));
        let mut messages = app.hub.messages.subscribe();
        let hub = tokio::spawn(run(app.clone()));
        let last = Key::Bot(0, 0, 1);
        for _ in 0..2 {
            app.model.lock().unwrap().touch(last);
            sleep(LOOK).await;
        }
        assert_eq!(
            app.model
                .lock()
                .unwrap()
                .remove_offline_bots(crate::model::NetDate::now()),
            2
        );
        sleep(UPDATES * 3).await;
        let mut said = Vec::new();
        while let Ok(message) = messages.try_recv() {
            let message: Value = serde_json::from_str(message.trim_end_matches(END)).unwrap();
            let body = &message["arguments"][0];
            said.push(format!(
                "{} {}",
                body["name"].as_str().unwrap(),
                body["body"]["action"].as_str().unwrap()
            ));
        }
        assert_eq!(said, ["bot updated", "bot deleted", "bot deleted", "channel updated"]);
        assert!(!hub.is_finished());
        hub.abort();
    }

    const HELLO: &str = "{\"protocol\":\"json\",\"version\":1}\u{1e}";

    #[test]
    fn a_client_is_answered_as_signalr_does() {
        let hear = |said: &[&str]| {
            let mut session = Session::default();
            let mut heard = (String::new(), false);
            for data in said {
                let (replies, ends) = session.hear(data.as_bytes());
                heard = (heard.0 + &replies, ends);
            }
            (heard.0.replace(END, "|"), heard.1)
        };
        let error = r#"{"type":7,"error":"Connection closed with an error.","allowReconnect":true}|"#;
        let handshake = r#"{"error":"An unexpected error occurred during connection handshake."}|"#;
        let long = "x".repeat(MAX_MESSAGE + 1);
        for (said, reply, ends) in [
            (&[HELLO][..], "{}|", false),
            (&["{\"protocol\":\"json\",", "\"version\":1}\u{1e}"], "{}|", false),
            (
                &["{\"protocol\":\"xml\",\"version\":1}\u{1e}"],
                r#"{"error":"The protocol 'xml' is not supported."}|"#,
                true,
            ),
            (
                &["{\"protocol\":\"json\",\"version\":9}\u{1e}"],
                r#"{"error":"The server does not support version 9 of the 'json' protocol."}|"#,
                true,
            ),
            (&["garbage\u{1e}"], handshake, true),
            (&[&long], handshake, true),
            (&[HELLO, "{\"type\":6}\u{1e}{\"type\":99}\u{1e}"], "{}|", false),
            (&[HELLO, "{\"type\":7}\u{1e}"], "{}|{\"type\":7}|", true),
            (&[HELLO, "{\"a\":1}\u{1e}"], &format!("{{}}|{error}"), true),
            (&[HELLO, &long], &format!("{{}}|{error}"), true),
            (
                &[HELLO, "{\"type\":1,\"target\":\"Foo\",\"arguments\":[]}\u{1e}"],
                "{}|",
                false,
            ),
            (
                &[
                    HELLO,
                    "{\"type\":1,\"invocationId\":\"5\",\"target\":\"Foo\",\"arguments\":[]}\u{1e}",
                ],
                r#"{}|{"type":3,"invocationId":"5","error":"Failed to invoke 'Foo' due to an error on the server. HubException: Method does not exist."}|"#,
                false,
            ),
        ] {
            assert_eq!(hear(said), (reply.into(), ends), "{said:?}");
        }
    }

    /// A file can go while the hub still holds an update of it back.
    #[test]
    fn what_is_told_of_a_download() {
        let mut model = Model::default();
        let mut bot = Bot::new(Common::new("bot"));
        bot.common.connected = true;
        let mut packets = ["a.mkv", "b.mkv"].map(|name| Packet {
            common: Common::new(name),
            id: 1,
            size: 1000,
            real_size: 0,
            real_name: None,
            last_updated: NetDate::NEVER,
            last_mentioned: NetDate::NEVER,
            indexed: Default::default(),
        });
        packets[0].common.enable(true);
        let sender = packets[0].common.guid;
        bot.packets.extend(packets);
        let mut channel = Channel::new("#one");
        channel.bots.push(bot);
        model.servers.push(Server {
            common: Common::new("irc.lab.test"),
            port: 6667,
            choice: None,
            channels: vec![channel],
        });
        let mut one = File::new("a.mkv", "a", 1000);
        one.bot = model.bot_id((0, 0, 0));
        (one.packet, one.current_size, one.speed) = (Some(sender), 250, 50);
        model.files.extend([one, File::new("c.mkv", "c", 1)]);

        let mut followed = wanted(&model);
        let mut said = |model: &Model, key| message(model, key, false, &mut followed).unwrap_or_default();
        let (one, other) = (Key::Packet(0, 0, 0, 0), Key::Packet(0, 0, 0, 1));
        let news = said(&model, Key::File(0));
        for part in [
            r#""speed":50,"timeMissing":15,"#,
            r#""botName":"bot","state":"downloading""#,
            r#""downloading":true,"progress":25"#,
            // the bot is in the channel
            r#""enabled":true,"connected":true,"lastUpdated""#,
        ] {
            assert!(news.contains(part), "{news}");
        }
        assert_eq!(news.matches(END).count(), 2);
        assert_eq!(said(&model, other), "");
        // the bot left, whatever its packet does
        let bot = &mut model.servers[0].channels[0].bots[0];
        (bot.common.connected, bot.packets[0].common.connected) = (false, true);
        assert!(said(&model, one).contains(r#""connected":false"#));
        model.servers[0].channels[0].bots[0].packets[0].common.connected = false;
        // the end of it is told, once
        model.remove(Key::File(0));
        model.servers[0].channels[0].bots[0].packets[0].common.enable(false);
        assert!(said(&model, one).contains(r#""enabled":false"#));
        assert_eq!(said(&model, one), "");
        assert_eq!(said(&model, Key::File(1)), "");
        assert_eq!(said(&model, Key::Packet(0, 0, 0, 7)), "");
        assert_eq!((model.changed.len(), &model.gone[0].0), (0, &Key::File(0)));
    }

    #[test]
    fn updates_of_an_object_are_a_second_apart() {
        let mut throttle = Throttle::default();
        let start = Instant::now();
        let mut due =
            |after: u64, changed: &[(Key, bool)]| throttle.due(changed.to_vec(), start + Duration::from_millis(after));
        let (one, two) = (Key::Server(1), Key::Server(2));
        assert_eq!(
            due(0, &[(one, true), (one, false), (two, false)]),
            [(one, true), (one, false), (two, false)]
        );
        assert_eq!(due(200, &[(one, false), (one, false)]), []);
        // the last change always goes, once
        assert_eq!(due(1000, &[]), [(one, false)]);
        assert_eq!(due(1400, &[(two, false)]), [(two, false)]);
        assert_eq!(due(2000, &[]), []);
        assert_eq!(due(9000, &[(one, false)]), [(one, false)]);
    }

    #[tokio::test(start_paused = true)]
    async fn one_connection_too_many() {
        let hub = Hub::new();
        let known = |id: &str| hub.connections.lock().unwrap().contains_key(id);
        assert!(hub.admit("polls".into(), Transport::None));
        for n in 1..MAX_CONNECTIONS {
            tokio::time::advance(Duration::from_millis(1)).await;
            assert!(hub.admit(n.to_string(), Transport::None));
        }
        tokio::time::advance(Duration::from_millis(1)).await;
        // the oldest one is in use
        assert_eq!(hub.poll("polls", || true).await.status(), 200);
        assert_eq!(hub.negotiate(Some("1")).status(), 200);
        assert_eq!(hub.connections.lock().unwrap().len(), MAX_CONNECTIONS);
        assert!(known("polls") && !known("1") && known("2"));
        // nor does it lose its place between two polls, however many come meanwhile
        for _ in 0..MAX_CONNECTIONS * 2 {
            tokio::time::advance(Duration::from_millis(1)).await;
            assert_eq!(hub.negotiate(Some("1")).status(), 200);
        }
        assert!(known("polls"));

        for connection in hub.connections.lock().unwrap().values_mut() {
            connection.transport = Transport::WebSocket;
        }
        assert_eq!(hub.negotiate(Some("1")).status(), 503);
        assert_eq!(hub.connections.lock().unwrap().len(), MAX_CONNECTIONS);
    }

    /// Those that went away keep no place from who is about to poll.
    #[tokio::test(start_paused = true)]
    async fn new_ones_after_many_that_went_away() {
        let hub = Hub::new();
        for n in 0..MAX_CONNECTIONS {
            assert!(hub.admit(n.to_string(), Transport::None));
            assert_eq!(hub.poll(&n.to_string(), || true).await.status(), 200);
        }
        tokio::time::advance(NEXT_POLL + Duration::from_millis(1)).await;
        assert!(hub.admit("first".into(), Transport::None));
        assert!(hub.admit("second".into(), Transport::None));
        assert_eq!(hub.poll("first", || true).await.status(), 200);
        assert_eq!(hub.poll("second", || true).await.status(), 200);
    }

    #[tokio::test(start_paused = true)]
    async fn polling() {
        let hub = Arc::new(Hub::new());
        let negotiated = hub.negotiate(Some("1"));
        let body = axum::body::to_bytes(negotiated.into_body(), 1000).await.unwrap();
        let id = serde_json::from_slice::<Value>(&body).unwrap()["connectionToken"].clone();
        let id = id.as_str().unwrap().to_string();
        let poll = |logged_in: bool| {
            let (hub, id) = (hub.clone(), id.clone());
            tokio::spawn(async move {
                let answer = hub.poll(&id, move || logged_in).await;
                let status = answer.status().as_u16();
                let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await.unwrap();
                (status, String::from_utf8(body.into()).unwrap().replace(END, "|"))
            })
        };
        let answer = |status, text: &str| (status, text.to_string());
        assert_eq!(poll(true).await.unwrap(), answer(200, ""));
        let _ = hub.messages.send("before the handshake".into());
        hub.said(&id, HELLO.as_bytes());
        assert_eq!(poll(true).await.unwrap(), answer(200, "{}|"));

        // a new poll ends the one that waits, and gets the messages
        let (first, second) = (poll(true), poll(true));
        assert_eq!(first.await.unwrap(), answer(204, ""));
        let _ = hub.messages.send("a|".into());
        let _ = hub.messages.send("b|".into());
        hub.news.notify_waiters();
        assert_eq!(second.await.unwrap(), answer(200, "a|b|"));
        // nothing for 90 seconds
        assert_eq!(poll(true).await.unwrap(), answer(200, ""));

        // one that says much and never asks for the answers
        hub.negotiate(Some("1"));
        let other = hub
            .connections
            .lock()
            .unwrap()
            .keys()
            .find(|other| **other != id)
            .unwrap()
            .clone();
        let call = "{\"type\":1,\"invocationId\":\"1\",\"target\":\"x\",\"arguments\":[]}\u{1e}";
        assert_eq!(hub.said(&other, HELLO.as_bytes()).status(), 200);
        assert_eq!(hub.said(&other, call.repeat(100).as_bytes()).status(), 200);
        assert_eq!(hub.said(&other, call.repeat(500).as_bytes()).status(), 404);
        assert_eq!(hub.connections.lock().unwrap().len(), 1);

        // one that is too far behind, one without its login, and one that went away while its poll waited
        for _ in 0..=BACKLOG {
            let _ = hub.messages.send("c|".into());
        }
        assert_eq!(poll(true).await.unwrap(), answer(204, ""));
        assert_eq!(poll(true).await.unwrap(), answer(404, "No Connection with that ID"));

        hub.negotiate(Some("1"));
        let id = hub.connections.lock().unwrap().keys().next().unwrap().clone();
        assert_eq!(hub.poll(&id, || true).await.status(), 200);
        hub.said(&id, HELLO.as_bytes());
        assert_eq!(hub.poll(&id, || false).await.status(), 200);
        assert_eq!(hub.poll(&id, || false).await.status(), 204);
        hub.negotiate(Some("1"));
        let id = hub.connections.lock().unwrap().keys().next().unwrap().clone();
        assert_eq!(hub.poll(&id, || true).await.status(), 200);
        hub.said(&id, HELLO.as_bytes());
        assert_eq!(hub.poll(&id, || true).await.status(), 200);
        let abandoned = tokio::time::timeout(Duration::from_secs(1), hub.poll(&id, || true));
        assert!(abandoned.await.is_err());
        tokio::time::sleep(GONE).await;
        hub.sweep();
        assert!(hub.connections.lock().unwrap().is_empty());
    }

    /// What is gone is said, and the updates of those after it are not of another object.
    #[tokio::test(start_paused = true)]
    async fn what_is_deleted() {
        let app = Arc::new(App::of_a_test());
        let mut messages = app.hub.messages.subscribe();
        let key = {
            let mut model = app.model.lock().unwrap();
            for name in ["a", "b"] {
                model.searches.push(crate::model::Search {
                    common: crate::model::Common::new(name),
                    size: 0,
                });
            }
            model.api_keys.push(crate::model::ApiKey {
                common: crate::model::Common::new("key"),
                error_count: 0,
                success_count: 0,
            });
            model.touch(Key::Search(1));
            model.remove(Key::Search(0));
            let key = model.api_keys[0].common.guid;
            model.remove(Key::ApiKey(0));
            key
        };
        let running = tokio::spawn(run(app.clone()));
        let mut said = String::new();
        for _ in 0..3 {
            said += &messages.recv().await.unwrap();
        }
        running.abort();
        assert_eq!(said.matches(r#""action":"deleted""#).count(), 2);
        assert!(
            said.contains(r#""action":"updated""#) && said.contains(r#""name":"b""#),
            "{said}"
        );
        assert!(!said.contains(&key.to_string()), "the GUID of an API key is the key");
    }
}
