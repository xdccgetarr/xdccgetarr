//! The login: the username and the web password, the tickets of the cookie, the lockout after wrong
//! passwords, the reset of a lost password.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::constant_time::verify_slices_are_equal;
use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::{hmac, pbkdf2, rand};
use axum::http::{HeaderMap, StatusCode, header::SET_COOKIE};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use serde_json::{Value, json};
use tokio::sync::{OnceCell, Semaphore};
use tokio::time::{sleep, timeout};

use crate::body::Body;
use crate::environment::{canonical, username};
use crate::log::{Level, log, log_for_console};
use crate::policy::{Caller, Policy};
use crate::settings::{Settings, make_private, write_private};
use crate::web::{answer, blocking, error};

/// the web password of a new XG, and of one whose Password was emptied
pub const DEFAULT_PASSWORD: &str = "xgisgreat";
const DEFAULT_USERNAME: &str = "xdccgetarr";
const ITERATIONS: NonZeroU32 = NonZeroU32::new(220_000).unwrap();
const COOKIE: &str = "xg.password";
/// of a ticket, in seconds: a cookie with Remember Me lives as long
const LIFETIME: i64 = 7 * 24 * 3600;
/// what a wrong password waits for its answer
const WRONG_DELAY: Duration = Duration::from_secs(1);
/// of an address
const MAX_FAILURES: u32 = 5;
/// of all addresses of an IPv6 network: a host has as many of them as it wants
const MAX_NETWORK_FAILURES: u32 = 20;
/// how many addresses of an IPv6 network may ask for a reset within a minute
const MAX_NETWORK_RESETS: usize = 5;
const LOCKOUT: i64 = 5 * 60 * 1000;
/// of each list that others can fill
const MAX_ENTRIES: usize = 10_000;
const LOGIN_FAILED: &str = "Incorrect Username or Password";
/// signs the tickets, and the restores
pub const KEY_FILE: &str = "xg.sessionkey";
/// the tickets of logouts, one to a line, each with its end
pub const LOGOUTS_FILE: &str = "xg.logouts";
pub const RESET_VARIABLE: &str = "XG__AUTH__RESETTOKEN";

/// in milliseconds, as the interface counts
fn now() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    now.as_millis() as i64
}

/// The longest password that is read.
pub const MAX_PASSWORD: usize = 4096;

pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    rand::fill(&mut bytes).expect("the system has no random numbers");
    bytes
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn equal(a: &[u8], b: &[u8]) -> bool {
    verify_slices_are_equal(a, b).is_ok()
}

fn auth_log(level: Level, message: &str) {
    log(level, "Auth", message);
}

/// A web password as xg.config has it.
#[derive(Clone, Debug, PartialEq)]
pub struct Hashed {
    hash: [u8; 32],
    salt: Vec<u8>,
    iterations: NonZeroU32,
}

impl Hashed {
    pub fn new(password: &str) -> Hashed {
        let salt = random::<16>().to_vec();
        let hash = derive(password, &salt, ITERATIONS);
        Hashed {
            hash,
            salt,
            iterations: ITERATIONS,
        }
    }

    /// None for one that nobody can log in with.
    fn from_settings(settings: &Settings) -> Option<Hashed> {
        let bytes = |name| BASE64_STANDARD.decode(settings.text(name).trim()).ok();
        let iterations = settings.number("PasswordIterations");
        Some(Hashed {
            hash: bytes("Password")?.try_into().ok()?,
            salt: bytes("PasswordSalt").filter(|salt| !salt.is_empty())?,
            iterations: NonZeroU32::new(iterations as u32).filter(|_| (10_000..=10_000_000).contains(&iterations))?,
        })
    }

    pub fn write_to(&self, settings: &mut Settings) {
        settings.set("Password", BASE64_STANDARD.encode(self.hash));
        settings.set("PasswordSalt", BASE64_STANDARD.encode(&self.salt));
        settings.set("PasswordIterations", self.iterations.to_string());
    }

    fn matches(&self, password: &str) -> bool {
        equal(&derive(password, &self.salt, self.iterations), &self.hash)
    }
}

fn derive(password: &str, salt: &[u8], iterations: NonZeroU32) -> [u8; 32] {
    let mut hash = [0; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA512,
        iterations,
        salt,
        password.as_bytes(),
        &mut hash,
    );
    hash
}

type SharedCheck = Arc<OnceCell<Check>>;

/// The username and the password of now. A change makes new ones: then every ticket is worth nothing.
struct Credentials {
    username: String,
    password: Option<Hashed>,
    is_default: bool,
    /// the Basic headers that were right, and those being checked, as keyed hashes
    basic: Mutex<HashSet<Vec<u8>>>,
    checking: Mutex<HashMap<(Vec<u8>, IpAddr), SharedCheck>>,
}

#[derive(Clone, Debug, PartialEq)]
struct Ticket {
    id: String,
    issued: i64,
    expires: i64,
    persistent: bool,
}

impl Credentials {
    fn new(username: String, password: Option<Hashed>, is_default: bool) -> Arc<Credentials> {
        Arc::new(Credentials {
            username,
            password,
            is_default,
            basic: Mutex::default(),
            checking: Mutex::default(),
        })
    }

    fn mac(&self, key: &hmac::Key, password: &Hashed, ticket: &Ticket) -> String {
        let signed = format!(
            "2\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
            self.username,
            BASE64_STANDARD.encode(&password.salt),
            BASE64_STANDARD.encode(password.hash),
            ticket.id,
            ticket.issued,
            ticket.expires,
            ticket.persistent as u8,
        );
        hex(hmac::sign(key, signed.as_bytes()).as_ref())
    }

    fn issue(&self, key: &hmac::Key, now: i64, persistent: bool, id: Option<String>) -> Option<String> {
        let issued = now / 1000;
        let ticket = Ticket {
            id: id.unwrap_or_else(|| hex(&random::<16>())),
            issued,
            expires: issued + LIFETIME,
            persistent,
        };
        let mac = self.mac(key, self.password.as_ref()?, &ticket);
        let Ticket { id, expires, .. } = &ticket;
        Some(format!("2.{id}.{issued}.{expires}.{}.{mac}", persistent as u8))
    }

    fn read(&self, key: &hmac::Key, cookie: &str, now: i64) -> Option<Ticket> {
        let password = self.password.as_ref()?;
        if cookie.len() > 200 {
            return None;
        }
        let parts: Vec<&str> = cookie.split('.').collect();
        let ["2", id, issued, expires, persistent @ ("0" | "1"), mac] = parts[..] else {
            return None;
        };
        if id.len() != 32 || !id.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
            return None;
        }
        // parse() also takes a '+'
        let number = |text: &str| text.bytes().all(|c| c.is_ascii_digit()).then(|| text.parse().ok())?;
        let ticket = Ticket {
            id: id.into(),
            issued: number(issued)?,
            expires: number(expires)?,
            persistent: persistent == "1",
        };
        let right = equal(self.mac(key, password, &ticket).as_bytes(), mac.as_bytes());
        let lives = now / 1000 < ticket.expires && ticket.expires.checked_sub(ticket.issued)? <= LIFETIME;
        (right && lives).then_some(ticket)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Check {
    Right,
    /// a Basic header that was right before: it says nothing about who else is guessing
    Remembered,
    Wrong,
    /// not looked at, as too many others are, or another one of the same address: not counted
    Skipped,
}

struct Failures {
    count: u32,
    locked_until: i64,
    expires: i64,
}

/// The addresses with wrong passwords, and their IPv6 networks.
#[derive(Default)]
struct Lockout {
    addresses: Guesses,
    networks: Guesses,
    /// those with a right password, and until when: others of their network do not lock them out
    known: HashMap<IpAddr, i64>,
}

impl Lockout {
    /// Until when the address is locked out, by itself or with its network.
    fn locked_until(&mut self, client: IpAddr, now: i64) -> Option<i64> {
        let network = network(client).filter(|_| !self.is_known(client, now));
        let of_network = network.and_then(|network| self.networks.locked_until(network, now));
        self.addresses.locked_until(client, now).max(of_network)
    }

    fn failed(&mut self, client: IpAddr, now: i64) -> Option<i64> {
        let network = network(client).filter(|_| !self.is_known(client, now));
        let of_network = network.and_then(|network| self.networks.failed(network, now, MAX_NETWORK_FAILURES));
        self.addresses.failed(client, now, MAX_FAILURES).max(of_network)
    }

    /// The others of its network may still guess.
    fn succeeded(&mut self, client: IpAddr, now: i64) {
        self.addresses.0.remove(&client);
        if network(client).is_some() {
            make_room(&mut self.known, now, |until| *until);
            self.known.insert(client, now + LIFETIME * 1000);
        }
    }

    fn is_known(&self, client: IpAddr, now: i64) -> bool {
        self.known.get(&client).is_some_and(|until| *until > now)
    }
}

/// The /64 of an IPv6 address: what one line or one home has. None where that says nothing: all devices on a
/// link share fe80::/64, and all of IPv4 is behind 64:ff9b::/96.
fn network(client: IpAddr) -> Option<IpAddr> {
    match client {
        IpAddr::V4(_) => None,
        IpAddr::V6(address)
            if matches!(
                address.segments(),
                [0xfe80, 0, 0, 0, ..] | [0x64, 0xff9b, 0, 0, 0, 0, ..]
            ) =>
        {
            None
        }
        IpAddr::V6(address) => Some(IpAddr::from((u128::from(address) >> 64 << 64).to_be_bytes())),
    }
}

/// Failures add up while each comes within LOCKOUT of the one before.
#[derive(Default)]
struct Guesses(HashMap<IpAddr, Failures>);

impl Guesses {
    fn locked_until(&mut self, client: IpAddr, now: i64) -> Option<i64> {
        if self.0.get(&client)?.expires <= now {
            self.0.remove(&client);
        }
        let until = self.0.get(&client)?.locked_until;
        (until > now).then_some(until)
    }

    /// Until when it is locked out, from the last failure of `most` on.
    fn failed(&mut self, client: IpAddr, now: i64, most: u32) -> Option<i64> {
        if self.0.get(&client).is_none_or(|failures| failures.expires <= now) {
            make_room(&mut self.0, now, |failures| failures.expires);
            let none = Failures {
                count: 0,
                locked_until: 0,
                expires: 0,
            };
            self.0.insert(client, none);
        }
        let failures = self.0.get_mut(&client)?;
        failures.count += 1;
        failures.expires = now + LOCKOUT;
        if failures.count < most {
            return None;
        }
        failures.locked_until = failures.expires;
        Some(failures.expires)
    }
}

/// In a full list the expired ones go, and with none expired the one that would be the next.
fn make_room<K: Clone + Eq + std::hash::Hash, V>(list: &mut HashMap<K, V>, now: i64, expires: fn(&V) -> i64) {
    if list.len() < MAX_ENTRIES {
        return;
    }
    list.retain(|_, value| expires(value) > now);
    if list.len() >= MAX_ENTRIES
        && let Some(next) = list
            .iter()
            .min_by_key(|(_, value)| expires(value))
            .map(|(key, _)| key.clone())
    {
        list.remove(&next);
    }
}

pub type Digest = [u8; 32];

pub fn sha256(text: &str) -> Digest {
    digest(&SHA256, text.as_bytes()).as_ref().try_into().expect("32 bytes")
}

/// The tokens that set a new password, kept as their hashes: one written to the console on request, and that
/// of the environment. Each works once.
#[derive(Default)]
struct Reset {
    issued: Option<(Digest, i64)>,
    configured: Option<Digest>,
    /// until when an address gets no other token
    requests: HashMap<IpAddr, i64>,
}

impl Reset {
    const LIFETIME: i64 = 15 * 60 * 1000;

    /// The new token of a request, if it gets one.
    fn request(&mut self, client: IpAddr, now: i64, instance: &str) -> Option<String> {
        self.requests.retain(|_, until| *until > now);
        let network_of_client = network(client);
        let others = self
            .requests
            .keys()
            .filter(|other| network(**other) == network_of_client);
        if self.requests.contains_key(&client) || network_of_client.is_some() && others.count() >= MAX_NETWORK_RESETS {
            return None;
        }
        if self.requests.len() < MAX_ENTRIES {
            self.requests.insert(client, now + 60_000);
        }
        if self.issued.is_some_and(|(_, expires)| expires > now) {
            let message = format!(
                "Auth-ResetTokenActive ip {client} a password reset token has already been issued, restart {instance} to issue another"
            );
            auth_log(Level::Info, &message);
            return None;
        }
        let token = new_token();
        self.issued = Some((sha256(&token), now + Reset::LIFETIME));
        Some(token)
    }

    /// Whether it is the issued one, and whether it is the configured one.
    fn matches(&self, token: &str, now: i64) -> (bool, bool) {
        let given = sha256(token);
        let is = |expected: Option<Digest>| expected.is_some_and(|expected| equal(&expected, &given));
        let issued = self.issued.filter(|(_, expires)| *expires > now).map(|(hash, _)| hash);
        (is(issued), is(self.configured))
    }
}

fn new_token() -> String {
    const SIGNS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let mut token = String::new();
    while token.len() < 20 {
        // a byte beyond the last whole round would make some signs likelier
        let byte = random::<1>()[0] as usize;
        if byte < 256 / SIGNS.len() * SIGNS.len() {
            token.push(SIGNS[byte % SIGNS.len()] as char);
        }
    }
    token
}

/// What the handlers know of a request.
pub struct Call {
    pub headers: HeaderMap,
    pub caller: Caller,
    /// let in by the settings or a Basic password, without the cookie
    pub authenticated: bool,
    /// cut after 64 KB and a byte
    pub body: Vec<u8>,
}

/// Every value of a header. None is left out: the server refuses a request with one that is not UTF-8.
pub fn texts<'a>(headers: &'a HeaderMap, name: &str) -> impl DoubleEndedIterator<Item = &'a str> {
    let values = headers.get_all(name).into_iter();
    values.filter_map(|value| std::str::from_utf8(value.as_bytes()).ok())
}

/// The value of a header, the first one when it is there twice; empty without one.
pub fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    texts(headers, name).next().unwrap_or("")
}

/// The last one of that name, in any case.
pub fn cookie(headers: &HeaderMap) -> &str {
    texts(headers, "cookie")
        .flat_map(|value| value.split(';'))
        .filter_map(|cookie| cookie.trim().split_once('='))
        .rfind(|(name, _)| name.eq_ignore_ascii_case(COOKIE))
        .map_or("", |(_, value)| value)
}

pub struct Login {
    policy: Mutex<Arc<Policy>>,
    /// what the environment sets it to
    username: Option<String>,
    instance: String,
    /// for one change of the settings or the credentials at a time, while it waits for the disk
    saving: Mutex<()>,
    settings: Arc<Mutex<Settings>>,
    session_key: hmac::Key,
    /// makes the hashes of the Basic headers: nobody can guess where one lands
    basic_key: hmac::Key,
    credentials: Mutex<Arc<Credentials>>,
    lockout: Mutex<Lockout>,
    /// the tickets of logouts, until they expire
    logged_out: Mutex<HashMap<String, i64>>,
    reset: Mutex<Reset>,
    /// a hash takes a processor for a while: two at once, and one for each address
    slots: Semaphore,
    hashing: Mutex<HashSet<IpAddr>>,
}

impl Login {
    pub fn new(
        shared: Arc<Mutex<Settings>>,
        policy: Policy,
        environment_username: Option<String>,
        reset_token: Option<String>,
        instance: String,
    ) -> Login {
        let warn = |level, message: &str| log(level, "Plugin", &format!("StartRun() {message}"));
        let settings = shared.lock().unwrap();
        let name = match &environment_username {
            Some(name) => name.clone(),
            None => username(settings.text("Username")).unwrap_or_else(|error| {
                warn(
                    Level::Error,
                    &format!("the Username in xg.config is wrong ({error}): the username is {DEFAULT_USERNAME}"),
                );
                DEFAULT_USERNAME.into()
            }),
        };
        let password = Hashed::from_settings(&settings);
        if password.is_none() {
            warn(
                Level::Error,
                &format!(
                    "the web password in xg.config (Password, PasswordSalt, PasswordIterations) is broken: nobody can log in. \
                     Empty Password and restart XG for the default password {DEFAULT_PASSWORD}"
                ),
            );
        }
        let is_default = password
            .as_ref()
            .is_some_and(|password| password.matches(DEFAULT_PASSWORD));
        let warn_of = |problem: String| warn(Level::Warn, &problem);
        let (session_key, logged_out) = match logouts(&settings.folder, now()) {
            Ok(logged_out) => (session_key(&settings.folder, warn_of), logged_out),
            Err(error) => {
                warn_of(format!(
                    "can not read {LOGOUTS_FILE} ({error}): a new key logs everybody out"
                ));
                let key = new_session_key(&settings.folder, warn_of);
                // the logouts of the old key
                let _ = std::fs::remove_file(format!("{}{LOGOUTS_FILE}", settings.folder));
                (key, HashMap::new())
            }
        };
        drop(settings);
        let key = |bytes: [u8; 32]| hmac::Key::new(hmac::HMAC_SHA256, &bytes);
        Login {
            policy: Mutex::new(Arc::new(policy)),
            username: environment_username,
            instance,
            saving: Mutex::default(),
            settings: shared,
            session_key: key(session_key),
            basic_key: key(random()),
            credentials: Mutex::new(Credentials::new(name, password, is_default)),
            lockout: Mutex::default(),
            logged_out: Mutex::new(logged_out),
            reset: Mutex::new(Reset {
                configured: reset_token.map(|token| sha256(&token)),
                ..Reset::default()
            }),
            slots: Semaphore::new(2),
            hashing: Mutex::default(),
        }
    }

    /// Only for a moment: every request may need them.
    pub fn settings(&self) -> MutexGuard<'_, Settings> {
        self.settings.lock().unwrap()
    }

    /// Changes settings and saves them, or leaves all as it was. It waits for the disk.
    pub fn change_settings(&self, change: impl FnOnce(&mut Settings)) -> Result<(), String> {
        let _one = self.saving.lock().unwrap();
        self.save_settings(change)
    }

    /// For who holds `saving`.
    fn save_settings(&self, change: impl FnOnce(&mut Settings)) -> Result<(), String> {
        let now = self.settings().clone();
        let next = now.changed(change)?;
        *self.settings() = next;
        Ok(())
    }

    /// That of now: a change of the settings makes a new one.
    pub fn policy(&self) -> Arc<Policy> {
        self.policy.lock().unwrap().clone()
    }

    pub fn set_policy(&self, policy: Policy) {
        *self.policy.lock().unwrap() = Arc::new(policy);
    }

    pub fn password_is_default(&self) -> bool {
        self.credentials().is_default
    }

    pub fn username(&self) -> String {
        self.credentials().username.clone()
    }

    fn credentials(&self) -> Arc<Credentials> {
        self.credentials.lock().unwrap().clone()
    }

    fn ticket(&self, headers: &HeaderMap) -> Option<Ticket> {
        self.ticket_of(cookie(headers))
    }

    fn ticket_of(&self, cookie: &str) -> Option<Ticket> {
        let ticket = self.credentials().read(&self.session_key, cookie, now())?;
        (!self.logged_out.lock().unwrap().contains_key(&ticket.id)).then_some(ticket)
    }

    pub fn is_logged_in(&self, cookie: &str) -> bool {
        self.ticket_of(cookie).is_some()
    }

    /// The ticket of a browser that logs in with Basic, for the hub: it ends with a change of the password.
    pub fn basic_ticket(&self) -> String {
        let ticket = self.credentials().issue(&self.session_key, now(), false, None);
        ticket.unwrap_or_default()
    }

    /// The new cookie of a login that is past half of its life.
    pub fn renewed(&self, headers: &HeaderMap) -> Option<String> {
        let ticket = self.ticket(headers)?;
        let now = now();
        if now / 1000 - ticket.issued <= (ticket.expires - ticket.issued) / 2 {
            return None;
        }
        let renewed = self
            .credentials()
            .issue(&self.session_key, now, ticket.persistent, Some(ticket.id))?;
        Some(login_cookie(&renewed, ticket.persistent, headers))
    }

    /// Until when the address is locked out.
    fn locked(&self, client: IpAddr) -> Option<i64> {
        let until = self.lockout.lock().unwrap().locked_until(client, now())?;
        // without the username, which is often a password in the wrong field
        auth_log(Level::Warn, &format!("Auth-Lockout ip {client}"));
        Some(until)
    }

    fn failed(&self, client: IpAddr) -> Option<i64> {
        let until = self.lockout.lock().unwrap().failed(client, now());
        auth_log(Level::Warn, &format!("Auth-Failure ip {client}"));
        until
    }

    fn succeeded(&self, client: IpAddr) {
        self.lockout.lock().unwrap().succeeded(client, now());
    }

    async fn check_password(&self, credentials: &Credentials, password: &str, client: IpAddr) -> Check {
        let Some(stored) = credentials.password.clone().filter(|_| !password.is_empty()) else {
            return Check::Wrong;
        };
        if !self.hashing.lock().unwrap().insert(client) {
            return Check::Skipped;
        }
        let check = match timeout(Duration::from_secs(5), self.slots.acquire()).await {
            Err(_) => Check::Skipped,
            // others failed while it waited
            Ok(_permit) if self.locked(client).is_some() => Check::Skipped,
            Ok(_permit) => {
                let password = password.to_string();
                match tokio::task::spawn_blocking(move || stored.matches(&password)).await {
                    Ok(true) => Check::Right,
                    _ => Check::Wrong,
                }
            }
        };
        self.hashing.lock().unwrap().remove(&client);
        check
    }

    /// The password is hashed for a wrong username too: the time does not tell which one is wrong.
    async fn check(&self, credentials: &Credentials, username: &str, password: &str, client: IpAddr) -> Check {
        let known = equal(&sha256(&canonical(username)), &sha256(&credentials.username));
        match self.check_password(credentials, password, client).await {
            Check::Right if !known => Check::Wrong,
            check => check,
        }
    }

    /// Whether an Authorization header is right: None when it is none of Basic. A wrong one is counted, and
    /// waits for its answer.
    pub async fn basic(&self, header: &str, client: IpAddr) -> Option<bool> {
        const REMEMBERED: usize = 64;
        let (username, password) = basic_credentials(header)?;
        if self.locked(client).is_some() {
            sleep(WRONG_DELAY).await;
            return Some(false);
        }
        let credentials = self.credentials();
        let key = hmac::sign(&self.basic_key, header.as_bytes()).as_ref().to_vec();
        let check = if credentials.basic.lock().unwrap().contains(&key) {
            Check::Remembered
        } else {
            // the requests of a browser's first page come at once: they share one check
            let checking = (key.clone(), client);
            let shared = credentials
                .checking
                .lock()
                .unwrap()
                .entry(checking.clone())
                .or_default()
                .clone();
            let check = *shared
                .get_or_init(|| self.check(&credentials, &username, &password, client))
                .await;
            credentials.checking.lock().unwrap().remove(&checking);
            check
        };
        match check {
            Check::Remembered => {}
            Check::Right => {
                self.succeeded(client);
                let mut basic = credentials.basic.lock().unwrap();
                if basic.len() >= REMEMBERED {
                    basic.clear();
                }
                basic.insert(key);
            }
            Check::Wrong => drop(self.failed(client)),
            Check::Skipped => {}
        }
        let right = matches!(check, Check::Right | Check::Remembered);
        if !right {
            sleep(WRONG_DELAY).await;
        }
        Some(right)
    }

    /// Whether the browser may use XG, and how it logs in.
    pub fn state(&self, call: &Call) -> Response {
        let logged_in = call.authenticated || self.ticket(&call.headers).is_some();
        let mut state = json!({
            "loggedIn": logged_in,
            "authenticationMethod": self.policy().method.to_lowercase(),
            "loginRequired": !call.authenticated,
        });
        // a stranger learns nothing of the password
        if logged_in {
            state["passwordIsDefault"] = self.credentials().is_default.into();
        }
        answer(StatusCode::OK, &state)
    }

    pub async fn login(self: &Arc<Self>, call: &Call) -> Response {
        let mut body = Body::new(&call.body);
        let (name, password) = (body.text("username", 256), body.text("password", MAX_PASSWORD));
        let persistent = body.flag("rememberMe").unwrap_or_default();
        let (Some(name), Some(password), true) = (name, password, body.wrong.is_empty()) else {
            return error(StatusCode::BAD_REQUEST, "username and password are required");
        };
        // its other fields may be large, and a refusal takes a second
        drop(body);
        let client = call.caller.client;
        if let Some(until) = self.locked(client) {
            return refused(StatusCode::UNAUTHORIZED, LOGIN_FAILED, Some(until), json!({})).await;
        }
        let mut credentials = self.credentials();
        let check = self.check(&credentials, &name, &password, client).await;
        if check != Check::Right {
            let until = (check == Check::Wrong).then(|| self.failed(client)).flatten();
            return refused(StatusCode::UNAUTHORIZED, LOGIN_FAILED, until, json!({})).await;
        }
        self.succeeded(client);
        if credentials
            .password
            .as_ref()
            .is_some_and(|stored| stored.iterations != ITERATIONS)
        {
            let login = self.clone();
            credentials = match blocking(move || login.hash_again(credentials, &password)).await {
                Ok(credentials) => credentials,
                Err(error) => return *error,
            };
        }
        self.logged_in(&credentials, persistent, &call.headers)
    }

    fn logged_in(&self, credentials: &Credentials, persistent: bool, headers: &HeaderMap) -> Response {
        let ticket = credentials.issue(&self.session_key, now(), persistent, None);
        let cookie = login_cookie(&ticket.unwrap_or_default(), persistent, headers);
        (StatusCode::NO_CONTENT, [(SET_COOKIE, cookie)]).into_response()
    }

    /// A hash with other iterations, typed into xg.config, becomes the usual one; every other login ends.
    fn hash_again(&self, old: Arc<Credentials>, password: &str) -> Arc<Credentials> {
        let hashed = Hashed::new(password);
        let _one = self.saving.lock().unwrap();
        // changed in the meantime: that stays
        if !Arc::ptr_eq(&self.credentials(), &old) {
            return old;
        }
        let log = |level, message: &str| log(level, "ApiV1Module", &format!("Login() {message}"));
        if let Err(error) = self.save(None, &hashed) {
            log(
                Level::Warn,
                &format!("can not save the web password hashed again: {error}"),
            );
            return old;
        }
        let had = old.password.as_ref().map_or(0, |password| password.iterations.get());
        log(
            Level::Info,
            &format!("hashed the web password again with {ITERATIONS} iterations, it had {had}"),
        );
        let next = Credentials::new(old.username.clone(), Some(hashed), old.is_default);
        *self.credentials.lock().unwrap() = next.clone();
        next
    }

    /// Writes them to xg.config, or leaves all as it was. For who holds `saving`.
    fn save(&self, username: Option<&str>, password: &Hashed) -> Result<(), String> {
        self.save_settings(|settings| {
            if let Some(username) = username {
                settings.set("Username", username);
            }
            password.write_to(settings);
        })
    }

    /// What needs the web password again, also of who is logged in: none when it is right. `what` is the name
    /// of the action in the log, `unchanged` what a refusal leaves as it was.
    pub async fn password_denied(
        &self,
        caller: &Caller,
        password: Option<String>,
        [what, needed, unchanged]: [&str; 3],
    ) -> Option<Response> {
        let password = password.unwrap_or_default();
        let mut until = self.locked(caller.client);
        let why = if until.is_some() {
            "a password during a lockout"
        } else if password.is_empty() {
            // a question for it, not a guess
            "no password"
        } else {
            match self.check_password(&self.credentials(), &password, caller.client).await {
                Check::Right | Check::Remembered => {
                    self.succeeded(caller.client);
                    return None;
                }
                Check::Wrong => {
                    until = self.failed(caller.client);
                    "a wrong password"
                }
                Check::Skipped => "no time to check the password",
            }
        };
        let message = format!("{what}() {why} from {}: {unchanged}", caller.text);
        log(Level::Warn, "ApiV1Module", &message);
        let message = if password.is_empty() {
            needed
        } else {
            "The password is wrong"
        };
        let body = json!({ "passwordRequired": true });
        Some(refused(StatusCode::UNAUTHORIZED, message, until, body).await)
    }

    pub async fn logout(self: &Arc<Self>, call: &Call) -> Response {
        if let Some(ticket) = self.ticket(&call.headers) {
            // a copy of the cookie is worth nothing now, also one renewed before
            let now = now();
            {
                let mut logged_out = self.logged_out.lock().unwrap();
                make_room(&mut logged_out, now, |expires| *expires);
                logged_out.insert(ticket.id, now + LIFETIME * 1000);
            }
            let login = self.clone();
            if let Ok(Err(error)) = blocking(move || login.save_logouts()).await {
                let message = format!("Logout() can not write {LOGOUTS_FILE}, a restart forgets this logout: {error}");
                auth_log(Level::Warn, &message);
            }
            let name = &self.credentials().username;
            auth_log(
                Level::Info,
                &format!("Auth-Logout ip {} username '{name}'", call.caller.client),
            );
        }
        let cookie = format!(
            "{COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT{}",
            secure(&call.headers)
        );
        (StatusCode::NO_CONTENT, [(SET_COOKIE, cookie)]).into_response()
    }

    /// So that they are still out after a restart.
    fn save_logouts(&self) -> std::io::Result<()> {
        let _one = self.saving.lock().unwrap();
        let path = format!("{}{LOGOUTS_FILE}", self.settings().folder);
        let now = now();
        let text: String = {
            let logged_out = self.logged_out.lock().unwrap();
            let lasting = logged_out.iter().filter(|(_, expires)| **expires > now);
            lasting.map(|(id, expires)| format!("{id} {expires}\n")).collect()
        };
        write_private(&path, text.as_bytes())
    }

    /// Another username, web password or both. Every other login ends, this browser gets a new cookie.
    pub async fn change(self: &Arc<Self>, call: &Call) -> Response {
        let mut body = Body::new(&call.body);
        let current = body.text("currentPassword", MAX_PASSWORD);
        let password = body.text("newPassword", MAX_PASSWORD);
        let name = body.text("username", 256);
        let credentials = self.credentials();
        let new_name = name
            .as_deref()
            .map(canonical)
            .filter(|name| *name != credentials.username);
        let mut wrong = body.wrong.join("; ");
        if wrong.is_empty() {
            wrong = if current.is_none() {
                "currentPassword is required".into()
            } else if (password.is_some() || name.is_none()) && password.as_deref().unwrap_or("").trim().is_empty() {
                "newPassword must not be empty".into()
            } else if password.as_deref() == Some(DEFAULT_PASSWORD) {
                "newPassword must not be XG's default password".into()
            } else if let Some(Err(error)) = name.as_deref().map(username) {
                error
            } else if self.username.is_some() && new_name.is_some() {
                "username is set from the environment (XG__AUTH__USERNAME): change it there".into()
            } else {
                String::new()
            };
        }
        let current = current.unwrap_or_default();
        if !wrong.is_empty() {
            return error(StatusCode::BAD_REQUEST, &wrong);
        }
        let warn = |message: String| log(Level::Warn, "ApiV1Module", &format!("ChangePassword() {message}"));
        let client = call.caller.client;
        let mut until = self.locked(client);
        let check = match until {
            Some(_) => Check::Skipped,
            None => self.check_password(&credentials, &current, client).await,
        };
        if check != Check::Right {
            // nothing typed is no guess
            if check == Check::Wrong && !current.is_empty() {
                until = self.failed(client);
            }
            let what = if until.is_some() {
                "a lockout of"
            } else {
                "a wrong current password from"
            };
            warn(format!("{what} {}", call.caller.text));
            // no 401: the browser is still logged in
            return refused(
                StatusCode::BAD_REQUEST,
                "The current password is wrong",
                until,
                json!({}),
            )
            .await;
        }
        self.succeeded(client);
        let what = match (&new_name, &password) {
            (Some(_), Some(_)) => "the username and the web password",
            (Some(_), None) => "the username",
            (None, Some(_)) => "the web password",
            (None, None) => "nothing",
        };
        let (login, by) = (self.clone(), call.caller.text.clone());
        let changed = blocking(move || {
            let hashed = password.map(|password| Hashed::new(&password));
            let _one = login.saving.lock().unwrap();
            let next = login.apply(new_name, hashed)?;
            warn(format!("{by} changed {what}"));
            Ok::<_, String>(next)
        });
        let next = match changed.await {
            Ok(Ok(next)) => next,
            Ok(Err(error)) => return internal_error(&error),
            Err(error) => return *error,
        };
        // the old ticket ended with the change above, so the new one is always kept
        let persistent = self.ticket(&call.headers).is_none_or(|ticket| ticket.persistent);
        self.logged_in(&next, persistent, &call.headers)
    }

    /// With what is new instead of the old, saved and in effect. For who holds `saving`.
    fn apply(&self, username: Option<String>, password: Option<Hashed>) -> Result<Arc<Credentials>, String> {
        let old = self.credentials();
        let is_default = password.is_none() && old.is_default;
        let password = password.or_else(|| old.password.clone()).ok_or("no web password")?;
        self.save(username.as_deref(), &password)?;
        let username = username.unwrap_or_else(|| old.username.clone());
        let next = Credentials::new(username, Some(password), is_default);
        *self.credentials.lock().unwrap() = next.clone();
        Ok(next)
    }

    /// Writes a reset token to the console. The answer only says whether there is a new one.
    pub fn request_reset(&self, call: &Call) -> Response {
        let client = call.caller.client;
        let token = match self.policy().method {
            "Forms" => self.reset.lock().unwrap().request(client, now(), &self.instance),
            _ => None,
        };
        let mut is_shown = token.is_some();
        if let Some(token) = &token {
            let message = format!("Auth-ResetRequested ip {client} token: {token} valid for 15 minutes");
            if !log_for_console(Level::Warn, "Auth", &message, token) {
                // nobody can read it: another request gets one
                self.reset.lock().unwrap().issued = None;
                is_shown = false;
            }
        }
        answer(StatusCode::OK, &json!({ "tokenUnavailable": !is_shown }))
    }

    /// A new password for who has a reset token. Every login ends.
    pub async fn reset(self: &Arc<Self>, call: &Call) -> Response {
        let mut body = Body::new(&call.body);
        let token = body.text("token", 1024).unwrap_or_default();
        let name = body.text("username", 256).unwrap_or_default();
        let password = body.text("password", MAX_PASSWORD).unwrap_or_default();
        let confirmation = body.text("passwordConfirmation", MAX_PASSWORD).unwrap_or_default();
        let invalid = |message: &str| {
            answer(
                StatusCode::BAD_REQUEST,
                &json!({ "message": message, "resetInvalid": true }),
            )
        };
        if !body.wrong.is_empty() || name.trim().is_empty() || password.trim().is_empty() || password != confirmation {
            return invalid("Username and password are required, and the passwords must match");
        }
        drop(body);
        let mut wrong = Vec::new();
        if password == DEFAULT_PASSWORD {
            wrong.push("password must not be XG's default password".to_string());
        }
        if self.username.is_none() {
            wrong.extend(username(&name).err());
        }
        if !wrong.is_empty() {
            return invalid(&wrong.join("; "));
        }
        let failed = |until| {
            refused(
                StatusCode::UNAUTHORIZED,
                "Invalid or expired reset token",
                until,
                json!({ "resetFailed": true }),
            )
        };
        if self.policy().method != "Forms" {
            return failed(None).await;
        }
        let client = call.caller.client;
        if let Some(until) = self.locked(client) {
            return failed(Some(until)).await;
        }
        if self.reset.lock().unwrap().matches(&token, now()) == (false, false) {
            return failed(self.failed(client)).await;
        }
        let name = canonical(&name);
        // told only to who has a token, which stays
        if self.username.as_ref().is_some_and(|username| *username != name) {
            return invalid("username is set from the environment (XG__AUTH__USERNAME): reset it with that username");
        }
        let login = self.clone();
        match blocking(move || login.reset_with(&token, name, &password, client)).await {
            Ok(Ok(true)) => StatusCode::NO_CONTENT.into_response(),
            Ok(Ok(false)) => failed(None).await,
            Ok(Err(error)) => internal_error(&error),
            Err(error) => *error,
        }
    }

    /// The new username and password of who has the token, which ends. False when it has ended already.
    fn reset_with(&self, token: &str, name: String, password: &str, client: IpAddr) -> Result<bool, String> {
        let hashed = Hashed::new(password);
        let _one = self.saving.lock().unwrap();
        // a reset at the same time may have used it
        let (issued, configured) = self.reset.lock().unwrap().matches(token, now());
        if !issued && !configured {
            return Ok(false);
        }
        let new_name = Some(name).filter(|name| *name != self.credentials().username);
        let next = self.apply(new_name, Some(hashed))?;
        let mut reset = self.reset.lock().unwrap();
        // not one that was asked for while the file was written
        if reset.matches(token, now()).0 {
            reset.issued = None;
        }
        if configured {
            reset.configured = None;
            auth_log(
                Level::Info,
                &format!(
                    "Auth-ResetTokenDisabled ip {client} the configured password reset token has been used and is now \
                     disabled, remove the {RESET_VARIABLE} environment variable"
                ),
            );
        }
        self.succeeded(client);
        let message = format!("Auth-PasswordReset ip {client} username '{}'", next.username);
        auth_log(Level::Warn, &message);
        Ok(true)
    }
}

/// Slow, as every answer to a wrong password.
async fn refused(status: StatusCode, message: &str, locked_until: Option<i64>, mut body: Value) -> Response {
    body["message"] = match locked_until {
        Some(until) => {
            let seconds = (until - now() + 999).max(0) / 1000;
            let (minutes, seconds) = (seconds / 60, seconds % 60);
            format!("Too many failed sign in attempts. Please try again in {minutes}:{seconds:02}.").into()
        }
        None => message.into(),
    };
    if let Some(until) = locked_until {
        body["lockoutUntil"] = until.into();
    }
    sleep(WRONG_DELAY).await;
    answer(status, &body)
}

/// The API's answer when something breaks; why goes to the log.
pub fn internal_error(why: &str) -> Response {
    log(Level::Error, "ApiV1Module", &format!("api v1 request failed: {why}"));
    error(StatusCode::INTERNAL_SERVER_ERROR, "Internal error")
}

/// The username and the password of an Authorization header: the first ':' ends the username.
fn basic_credentials(header: &str) -> Option<(String, String)> {
    let (scheme, encoded) = header.split_once(' ')?;
    let decoded = BASE64_STANDARD.decode(encoded.trim()).ok()?;
    let decoded = String::from_utf8_lossy(&decoded);
    let (username, password) = decoded.split_once(':')?;
    scheme
        .eq_ignore_ascii_case("Basic")
        .then(|| (username.into(), password.into()))
}

fn login_cookie(ticket: &str, persistent: bool, headers: &HeaderMap) -> String {
    // without Max-Age the browser forgets it when it closes
    let kept = if persistent {
        format!("; Max-Age={LIFETIME}")
    } else {
        String::new()
    };
    format!(
        "{COOKIE}={ticket}; Path=/; HttpOnly; SameSite=Strict{kept}{}",
        secure(headers)
    )
}

/// Only behind a proxy with TLS: a browser drops a Secure cookie that comes over plain HTTP.
fn secure(headers: &HeaderMap) -> &'static str {
    let protocol = header(headers, "x-forwarded-proto").split(',').next().unwrap_or("");
    if protocol.trim().eq_ignore_ascii_case("https") {
        "; Secure"
    } else {
        ""
    }
}

/// Those that have not ended.
fn logouts(folder: &str, now: i64) -> std::io::Result<HashMap<String, i64>> {
    let text = match std::fs::read_to_string(format!("{folder}{LOGOUTS_FILE}")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        text => text?,
    };
    let logout = |line: &str| {
        let (id, expires) = line.split_once(' ')?;
        let is_id = id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit());
        Some((id.to_string(), expires.parse().ok().filter(|_| is_id)?))
    };
    let logouts: Option<HashMap<String, i64>> = text.lines().map(logout).collect();
    let mut logouts = logouts.ok_or(std::io::ErrorKind::InvalidData)?;
    logouts.retain(|_, expires| *expires > now);
    Ok(logouts)
}

/// Signs what a restore leaves for the next start: only XG has the key.
pub fn sign_restore(folder: &str, files: &str) -> String {
    let key = session_key(folder, |problem| log(Level::Warn, "Backups", &problem));
    let key = hmac::Key::new(hmac::HMAC_SHA256, &key);
    // no ticket starts so
    hex(hmac::sign(&key, format!("restore\n{files}").as_bytes()).as_ref())
}

pub fn is_restore_signed(folder: &str, files: &str, signature: &str) -> bool {
    equal(sign_restore(folder, files).as_bytes(), signature.as_bytes())
}

/// The key that signs the tickets, kept in a file so that a restart logs nobody out.
fn session_key(folder: &str, warn: impl Fn(String)) -> [u8; 32] {
    use std::fs;
    use std::io::ErrorKind;

    let path = format!("{folder}{KEY_FILE}");
    match fs::read(&path) {
        Ok(key) => match key.try_into() {
            Ok(key) => {
                if let Err(error) = make_private(&path) {
                    warn(format!(
                        "can not make {path} readable by XG's user only ({error}): others on the host may read the key of the logins"
                    ));
                }
                return key;
            }
            Err(_) => warn(format!("{path} is not 32 bytes: a new key logs everybody out")),
        },
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => warn(format!("can not read {path} ({error}): a new key logs everybody out")),
    }
    new_session_key(folder, warn)
}

fn new_session_key(folder: &str, warn: impl Fn(String)) -> [u8; 32] {
    let path = format!("{folder}{KEY_FILE}");
    let key = random();
    if let Err(error) = write_private(&path, &key) {
        warn(format!(
            "can not write {path} ({error}): the logins last until XG stops"
        ));
    }
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1));

    // what needs another time;
    // those that HTTP can show are in tools/lab/check-web.py

    #[test]
    fn five_failures_lock_out_for_five_minutes() {
        let mut lockout = Lockout::default();
        for minute in 0..4 {
            assert_eq!(lockout.failed(CLIENT, minute * 60_000), None);
        }
        let last = 4 * 60_000;
        assert_eq!(lockout.failed(CLIENT, last), Some(last + LOCKOUT));
        assert_eq!(lockout.locked_until(CLIENT, last + LOCKOUT - 1), Some(last + LOCKOUT));
        assert_eq!(lockout.locked_until(CLIENT, last + LOCKOUT), None);
        // it starts anew, also when the last failure is five minutes ago
        for _ in 0..4 {
            assert_eq!(lockout.failed(CLIENT, last + LOCKOUT), None);
        }
        assert_eq!(lockout.failed(CLIENT, last + 2 * LOCKOUT), None);
    }

    #[test]
    fn many_addresses_of_one_network_count_together() {
        let mut lockout = Lockout::default();
        let at = |network: u16, host: u16| IpAddr::from([0x2001, 0xdb8, 0, network, 0, 0, 0, host]);
        // one address alone does not lock out its network
        for _ in 0..4 {
            assert_eq!(lockout.failed(at(1, 1), 0), None);
        }
        assert_eq!(lockout.failed(at(1, 1), 0), Some(LOCKOUT));
        assert_eq!(lockout.locked_until(at(1, 2), 0), None);
        for host in 2..16 {
            assert_eq!(lockout.failed(at(1, host), 0), None);
        }
        // what one of them has right does not clear the others
        lockout.succeeded(at(1, 2), 0);
        assert_eq!(lockout.failed(at(1, 16), 0), Some(LOCKOUT));
        assert_eq!(lockout.locked_until(at(1, 99), 0), Some(LOCKOUT));
        assert_eq!(lockout.locked_until(at(2, 1), 0), None);
        // nor do the others lock out who had it right, whose own failures count
        assert_eq!(lockout.locked_until(at(1, 2), 0), None);
        for _ in 0..4 {
            assert_eq!(lockout.failed(at(1, 2), 0), None);
        }
        assert_eq!(lockout.failed(at(1, 2), 0), Some(LOCKOUT));
        assert_eq!(lockout.locked_until(at(1, 99), LOCKOUT), None);
        // these are no network of one home
        for network in ["fe80::", "64:ff9b::"] {
            for host in 1..40 {
                let address = format!("{network}{host}").parse().unwrap();
                assert_eq!(lockout.failed(address, 0), None, "{address}");
            }
        }
        // an IPv4 address is one line
        for host in 0..30 {
            assert_eq!(lockout.failed(IpAddr::from([192, 0, 2, host]), 0), None);
        }
    }

    #[test]
    fn a_network_asks_for_few_resets() {
        let mut reset = Reset::default();
        let at = |network: u16, host: u16| IpAddr::from([0x2001, 0xdb8, 0, network, 0, 0, 0, host]);
        assert!(reset.request(at(1, 0), 0, "XG").is_some());
        reset.issued = None;
        for host in 1..MAX_NETWORK_RESETS as u16 {
            assert!(reset.request(at(1, host), 0, "XG").is_some());
            reset.issued = None;
        }
        assert_eq!(reset.request(at(1, 99), 0, "XG"), None);
        assert!(reset.request(at(2, 1), 0, "XG").is_some());
        reset.issued = None;
        assert!(reset.request(at(1, 99), 60_000, "XG").is_some());
    }

    #[tokio::test]
    async fn a_logout_outlives_a_restart() {
        let folder = std::env::temp_dir().join(format!("xg-login-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&folder).unwrap();
        let path = format!("{}/", folder.display());
        let mut settings = Settings::load(&path);
        settings.hash_password();
        let start = || {
            let settings = Arc::new(Mutex::new(settings.clone()));
            let policy = Policy::new(&settings.lock().unwrap(), &Default::default());
            Arc::new(Login::new(settings, policy, None, None, String::new()))
        };
        let login = start();
        let [out, stays] = [(); 2].map(|()| {
            login
                .credentials()
                .issue(&login.session_key, now(), true, None)
                .unwrap()
        });
        let call = Call {
            headers: HeaderMap::from_iter([(axum::http::header::COOKIE, format!("{COOKIE}={out}").parse().unwrap())]),
            caller: login.policy().caller(CLIENT, ""),
            authenticated: false,
            body: Vec::new(),
        };
        login.logout(&call).await;
        let again = start();
        assert!(!again.is_logged_in(&out) && again.is_logged_in(&stays));
        let file = folder.join(LOGOUTS_FILE);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        // those that ended are not kept
        assert_eq!(logouts(&path, now()).unwrap().len(), 1);
        assert_eq!(logouts(&path, now() + LIFETIME * 1000).unwrap().len(), 0);
        // with a list that can not be read nobody knows who is out
        for broken in [&b"\xff"[..], b"x", b"00000000000000000000000000000000 x"] {
            let stays = start().basic_ticket();
            assert!(start().is_logged_in(&stays));
            std::fs::write(&file, broken).unwrap();
            assert!(!start().is_logged_in(&stays), "{broken:?}");
            assert!(!file.exists());
        }
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[tokio::test]
    async fn many_at_once_are_checked_no_more_than_one_after_the_other() {
        let settings = Arc::new(Mutex::new(Settings::load("/nonexistent/")));
        let policy = Policy::new(&settings.lock().unwrap(), &Default::default());
        let login = Arc::new(Login::new(settings, policy, None, None, String::new()));
        let cheap = Hashed {
            hash: [0; 32],
            salt: vec![1],
            iterations: NonZeroU32::MIN,
        };
        let credentials = Credentials::new(String::new(), Some(cheap), false);
        let mut guesses = tokio::task::JoinSet::new();
        for host in 0..100u16 {
            let client = IpAddr::from([0x2001, 0xdb8, 0, 1, 0, 0, 0, host]);
            let (login, credentials) = (login.clone(), credentials.clone());
            guesses.spawn(async move {
                let check = login.check_password(&credentials, "x", client).await;
                if check == Check::Wrong {
                    login.failed(client);
                }
                check
            });
        }
        let checks = guesses.join_all().await;
        let checked = checks.iter().filter(|check| **check == Check::Wrong).count();
        // two at once
        assert!((20..=21).contains(&checked), "{checked}");
    }

    #[test]
    fn a_flood_of_addresses_fills_no_memory() {
        let mut lockout = Lockout::default();
        let address = |n: u32| IpAddr::from(n.to_be_bytes());
        for n in 0..MAX_ENTRIES as u32 + 5 {
            lockout.failed(address(n), n as i64);
        }
        assert_eq!(lockout.addresses.0.len(), MAX_ENTRIES);
        // the oldest went
        assert!(!lockout.addresses.0.contains_key(&address(4)) && lockout.addresses.0.contains_key(&address(5)));
        lockout.failed(CLIENT, 10 * LOCKOUT);
        assert_eq!(lockout.addresses.0.len(), 1);
    }

    #[test]
    fn a_reset_token_lives_for_15_minutes() {
        let mut reset = Reset::default();
        let token = reset.request(CLIENT, 0, "XG").unwrap();
        assert!(token.len() == 20 && !token.contains(['0', 'O', 'I', 'l', '1']));
        assert_eq!(reset.matches(&token, Reset::LIFETIME - 1), (true, false));
        assert_eq!(reset.matches(&token, Reset::LIFETIME), (false, false));
        assert_eq!(reset.matches("", 0), (false, false));
        // a minute later, and only once that one is over
        assert_eq!(reset.request(CLIENT, 59_999, "XG"), None);
        assert_eq!(reset.request(CLIENT, 60_000, "XG"), None);
        assert!(reset.request(CLIENT, Reset::LIFETIME, "XG").is_some());
    }

    #[test]
    fn a_ticket_ends_with_the_username_the_password_and_the_key() {
        let key = |byte| hmac::Key::new(hmac::HMAC_SHA256, &[byte; 32]);
        let of = |name: &str, hash| {
            let password = Hashed {
                hash: [hash; 32],
                salt: vec![1; 16],
                iterations: ITERATIONS,
            };
            Credentials::new(name.into(), Some(password), false)
        };
        let now = 1_796_126_400_000;
        let ticket = of("me", 1).issue(&key(1), now, true, None).unwrap();
        assert!(ticket.contains(".1796126400.1796731200.1."), "{ticket}");
        assert!(of("me", 1).read(&key(1), &ticket, now + LIFETIME * 1000 - 1).is_some());
        assert_eq!(of("me", 1).read(&key(1), &ticket, now + LIFETIME * 1000), None);
        assert_eq!(of("you", 1).read(&key(1), &ticket, now), None);
        assert_eq!(of("me", 2).read(&key(1), &ticket, now), None);
        assert_eq!(of("me", 1).read(&key(2), &ticket, now), None);
    }
}
