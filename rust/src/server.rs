//! The web server: who may ask what, the files of the interface, and the limits. What comes
//! in front of the API.

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::future::poll_fn;
use std::io::{Error, ErrorKind, Result};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::Query;
use axum::http::header::{
    CACHE_CONTROL, CONNECTION, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG, LAST_MODIFIED, LOCATION,
    SET_COOKIE, WWW_AUTHENTICATE, X_FRAME_OPTIONS,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, Uri, Version, request::Parts};
use axum::response::{IntoResponse, Response};
use hyper::body::{Frame, Incoming, SizeHint};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use socket2::{Domain, Socket, Type};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;

use crate::config::Started;
use crate::log::{Level, log};
use crate::login::{Call, Login, cookie, header, internal_error, texts};
use crate::policy::{Caller, clipped, name_of};
use crate::sabnzbd::form::{self, Form, Kind};
use crate::settings::Settings;
use crate::web::{error, read as read_api};
use crate::write::write;
use crate::{App, environment, health, hub, newznab, sabnzbd, system};

const MAX_REQUEST_LINE: usize = 8 * 1024;
const MAX_HEADERS: usize = 100;
const MAX_HEADER_SIZE: usize = 32 * 1024;
const MAX_REQUEST_BODY: u64 = 30_000_000;
/// how long a connection may take for the headers of its next request
const IDLE: Duration = Duration::from_secs(130);
/// a body must come faster than this many bytes a second, after some seconds
const BODY_RATE: u64 = 240;
const BODY_GRACE: Duration = Duration::from_secs(5);
/// what is wrong with a body then
pub const TOO_LARGE: &str = "the body is too large";
/// Connections at the same time, far more than browsers and apps open.
/// Those of the messages hub are not among them: it has a limit of its own.
const MAX_CONNECTIONS: usize = 512;
/// how often the log says that they are all open
const WARNED: Duration = Duration::from_secs(60 * 60);
/// how long a client may take nothing of an answer
const STUCK: Duration = Duration::from_secs(30);
/// what the system keeps of an answer before it is sent: with more, a slow client would seem to take nothing
const UNSENT: u32 = 64 * 1024;
/// what the requests get to end when XG stops
const STOP: Duration = Duration::from_secs(5);

/// how much of a body the API reads: enough to see that it is too large
const MAX_BODY: usize = 64 * 1024 + 1;
const REFUSED_LOGGED: Duration = Duration::from_secs(60);

const DEFAULT_INSTANCE: &str = "XDCCGetarr";
const API: &str = "/api/v1";
const UPLOAD: &str = "POST /system/backup/restore/upload";

/// Every route of the API.
const ROUTES: &[&str] = &[
    "POST /login",
    "POST /logout",
    "GET /auth",
    "POST /reset-password/request",
    "POST /reset-password",
    "GET /system/status",
    "GET /health",
    "GET /diskspace",
    "GET /stats",
    "GET /system/task",
    "GET /system/task/{id}",
    "GET /command",
    "GET /command/{id}",
    "POST /command",
    "GET /system/backup",
    "POST /system/backup",
    UPLOAD,
    "POST /system/backup/restore/{id}",
    "GET /system/backup/{id}/file",
    "DELETE /system/backup/{id}",
    "GET /log/file",
    "GET /log/file/{filename}",
    "DELETE /log/file",
    "GET /servers",
    "POST /servers",
    "PUT /servers/{guid}",
    "DELETE /servers/{guid}",
    "GET /channels",
    "POST /channels",
    "PUT /channels/{guid}",
    "DELETE /channels/{guid}",
    "GET /bots",
    "GET /packets",
    "PUT /packets/{guid}",
    "GET /files",
    "DELETE /files/{guid}",
    "GET /history",
    "DELETE /history",
    "GET /searches",
    "POST /searches",
    "PUT /searches/{guid}",
    "DELETE /searches/{guid}",
    "GET /apikeys",
    "POST /apikeys",
    "PUT /apikeys/{id}",
    "DELETE /apikeys/{id}",
    "GET /networks",
    "GET /notifications",
    "DELETE /notifications",
    "GET /notification",
    "GET /notification/schema",
    "POST /notification",
    "POST /notification/test",
    "PUT /notification/{id}",
    "DELETE /notification/{id}",
    "GET /config",
    "PUT /config",
    "PUT /config/filehandlers",
    "PUT /password",
    "GET /release",
    "POST /release",
];

/// As XG keeps it, or what is wrong with it.
pub fn bind_address(text: &str) -> std::result::Result<String, String> {
    let text = text.trim();
    match environment::address(text.trim_matches(['[', ']'])) {
        Some(address) => Ok(address.to_string()),
        None if text.eq_ignore_ascii_case("localhost") => Ok("localhost".into()),
        None if text.is_empty() || text == "*" => Ok("*".into()),
        None => Err(format!("'{}' is not an IP address, localhost or *", clipped(text))),
    }
}

/// Empty, or with a slash before it.
pub fn url_base(text: &str) -> std::result::Result<String, String> {
    let base = text.trim().trim_matches('/');
    let plain = |c: u8| c.is_ascii_alphanumeric() || b"-._~".contains(&c);
    let part = |part: &str| !matches!(part, "" | "." | "..") && part.bytes().all(plain);
    if base.is_empty() {
        Ok(String::new())
    } else if base.len() <= 200 && base.split('/').all(part) {
        Ok(format!("/{base}"))
    } else {
        Err(format!(
            "'{}' is not a path like /xg: letters, digits and - . _ ~ between its slashes",
            clipped(text.trim())
        ))
    }
}

pub fn instance_name(text: &str) -> std::result::Result<String, String> {
    let name = text.trim();
    match (1..=64).contains(&name.encode_utf16().count()) && !name.contains(char::is_control) {
        true => Ok(name.into()),
        false => Err("the instance name must have 1 to 64 characters, without control characters".into()),
    }
}

/// Where XG listens and what it is called.
pub struct Host {
    /// an address, `localhost`, or `*` for any
    bind: String,
    port: i32,
    /// empty, or like `/xg`
    url_base: String,
    pub instance: String,
}

impl Host {
    /// What is wrong is logged, and the default taken.
    pub fn new(settings: &Settings) -> Host {
        let wrong = |message: String| log(Level::Error, "HostOptions", &format!("From() {message}"));
        let bind = bind_address(settings.text("BindAddress")).unwrap_or_else(|error| {
            wrong(format!("BindAddress: {error}, listening on every interface"));
            "*".into()
        });
        let url_base = url_base(settings.text("UrlBase")).unwrap_or_else(|error| {
            wrong(format!("UrlBase: {error}, serving at /"));
            String::new()
        });
        let instance = instance_name(settings.text("InstanceName")).unwrap_or_else(|error| {
            wrong(format!("InstanceName: {error}"));
            DEFAULT_INSTANCE.into()
        });
        Host {
            bind,
            port: settings.number("WebserverPort"),
            url_base,
            instance,
        }
    }

    fn listen(&mut self) -> Result<Vec<TcpListener>> {
        let port = u16::try_from(self.port).map_err(|_| Error::from(ErrorKind::InvalidInput))?;
        let on = |address: IpAddr| listen(SocketAddr::new(address, port));
        let (any, local) = (Ipv4Addr::UNSPECIFIED.into(), Ipv4Addr::LOCALHOST.into());
        let in_use = |error: &Error| error.kind() == ErrorKind::AddrInUse;
        match self.bind.as_str() {
            "*" => match on(Ipv6Addr::UNSPECIFIED.into()) {
                Err(error) if !in_use(&error) => Ok(vec![on(any)?]),
                listener => Ok(vec![listener?]),
            },
            "localhost" => match on(Ipv6Addr::LOCALHOST.into()) {
                Err(error) if !in_use(&error) => Ok(vec![on(local)?]),
                listener => Ok(vec![on(local)?, listener?]),
            },
            bind => match on(bind.parse().map_err(Error::other)?) {
                // an address this host does not have, such as that of a VPN that is not up yet: never on more
                // interfaces than the owner chose
                Err(error) if bind != "127.0.0.1" => {
                    let message = format!("Start() can not listen on {bind}, listening on 127.0.0.1 only: {error}");
                    log(Level::Error, "KestrelHost", &message);
                    self.bind = "127.0.0.1".into();
                    Ok(vec![on(local)?])
                }
                listener => Ok(vec![listener?]),
            },
        }
    }
}

fn listen(address: SocketAddr) -> Result<TcpListener> {
    let socket = Socket::new(Domain::for_address(address), Type::STREAM.nonblocking(), None)?;
    if address.ip() == Ipv6Addr::UNSPECIFIED {
        // IPv4 too, whatever the system's default is
        socket.set_only_v6(false)?;
    }
    socket.set_reuse_address(true)?;
    socket.bind(&address.into())?;
    socket.listen(512)?;
    TcpListener::from_std(socket.into())
}

/// As many open files as the system lets XG have: each connection is one, and so is each
/// download.
fn raise_file_limit() {
    // SAFETY: `limit` is valid for both calls
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
            limit.rlim_cur = limit.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

pub struct Web {
    pub app: Arc<App>,
    pub login: Arc<Login>,
    pub started: Started,
    /// of the interface
    pub folder: PathBuf,
    pub url_base: String,
    pub instance: String,
    /// when an address was last logged, and by whom
    refused: Mutex<HashMap<(IpAddr, &'static str), Instant>>,
}

/// The web server while it runs.
pub struct Server(watch::Sender<()>);

/// The files of the interface, next to the program.
pub fn ui_folder() -> std::io::Result<PathBuf> {
    Ok(std::env::current_exe()?.with_file_name("ui"))
}

impl Server {
    pub fn start(mut host: Host, app: Arc<App>, login: Login, started: Started) -> Result<Server> {
        raise_file_limit();
        let listeners = host.listen()?;
        let port = listeners[0].local_addr()?.port();
        let below = if host.url_base.is_empty() { "" } else { " below " };
        let message = format!("Start() listening on {} port {port}{below}{}", host.bind, host.url_base);
        log(Level::Info, "KestrelHost", &message);
        let web = Arc::new(Web {
            app,
            login: Arc::new(login),
            started,
            folder: ui_folder()?,
            url_base: host.url_base,
            instance: host.instance,
            refused: Mutex::default(),
        });
        let (stop, stopped) = watch::channel(());
        let places = Arc::new(Places::default());
        for listener in listeners {
            tokio::spawn(accept(web.clone(), listener, places.clone(), stopped.clone()));
        }
        tokio::spawn(health::watch(web));
        Ok(Server(stop))
    }

    /// Takes no more requests, and lets those that run end.
    pub async fn stop(self) {
        let _ = self.0.send(());
        let _ = timeout(STOP, self.0.closed()).await;
    }
}

async fn accept(web: Arc<Web>, listener: TcpListener, places: Arc<Places>, mut stopped: watch::Receiver<()>) {
    let mut warned: Option<Instant> = None;
    loop {
        let next = async {
            let accepted = listener.accept().await;
            let place = match places.take() {
                Some(place) => place,
                None => {
                    if warned.is_none_or(|warned| warned.elapsed() > WARNED) {
                        warned = Some(Instant::now());
                        let message = format!(
                            "Accept() {MAX_CONNECTIONS} connections are open: a new one takes the place of the one \
                             that waited longest"
                        );
                        log(Level::Warn, "KestrelHost", &message);
                    }
                    places.take_from_others().await
                }
            };
            (accepted, place)
        };
        let (accepted, place) = tokio::select! {
            next = next => next,
            _ = stopped.changed() => return,
        };
        match accepted {
            Ok((stream, peer)) => {
                tokio::spawn(connection(
                    web.clone(),
                    stream,
                    peer.ip().to_canonical(),
                    Arc::new(place),
                    stopped.clone(),
                ));
            }
            // no file is left for it: the next one waits until some connection ends
            Err(_) => sleep(Duration::from_millis(100)).await,
        }
    }
}

/// The connections: how many are open, and those that XG works out no answer for, the one that waited longest
/// for its client first.
#[derive(Default)]
struct Places {
    state: Mutex<PlacesState>,
    changed: Notify,
}

#[derive(Default)]
struct PlacesState {
    open: usize,
    next: u64,
    waiting: BTreeMap<u64, (CancellationToken, Instant)>,
}

impl Places {
    /// None when all are taken.
    fn take(self: &Arc<Self>) -> Option<Place> {
        {
            let mut state = self.state.lock().unwrap();
            if state.open >= MAX_CONNECTIONS {
                return None;
            }
            state.open += 1;
        }
        let place = Place {
            places: self.clone(),
            closed: CancellationToken::new(),
            waits: Mutex::default(),
        };
        place.wait();
        Some(place)
    }

    /// A client gets this long to send its request, or to take a piece of an answer.
    const PATIENCE: Duration = Duration::from_secs(1);

    /// One that XG works out an answer for keeps its place.
    async fn take_from_others(self: &Arc<Self>) -> Place {
        // also when all of them ask again and again
        let latest = Instant::now() + Self::PATIENCE;
        loop {
            let changed = self.changed.notified();
            if let Some(place) = self.take() {
                return place;
            }
            let longest = {
                let mut state = self.state.lock().unwrap();
                let first = state.waiting.first_entry();
                match first.map(|first| ((first.get().1 + Self::PATIENCE).min(latest), first)) {
                    Some((until, first)) if until <= Instant::now() => {
                        first.remove().0.cancel();
                        state.open -= 1;
                        continue;
                    }
                    first => first.map(|(until, _)| until),
                }
            };
            match longest {
                Some(until) => drop(timeout_at(until, changed).await),
                None => changed.await,
            }
        }
    }
}

struct Place {
    places: Arc<Places>,
    /// another connection has the place now
    closed: CancellationToken,
    /// its number in `waiting`
    waits: Mutex<Option<u64>>,
}

impl Place {
    /// For the client, from now on: behind all others that wait.
    fn wait(&self) {
        let mut state = self.places.state.lock().unwrap();
        let mut waits = self.waits.lock().unwrap();
        if self.closed.is_cancelled() {
            return;
        }
        state.next += 1;
        let number = state.next;
        if let Some(before) = waits.replace(number) {
            state.waiting.remove(&before);
        }
        state.waiting.insert(number, (self.closed.clone(), Instant::now()));
        self.places.changed.notify_waiters();
    }

    /// Its request is there: XG works out the answer.
    fn is_answered(&self) {
        let mut state = self.places.state.lock().unwrap();
        if let Some(number) = self.waits.lock().unwrap().take() {
            state.waiting.remove(&number);
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.is_answered();
        if !self.closed.is_cancelled() {
            self.places.state.lock().unwrap().open -= 1;
            self.places.changed.notify_waiters();
        }
    }
}

/// The body of an answer. Its connection waits for the client, which takes piece after piece, and then for the
/// next request.
struct Answer {
    body: Body,
    place: Arc<Place>,
}

impl HttpBody for Answer {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Bytes>, axum::Error>>> {
        let piece = Pin::new(&mut self.body).poll_frame(cx);
        if piece.is_ready() {
            self.place.wait();
        }
        piece
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        self.place.wait();
    }
}

async fn connection(
    web: Arc<Web>,
    stream: TcpStream,
    peer: IpAddr,
    place: Arc<Place>,
    mut stopped: watch::Receiver<()>,
) {
    let closed = place.closed.clone();
    let _ = stream.set_nodelay(true);
    let socket = socket2::SockRef::from(&stream);
    let _ = socket.set_tcp_user_timeout(Some(STUCK));
    let _ = socket.set_tcp_notsent_lowat(UNSENT);
    let service = service_fn(move |mut request: Request<Incoming>| {
        let gone = CancellationToken::new();
        request.extensions_mut().insert(gone.clone());
        request.extensions_mut().insert(place.clone());
        if request.body().is_end_stream() {
            place.is_answered();
        }
        let place = place.clone();
        let waits = gone.drop_guard();
        // on its own: a wrong password counts also when the client goes away
        let answer = tokio::spawn(web.clone().answer(peer, request));
        async move {
            let _waits = waits;
            let answer = answer.await.unwrap_or_else(|error| internal_error(&error.to_string()));
            place.wait();
            Ok::<_, Infallible>(answer.map(|body| Answer { body, place }))
        }
    });
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(IDLE)
        .max_headers(MAX_HEADERS)
        .max_buf_size(MAX_REQUEST_LINE + MAX_HEADER_SIZE)
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades();
    let mut connection = pin!(connection);
    tokio::select! {
        biased;
        _ = closed.cancelled() => return,
        // it ends when the client goes away: nothing to do about it
        _ = connection.as_mut() => return,
        _ = stopped.changed() => connection.as_mut().graceful_shutdown(),
    }
    let _ = connection.await;
}

/// What is refused before XG looks at it.
fn refused(request: &Request<Incoming>) -> Option<StatusCode> {
    let (uri, headers) = (request.uri(), request.headers());
    let target = uri.to_string();
    let line = request.method().as_str().len() + target.len() + "  HTTP/1.1\r\n".len();
    if line > MAX_REQUEST_LINE {
        return Some(StatusCode::URI_TOO_LONG);
    }
    let size = |(name, value): (&HeaderName, &HeaderValue)| name.as_str().len() + value.len() + ": \r\n".len();
    if headers.iter().map(size).sum::<usize>() > MAX_HEADER_SIZE {
        return Some(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE);
    }
    let hosts = headers.get_all("host").iter().count();
    let host = header(headers, "host");
    let authority = uri.authority().map(|authority| authority.as_str());
    let wrong = !target.is_ascii()
        || uri.path().contains("%00")
        || headers
            .values()
            .any(|value| std::str::from_utf8(value.as_bytes()).is_err())
        || hosts > 1
        || (hosts == 0 && request.version() == Version::HTTP_11)
        || !is_host(host)
        || authority.is_some_and(|authority| host != authority && host != format!("{authority}:80"));
    wrong.then_some(StatusCode::BAD_REQUEST)
}

/// Whether it is a name or an address, with or without a port.
fn is_host(host: &str) -> bool {
    let (name, port) = match host.find(']') {
        Some(end) if host.starts_with('[') => host.split_at(end + 1),
        _ => host.split_at(host.find(':').unwrap_or(host.len())),
    };
    let right = match name.strip_prefix('[') {
        Some(address) => address
            .trim_end_matches(']')
            .bytes()
            .all(|c| c.is_ascii_hexdigit() || b":.".contains(&c)),
        None => name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"!$&'()-._~".contains(&c)),
    };
    let digits = port.strip_prefix(':').unwrap_or("x");
    right && (port.is_empty() || !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit()))
}

/// Whether the path is the prefix or below it.
fn below(path: &str, prefix: &str) -> bool {
    path.get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
        && matches!(path.as_bytes().get(prefix.len()), None | Some(b'/'))
}

fn is(path: &str, name: &str) -> bool {
    path.trim_end_matches('/').eq_ignore_ascii_case(name)
}

fn plain(status: StatusCode, text: &'static str) -> Response {
    (status, [(CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response()
}

impl Web {
    async fn answer(self: Arc<Web>, peer: IpAddr, request: Request<Incoming>) -> Response {
        if let Some(status) = refused(&request) {
            return (status, [(CONNECTION, "close")]).into_response();
        }
        let mut response = self.guarded(peer, request).await;
        let headers = response.headers_mut();
        headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
        let nobody = HeaderValue::from_static("frame-ancestors 'none'");
        headers.insert(CONTENT_SECURITY_POLICY, nobody);
        response
    }

    async fn guarded(self: Arc<Web>, peer: IpAddr, request: Request<Incoming>) -> Response {
        let (mut parts, body) = request.into_parts();
        let body = BodyReader::new(body, parts.extensions.remove());
        let policy = self.login.policy();
        // before anything else: a page that points its own name at XG gets nothing
        let host = header(&parts.headers, "host");
        if !policy.allows_host(host) {
            self.log_refused(host, peer);
            return plain(
                StatusCode::BAD_REQUEST,
                "Bad Request: this host is not in the Allowed Hosts of XDCCGetarr\n",
            );
        }
        let (uri, method) = (parts.uri.clone(), parts.method.clone());
        let get = method == Method::GET || method == Method::HEAD;
        if !self.url_base.is_empty() && !below(uri.path(), &self.url_base) {
            return match uri.path() {
                "/" if get => (StatusCode::FOUND, [(LOCATION, format!("{}/", self.url_base))]).into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            };
        }
        // as it was sent, never decoded
        let path = match &uri.path()[self.url_base.len()..] {
            "" => "/",
            path => path,
        };
        let forwarded: Vec<&str> = texts(&parts.headers, "x-forwarded-for").collect();
        let caller = policy.caller(peer, &forwarded.join(","));

        // a read, a search or a poll ends when its client goes away
        let gone: CancellationToken = parts.extensions.remove().unwrap_or_default();
        // Prowlarr, Sonarr and the others have an API key and no login
        if below(path, "/sabnzbd") || below(path, "/newznab") {
            return if is(path, "/sabnzbd/api") && (get || method == Method::POST) {
                self.sabnzbd(&parts, body, peer).await
            } else if is(path, "/newznab/api") && get {
                tokio::select! {
                    answer = self.newznab(&parts, peer) => answer,
                    _ = gone.cancelled() => StatusCode::NO_CONTENT.into_response(),
                }
            } else if is(path, "/sabnzbd/api") || is(path, "/newznab/api") {
                StatusCode::METHOD_NOT_ALLOWED.into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            };
        }
        let bypassed = policy.login_bypassed(&caller);
        let basic = !bypassed && policy.method == "Basic";
        if basic {
            let right = self.login.basic(header(&parts.headers, "authorization"), caller.client);
            if right.await != Some(true) {
                let mut challenge = plain(StatusCode::UNAUTHORIZED, "Unauthorized\n");
                let realm = HeaderValue::from_static("Basic realm=\"XDCCGetarr\"");
                challenge.headers_mut().insert(WWW_AUTHENTICATE, realm);
                return challenge;
            }
        }
        if below(path, "/signalr") {
            return tokio::select! {
                answer = self.clone().hub(&mut parts, body, path, caller, basic) => answer,
                _ = gone.cancelled(), if get => StatusCode::NO_CONTENT.into_response(),
            };
        }
        if below(path, API) {
            // a password is checked to the end
            let ends = get && !parts.headers.contains_key("x-xg-password");
            let mut call = Call {
                headers: parts.headers,
                caller,
                authenticated: bypassed || basic,
                body: Vec::new(),
            };
            return tokio::select! {
                answer = self.clone().api(&method, &uri, &path[API.len()..], &mut call, body) => answer,
                _ = gone.cancelled(), if ends => StatusCode::NO_CONTENT.into_response(),
            };
        }
        if !get {
            return match is_page(path) {
                true => StatusCode::METHOD_NOT_ALLOWED.into_response(),
                false => StatusCode::NOT_FOUND.into_response(),
            };
        }
        if let Some(file) = self.file(path) {
            return send(&file, &parts.headers, method == Method::HEAD).await;
        }
        if below(path, "/v2") {
            // the pages of before, also with what a browser would take for another host: /v2//example.org
            let rest = path["/v2".len()..].trim_start_matches(['/', '\\']);
            let query = uri.query().map_or(String::new(), |query| format!("?{query}"));
            let location = format!("{}/{rest}{query}", self.url_base);
            return (StatusCode::FOUND, [(LOCATION, location)]).into_response();
        }
        if is_page(path) {
            return self.index();
        }
        StatusCode::NOT_FOUND.into_response()
    }

    /// Whether a refusal is logged: one line a minute for each address, not one for each request.
    fn is_logged(&self, peer: IpAddr, logger: &'static str) -> bool {
        let mut logged = self.refused.lock().unwrap();
        let last = logged.get(&(peer, logger));
        if last.is_some_and(|last| last.elapsed() < REFUSED_LOGGED) {
            return false;
        }
        if logged.len() > 1000 {
            logged.clear();
        }
        logged.insert((peer, logger), Instant::now());
        true
    }

    fn log_refused(&self, host: &str, peer: IpAddr) {
        const LOGGER: &str = "SecurityGate";
        if !self.is_logged(peer, LOGGER) {
            return;
        }
        let mut host = name_of(host).unwrap_or_default();
        if host.len() > 100 {
            // is_host() lets ASCII only through
            host.truncate(100);
            host.push_str("...");
        }
        let message = format!("Check() refused the host '{host}' of {peer}: not in the Allowed Hosts");
        log(Level::Warn, LOGGER, &message);
    }

    async fn hub(
        self: Arc<Web>,
        parts: &mut Parts,
        mut body: BodyReader,
        path: &str,
        caller: Caller,
        basic: bool,
    ) -> Response {
        // a page of another origin of the same site has the cookie too, and a WebSocket needs no other check
        if !same_origin(&parts.headers) {
            return StatusCode::FORBIDDEN.into_response();
        }
        let ticket = match basic {
            true => self.login.basic_ticket(),
            false => cookie(&parts.headers).to_string(),
        };
        let web = self.clone();
        let peer = caller.proxy.unwrap_or(caller.client);
        let forwarded = texts(&parts.headers, "x-forwarded-for").collect::<Vec<_>>().join(",");
        // asked again for each message: a logout, another password or other settings end them
        let logged_in = move || {
            let policy = web.login.policy();
            policy.login_bypassed(&policy.caller(peer, &forwarded)) || web.login.is_logged_in(&ticket)
        };
        if !logged_in() {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let parameters: HashMap<String, String> = Query::try_from_uri(&parts.uri).map_or(HashMap::new(), |all| all.0);
        let parameter = |name: &str| {
            let found = parameters.iter().find(|(known, _)| known.eq_ignore_ascii_case(name));
            found.map(|(_, value)| value.as_str())
        };
        if is(path, "/signalr/messages/negotiate") {
            return hub::negotiate(&self.app, &parts.method, parameter("negotiateVersion"));
        }
        if !is(path, "/signalr/messages") {
            return StatusCode::NOT_FOUND.into_response();
        }
        let id = parameter("id").unwrap_or_default().to_string();
        match body.whole(MAX_BODY).await {
            Ok(body) => hub::connect(&self.app, parts, id, &body, logged_in).await,
            Err(error) => internal_error(&error),
        }
    }

    async fn api(
        self: Arc<Web>,
        method: &Method,
        uri: &Uri,
        path: &str,
        call: &mut Call,
        mut body: BodyReader,
    ) -> Response {
        let (asked, method) = (
            method.as_str(),
            if method == Method::HEAD { "GET" } else { method.as_str() },
        );
        let of_path = || {
            ROUTES
                .iter()
                .filter_map(|route| route.split_once(' '))
                .filter(|(_, pattern)| matches(pattern, path))
        };
        let route = of_path().find(|(known, _)| method.eq_ignore_ascii_case(known));
        let Some((method, pattern)) = route else {
            return match of_path().next() {
                Some(_) => StatusCode::METHOD_NOT_ALLOWED.into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            };
        };
        let route = format!("{method} {pattern}");
        // an upload shows its login before a byte of it is read
        if route != UPLOAD {
            match body.whole(MAX_BODY).await {
                Ok(body) => call.body = body,
                Err(error) => {
                    let mut response = internal_error(&error);
                    response
                        .headers_mut()
                        .insert(CONNECTION, HeaderValue::from_static("close"));
                    return response;
                }
            }
        }
        let logged_in = call.authenticated || self.login.is_logged_in(cookie(&call.headers));
        if let Some(denied) = denied(asked, path, logged_in, header(&call.headers, "x-requested-with")) {
            return denied;
        }
        let mut response = match route.as_str() {
            "POST /login" => self.login.login(call).await,
            "POST /logout" => self.login.logout(call).await,
            "GET /auth" => self.login.state(call),
            "POST /reset-password/request" => self.login.request_reset(call),
            "POST /reset-password" => self.login.reset(call).await,
            "PUT /password" => self.login.change(call).await,
            UPLOAD => {
                body.is_upload = true;
                system::restore_upload(&self, call, body).await
            }
            route if method == "GET" => {
                let read = match read_api(&self, pattern, uri, call).await {
                    None => system::read(&self, route, uri, call).await,
                    read => read,
                };
                read.unwrap_or_else(|| StatusCode::NOT_IMPLEMENTED.into_response())
            }
            route => {
                let name = path.trim_end_matches('/').rsplit('/').next().unwrap_or_default();
                let written = write(&self, route, name, call).await;
                written.unwrap_or_else(|| StatusCode::NOT_IMPLEMENTED.into_response())
            }
        };
        if !response.headers().contains_key(SET_COOKIE)
            && let Some(cookie) = self.login.renewed(&call.headers)
            && let Ok(cookie) = HeaderValue::from_str(&cookie)
        {
            response.headers_mut().insert(SET_COOKIE, cookie);
        }
        response
    }

    async fn newznab(&self, parts: &Parts, peer: IpAddr) -> Response {
        let host = header(&parts.headers, "host");
        let url = format!("http://{}{}/newznab/api", authority(host), self.url_base);
        let known = |key: &str| self.knows(key, peer, "NewznabHandler", "Newznab");
        newznab::answer(&self.app, parameters(&parts.uri), &url, known).await
    }

    async fn sabnzbd(&self, parts: &Parts, mut body: BodyReader, peer: IpAddr) -> Response {
        let mut form = Form::default();
        let mut close = false;
        let knows = |key: &str| self.knows(key, peer, "SabnzbdHandler", "SABnzbd");
        let query = fields(parts.uri.query().unwrap_or_default());
        // a key in the query is looked at before the body is read; the version needs none
        let needs_key = value(&query, "mode").is_none_or(|mode| !mode.trim().eq_ignore_ascii_case("version"));
        let key = value(&query, "apikey").filter(|_| needs_key);
        let known = key.map(|key| !key.trim().is_empty() && knows(&key));
        if known == Some(false) {
            close = !body.is_empty();
            body.ignore();
        } else if let Some(kind) = Kind::of(header(&parts.headers, "content-type")) {
            // what is no form is not read, and a broken one counts as none
            match body.whole(form::MAX_FORM).await {
                Ok(body) => form = kind.read(&body).unwrap_or_default(),
                Err(_) => close = true,
            }
        }
        let request = sabnzbd::Request {
            // the query wins
            parameter: |name: &str| value(&query, name).or(value(&form.fields, name)).unwrap_or_default(),
            upload: form.file.take(),
            client: form::client(header(&parts.headers, "user-agent")),
        };
        let known = |key: &str| known.unwrap_or_else(|| knows(key));
        let mut response = sabnzbd::respond(&self.app, request, known).await;
        if close {
            response
                .headers_mut()
                .insert(CONNECTION, HeaderValue::from_static("close"));
        }
        response
    }

    /// A key that is there and enabled. Its page counts how often it was used, and refused.
    fn knows(&self, key: &str, peer: IpAddr, logger: &'static str, api: &str) -> bool {
        let known = newznab::guid(key).is_some_and(|key| self.app.model.lock().unwrap().uses(key));
        if !known && self.is_logged(peer, logger) {
            let message = format!("{api} request rejected: invalid or disabled api key");
            log(Level::Warn, logger, &message);
        }
        known
    }

    /// The file of the interface at a path, none for what is no file of a web page.
    fn file(&self, path: &str) -> Option<PathBuf> {
        let name = path.trim_start_matches('/');
        content_type(name)?;
        if path.contains("..") || path.contains(['%', '\\']) || name.split('/').any(|part| part.starts_with('.')) {
            return None;
        }
        Some(self.folder.join(name)).filter(|file| !below(path, "/api") && file.is_file())
    }

    fn index(&self) -> Response {
        let Ok(html) = std::fs::read(self.folder.join("index.html")) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let html = String::from_utf8_lossy(&html);
        let html = rewritten(html.trim_start_matches('\u{feff}'), &self.url_base, &self.instance);
        let headers = [(CONTENT_TYPE, "text/html; charset=utf-8"), (CACHE_CONTROL, "no-cache")];
        (headers, html).into_response()
    }
}

fn is_page(path: &str) -> bool {
    let api = ["/api", "/sabnzbd", "/newznab", "/signalr"]
        .iter()
        .any(|api| below(path, api));
    // a browser takes // for another host
    !api && !path.starts_with("//") && !path.rsplit('/').next().unwrap_or("").contains('.')
}

fn matches(pattern: &str, path: &str) -> bool {
    let (pattern, path) = (pattern.trim_matches('/').split('/'), path.trim_matches('/').split('/'));
    let same = |(pattern, part): (&str, &str)| match pattern.starts_with('{') {
        true => !part.is_empty(),
        false => pattern.eq_ignore_ascii_case(part),
    };
    pattern.clone().count() == path.clone().count() && pattern.zip(path).all(same)
}

/// The answer to who may not: no login, or a request that a page of another site can send too.
fn denied(method: &str, path: &str, logged_in: bool, requested_with: &str) -> Option<Response> {
    let route = format!("{method} {}", path.trim_end_matches('/').to_ascii_lowercase());
    let open = [
        "POST /login",
        "POST /logout",
        "POST /reset-password",
        "POST /reset-password/request",
    ];
    if route == "GET /auth" {
        None
    } else if !logged_in && !open.contains(&route.as_str()) {
        Some(error(StatusCode::UNAUTHORIZED, "Not logged in"))
    } else if requested_with.trim().is_empty() {
        let message = "Writes need the X-Requested-With header";
        Some(error(StatusCode::FORBIDDEN, message))
    } else {
        None
    }
}

/// The body of a request while it comes.
pub struct BodyReader {
    body: Incoming,
    /// of its connection, until all of it is there
    place: Option<Arc<Place>>,
    /// of who may send much: each piece shows that it goes on
    is_upload: bool,
    start: Instant,
    length: u64,
}

impl BodyReader {
    fn new(body: Incoming, place: Option<Arc<Place>>) -> BodyReader {
        BodyReader {
            body,
            place,
            is_upload: false,
            start: Instant::now(),
            length: 0,
        }
    }

    /// The next part, none at the end. An error for one that is longer than `max`, too slow or broken.
    pub async fn next(&mut self, max: u64) -> std::result::Result<Option<Bytes>, String> {
        let too_large = |length| {
            if length > max {
                Err(TOO_LARGE.to_string())
            } else {
                Ok(())
            }
        };
        too_large(self.length + self.body.size_hint().lower())?;
        loop {
            let until = self.start + BODY_GRACE.max(Duration::from_secs(self.length / BODY_RATE));
            let frame = timeout_at(until, poll_fn(|cx| Pin::new(&mut self.body).poll_frame(cx))).await;
            let Some(frame) = frame.map_err(|_| "the body comes too slowly")? else {
                if let Some(place) = self.place.take() {
                    place.is_answered();
                }
                return Ok(None);
            };
            if let Ok(data) = frame.map_err(|error| error.to_string())?.into_data() {
                self.length += data.len() as u64;
                too_large(self.length)?;
                if let Some(place) = self.place.as_ref().filter(|_| self.is_upload) {
                    place.wait();
                }
                return Ok(Some(data));
            }
        }
    }

    /// The start of it, at most `keep` bytes.
    async fn whole(&mut self, keep: usize) -> std::result::Result<Vec<u8>, String> {
        let mut kept = Vec::new();
        while let Some(data) = self.next(MAX_REQUEST_BODY).await? {
            kept.extend_from_slice(&data[..data.len().min(keep - kept.len())]);
        }
        Ok(kept)
    }

    fn is_empty(&self) -> bool {
        self.body.is_end_stream()
    }

    /// Lets what still comes go, for a moment: most programs only read the answer once they sent it all.
    pub fn ignore(mut self) {
        // it may be answered by then
        self.place = None;
        tokio::spawn(timeout(BODY_GRACE, async move {
            while let Ok(Some(_)) = self.next(u64::MAX).await {}
        }));
    }
}

/// A parameter by its name in any case, the values of one that is there twice with a comma, but for empty
/// ones; empty without.
pub fn parameters(uri: &Uri) -> impl Fn(&str) -> String {
    let query = fields(uri.query().unwrap_or_default());
    move |name| value(&query, name).unwrap_or_default()
}

/// The names and values of a query or a form.
pub fn fields(text: &str) -> Vec<(String, String)> {
    pairs(text).collect()
}

/// The same, one after the other.
pub fn pairs(text: &str) -> impl Iterator<Item = (String, String)> {
    let parts = text.split('&').filter(|part| !part.is_empty());
    parts
        .map(|part| part.split_once('=').unwrap_or((part, "")))
        .map(|(name, value)| (unescaped(name), unescaped(value)))
}

/// None when it is not there at all, which leaves it to the form.
fn value(fields: &[(String, String)], name: &str) -> Option<String> {
    let values = fields
        .iter()
        .filter(|(known, _)| known.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str());
    let mut values = values.peekable();
    values.peek()?;
    Some(values.filter(|value| !value.is_empty()).collect::<Vec<_>>().join(","))
}

/// `+` is a blank. What is no UTF-8 stays as it was sent.
fn unescaped(text: &str) -> String {
    let text = text.replace('+', " ");
    let mut unescaped = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(start) = rest.find('%') {
        unescaped.push_str(&rest[..start]);
        rest = &rest[start..];
        let byte = |code: &str| {
            u8::from_str_radix(code.get(1..3)?, 16)
                .ok()
                .filter(|_| !code.contains('+'))
        };
        // a character has at most four bytes
        let codes = (0..4).map_while(|n| rest.get(3 * n..3 * n + 3));
        let bytes: Vec<u8> = codes
            .map_while(|code| code.starts_with('%').then(|| byte(code))?)
            .collect();
        let c = bytes
            .utf8_chunks()
            .next()
            .and_then(|chunk| chunk.valid().chars().next());
        match c {
            Some(c) => {
                unescaped.push(c);
                rest = &rest[3 * c.len_utf8()..];
            }
            None => {
                unescaped.push('%');
                rest = &rest[1..];
            }
        }
    }
    unescaped + rest
}

/// A Host header as it is in an address: in lower case, without the port of http.
fn authority(host: &str) -> String {
    let host = host.to_ascii_lowercase();
    let (name, port) = match host.rsplit_once(':') {
        Some((name, port)) if !port.contains(']') => (name, port),
        _ => (host.as_str(), ""),
    };
    let address = name
        .strip_prefix('[')
        .and_then(|name| name.strip_suffix(']')?.parse::<Ipv6Addr>().ok());
    let name = address.map_or(name.into(), |address| format!("[{address}]"));
    // also one that is no port, as 65536
    match port.trim_start_matches('0') {
        "" if port.is_empty() => name,
        "80" => name,
        "" => name + ":0",
        port => format!("{name}:{port}"),
    }
}

/// No Origin, or one whose host and port are the request's: a browser opens a WebSocket for any page.
fn same_origin(headers: &HeaderMap) -> bool {
    let origin = header(headers, "origin");
    if origin.is_empty() {
        return true;
    }
    let Some((scheme, origin)) = origin.split_once("://") else {
        return false;
    };
    let port = if scheme.eq_ignore_ascii_case("https") {
        ":443"
    } else {
        ":80"
    };
    let without = |host: &str| host.strip_suffix(port).unwrap_or(host).to_ascii_lowercase();
    without(origin) == without(header(headers, "host"))
}

/// Of the files that a web page has; nothing else is served.
fn content_type(name: &str) -> Option<&'static str> {
    let (_, extension) = name.rsplit('/').next()?.rsplit_once('.')?;
    Some(match extension.to_ascii_lowercase().as_str() {
        "html" => "text/html",
        "js" | "mjs" => "text/javascript",
        "css" => "text/css",
        "map" => "text/plain",
        "png" => "image/png",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "jpg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "woff" => "application/font-woff",
        "woff2" => "font/woff2",
        "webmanifest" => "application/manifest+json",
        _ => return None,
    })
}

/// A file, or that the browser has it already. In pieces: a slow client does not keep it in memory.
async fn send(path: &Path, headers: &HeaderMap, head: bool) -> Response {
    const PIECE: usize = 16 * 1024;
    let opened = async {
        let file = tokio::fs::File::open(path).await?;
        let about = file.metadata().await?;
        Ok::<_, Error>((file, about.len(), about.modified()?))
    };
    let (file, length, modified) = match opened.await {
        Ok(opened) => opened,
        Err(error) => {
            log(Level::Error, "KestrelHost", &format!("{}: {error}", path.display()));
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let tag = etag(modified);
    let not_modified = match header(headers, "if-none-match") {
        "" => httpdate::parse_http_date(header(headers, "if-modified-since"))
            // the header has whole seconds
            .is_ok_and(|since| modified < since + Duration::from_secs(1)),
        known => known == tag,
    };
    if not_modified {
        return StatusCode::NOT_MODIFIED.into_response();
    }
    let kind = content_type(&path.to_string_lossy()).unwrap_or_default();
    let headers = [
        (ETAG, tag),
        (LAST_MODIFIED, httpdate::fmt_http_date(modified)),
        (CONTENT_TYPE, kind.into()),
        (CONTENT_LENGTH, length.to_string()),
    ];
    let body = match head {
        true => Body::empty(),
        false => Body::from_stream(ReaderStream::with_capacity(file, PIECE)),
    };
    (headers, body).into_response()
}

/// The time in 100 ns since year 1.
fn etag(modified: SystemTime) -> String {
    let since = modified.duration_since(UNIX_EPOCH).unwrap_or_default();
    format!("\"{:x}\"", since.as_nanos() / 100 + 621_355_968_000_000_000)
}

/// The page with its URL base, from which it takes its files, and its name.
fn rewritten(html: &str, url_base: &str, instance: &str) -> String {
    let mut html = html.to_string();
    let base = format!("<base href=\"{url_base}/\" />");
    if let Some((start, end)) = tag(&html, "<base", false) {
        html.replace_range(start..end, &base);
    } else if !url_base.is_empty() {
        let doctype = |html: &str| {
            html.trim_start()
                .get(..9)
                .is_some_and(|start| start.eq_ignore_ascii_case("<!doctype"))
        };
        let at = match tag(&html, "<head", true) {
            Some((_, end)) => end,
            None if doctype(&html) => html.find('>').map_or(0, |end| end + 1),
            None => 0,
        };
        html.insert_str(at, &base);
    }
    if instance != DEFAULT_INSTANCE
        && let Some(start) = html.to_ascii_lowercase().find("<title>")
        && let text = start + "<title>".len()
        && let Some(end) = html[text..].find('<').map(|end| text + end)
        && html[end..]
            .get(..8)
            .is_some_and(|tag| tag.eq_ignore_ascii_case("</title>"))
    {
        html.replace_range(text..end, &escaped(instance));
    }
    html
}

/// Where a tag starts and ends; `bare` when it may be without attributes.
fn tag(html: &str, name: &str, bare: bool) -> Option<(usize, usize)> {
    let lower = html.to_ascii_lowercase();
    let mut starts = lower.match_indices(name).map(|(start, _)| start);
    starts.find_map(|start| {
        let rest = &html[start + name.len()..];
        let right = rest.starts_with(char::is_whitespace) || (bare && rest.starts_with('>'));
        let end = rest.find('>').filter(|_| right)?;
        Some((start, start + name.len() + end + 1))
    })
}

/// For HTML.
fn escaped(text: &str) -> String {
    let mut escaped = String::new();
    for c in text.chars() {
        match c {
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '&' => escaped.push_str("&amp;"),
            '"' => escaped.push_str("&quot;"),
            '\'' | '\u{a0}'..='\u{ff}' | '\u{10000}'.. => escaped.push_str(&format!("&#{};", c as u32)),
            _ => escaped.push(c),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_new_connection_takes_the_place_that_waited_longest() {
        let places = Arc::new(Places::default());
        let mut open: Vec<Place> = (0..MAX_CONNECTIONS).map(|_| places.take().unwrap()).collect();
        assert!(places.take().is_none());
        // one that has just come may still send its request
        let began = Instant::now();
        let new = places.take_from_others().await;
        assert!(open[0].closed.is_cancelled() && began.elapsed() >= Places::PATIENCE);
        open[0] = new;
        // the first one is answered, the second one took a piece of its answer
        open[0].is_answered();
        open[1].wait();
        let is_closed = |open: &[Place], at: usize| open[at].closed.is_cancelled();
        let new = places.take_from_others().await;
        assert!(is_closed(&open, 2) && !(is_closed(&open, 0) || is_closed(&open, 1) || is_closed(&open, 3)));
        new.is_answered();
        // all are answered: it waits until one is not
        for place in &open {
            place.is_answered();
        }
        assert!(
            timeout(Duration::from_secs(50), places.take_from_others())
                .await
                .is_err()
        );
        open[5].wait();
        let last = places.take_from_others().await;
        assert!(is_closed(&open, 5));
        // all ask again and again, none of them waits for long
        last.is_answered();
        let asking = async {
            loop {
                for place in &open {
                    place.is_answered();
                    place.wait();
                }
                tokio::time::sleep(Places::PATIENCE / 2).await;
            }
        };
        let newest = tokio::select! {
            place = timeout(Places::PATIENCE * 2, places.take_from_others()) => place.unwrap(),
            () = asking => unreachable!(),
        };
        // each place is free once
        open.clear();
        drop((new, last, newest));
        assert_eq!(places.state.lock().unwrap().open, 0);
        assert!(places.state.lock().unwrap().waiting.is_empty());
    }
}
