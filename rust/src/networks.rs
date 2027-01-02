//! How each server is searched: by a file of the folder `networks`, by a definition that XG ships, or as the
//! user set it by hand. The live search at the bots or with a search engine, and what the showcases list.

pub mod bots;
pub mod definition;
pub mod engines;
pub mod showcase;
pub mod xdcc_eu;
pub mod xdcc_search_com;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use tokio::task::JoinSet;
use tokio::time::Instant;
use uuid::Uuid;

use crate::irc::requests::{self, Before};
use crate::log::{Level, local_time_in, log};
use crate::model::{Channel, Choice, Common, Key, Model, Server};
use crate::names::Label;
use crate::newznab::without_article;
use crate::parsers::Ask;
use crate::showcases::{Grabs, Shop, Showcases, today};
use crate::{App, irc, names, parsers};
use bots::{BotSearch, Said, format_query, wait};
use definition::{Definition, bare, same};
use engines::{Engine, Row, Site};
use showcase::Showcase;

/// The nicks of a channel are there so long after the join.
const NICKS: Duration = Duration::from_secs(10);
/// How many packets are added before others get their turn.
const AT_ONCE: usize = 50;
/// The definitions that XG ships, each a file of `networks/shipped`.
const SHIPPED: [&str; 12] = [
    include_str!("networks/shipped/abandoned-irc.json"),
    include_str!("networks/shipped/abjects.json"),
    include_str!("networks/shipped/arabaphenix.json"),
    include_str!("networks/shipped/coreirc.json"),
    include_str!("networks/shipped/devilirc.json"),
    include_str!("networks/shipped/irc-files.json"),
    include_str!("networks/shipped/openjoke.json"),
    include_str!("networks/shipped/pureirc.json"),
    include_str!("networks/shipped/rizon.json"),
    include_str!("networks/shipped/scenep2p.json"),
    include_str!("networks/shipped/terrachat.json"),
    include_str!("networks/shipped/williamgattone.json"),
];

pub struct Network {
    /// the name of its file, empty without one
    pub file: String,
    /// the server it was made for; none for that of a file
    server: Option<Uuid>,
    pub definition: Definition,
    /// how its bots are asked
    search: Option<Mutex<BotSearch>>,
    showcases: Vec<Showcase>,
    /// what they list, of all networks
    listed: Option<Arc<Mutex<Showcases>>>,
    /// the server whose channels XG is in, and from when it can be searched; none while it is in none
    /// The connection goes on when the user changes how the server is searched.
    ready: Arc<Mutex<Option<(Uuid, Instant)>>>,
}

/// What to ask an engine, and for which networks, with their servers.
struct Page {
    engine: &'static Engine,
    url: String,
    query: String,
    networks: Vec<(Uuid, Arc<Network>)>,
}

pub struct Networks {
    /// Those of the files, then one for each other server. Locked after the model.
    all: RwLock<Vec<Arc<Network>>>,
    /// without those that a file replaces
    pub shipped: Vec<Definition>,
    /// none before the start
    pub showcases: Option<Arc<Mutex<Showcases>>>,
    pub grabs: Grabs,
    /// one for each search engine
    pub sites: [Site; 2],
}

impl Default for Networks {
    fn default() -> Networks {
        Networks {
            all: Default::default(),
            shipped: Vec::new(),
            showcases: None,
            grabs: Grabs::default(),
            sites: [&xdcc_eu::ENGINE, &xdcc_search_com::ENGINE].map(Site::new),
        }
    }
}

impl Network {
    fn new(file: &str, definition: Definition) -> Result<Network, String> {
        Ok(Network {
            file: file.into(),
            server: None,
            search: BotSearch::new(&definition).map(Mutex::new),
            showcases: definition
                .showcases
                .iter()
                .map(Showcase::new)
                .collect::<Result<_, _>>()?,
            definition,
            listed: None,
            ready: Arc::default(),
        })
    }

    fn is_searched(&self) -> bool {
        self.search.is_some() || self.definition.engine().is_some()
    }

    fn is_ready(&self) -> bool {
        self.ready
            .lock()
            .unwrap()
            .is_some_and(|(_, ready)| Instant::now() >= ready)
    }

    /// XG joined a channel. Who searches the moment he joins looks like a bot.
    pub fn joined(&self, server: Uuid) {
        let mut ready = self.ready.lock().unwrap();
        if ready.is_some_and(|(of, _)| of == server) {
            return;
        }
        let wait = match &self.definition.search {
            Some(search) => Duration::from_secs(search.warmup_seconds as u64),
            None => NICKS,
        };
        *ready = Some((server, Instant::now() + wait));
        if self.is_searched() {
            let time = &local_time_in(wait)[11..];
            let message = format!("search {} starts at {time}", self.definition.id);
            log(Level::Info, "IrcConnection", &message);
        }
    }

    /// A server that the user removed may end after the one he added in its place joined.
    pub fn disconnected(&self, server: Uuid) {
        self.ready.lock().unwrap().take_if(|(of, _)| *of == server);
    }

    /// The bot to ask now, and what. `users` gives who is in a channel.
    pub fn tick(&self, users: impl Fn(&str) -> Vec<String>) -> Option<(String, String)> {
        let search = self.search.as_ref().filter(|_| self.is_ready())?;
        let all = || {
            self.definition
                .channels
                .iter()
                .flat_map(|channel| users(channel))
                .collect()
        };
        search.lock().unwrap().tick(all)
    }

    /// Reads what a nick said in a channel, or to XG alone. None when it is for the parsers, and
    /// not the answer to a search or a line of a showcase: "nothing found, try XDCC LIST" would make XG do that.
    pub fn reads(
        &self,
        model: &mut Model,
        (s, c): (usize, usize),
        private: bool,
        nick: &str,
        text: &str,
    ) -> Option<(Vec<Ask>, Before)> {
        if private {
            let search = self.search.as_ref()?;
            let said = search.lock().unwrap().heard(nick, text);
            return match said {
                Said::Pack(id, name) => Some(requests::add_packet(model, (s, c), nick, id, &name, None)),
                Said::Other => None,
                _ => Some(Default::default()),
            };
        }
        let channel = model.servers[s].channels[c].common.name();
        let from = self.showcases.iter().find(|showcase| showcase.is_from(channel, nick));
        let (Some(showcase), Some(showcases)) = (from, &self.listed) else {
            return None;
        };
        if let Some(release) = showcase.read(nick, text, today())? {
            let shop = Shop {
                network: self.definition.id.clone(),
                host: model.servers[s].common.name().into(),
                channel: channel.into(),
                pattern: showcase.pattern.clone(),
            };
            let what = format!("{} {} ({})", shop.network, release.title, release.label.name());
            if showcases.lock().unwrap().heard(release, shop, nick) {
                log(Level::Info, "AParser", &format!("Showcase: heard {what}"));
            }
        }
        Some(Default::default())
    }
}

impl Networks {
    /// Reads the files, and gives the model their servers and channels. Before anything connects.
    pub fn load(folder: &str, model: &mut Model) -> Networks {
        let read = |json: &&str| Definition::read(json).expect("XG ships only right definitions");
        let shipped = SHIPPED.iter().filter_map(read).collect();
        Networks::load_with(folder, model, shipped)
    }

    fn load_with(folder: &str, model: &mut Model, mut shipped: Vec<Definition>) -> Networks {
        let mut files = read_all(&format!("{folder}networks"));
        shipped.retain(|shipped| {
            let is_it = |file: &Network| file.definition.id == shipped.id || file.definition.host() == shipped.host();
            !files.iter().any(is_it)
        });
        link(model, &files, &shipped);
        apply(model, &files, &format!("{folder}networks.hosts"));
        let days = crate::environment::variable("XG_SHOWCASE_DAYS");
        let showcases = Arc::new(Mutex::new(Showcases::open(folder, days)));
        for network in &mut files {
            network.listed = Some(showcases.clone());
        }
        let networks = Networks {
            shipped,
            showcases: Some(showcases),
            ..Networks::default()
        };
        for network in &files {
            networks.warn_of_proxies(&network.definition);
        }
        *networks.all.write().unwrap() = files.into_iter().map(Arc::new).collect();
        for server in &model.servers {
            networks.set(server);
        }
        networks
    }

    pub fn all(&self) -> Vec<Arc<Network>> {
        self.all.read().unwrap().clone()
    }

    /// Follows a server that is new, or that the user changed. A file with its host wins.
    pub fn set(&self, server: &Server) {
        let (name, guid) = (server.common.name(), server.common.guid);
        let mut all = self.all.write().unwrap();
        let old = all.iter().position(|network| network.server == Some(guid));
        let old = old.map(|at| all.remove(at));
        if all
            .iter()
            .any(|n| n.server.is_none() && same(&n.definition.host(), name))
        {
            return;
        }
        let choice = server.choice.clone().unwrap_or_default();
        let shipped = self
            .shipped
            .iter()
            .find(|d| Some(&*d.id) == choice.definition.as_deref());
        let mut definition = match shipped {
            Some(shipped) => shipped.clone(),
            None => Definition::by_hand(name, server.port, &choice),
        };
        // it may have ircs:// before the host
        definition.server.host = name.into();
        self.warn_of_proxies(&definition);
        let mut network = Network::new("", definition).expect("its expressions were read before");
        network.server = Some(guid);
        network.listed = self.showcases.clone();
        if let Some(old) = old {
            network.ready = old.ready.clone();
        }
        all.push(Arc::new(network));
    }

    pub fn remove(&self, server: Uuid) {
        self.all
            .write()
            .unwrap()
            .retain(|network| network.server != Some(server));
    }

    /// Whether a definition says how a server is searched, and not the user.
    pub fn is_defined(&self, server: &Server) -> bool {
        let choice = server.choice.as_ref().and_then(|choice| choice.definition.as_deref());
        self.shipped.iter().any(|d| Some(&*d.id) == choice)
            || self
                .of(server.common.name())
                .is_some_and(|network| network.server.is_none())
    }

    fn site(&self, engine: &Engine) -> &Site {
        let site = self.sites.iter().find(|site| site.engine.name == engine.name);
        site.expect("each engine has its site")
    }

    pub fn of(&self, server: &str) -> Option<Arc<Network>> {
        let is_it = |network: &&Arc<Network>| same(&network.definition.host(), server);
        self.all.read().unwrap().iter().find(is_it).cloned()
    }

    fn warn_of_proxies(&self, definition: &Definition) {
        let Some((engine, _)) = definition.engine() else { return };
        if self.site(engine).is_used.swap(true, Ordering::Relaxed) {
            return;
        }
        for name in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
            if crate::environment::variable(name).is_some_and(|proxy| !proxy.is_empty()) {
                let message = format!("XG does not use the proxy of {name}: it asks {} itself", engine.name);
                return log(Level::Warn, engine.logger, &message);
            }
        }
    }

    /// Nobody waits for the bots any more.
    pub fn stop(&self) {
        for search in self.all().iter().filter_map(|network| network.search.as_ref()) {
            search.lock().unwrap().clear();
        }
    }
}

/// The usable files of the folder. What is wrong with the others is logged.
fn read_all(folder: &str) -> Vec<Network> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let mut paths: Vec<_> = entries.map(|entry| entry.path()).collect();
    paths.retain(|path| path.is_file() && path.to_string_lossy().ends_with(".json"));
    paths.sort();
    let mut networks: Vec<Network> = Vec::new();
    for path in paths {
        let file = path.file_name().unwrap_or_default().to_string_lossy();
        let say = |level, what: String| {
            log(
                level,
                "NetworkDefinitions",
                &format!("network definition {file} {what}"),
            );
        };
        let json = std::fs::read(&path).map_err(|error| format!("can not be read: {error}"));
        let definition = json.and_then(|json| Definition::read(&String::from_utf8_lossy(&json)));
        let network = match definition {
            Ok(Some(definition)) => Network::new(&file, definition),
            Ok(None) => {
                say(Level::Info, "is disabled".into());
                continue;
            }
            Err(error) => Err(error),
        };
        let network = match network {
            Ok(network) => network,
            Err(error) => {
                say(Level::Error, error);
                continue;
            }
        };
        let (id, host) = (&network.definition.id, network.definition.host());
        if networks
            .iter()
            .any(|n| n.definition.id == *id || n.definition.host() == host)
        {
            let error = format!("is not used: another file already defines {id} or {host}");
            say(Level::Error, error);
            continue;
        }
        say(
            Level::Info,
            format!("loaded: {id} on {host}:{}", network.definition.server.port),
        );
        if !network.showcases.is_empty() && !network.is_searched() {
            let what = "has showcases but no search, xdccEu or xdccSearchCom: an item can only be grabbed when a bot announces its pack";
            say(Level::Info, what.into());
        }
        networks.push(network);
    }
    networks
}

/// Gives each server its definition: the one it has, whose host may be new in this version of XG, or for a
/// server without a choice the shipped one with its host. A server keeps its port, unless it moves to another
/// host without TLS.
fn link(model: &mut Model, files: &[Network], shipped: &[Definition]) {
    let say = |id: &str, what: String| {
        log(
            Level::Info,
            "NetworkDefinitions",
            &format!("network definition {id} {what}"),
        );
    };
    let mut s = 0;
    while s < model.servers.len() {
        let server = &model.servers[s];
        let (name, is_by_hand) = match &server.choice {
            Some(Choice { definition: None, .. }) => ("", true),
            _ => (server.common.name(), false),
        };
        let id = server.choice.as_ref().and_then(|choice| choice.definition.as_deref());
        let mut known = files.iter().map(|file| &file.definition).chain(shipped);
        let of_host = || shipped.iter().find(|d| same(&d.host(), bare(name)));
        let Some(definition) = known
            .find(|d| Some(&*d.id) == id)
            .or_else(of_host)
            .filter(|_| !is_by_hand)
        else {
            s += 1;
            continue;
        };
        let (host, is_tls) = (definition.host(), server.port == 6697 || bare(name) != name);
        let is_moved = !same(bare(name), bare(&host));
        let new = match bare(name) == name {
            true => host.clone(),
            false => format!("ircs://{}", bare(&host)),
        };
        if is_moved && model.server(&new).is_some() {
            say(
                &definition.id,
                format!("moved from {name} to {new}, removed server {name}"),
            );
            model.remove(Key::Server(s));
            continue;
        }
        let is_linked = id == Some(&definition.id);
        let port = if is_tls || !is_moved {
            server.port
        } else {
            definition.server.port
        };
        if is_moved || !is_linked || port != server.port {
            let name = name.to_string();
            let server = &mut model.servers[s];
            if is_moved {
                server.common.name = Some(new.clone().into());
            }
            server.port = port;
            server.choice = Some(Choice {
                definition: Some(definition.id.as_str().into()),
                ..Choice::default()
            });
            say(&definition.id, format!("is that of {name}, now {new}:{port}"));
            model.touch(Key::Server(s));
        }
        s += 1;
    }
}

/// Adds the servers and channels that are missing. What the user switched off stays off. No bot there is
/// asked for its version: it looks like a flood.
///
/// The file has the host of each network at the last start. A network that names another one now loses the
/// old server, or XG would be there twice.
fn apply(model: &mut Model, networks: &[Network], hosts_file: &str) {
    let say = |level, message: String| log(level, "NetworkDefinitions", &message);
    let about = |id: &str, what: String| say(Level::Info, format!("network definition {id} {what}"));
    let old = match std::fs::read_to_string(hosts_file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            let message = format!("network definition hosts can not be read from {hosts_file}: {error}");
            say(Level::Warn, message);
            String::new()
        }
    };
    let words = old.lines().map(|line| line.split_whitespace().collect::<Vec<_>>());
    let old: HashMap<String, String> = words
        .filter_map(|words| match words[..] {
            [id, host] => Some((id.into(), host.to_lowercase())),
            _ => None,
        })
        .collect();
    let mut lines = Vec::new();
    for (id, was) in &old {
        let Some(network) = networks.iter().find(|n| n.definition.id == *id) else {
            // for the start that reads its file again
            lines.push(format!("{id} {was}\n"));
            continue;
        };
        if networks.iter().any(|n| n.definition.host() == *was) {
            continue;
        }
        if let Some(s) = model.server(was) {
            model.remove(Key::Server(s));
            let host = network.definition.host();
            about(id, format!("moved from {was} to {host}, removed server {was}"));
        }
    }
    for network in networks {
        let (definition, host) = (&network.definition, network.definition.host());
        let (id, port) = (&definition.id, definition.server.port);
        lines.push(format!("{id} {host}\n"));
        let s = match model.server(&host) {
            Some(s) => s,
            None => {
                let mut common = Common::new(&host);
                common.enable(true);
                model.servers.push(Server {
                    common,
                    port,
                    choice: None,
                    error: None,
                    channels: Vec::new(),
                });
                about(id, format!("added server {host}:{port}"));
                let s = model.servers.len() - 1;
                model.added(Key::Server(s));
                s
            }
        };
        if model.servers[s].port != port {
            let old = std::mem::replace(&mut model.servers[s].port, port);
            about(id, format!("changed the port of {host} from {old} to {port}"));
            model.touch(Key::Server(s));
        }
        for name in &definition.channels {
            let channels = &mut model.servers[s].channels;
            match channels.iter().position(|channel| same(channel.common.name(), name)) {
                Some(c) => {
                    if std::mem::take(&mut channels[c].ask_for_version) {
                        model.touch(Key::Channel(s, c));
                    }
                }
                None => {
                    let mut channel = Channel::new(&name.to_lowercase());
                    channel.common.enable(true);
                    channels.push(channel);
                    let c = channels.len() - 1;
                    about(id, format!("added channel {name}"));
                    model.added(Key::Channel(s, c));
                }
            }
        }
    }
    if let Err(error) = std::fs::write(hosts_file, lines.concat()) {
        let message = format!("network definition hosts can not be saved in {hosts_file}: {error}");
        say(Level::Warn, message);
    }
}

/// Asks the networks for a title, and returns when the bots and the engines answered or after `wait`: the
/// packets they named are in the model then. `labels` are what is wanted, all without any. A grab of a
/// showcase item names its networks in `only`, and gets a third of the daily limits.
///
/// True when each of these networks was asked and answered in time.
pub async fn search(
    app: &Arc<App>,
    title: &str,
    season: Option<i32>,
    labels: &[Label],
    wait_for: Duration,
    only: Option<&[&str]>,
) -> bool {
    let (deadline, for_grab) = (Instant::now() + wait_for, only.is_some());
    let is_asked = |network: &&Arc<Network>| only.is_none_or(|only| only.contains(&&*network.definition.id));
    let all = app.networks.all();
    let networks: Vec<&Arc<Network>> = all.iter().filter(is_asked).collect();
    let mut answered = only.is_none_or(|only| only.len() == networks.len());
    let mut requests = Vec::new();
    // one request for all networks that have the same words
    let mut pages: Vec<Page> = Vec::new();
    for network in networks {
        let definition = &network.definition;
        let server = {
            let model = app.model.lock().unwrap();
            model
                .server(&definition.host())
                .map(|s| &model.servers[s].common)
                .filter(|server| server.connected)
                .map(|server| server.guid)
        };
        let Some(server) = server.filter(|_| network.is_ready()) else {
            answered &= !network.is_searched() && (server.is_some() || !for_grab);
            continue;
        };
        let title = definition.search_title(title, season);
        if let Some(search) = &network.search {
            let asked = search.lock().unwrap().request(&title, labels, for_grab);
            // asked before, over a limit, or no bots for what is wanted
            answered &= !asked.is_empty();
            requests.extend(asked);
        } else if let Some((engine, url)) = definition.engine() {
            let query = format_query(&title, " ");
            match pages.iter_mut().find(|page| page.url == url && page.query == query) {
                _ if query.is_empty() => {}
                Some(page) => page.networks.push((server, network.clone())),
                None => pages.push(Page {
                    engine,
                    url: url.into(),
                    query,
                    networks: vec![(server, network.clone())],
                }),
            }
        }
    }

    // the bots answer meanwhile, and no engine waits for another
    let mut asked = JoinSet::new();
    for page in pages {
        asked.spawn(ask_page(app.clone(), page, deadline, for_grab));
    }
    while let Some(is_answered) = asked.join_next().await {
        answered &= is_answered.unwrap_or(false);
    }
    if requests.is_empty() {
        return answered;
    }
    let names: Vec<&str> = requests.iter().map(|(name, _)| &**name).collect();
    let say = |what: String| log(Level::Info, irc::PLUGIN, &format!("Search('{title}') {what}"));
    say(format!("waits for {}", names.join(", ")));
    for (name, answer) in requests {
        match wait(answer, deadline).await {
            Some(done) => answered &= done,
            None => {
                say(format!("answers with what is known, {name} is not complete yet"));
                return false;
            }
        }
    }
    answered
}

/// Whether an engine was asked, and gave an answer that XG can read.
async fn ask_page(app: Arc<App>, page: Page, deadline: Instant, for_grab: bool) -> bool {
    let added = ask_engine(&app, &page, &page.query, deadline, for_grab).await;
    // Radarr writes L'esorcista as "lesorcista", the bots L.Esorcista: nothing found, the words apart
    let words = page.query.split(' ');
    let apart: Vec<String> = words.map(|word| without_article(word).unwrap_or(word.into())).collect();
    let apart = apart.join(" ");
    if added == Some(0) && apart != page.query {
        return ask_engine(&app, &page, &apart, deadline, for_grab).await.is_some();
    }
    added.is_some()
}

/// How many packets an engine names for these networks, which are in the model then. None when it was not
/// asked, or gave no answer that XG can read.
async fn ask_engine(app: &Arc<App>, page: &Page, query: &str, deadline: Instant, for_grab: bool) -> Option<usize> {
    let name = page.engine.name;
    let fetch = |url| engines::fetch(app.clone(), name, url);
    let site = app.networks.site(page.engine);
    let rows = site.search(&page.url, query, deadline, for_grab, fetch).await?;
    let (mut total, mut lines) = (0, Vec::new());
    for (server, network) in &page.networks {
        let (added, line) = add_rows(app, *server, &network.definition, name, &rows).await;
        total += added;
        lines.push(line);
    }
    let message = format!(
        "{name} '{query}': {} packs, {}; the others are on other networks or channels, or their bot is not there",
        rows.len(),
        lines.join(", ")
    );
    log(Level::Info, irc::PLUGIN, &message);
    Some(total)
}

/// Who XG sees in some channels.
struct Seen {
    /// for each row, whether its bot is in its channel
    present: Vec<bool>,
    users: usize,
    /// a few nicks that look like bots
    bots: Vec<String>,
}

/// Whether a wanted packet has the number of a row, and another name.
fn is_wanted_as_another(channel: &Channel, row: &Row) -> bool {
    let Some(b) = channel.bot(&row.bot) else { return false };
    let mut packets = channel.bots[b].packets.iter();
    let packet = packets.find(|packet| packet.id == row.pack && packet.common.enabled);
    packet.is_some_and(|packet| packet.common.name() != names::packet_name(&row.name))
}

/// Adds the packets of the rows that belong to a network: on its server, in one of its channels, from a
/// bot that is there now, as `engine` keeps bots that left for days. How many, and what the log says.
async fn add_rows(app: &App, server: Uuid, definition: &Definition, engine: &str, rows: &[Row]) -> (usize, String) {
    let host = definition.host();
    let host = bare(&host);
    let channels: Vec<String> = {
        let model = app.model.lock().unwrap();
        let s = model.find_server(server);
        let channels = s.into_iter().flat_map(|s| &model.servers[s].channels);
        channels.map(|channel| channel.common.name().into()).collect()
    };
    let is_ours = |row: &&Row| channels.iter().any(|channel| same(channel, &row.channel));
    let (own, others): (Vec<&Row>, Vec<&Row>) = rows.iter().filter(is_ours).partition(|row| same(&row.host, host));
    let wanted: Vec<(String, String)> = own.iter().map(|row| (row.channel.clone(), row.bot.clone())).collect();
    let look = move |client: &irc::Client| {
        let present: Vec<bool> = wanted.iter().map(|(channel, bot)| client.sees(channel, bot)).collect();
        let (mut users, mut bots) = (HashSet::new(), Vec::new());
        if !present.contains(&true) {
            let channels: HashSet<String> = wanted.iter().map(|(channel, _)| channel.to_lowercase()).collect();
            users = channels.iter().flat_map(|channel| client.users(channel)).collect();
            bots = users.iter().filter(|nick| nick.contains('|')).cloned().collect();
            bots.sort_unstable();
            bots.truncate(5);
        }
        Seen {
            present,
            users: users.len(),
            bots,
        }
    };
    let seen = match own.is_empty() {
        true => None,
        false => irc::look(app, server, look).await,
    };
    let seen = seen.unwrap_or_else(|| Seen {
        present: vec![false; own.len()],
        users: 0,
        bots: Vec::new(),
    });

    let mut added = 0;
    let mut absent: Vec<&Row> = Vec::new();
    let rows: Vec<(&Row, bool)> = own.into_iter().zip(seen.present).collect();
    for rows in rows.chunks(AT_ONCE) {
        {
            let mut model = app.model.lock().unwrap();
            // none when the user removed it meanwhile
            let Some(s) = model.find_server(server) else { break };
            for (row, present) in rows {
                match model.servers[s].channel(&row.channel).filter(|_| *present) {
                    Some(c) => {
                        // only the bot itself says that a wanted packet is another file now
                        if !is_wanted_as_another(&model.servers[s].channels[c], row) {
                            parsers::add_packet(&mut model, s, c, &row.bot, row.pack, &row.name, row.size);
                        }
                        added += 1;
                    }
                    None => absent.push(row),
                }
            }
        }
        tokio::task::yield_now().await;
    }

    let mut line = format!("{added} for {}", definition.id);
    if added > 0 {
        return (added, line);
    }
    // a host that the engine writes in another way keeps every row out; it may also be another network
    let mut hosts: Vec<&str> = Vec::new();
    for row in others {
        if hosts.len() < 3 && !hosts.iter().any(|host| same(host, &row.host)) {
            hosts.push(&row.host);
        }
    }
    if !hosts.is_empty() {
        line += &format!(" ({engine} has channels of the same name on {})", hosts.join(", "));
    }
    // without their names a listed pack looks lost
    let mut names: Vec<String> = Vec::new();
    for row in &absent {
        let name = format!("{} in {}", row.bot, row.channel);
        if !names.contains(&name) {
            names.push(name);
        }
        if names.len() > 3 {
            names[3] = "...".into();
            break;
        }
    }
    if !names.is_empty() {
        let bots = match &seen.bots[..] {
            [] => "none looks like a bot".into(),
            bots => format!("with bots such as {}", bots.join(", ")),
        };
        line += &format!(
            " ({} from bots not in the channel now: {}; XG sees {} users there, {bots})",
            absent.len(),
            names.join(", "),
            seen.users
        );
    }
    (0, line)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const ARA: &str = r##"{"id": "ara", "server": {"host": "irc.ara.it"}, "channels": ["#Ara"], "xdccEu": {}}"##;

    fn folder() -> String {
        let folder = format!(
            "{}/xg-networks-{}/",
            std::env::temp_dir().display(),
            uuid::Uuid::new_v4()
        );
        std::fs::create_dir_all(format!("{folder}networks")).unwrap();
        folder
    }

    /// Networks as their files describe them, in a model of their servers, which are connected.
    pub fn load(definitions: &[&str]) -> (Model, Networks) {
        let folder = folder();
        for (n, definition) in definitions.iter().enumerate() {
            std::fs::write(format!("{folder}networks/{n}.json"), definition).unwrap();
        }
        let mut model = Model::default();
        let networks = Networks::load(&folder, &mut model);
        std::fs::remove_dir_all(folder).unwrap();
        assert_eq!(networks.all().len(), definitions.len());
        for server in &mut model.servers {
            server.common.connected = true;
        }
        for network in networks.all() {
            *network.ready.lock().unwrap() = Some((Uuid::nil(), Instant::now()));
        }
        (model, networks)
    }

    fn names(model: &Model) -> Vec<&str> {
        model.servers.iter().map(|server| server.common.name()).collect()
    }

    #[test]
    fn only_usable_files_are_loaded() {
        let folder = folder();
        for (file, text) in [
            ("a.json", ARA.into()),
            ("b.json", "{ \"id\": ".into()),
            (
                "c.json",
                ARA.replace("ara", "off").replace("{}}", "{}, \"enabled\": false}"),
            ),
            (
                "d.json",
                ARA.replace("\"ara\"", "\"copy\"").replace("irc.ara", "IRC.Ara"),
            ),
            ("e.json", ARA.replace("irc.ara", "irc.copy")),
            ("f.txt", ARA.replace("ara", "text")),
            ("g.json", ARA.replace("ara", "last")),
        ] {
            std::fs::write(format!("{folder}networks/{file}"), text).unwrap();
        }
        std::fs::create_dir(format!("{folder}networks/z.json")).unwrap();
        let files: Vec<String> = read_all(&format!("{folder}networks"))
            .into_iter()
            .map(|n| n.file)
            .collect();
        assert_eq!(files, ["a.json", "g.json"]);
        assert!(read_all(&format!("{folder}missing")).is_empty());
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn servers_and_channels_are_added() {
        let (folder, mut model) = (folder(), Model::default());
        let hosts = format!("{folder}networks.hosts");
        for host in ["irc.old.net", "irc.shared.net", "irc.disabled.net", "irc.hand.net"] {
            let mut channel = Channel::new("#ara");
            channel.ask_for_version = true;
            model.servers.push(Server {
                common: Common::new(host),
                port: 6697,
                choice: None,
                error: None,
                channels: vec![channel],
            });
        }
        let old = "ara IRC.Old.net\ncopy irc.shared.net\ndisabled irc.disabled.net\nbroken\n";
        std::fs::write(&hosts, old).unwrap();
        let network = |id: &str, host: &str| {
            let json = ARA.replace("\"ara\"", &format!("\"{id}\"")).replace("irc.ara.it", host);
            Network::new("", Definition::read(&json).unwrap().unwrap()).unwrap()
        };
        let networks = [
            network("ara", "irc.ara.it"),
            network("copy", "irc.copy.net"),
            network("other", "irc.shared.net"),
        ];
        let old = model.servers[0].common.guid;
        apply(&mut model, &networks, &hosts);
        // the server of `ara` moved; the old one of `copy` is that of `other` now
        let all = [
            "irc.shared.net",
            "irc.disabled.net",
            "irc.hand.net",
            "irc.ara.it",
            "irc.copy.net",
        ];
        assert_eq!(names(&model), all);
        assert_eq!(model.removed, [("server", old)]);
        let of = |name: &str| &model.servers[model.server(name).unwrap()];
        assert!(of("irc.ara.it").common.enabled && of("irc.ara.it").channels[0].common.enabled);
        assert_eq!(of("irc.ara.it").channels[0].common.name(), "#ara");
        // what is off stays off, and nobody there is asked for a version
        let shared = of("irc.shared.net");
        assert!(!shared.common.enabled && !shared.channels[0].common.enabled);
        assert_eq!((shared.port, shared.channels.len()), (6667, 1));
        assert!(!shared.channels[0].ask_for_version);
        assert!(of("irc.hand.net").channels[0].ask_for_version);
        let mut lines: Vec<String> = std::fs::read_to_string(&hosts)
            .unwrap()
            .lines()
            .map(Into::into)
            .collect();
        lines.sort();
        let expected = [
            "ara irc.ara.it",
            "copy irc.copy.net",
            "disabled irc.disabled.net",
            "other irc.shared.net",
        ];
        assert_eq!(lines, expected);
        apply(&mut model, &networks, &hosts);
        // neither without the file, nor when it can not be written
        apply(&mut model, &networks[..1], &format!("{folder}missing/hosts"));
        assert_eq!(names(&model), all);
        std::fs::remove_dir_all(folder).unwrap();
    }

    fn by_hand(name: &str, port: i32, choice: Option<Choice>) -> Server {
        Server {
            common: Common::new(name),
            port,
            choice,
            error: None,
            channels: vec![Channel::new("#mine")],
        }
    }

    fn chosen(id: &str) -> Option<Choice> {
        Some(Choice {
            definition: Some(id.into()),
            ..Choice::default()
        })
    }

    /// What XG ships in these tests.
    fn ships(ids_and_hosts: &[(&str, &str)]) -> Vec<Definition> {
        let read = |(id, host): &(&str, &str)| {
            let json = ARA.replace("\"ara\"", &format!("\"{id}\"")).replace("irc.ara.it", host);
            Definition::read(&json).unwrap().unwrap()
        };
        ids_and_hosts.iter().map(read).collect()
    }

    fn servers(model: &Model) -> Vec<(&str, i32, Option<&str>)> {
        let servers = model.servers.iter();
        let of = servers.map(|s| {
            (
                s.common.name(),
                s.port,
                s.choice.as_ref().and_then(|c| c.definition.as_deref()),
            )
        });
        of.collect()
    }

    #[test]
    fn a_server_gets_the_definition_with_its_host() {
        let folder = folder();
        let mut model = Model::default();
        for (name, port, choice) in [
            ("irc.ara.it", 6668, None),
            ("ircs://irc.two.net", 6697, None),
            ("irc.three.net", 6667, Some(Choice::default())),
            ("irc.other.net", 6667, None),
        ] {
            model.servers.push(by_hand(name, port, choice));
        }
        let shipped = ships(&[
            ("ara", "irc.ara.it"),
            ("two", "irc.two.net"),
            ("three", "irc.three.net"),
        ]);
        let networks = Networks::load_with(&folder, &mut model, shipped);
        let expected = [
            ("irc.ara.it", 6668, Some("ara")),
            ("ircs://irc.two.net", 6697, Some("two")),
            ("irc.three.net", 6667, None),
            ("irc.other.net", 6667, None),
        ];
        assert_eq!(servers(&model), expected);
        // no channel is joined that the user did not choose
        assert!(model.servers.iter().all(|server| server.channels.len() == 1));
        let is_searched = |name| networks.of(name).unwrap().is_searched();
        let searched = expected.map(|(name, ..)| is_searched(name));
        assert_eq!(searched, [true, true, false, false]);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_file_wins_over_what_xg_ships() {
        let folder = folder();
        std::fs::write(format!("{folder}networks/a.json"), ARA).unwrap();
        let mut model = Model::default();
        model.servers.push(by_hand("irc.ara.it", 6667, chosen("same-host")));
        let shipped = || {
            ships(&[
                ("ara", "irc.same-id.net"),
                ("same-host", "irc.ara.it"),
                ("other", "irc.other.net"),
            ])
        };
        let networks = Networks::load_with(&folder, &mut model, shipped());
        let left: Vec<&str> = networks.shipped.iter().map(|d| &*d.id).collect();
        assert_eq!((left, networks.all().len()), (vec!["other"], 1));
        assert_eq!(networks.of("irc.ara.it").unwrap().file, "a.json");
        assert_eq!(model.servers[0].channels.len(), 2);
        // without the file the server, its channels and what XG ships are left
        std::fs::remove_file(format!("{folder}networks/a.json")).unwrap();
        let networks = Networks::load_with(&folder, &mut model, shipped());
        assert_eq!(servers(&model), [("irc.ara.it", 6667, Some("same-host"))]);
        assert_eq!(model.servers[0].channels.len(), 2);
        assert_eq!(networks.of("irc.ara.it").unwrap().definition.id, "same-host");
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_server_follows_the_new_host_of_its_definition() {
        let folder = folder();
        let mut model = Model::default();
        model.servers.push(by_hand("irc.old.it", 6697, chosen("ara")));
        let guid = model.servers[0].common.guid;
        let networks = Networks::load_with(&folder, &mut model, ships(&[("ara", "irc.ara.it")]));
        assert_eq!(servers(&model), [("irc.ara.it", 6697, Some("ara"))]);
        assert_eq!(
            (model.servers[0].common.guid, model.servers[0].channels.len()),
            (guid, 1)
        );
        assert!(networks.of("irc.ara.it").unwrap().is_searched() && networks.of("irc.old.it").is_none());
        std::fs::remove_dir_all(folder).unwrap();
    }

    fn row(host: &str, channel: &str, bot: &str, pack: i32) -> Row {
        Row {
            host: host.into(),
            channel: channel.into(),
            bot: bot.into(),
            pack,
            size: Some(1 << 20),
            name: format!("Some.Show.1x{pack:02}.mkv"),
        }
    }

    #[tokio::test]
    async fn rows_of_bots_that_are_there_become_packets() {
        let (mut model, networks) = load(&[ARA]);
        let app = App::for_test(Model::default(), networks);
        let network = app.networks.all().remove(0);
        let definition = &network.definition;
        let nicks = |nicks| format!(":irc 353 xg = #ara :xg {nicks}");
        let join = [":irc 001 xg :Hi", ":xg!x@y JOIN #ara"];
        app.irc
            .knows(&mut model, 0, &[join[0], join[1], &nicks("ArA|Tv|01 @ArA|Tv|02")]);
        let ara = model.servers[0].common.guid;
        *app.model.lock().unwrap() = model;
        let rows = [
            row("IRC.ara.it", "#ARA", "ara|tv|01", 1),
            row("irc.ara.it", "#ara", "ArA|Tv|02", 2),
            row("irc.ara.it", "#ara", "ArA|Tv|09", 3),
            row("irc.ara.it", "#other", "ArA|Tv|01", 4),
            row("irc.other.it", "#ara", "ArA|Tv|01", 5),
        ];
        assert_eq!(
            add_rows(&app, ara, definition, "xdcc.eu", &rows).await,
            (2, "2 for ara".into())
        );
        let packets = |app: &App| {
            let model = app.model.lock().unwrap();
            let bots = model.servers[0].channels[0].bots.iter();
            let packets = bots.flat_map(|bot| bot.packets.iter().map(move |p| (bot.common.connected, p.id, p.size)));
            packets.collect::<Vec<_>>()
        };
        assert_eq!(packets(&app), [(true, 1, 1 << 20), (true, 2, 1 << 20)]);

        // a wanted packet keeps its name and stays wanted, any other gets the new one
        app.model.lock().unwrap().servers[0].channels[0].bots[0].packets[0]
            .common
            .enabled = true;
        let mut others = [
            row("irc.ara.it", "#ara", "ArA|Tv|01", 1),
            row("irc.ara.it", "#ara", "ArA|Tv|02", 2),
        ];
        for row in &mut others {
            row.name = "Other.Show.1x01.mkv".into();
        }
        assert_eq!(add_rows(&app, ara, definition, "xdcc.eu", &others).await.0, 2);
        let of = |b: usize| {
            let packet = &app.model.lock().unwrap().servers[0].channels[0].bots[b].packets[0];
            (packet.common.enabled, packet.title().to_string())
        };
        assert_eq!(of(0), (true, "Some.Show.1x01.mkv".into()));
        assert_eq!(of(1), (false, "Other.Show.1x01.mkv".into()));

        let (count, line) = add_rows(&app, ara, definition, "xdcc.eu", &rows[2..]).await;
        let expected = "0 for ara (xdcc.eu has channels of the same name on irc.other.it) (1 from bots not in the channel \
                        now: ArA|Tv|09 in #ara; XG sees 3 users there, with bots such as ArA|Tv|01, ArA|Tv|02)";
        assert_eq!((count, &*line), (0, expected));

        // no other nick is in the log
        let mut model = std::mem::take(&mut *app.model.lock().unwrap());
        app.irc.knows(&mut model, 0, &[join[0], join[1], &nicks("mario luigi")]);
        *app.model.lock().unwrap() = model;
        let gone: Vec<Row> = (1..6)
            .map(|n| row("irc.ara.it", "#ara", &format!("Bot{}", n / 2), n))
            .collect();
        let expected = "0 for ara (5 from bots not in the channel now: Bot0 in #ara, Bot1 in #ara, Bot2 in #ara; \
                        XG sees 3 users there, none looks like a bot)";
        assert_eq!(add_rows(&app, ara, definition, "xdcc.eu", &gone).await.1, expected);
        assert_eq!(add_rows(&app, ara, definition, "xdcc.eu", &[]).await.1, "0 for ara");
        let hosts: Vec<Row> = (1..6).map(|n| row(&format!("h{n}"), "#ara", "b", n)).collect();
        let expected = "0 for ara (xdcc.eu has channels of the same name on h1, h2, h3)";
        assert_eq!(add_rows(&app, ara, definition, "xdcc.eu", &hosts).await.1, expected);

        // the user removes the server of a search that runs
        let mut model = std::mem::take(&mut *app.model.lock().unwrap());
        app.irc.knows(&mut model, 0, &[join[0], join[1], &nicks("ArA|Tv|01")]);
        model.remove(Key::Server(0));
        *app.model.lock().unwrap() = model;
        assert_eq!(add_rows(&app, ara, definition, "xdcc.eu", &rows[..1]).await.0, 0);
    }

    /// A site that answers each request with `page`, or never. How many it got.
    async fn site(page: Option<&'static str>) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (url, asked) = (
            format!("http://{}/s", listener.local_addr().unwrap()),
            Arc::<AtomicUsize>::default(),
        );
        let count = asked.clone();
        tokio::spawn(async move {
            let mut open = Vec::new();
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                count.fetch_add(1, Ordering::Relaxed);
                stream.read_buf(&mut Vec::with_capacity(4096)).await.unwrap();
                if let Some(page) = page {
                    let answer = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{page}", page.len());
                    stream.write_all(answer.as_bytes()).await.unwrap();
                }
                open.push(stream);
            }
        });
        (url, asked)
    }

    #[tokio::test]
    async fn an_engine_does_not_wait_for_another() {
        let good = include_str!("networks/pages/xdcc_search_com_results.html");
        let of = |id: &str, host: &str, key: &str| {
            let json = r##"{"id": "ID", "server": {"host": "HOST"}, "channels": ["#elitewarez"], "KEY": {}}"##;
            json.replace("ID", id).replace("HOST", host).replace("KEY", key)
        };
        // the first never answers, or gives a page that XG can not read
        for first in [None, Some("<html>new</html>")] {
            let ((old, old_asked), (new, new_asked)) = (site(first).await, site(Some(good)).await);
            let files = [
                of("old", "irc.old.net", "xdccEu"),
                of("core", "irc.coreirc.net", "xdccSearchCom"),
                of("rizon", "irc.rizon.net", "xdccSearchCom"),
            ];
            let (mut model, mut networks) = load(&files.each_ref().map(|file| &**file));
            for network in networks.all.get_mut().unwrap() {
                let definition = &mut Arc::get_mut(network).unwrap().definition;
                for (page, url) in [(&mut definition.xdcc_eu, &old), (&mut definition.xdcc_search_com, &new)] {
                    if let Some(page) = page {
                        page.url = Some(url.clone());
                    }
                }
            }
            let app = App::for_test(Model::default(), networks);
            for s in 1..3 {
                let nicks = ":irc 353 xg = #elitewarez :xg [ewg]modek [ewg]-b-xtrem";
                let lines = [":irc 001 xg :Hi", ":xg!x@y JOIN #elitewarez", nicks];
                app.irc.knows(&mut model, s, &lines);
            }
            *app.model.lock().unwrap() = model;
            let app = Arc::new(app);
            let search = search(&app, "Ocean's", None, &[], Duration::from_secs(4), None);
            let packets = || {
                let model = app.model.lock().unwrap();
                let bots = |server: &Server| server.channels[0].bots.iter().map(|bot| bot.packets.len()).sum();
                model.servers.iter().map(bots).collect::<Vec<usize>>()
            };
            let come = async {
                while packets() != [0, 1, 1] {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            let come = tokio::time::timeout(Duration::from_secs(3), come);
            let (answered, come) = tokio::join!(search, come);
            assert!(!answered && come.is_ok(), "{first:?}: {:?}", packets());
            // one request for both networks of the second; the pack that both have counts once
            assert_eq!(
                [old_asked, new_asked].map(|asked| asked.load(Ordering::Relaxed)),
                [1, 1]
            );
            let unreadable = app.networks.sites.each_ref().map(Site::is_unreadable);
            assert_eq!(unreadable, [first.is_some(), false]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_what_is_said_to_xg_alone_is_an_answer() {
        let bots = r##"{"id": "lab", "server": {"host": "irc.lab"}, "channels": ["#lab"],
            "search": {"noResult": "nulla", "jitterSeconds": 0},
            "botGroups": [{"name": "tv", "nick": "^Bot$", "categories": ["tv"]}]}"##;
        let (mut model, networks) = load(&[bots]);
        let network = &networks.all()[0];
        let search = network.search.as_ref().unwrap();
        let answer = search.lock().unwrap().request("Show", &[], false).remove(0).1;
        network.disconnected(Uuid::nil());
        let (old, server) = (Uuid::new_v4(), model.servers[0].common.guid);
        assert!(network.tick(|_| vec!["Bot".into()]).is_none(), "not in the channel yet");
        network.joined(old);
        tokio::time::advance(Duration::from_secs(1)).await;
        // the user removed the server and added it again: the old connection ends last
        network.joined(server);
        network.disconnected(old);
        tokio::time::advance(Duration::from_secs(119)).await;
        // another join does not start it again
        network.joined(server);
        assert!(network.tick(|_| vec!["Bot".into()]).is_none());
        tokio::time::advance(Duration::from_secs(1)).await;
        let asked = network.tick(|_| vec!["Bot".into()]);
        assert_eq!(asked, Some(("Bot".into(), "xdcc search show".into())));
        let pack = " - Pack #7 matches, \"Show.1x01.mkv\"";
        assert!(network.reads(&mut model, (0, 0), false, "Bot", pack).is_none());
        assert!(model.servers[0].channels[0].bots.is_empty());
        assert!(network.reads(&mut model, (0, 0), true, "Bot", pack).is_some());
        let bot = &model.servers[0].channels[0].bots[0];
        assert!(bot.common.connected);
        assert_eq!((bot.packets[0].id, bot.packets[0].title()), (7, "Show.1x01.mkv"));
        let packet = &mut model.servers[0].channels[0].bots[0].packets[0];
        packet.common.enabled = true;
        let guid = packet.common.guid;
        let renamed = network.reads(&mut model, (0, 0), true, "Bot", &pack.replace("01", "02"));
        assert_eq!(renamed.unwrap().0, [Ask::Disabled(guid)]);
        assert!(
            network
                .reads(&mut model, (0, 0), true, "Bot", "nulla, try XDCC LIST")
                .is_some()
        );
        assert_eq!(wait(answer, Instant::now()).await, Some(true));
        network.disconnected(server);
        assert!(!network.is_ready());
    }
}
