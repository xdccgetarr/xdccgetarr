//! XG's connections to IRC, one for each server that is switched on, and what changes them while XG
//! runs. What a line means is in irc/client.rs, what XG asks the bots for in irc/requests.rs.

mod client;
pub mod requests;

pub use client::Client;

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, lookup_host};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::time::{Instant, interval_at, sleep_until, timeout};
use tokio_rustls::rustls::pki_types::ServerName;
use uuid::Uuid;

use crate::events::News;
use crate::log::{Level, log};
use crate::model::{Channel, Choice, Common, Key, Model, Server, lower_name};
use crate::parsers::Ask;
use crate::settings::Settings;
use crate::tls::{Certificates, is_local};
use crate::{App, channel_text, downloads};
use requests::{Before, Place};

/// XG's CommandWaitTime: before XG connects again, and before some other things.
const WAIT: Duration = Duration::from_secs(15);
/// Twice as long after each connection in a row that the server did not welcome, up to this.
const LONGEST_WAIT: Duration = Duration::from_secs(600);
/// After a connection that lasted this long XG connects again at once.
const LASTED: Duration = Duration::from_secs(10);
/// XG's RunLoopTime: how often it looks at what waits.
const TICK: Duration = Duration::from_secs(5);
/// For each address of a server but the last, which has the time that the system gives it.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SLOW_CONNECT: Duration = Duration::from_secs(60);
const LOOK_TIMEOUT: Duration = Duration::from_secs(5);
/// With its namespace: the web server has a Plugin too.
pub const PLUGIN: &str = "XG.Plugin.Irc.Plugin";
/// Between two lines that XG sends.
const SEND_DELAY: Duration = Duration::from_millis(200);
/// How often XG looks whether to ask for a sign of life, and how long it waits for one.
const IDLE: Duration = Duration::from_secs(60);
const PING_TIMEOUT: Duration = Duration::from_secs(300);
const SILENCE: Duration = Duration::from_secs(600);
/// A line of the server that is longer is left out.
const MAX_LINE: usize = 16 * 1024;
/// What XG has to send while the server does not read.
const MAX_OUTPUT: usize = 64 * 1024;

/// Who XG is on every server, as the settings say.
pub struct Identity {
    pub nick: String,
    password: String,
    email: String,
    /// registers a nick that is not registered yet
    register: bool,
}

pub struct Irc {
    identity: Mutex<Arc<Identity>>,
    certificates: Mutex<Arc<Certificates>>,
    started: Instant,
    /// by the GUID of the server; none once XG stops
    connections: Mutex<Option<HashMap<Uuid, UnboundedSender<Order>>>>,
    /// the servers that XG waits for before it connects again: a message ends the wait, without its sender
    /// nothing follows it
    waiting: Mutex<HashMap<Uuid, oneshot::Sender<()>>>,
}

/// What a connection has to do for others.
pub enum Order {
    Disconnect,
    Join(String),
    Part(String),
    Look(Look),
    /// a packet of a bot is wanted, or no longer
    Enabled(Place, Uuid),
    Disabled(Place, Uuid),
    /// ask the bot for its next packet after a while
    Ask(Place, Duration),
    /// the same, unless it is to be asked already
    AskLater(Place, Duration),
    /// the bot must drop its offer
    Cancel(Place),
    /// a line for the server that a download needs
    Answer(String),
    /// what a list asks for that a user of a channel sent
    Asked(Uuid, String, Vec<Ask>, Before),
    /// the settings changed; another nick is for the next connection
    Identity(Arc<Identity>),
}

/// Reads what only the connection knows.
type Look = Box<dyn FnOnce(&Client) + Send>;

pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

impl Identity {
    fn new(settings: &Settings) -> Arc<Identity> {
        crate::log::set_secrets("nickserv", [settings.text("IrcPasswort").into()]);
        Arc::new(Identity {
            nick: settings.text("IrcNick").into(),
            password: settings.text("IrcPasswort").into(),
            email: settings.text("IrcRegisterEmail").into(),
            register: settings.flag("AutoRegisterNickserv"),
        })
    }
}

impl Irc {
    pub fn new(settings: &Settings) -> Irc {
        Irc {
            identity: Mutex::new(Identity::new(settings)),
            certificates: Mutex::new(Certificates::new(settings)),
            started: Instant::now(),
            connections: Mutex::new(Some(HashMap::new())),
            waiting: Mutex::default(),
        }
    }

    pub fn settings_changed(&self, settings: &Settings) {
        let identity = Identity::new(settings);
        *self.identity.lock().unwrap() = identity.clone();
        *self.certificates.lock().unwrap() = Certificates::new(settings);
        for connection in self.connections.lock().unwrap().iter().flat_map(HashMap::values) {
            let _ = connection.send(Order::Identity(identity.clone()));
        }
    }

    pub fn certificates(&self) -> Arc<Certificates> {
        self.certificates.lock().unwrap().clone()
    }

    pub fn order(&self, server: Uuid, order: Order) -> bool {
        let connections = self.connections.lock().unwrap();
        let connection = connections.as_ref().and_then(|connections| connections.get(&server));
        connection.is_some_and(|connection| connection.send(order).is_ok())
    }

    /// The orders for a server, instead of its connection.
    #[cfg(test)]
    pub fn orders(&self, server: Uuid) -> UnboundedReceiver<Order> {
        let (connection, orders) = unbounded_channel();
        self.connections
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .insert(server, connection);
        orders
    }
}

#[cfg(test)]
impl Irc {
    /// Makes up a connection on which the server sent some lines.
    pub fn knows(&self, model: &mut Model, s: usize, lines: &[&str]) {
        let server = model.servers[s].common.guid;
        let mut client = Client::new(server, self.identity.lock().unwrap().clone(), None);
        for line in lines {
            client.line(model, line);
        }
        let (send, mut orders) = unbounded_channel();
        self.connections.lock().unwrap().as_mut().unwrap().insert(server, send);
        tokio::spawn(async move {
            while let Some(order) = orders.recv().await {
                if let Order::Look(look) = order {
                    look(&client);
                }
            }
        });
    }
}

/// Connects to every server that is switched on.
pub fn start(app: &Arc<App>) {
    let servers: Vec<Uuid> = {
        let model = app.model.lock().unwrap();
        let servers = model.servers.iter().filter(|server| server.common.enabled);
        servers.map(|server| server.common.guid).collect()
    };
    for server in servers {
        connect(app, server, 0);
    }
}

/// Closes every connection, no new one follows.
pub fn stop(app: &App) {
    let connections = app.irc.connections.lock().unwrap().take().unwrap_or_default();
    let model = app.model.lock().unwrap();
    for (server, connection) in connections {
        if let Some(s) = model.find_server(server) {
            let message = format!("StopRun({})", model.servers[s]);
            log(Level::Info, "IrcConnection", &message);
        }
        let _ = connection.send(Order::Disconnect);
    }
}

/// With its channels, which it joins at once. None when there is a server with this name.
pub fn add_server(app: &Arc<App>, name: &str, port: i32, choice: Choice, channels: &[String]) -> Option<Uuid> {
    let guid = {
        let mut model = app.model.lock().unwrap();
        if model.server(name).is_some() {
            return None;
        }
        let mut common = Common::new(&lower_name(name.trim()));
        common.enable(true);
        let guid = common.guid;
        model.servers.push(Server {
            common,
            port,
            choice: Some(choice),
            error: None,
            channels: Vec::new(),
        });
        let s = model.servers.len() - 1;
        model.added(Key::Server(s));
        for name in channels {
            if model.servers[s].channel(name).is_none() {
                let mut channel = Channel::new(name);
                channel.common.enable(true);
                model.servers[s].channels.push(channel);
                let c = model.servers[s].channels.len() - 1;
                model.added(Key::Channel(s, c));
            }
        }
        app.networks.set(&model.servers[s]);
        guid
    };
    connect(app, guid, 0);
    Some(guid)
}

/// With another name or port XG connects again. False when another server has the name.
pub fn change_server(app: &App, server: Uuid, name: &str, port: i32, choice: Choice) -> bool {
    let mut model = app.model.lock().unwrap();
    let Some(s) = model.find_server(server) else {
        return true;
    };
    if model.server(name).is_some_and(|other| other != s) {
        return false;
    }
    let (name, changed) = (lower_name(name.trim()), &mut model.servers[s]);
    let is_moved = changed.common.name() != name || changed.port != port;
    changed.common.name = Some(name.into());
    changed.port = port;
    changed.choice = Some(choice);
    app.networks.set(changed);
    model.touch(Key::Server(s));
    if is_moved {
        app.irc.order(server, Order::Disconnect);
    }
    if let Some(wait) = app.irc.waiting.lock().unwrap().remove(&server) {
        let _ = wait.send(());
    }
    true
}

pub fn enable_server(app: &Arc<App>, server: Uuid, enabled: bool) {
    let name = {
        let mut model = app.model.lock().unwrap();
        let Some(s) = model.find_server(server) else { return };
        if !model.servers[s].common.enable(enabled) {
            return;
        }
        model.touch(Key::Server(s));
        model.servers[s].to_string()
    };
    if enabled {
        connect(app, server, 0);
    } else {
        disconnect(app, server, &name);
    }
}

fn disconnect(app: &App, server: Uuid, name: &str) {
    let was_waiting = app.irc.waiting.lock().unwrap().remove(&server).is_some();
    let (level, text) = match app.irc.order(server, Order::Disconnect) || was_waiting {
        true => (Level::Info, ""),
        false => (Level::Error, " is not in the list"),
    };
    log(level, PLUGIN, &format!("ServerDisconnect({name}){text}"));
}

/// The server goes with its channels and bots. What its bots send goes on.
pub fn remove_server(app: &Arc<App>, server: Uuid) {
    let mut model = app.model.lock().unwrap();
    let Some(s) = model.find_server(server) else { return };
    let name = model.servers[s].to_string();
    let channels = model.servers[s].channels.iter();
    let channels: Vec<Uuid> = channels.map(|channel| channel.common.guid).collect();
    let wanted: Vec<_> = channels
        .iter()
        .flat_map(|channel| wanted_of(&model, *channel))
        .collect();
    model.remove(Key::Server(s));
    app.networks.remove(server);
    drop(model);
    if app
        .irc
        .connections
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|connections| connections.contains_key(&server))
    {
        disconnect(app, server, &name);
    }
    downloads::packets_removed(app, wanted, false);
}

/// Whether a name is one channel in a line for the server.
pub fn is_channel_name(name: &str) -> bool {
    !name.contains(|c: char| c == ',' || c.is_whitespace() || c.is_control())
}

/// None when the server has a channel with this name, or is gone.
pub fn add_channel(app: &App, server: Uuid, name: &str, message: Option<Box<str>>) -> Option<Uuid> {
    let mut model = app.model.lock().unwrap();
    let s = model.find_server(server)?;
    if model.servers[s].channel(name).is_some() {
        return None;
    }
    let channels = &mut model.servers[s].channels;
    let mut channel = Channel::new(name);
    channel.message_after_connect = message;
    channel.common.enable(true);
    let guid = channel.common.guid;
    channels.push(channel);
    let c = channels.len() - 1;
    model.added(Key::Channel(s, c));
    model.touch(Key::Server(s));
    app.irc.order(server, Order::Join(name.into()));
    Some(guid)
}

pub fn enable_channel(app: &App, channel: Uuid, enabled: bool) {
    let mut model = app.model.lock().unwrap();
    let Some((s, c)) = model.find_channel(channel) else {
        return;
    };
    let channel = &mut model.servers[s].channels[c];
    if channel.common.enable(enabled) {
        let name = channel.common.name().into();
        model.touch(Key::Channel(s, c));
        let order = if enabled { Order::Join(name) } else { Order::Part(name) };
        app.irc.order(model.servers[s].common.guid, order);
    }
}

/// The channel goes with its bots, and what they send ends.
pub fn remove_channel(app: &Arc<App>, channel: Uuid) {
    let mut model = app.model.lock().unwrap();
    let Some((s, c)) = model.find_channel(channel) else {
        return;
    };
    let wanted = wanted_of(&model, channel);
    let (server, name) = (
        model.servers[s].common.guid,
        model.servers[s].channels[c].common.name().into(),
    );
    model.remove(Key::Channel(s, c));
    drop(model);
    app.irc.order(server, Order::Part(name));
    downloads::packets_removed(app, wanted, true);
}

/// The wanted packets of a channel that is about to go, with what the history says then.
fn wanted_of(model: &Model, channel: Uuid) -> Before {
    let Some((s, c)) = model.find_channel(channel) else {
        return Vec::new();
    };
    let bots = 0..model.servers[s].channels[c].bots.len();
    bots.flat_map(|b| requests::wanted_of(model, (s, c, b))).collect()
}

/// Asks the connection of a server something; none without one.
pub async fn look<T: Send + 'static>(
    app: &App,
    server: Uuid,
    question: impl FnOnce(&Client) -> T + Send + 'static,
) -> Option<T> {
    let (send, answer) = oneshot::channel();
    let look = move |client: &Client| drop(send.send(question(client)));
    app.irc.order(server, Order::Look(Box::new(look)));
    // one that is not there yet reads its orders later
    timeout(LOOK_TIMEOUT, answer).await.ok()?.ok()
}

/// `failures`: how many connections in a row the server did not welcome.
fn connect(app: &Arc<App>, server: Uuid, failures: u32) {
    app.irc.waiting.lock().unwrap().remove(&server);
    let (enabled, name) = {
        let model = app.model.lock().unwrap();
        let Some(s) = model.find_server(server) else { return };
        (model.servers[s].common.enabled, model.servers[s].to_string())
    };
    let mut connections = app.irc.connections.lock().unwrap();
    let Some(connections) = connections.as_mut() else {
        return;
    };
    if !enabled {
        log(Level::Error, PLUGIN, &format!("ServerConnect({name}) is not enabled"));
    } else if let Entry::Vacant(place) = connections.entry(server) {
        log(Level::Info, PLUGIN, &format!("ServerConnect({name})"));
        let (orders, inbox) = unbounded_channel();
        place.insert(orders);
        tokio::spawn(run(app.clone(), server, name, inbox, failures));
    } else {
        log(
            Level::Error,
            PLUGIN,
            &format!("ServerConnect({name}) is already in the list"),
        );
    }
}

/// Has a client work on the model; none when its server is removed, which ends the connection.
fn on_model<T>(app: &App, client: &mut Client, work: impl FnOnce(&mut Client, &mut Model) -> T) -> Option<T> {
    let mut model = app.model.lock().unwrap();
    client.find(&model).then(|| work(client, &mut model))
}

/// How long XG waits before it connects again; none when it does so at once.
fn wait_after(failures: u32, lasted: Duration) -> Option<Duration> {
    match failures {
        0 => (lasted < LASTED).then_some(WAIT),
        _ => Some(LONGEST_WAIT.min(WAIT * 2u32.pow((failures - 1).min(10)))),
    }
}

/// One connection from its start to its end, and what follows it.
async fn run(app: Arc<App>, server: Uuid, name: String, mut orders: UnboundedReceiver<Order>, failures: u32) {
    log(Level::Info, "IrcConnection", &format!("StartRun({name})"));
    let began = Instant::now();
    let network = {
        let model = app.model.lock().unwrap();
        let s = model.find_server(server);
        s.and_then(|s| app.networks.of(model.servers[s].common.name()))
    };
    let mut client = Client::new(server, app.irc.identity.lock().unwrap().clone(), network.clone());
    if let Err(error) = talk(&app, &name, &mut client, &mut orders).await {
        log(
            Level::Warn,
            "XdccClient",
            &format!("Connect() connection failed {error}"),
        );
        let model = app.model.lock().unwrap();
        if let Some(s) = model.find_server(server) {
            let news = News::of("serverConnectFailed", &model.servers[s].common, None, Some(&error));
            app.happened(news);
        }
    }
    if let Some(why) = &client.error {
        log(
            Level::Warn,
            "XdccClient",
            &format!("{name} closed the connection: {why}"),
        );
    }
    log(Level::Info, "XdccClient", &format!("connection stopped {name}"));
    let disconnected = |client: &mut Client, model: &mut Model| {
        model.servers[client.server].error = client.error.take();
        model.disconnect_server(client.server);
    };
    on_model(&app, &mut client, disconnected);
    if let Some(network) = network {
        network.disconnected(server);
    }

    match app.irc.connections.lock().unwrap().as_mut() {
        Some(connections) => connections.remove(&server),
        None => return,
    };
    log(Level::Info, "IrcConnection", &format!("StopRun({name})"));
    log(Level::Info, PLUGIN, &format!("ServerDisconnected({name})"));
    let is_enabled = |client: &mut Client, model: &mut Model| model.servers[client.server].common.enabled;
    if on_model(&app, &mut client, is_enabled) != Some(true) {
        return;
    }
    // the user changed the server, or switched it off and on
    while let Ok(order) = orders.try_recv() {
        client.is_ended |= matches!(order, Order::Disconnect);
    }
    let mut failures = if client.registered || client.is_ended {
        0
    } else {
        failures + 1
    };
    let wait = wait_after(failures, began.elapsed()).filter(|_| !client.is_ended);
    if let Some(wait) = wait {
        let message = format!("ServerReconnect({name}) in {} seconds", wait.as_secs());
        log(Level::Info, PLUGIN, &message);
        let (sender, ended) = oneshot::channel();
        app.irc.waiting.lock().unwrap().insert(server, sender);
        match timeout(wait, ended).await {
            Ok(Ok(())) => failures = 0,
            // switched off, or on again: that has a connection of its own
            Ok(Err(_)) => return,
            Err(_) => {}
        }
    } else {
        log(Level::Info, PLUGIN, &format!("ServerReconnect({name})"));
    }
    connect(&app, server, failures);
}

/// An error is why there was no connection; how one ends is no error.
async fn talk(
    app: &Arc<App>,
    name: &str,
    client: &mut Client,
    orders: &mut UnboundedReceiver<Order>,
) -> Result<(), String> {
    let address_of = |client: &mut Client, model: &mut Model| {
        let server = &model.servers[client.server];
        (server.common.name().to_string(), server.port)
    };
    let Some((server, port)) = on_model(app, client, address_of) else {
        return Ok(());
    };
    let secure = server.get(..7).filter(|start| start.eq_ignore_ascii_case("ircs://"));
    let host = &server[secure.map_or(0, str::len)..];
    let tls = port == 6697 || secure.is_some();
    let with = if tls { " using TLS" } else { "" };
    log(Level::Info, "XdccClient", &format!("connecting {name}{with}"));

    let began = Instant::now();
    let doing = Mutex::new(String::new());
    let (stream, address) = {
        let opening = open(app, host, port, tls, &doing);
        tokio::pin!(opening);
        let mut slow = interval_at(began + SLOW_CONNECT, SLOW_CONNECT);
        loop {
            tokio::select! {
                stream = &mut opening => {
                    break stream.map_err(|error| format!("Could not connect to: {host}:{port} {error}"))?;
                }
                _ = slow.tick() => {
                    let (seconds, doing) = (began.elapsed().as_secs(), doing.lock().unwrap().clone());
                    let message = format!("Connect() still connecting to {name} after {seconds} s: {doing}");
                    log(Level::Warn, "XdccClient", &message);
                }
            }
        }
    };
    if began.elapsed() >= SLOW_CONNECT {
        let message = format!("Connect() connected to {name} after {} s", began.elapsed().as_secs());
        log(Level::Info, "XdccClient", &message);
    }
    if app.irc.connections.lock().unwrap().is_none() {
        return Ok(());
    }
    // the user changed it meanwhile
    if on_model(app, client, address_of) != Some((server.clone(), port)) {
        return Ok(());
    }
    client.is_local = is_local(address);
    // a server that was switched off meanwhile stays connected
    while let Ok(order) = orders.try_recv() {
        on_model(app, client, |client, model| obey(client, model, order));
    }
    if on_model(app, client, Client::connected).is_none() {
        return Ok(());
    }
    let _ = session(app, stream, (&server, host), client, orders).await;
    Ok(())
}

/// Tries the addresses of a host one after the other. `doing` says what it waits for.
pub async fn open(
    app: &App,
    host: &str,
    port: i32,
    tls: bool,
    doing: &Mutex<String>,
) -> Result<(Box<dyn Stream>, IpAddr), Box<dyn std::error::Error + Send + Sync>> {
    let port = u16::try_from(port)?;
    let now = |text| *doing.lock().unwrap() = text;
    now(format!("resolving {host}"));
    let addresses: Vec<SocketAddr> = lookup_host((host, port)).await?.collect();
    let mut last = Err(io::Error::from(io::ErrorKind::NotFound));
    for (i, address) in addresses.iter().enumerate() {
        let (ip, count) = (address.ip(), addresses.len());
        now(format!(
            "TCP connect to {host}:{port} at {ip} (address {} of {count})",
            i + 1
        ));
        let connecting = TcpStream::connect(address);
        last = if i + 1 < count {
            timeout(CONNECT_TIMEOUT, connecting)
                .await
                .unwrap_or_else(|late| Err(late.into()))
        } else {
            connecting.await
        };
        if last.is_ok() {
            break;
        }
    }
    let stream = last?;
    stream.set_nodelay(true)?;
    let address = stream.peer_addr()?;
    if !tls {
        return Ok((Box::new(stream), address.ip()));
    }
    now(format!("TLS handshake with {address}"));
    let connector = app.irc.certificates().connector(host, address.ip())?;
    let handshake = connector.connect(ServerName::try_from(host.to_string())?, stream);
    Ok((Box::new(timeout(SILENCE, handshake).await??), address.ip()))
}

/// False when the connection has to end.
fn obey(client: &mut Client, model: &mut Model, order: Order) -> bool {
    match order {
        Order::Disconnect => return false,
        Order::Join(channel) => client.send(&format!("JOIN {channel}")),
        Order::Look(look) => look(client),
        Order::Part(channel) => client.part(&channel),
        Order::Enabled(bot, packet) => client.enabled(model, bot, packet),
        Order::Disabled(bot, packet) => client.disabled(model, bot, packet),
        Order::Ask(bot, wait) => client.ask(bot, wait),
        Order::AskLater(bot, wait) => client.ask_later(bot, wait),
        Order::Cancel(bot) => client.cancel(model, bot),
        Order::Answer(line) => client.send(&line),
        Order::Asked(channel, nick, asks, before) => {
            if let Some((_, c)) = model.find_channel(channel) {
                client.all_asked(model, c, &nick, asks, &before);
            }
        }
        Order::Identity(identity) => client.identity = identity,
    }
    true
}

/// Reads, answers and sends until the connection ends.
async fn session(
    app: &Arc<App>,
    stream: Box<dyn Stream>,
    (server, host): (&str, &str),
    client: &mut Client,
    orders: &mut UnboundedReceiver<Order>,
) -> io::Result<()> {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut lines = Lines::new(reader);
    let (mut output, mut flushed) = (Vec::new(), true);
    let now = Instant::now();
    let (mut heard, mut next_send, mut pinged) = (now, now, now);
    client.last_pong = now;
    let mut idle = interval_at(now + IDLE, IDLE);
    // the same moments for all connections, counted from the start of XG
    let since = now - app.irc.started;
    let mut ticks = interval_at(
        now + TICK - Duration::from_nanos((since.as_nanos() % TICK.as_nanos()) as u64),
        TICK,
    );
    loop {
        downloads::act(app, client.events.drain(..));
        client.news.drain(..).for_each(|news| app.happened(news));
        if client.registered
            && Instant::now() >= next_send
            && let Some(line) = client.next_line()
        {
            next_send = Instant::now() + SEND_DELAY;
            client.urgent.push(line);
        }
        for line in client.urgent.drain(..) {
            output.extend_from_slice(line.as_bytes());
            output.extend_from_slice(b"\r\n");
            flushed = false;
        }
        if output.len() > MAX_OUTPUT {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let next_rejoin = client.next_rejoin();
        tokio::select! {
            line = lines.next() => match line? {
                Some(line) => {
                    heard = Instant::now();
                    channel_text::capture(server, &line);
                    if on_model(app, client, |client, model| client.line(model, &line)).is_none() {
                        return Ok(());
                    }
                    // many lines at once leave the others a turn
                    tokio::task::yield_now().await;
                }
                None => return Ok(()),
            },
            written = write(&mut writer, &output), if !flushed => match written? {
                0 => flushed = output.is_empty(),
                count => drop(output.drain(..count)),
            },
            () = sleep_until(next_send), if client.registered && client.has_lines() => {}
            _ = ticks.tick() => if on_model(app, client, Client::tick).is_none() {
                return Ok(());
            },
            () = sleep_until(next_rejoin.unwrap_or(now)), if next_rejoin.is_some() => {
                if on_model(app, client, Client::rejoin).is_none() {
                    return Ok(());
                }
            }
            order = orders.recv() => {
                let obeyed = order.and_then(|order| on_model(app, client, |client, model| obey(client, model, order)));
                if obeyed != Some(true) {
                    client.is_ended = true;
                    return Ok(());
                }
            }
            _ = idle.tick() => {
                if !client.registered {
                    continue;
                }
                if pinged.elapsed() >= PING_TIMEOUT {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                if pinged <= client.last_pong && client.last_pong.elapsed().as_secs() > IDLE.as_secs() {
                    client.ping(host);
                    pinged = Instant::now();
                }
            }
            () = sleep_until(heard + SILENCE) => return Err(io::ErrorKind::TimedOut.into()),
        }
    }
}

/// How much went out; 0 when all is out and has left TLS too.
async fn write(writer: &mut (impl AsyncWrite + Unpin), output: &[u8]) -> io::Result<usize> {
    if output.is_empty() {
        writer.flush().await?;
        return Ok(0);
    }
    match writer.write(output).await? {
        0 => Err(io::ErrorKind::WriteZero.into()),
        count => Ok(count),
    }
}

/// The lines of the server. `next` can be dropped at any time and nothing is lost.
pub struct Lines<R> {
    reader: R,
    buffer: Vec<u8>,
    /// where the next line starts, and up to where there is no end of it
    start: usize,
    seen: usize,
    /// the rest of a line that is too long
    skip: bool,
}

impl<R: AsyncRead + Unpin> Lines<R> {
    pub fn new(reader: R) -> Lines<R> {
        Lines {
            reader,
            buffer: Vec::with_capacity(4096),
            start: 0,
            seen: 0,
            skip: false,
        }
    }

    /// None at the end of the connection; a last line without its end is left out.
    pub async fn next(&mut self) -> io::Result<Option<String>> {
        loop {
            while let Some(length) = self.buffer[self.seen..].iter().position(|b| matches!(b, b'\r' | b'\n')) {
                let (start, end) = (self.start, self.seen + length);
                (self.start, self.seen) = (end + 1, end + 1);
                if !std::mem::take(&mut self.skip) && (1..=MAX_LINE).contains(&(end - start)) {
                    return Ok(Some(String::from_utf8_lossy(&self.buffer[start..end]).into_owned()));
                }
            }
            self.buffer.drain(..self.start);
            if self.buffer.len() > MAX_LINE {
                self.buffer.clear();
                self.skip = true;
            }
            (self.start, self.seen) = (0, self.buffer.len());
            if self.reader.read_buf(&mut self.buffer).await? == 0 {
                return Ok(None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio::time::sleep;

    /// What the server does with each connection: it lets XG in or not, and closes it after 20 seconds.
    #[tokio::test(start_paused = true)]
    async fn waits_longer_until_the_server_lets_it_in() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Arc::new(App::of_a_test());
        let server = add_server(&app, "127.0.0.1", port.into(), Choice::default(), &[]).unwrap();
        let state = || {
            let model = app.model.lock().unwrap();
            (
                model.servers[0].common.connected,
                model.servers[0].error.as_deref().map(String::from),
            )
        };
        let refused = Some("Too many connections".to_string());
        let mut closed = Instant::now();
        // the wait before each connection
        for (n, (wait, lets_in)) in [
            (0, false),
            (15, false),
            (30, false),
            (60, true),
            (0, false),
            (15, false),
        ]
        .into_iter()
        .enumerate()
        {
            let (mut stream, _) = listener.accept().await.unwrap();
            let waited = closed.elapsed().as_secs();
            assert!((wait..wait + 10).contains(&waited), "connection {n} after {waited} s");
            if lets_in {
                stream.write_all(b":irc.lab.test 001 me :Welcome\r\n").await.unwrap();
            }
            sleep(Duration::from_secs(20)).await;
            assert_eq!(
                state(),
                (
                    lets_in,
                    if lets_in || n == 0 || n == 4 {
                        None
                    } else {
                        refused.clone()
                    }
                )
            );
            if !lets_in {
                let error = b"ERROR :Closing Link: me[me@192.0.2.7] (Too many connections)\r\n";
                stream.write_all(error).await.unwrap();
            }
            closed = Instant::now();
        }
        // one that the user edits, or switches off and on, is tried at once
        for edit in [true, false] {
            sleep(Duration::from_secs(5)).await;
            if edit {
                change_server(&app, server, "127.0.0.1", port.into(), Choice::default());
            } else {
                enable_server(&app, server, false);
                enable_server(&app, server, true);
            }
            let tried = Instant::now();
            drop(listener.accept().await.unwrap());
            assert!(tried.elapsed() < Duration::from_secs(10));
        }
        // and after that it starts over
        let tried = Instant::now();
        drop(listener.accept().await.unwrap());
        assert!((15..25).contains(&tried.elapsed().as_secs()));
    }

    #[tokio::test]
    async fn a_long_line_is_left_out() {
        for (length, read) in [(MAX_LINE, true), (MAX_LINE + 1, false), (MAX_LINE * 3, false)] {
            let long = "x".repeat(length);
            // all in one read
            let text = format!("a\r\n{long}\r\nb\r\n");
            let mut lines = Lines::new(text.as_bytes());
            lines.buffer.reserve(text.len());
            let mut found = Vec::new();
            while let Some(line) = lines.next().await.unwrap() {
                found.push(line);
            }
            let expected = if read { vec!["a", &long, "b"] } else { vec!["a", "b"] };
            assert_eq!(found, expected, "{length}");
        }
    }
}
