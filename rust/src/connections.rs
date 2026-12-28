//! Settings › Connect: the connections of `connect.rs`, as `/api/v1/notification` shows and changes them.
//! Their secrets are masked. A saved one goes only where it went before.

use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{Map, Value, json};
use url::{Position, Url};

use crate::body::Body;
use crate::connect::{Connection, Event, Kind, http_url};
use crate::log::{Level, log};
use crate::login::{Call, MAX_PASSWORD, internal_error};
use crate::server::Web;
use crate::web::{Answer, answer, blocking, error, json_text, wrong};
use crate::write::{done, valid};

const MASK: &str = "********";
const MAX: usize = 50;

struct Field {
    name: &'static str,
    label: &'static str,
    help: Option<&'static str>,
    kind: &'static str,
    /// `apiKey`: the path of the URL is the secret
    privacy: &'static str,
    required: bool,
    /// the first one is the default
    options: Option<&'static [&'static str]>,
}

const FIELD: Field = Field {
    name: "",
    label: "",
    help: None,
    kind: "textbox",
    privacy: "normal",
    required: false,
    options: None,
};

const DISCORD: &[Field] = &[
    Field {
        name: "webHookUrl",
        label: "Webhook URL",
        help: Some("Discord channel webhook url"),
        kind: "url",
        privacy: "apiKey",
        required: true,
        ..FIELD
    },
    Field {
        name: "username",
        label: "Username",
        help: Some("The username to post as, defaults to Discord webhook default"),
        privacy: "userName",
        ..FIELD
    },
    Field {
        name: "avatar",
        label: "Avatar",
        help: Some(
            "Link to an image, e.g. https://example.com/xg.png, shown as the picture of these messages in Discord; \
             empty keeps the webhook's own",
        ),
        kind: "url",
        ..FIELD
    },
    Field {
        name: "author",
        label: "Author",
        help: Some("Override the embed author that shows for this notification. Blank is instance name"),
        ..FIELD
    },
];

const WEBHOOK: &[Field] = &[
    Field {
        name: "url",
        label: "Webhook URL",
        kind: "url",
        required: true,
        ..FIELD
    },
    Field {
        name: "method",
        label: "Method",
        help: Some("Which HTTP method to use submit to the Webservice"),
        kind: "select",
        options: Some(&["POST", "PUT"]),
        ..FIELD
    },
    Field {
        name: "username",
        label: "Username",
        privacy: "userName",
        ..FIELD
    },
    Field {
        name: "password",
        label: "Password",
        kind: "password",
        privacy: "password",
        ..FIELD
    },
];

const PROVIDERS: [(&str, &[Field]); 2] = [("Discord", DISCORD), ("Webhook", WEBHOOK)];

fn provider(name: &str) -> Option<&'static (&'static str, &'static [Field])> {
    PROVIDERS.iter().find(|known| known.0.eq_ignore_ascii_case(name))
}

/// The scheme, the host and the port.
fn server_of(url: &Url) -> String {
    let authority = &url[Position::BeforeHost..Position::AfterPort];
    format!("{}://{authority}", url.scheme())
}

/// A value without its secret.
fn masked(field: &Field, value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    if field.privacy == "password" {
        return MASK.into();
    }
    let Some(url) = http_url(value).filter(|_| field.kind == "url") else {
        return value.into();
    };
    if field.privacy == "apiKey" {
        return format!("{}/{MASK}", server_of(&url));
    }
    match url.query() {
        Some(query) if !query.is_empty() => format!("{}{}?{MASK}", server_of(&url), url.path()),
        _ if has_login(&url) => server_of(&url) + url.path(),
        _ => value.into(),
    }
}

fn has_login(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

fn resource(connection: &Connection) -> Value {
    let name = connection.implementation.as_str();
    let fields = provider(name).map_or(&[][..], |provider| provider.1);
    let fields = fields.iter().map(|field| {
        let mut shown = json!({
            "name": field.name,
            "label": field.label,
            "helpText": field.help,
            "type": field.kind,
            "privacy": field.privacy,
            "required": field.required,
            "value": masked(field, connection.field(field.name)),
        });
        if let Some(options) = field.options {
            shown["selectOptions"] = json!(options);
        }
        shown
    });
    json!({
        "id": connection.id,
        "name": connection.name,
        "implementation": name,
        "implementationName": provider(name).map_or(name, |provider| provider.0),
        "onGrab": connection.on_grab,
        "onDownload": connection.on_download,
        "onFailure": connection.on_failure,
        "onHealthIssue": connection.on_health_issue,
        "onHealthRestored": connection.on_health_restored,
        "includeHealthWarnings": connection.include_health_warnings,
        "fields": fields.collect::<Vec<_>>(),
    })
}

pub fn list(web: &Web) -> Response {
    let mut connections = web.app.connect.connections();
    connections.sort_by_key(|connection| connection.name.to_uppercase());
    answer(StatusCode::OK, &connections.iter().map(resource).collect::<Vec<_>>())
}

/// What there is to fill in for each kind.
pub fn schema() -> Response {
    let empty = PROVIDERS.map(|(name, fields)| {
        let default = |field: &Field| field.options.map_or("", |options| options[0]);
        let fields = fields.iter().map(|field| (field.name.into(), default(field).into()));
        resource(&Connection {
            name: name.into(),
            implementation: name.into(),
            fields: fields.collect(),
            ..Connection::default()
        })
    });
    answer(StatusCode::OK, &empty)
}

/// The connection of a body, over the saved one that it changes. A masked value is the saved one.
fn parse(body: &mut Body, saved: Option<&Connection>) -> Result<Connection, Box<Response>> {
    let name = body.text("name", 100).unwrap_or_default().trim().to_string();
    let implementation = body.text("implementation", 32).unwrap_or_default();
    let mut flag = |name| body.flag(name).unwrap_or_default();
    let mut connection = Connection {
        id: 0,
        name,
        implementation: String::new(),
        on_grab: flag("onGrab"),
        on_download: flag("onDownload"),
        on_failure: flag("onFailure"),
        on_health_issue: flag("onHealthIssue"),
        on_health_restored: flag("onHealthRestored"),
        include_health_warnings: flag("includeHealthWarnings"),
        fields: Map::new(),
    };
    if connection.name.is_empty() {
        body.wrong.push("name is required".into());
    }
    let Some((implementation, fields)) = provider(&implementation) else {
        body.wrong.push("implementation must be one of Discord, Webhook".into());
        return Err(wrong(body.wrong.join("; ")));
    };
    connection.implementation = (*implementation).into();
    let saved = saved.filter(|saved| saved.implementation.eq_ignore_ascii_case(implementation));
    let sent = sent(body)?;
    let mut restored = Vec::new();
    for field in *fields {
        let value = sent
            .iter()
            .rev()
            .find(|(name, _)| name.eq_ignore_ascii_case(field.name));
        let default = field.options.map_or("", |options| options[0]);
        let mut value = value.map_or(default, |(_, value)| value).trim();
        let before = saved.map_or("", |saved| saved.field(field.name));
        if !value.is_empty() && value != before && value == masked(field, before) {
            value = before;
            restored.push(field.label);
        }
        connection.fields.insert(field.name.into(), value.into());
    }
    let urls = |connection: &Connection| {
        let urls = fields.iter().filter(|field| field.kind == "url");
        let servers = urls.map(|field| http_url(connection.field(field.name)).map(|url| server_of(&url)));
        servers.collect::<Vec<_>>()
    };
    // else a new address would get the saved password
    if !restored.is_empty() && saved.is_some_and(|saved| urls(saved) != urls(&connection)) {
        let again = |label| format!("The URL is another server now: enter the {label} again");
        body.wrong.extend(restored.into_iter().map(again));
        return Err(wrong(body.wrong.join("; ")));
    }
    let checks = fields
        .iter()
        .filter_map(|field| check(field, connection.field(field.name)));
    body.wrong.extend(checks);
    valid(body).map(|()| connection)
}

/// The names and the values of the fields.
fn sent(body: &mut Body) -> Result<Vec<(String, String)>, Box<Response>> {
    let fields = match body.fields.remove("fields") {
        None => return Ok(Vec::new()),
        Some(Value::Array(fields)) => fields,
        Some(_) => {
            body.wrong.push("fields must be a list of {name, value}".into());
            return Err(wrong(body.wrong.join("; ")));
        }
    };
    let mut sent = Vec::new();
    for field in fields {
        let Value::Object(field) = field else { continue };
        let mut field = Body::of(field);
        let (name, value) = (field.text("name", 64), field.text("value", 2048));
        body.wrong.append(&mut field.wrong);
        sent.extend(name.map(|name| (name, value.unwrap_or_default())));
    }
    Ok(sent)
}

fn check(field: &Field, value: &str) -> Option<String> {
    let label = field.label;
    if value.is_empty() {
        return field.required.then(|| format!("{label} is required"));
    }
    if field.kind == "url" {
        return match http_url(value) {
            None => Some(format!("{label} must be an http or https URL")),
            Some(url) if has_login(&url) => Some(format!(
                "{label} must not hold a user name or password: use the fields for them"
            )),
            _ => None,
        };
    }
    let options = field.options.filter(|options| !options.contains(&value))?;
    Some(format!("{label} must be one of {}", options.join(", ")))
}

/// Asks for the web password: whoever is logged in could send what XG says elsewhere.
async fn allowed(web: &Web, call: &Call, body: &mut Body, what: &str) -> Result<(), Box<Response>> {
    let password = body.text("password", MAX_PASSWORD);
    let needed = "The web password is needed to change the connections";
    let words = [what, needed, "the connections stay"];
    let denied = web.login.password_denied(&call.caller, password, words).await;
    valid(body)?;
    denied.map_or(Ok(()), |denied| Err(Box::new(denied)))
}

/// Changes the connections and saves them; two that write at once do it one after the other. `edit` gives
/// the connection that it is about, `done` says for the log what happened to it.
async fn save(
    web: &Arc<Web>,
    call: &Call,
    edit: impl FnOnce(&mut Vec<Connection>) -> Result<Connection, Box<Response>> + Send + 'static,
    done: impl FnOnce(&str, &Connection) -> String + Send + 'static,
) -> Result<Connection, Box<Response>> {
    let (web, by) = (web.clone(), call.caller.text.clone());
    let saved = blocking(move || {
        let _one = web.started.changing.lock().unwrap();
        let mut connections = web.app.connect.connections();
        let edited = edit(&mut connections)?;
        let text = json_text(&connections);
        let saved = web.login.change_settings(|settings| settings.set("Connections", text));
        saved.map_err(|error| Box::new(internal_error(&error)))?;
        web.app.connect.set_connections(connections);
        warn(done(&by, &edited));
        Ok(edited)
    });
    saved.await?
}

fn place(connections: &[Connection], id: &str) -> Result<usize, Box<Response>> {
    let id = id.trim().parse::<i32>().ok();
    let place = connections.iter().position(|connection| Some(connection.id) == id);
    place.ok_or_else(|| Box::new(error(StatusCode::NOT_FOUND, "Unknown connection")))
}

fn is_new(connections: &[Connection], connection: &Connection) -> Result<(), Box<Response>> {
    let name = |connection: &Connection| connection.name.to_uppercase();
    let mut others = connections.iter().filter(|known| known.id != connection.id);
    match others.any(|known| name(known) == name(connection)) {
        true => Err(wrong("There is a connection with this name already")),
        false => Ok(()),
    }
}

fn warn(message: String) {
    log(Level::Warn, "ApiV1Module", &message);
}

pub async fn add(web: &Arc<Web>, call: &Call, mut body: Body) -> Answer {
    valid(&body)?;
    let mut connection = parse(&mut body, None)?;
    allowed(web, call, &mut body, "AddNotification").await?;
    let edit = move |connections: &mut Vec<Connection>| {
        if connections.len() >= MAX {
            return Err(wrong(format!("At most {MAX} connections")));
        }
        let last = connections.iter().map(|known| known.id).max().unwrap_or(0);
        connection.id = last.wrapping_add(1);
        is_new(connections, &connection)?;
        connections.push(connection.clone());
        Ok(connection)
    };
    let connection = save(
        web,
        call,
        edit,
        |by,
         Connection {
             implementation, name, ..
         }| { format!("AddNotification() {by} added the {implementation} connection '{name}'") },
    );
    let connection = connection.await?;
    Ok(answer(StatusCode::CREATED, &resource(&connection)))
}

pub async fn change(web: &Arc<Web>, call: &Call, id: &str, mut body: Body) -> Answer {
    valid(&body)?;
    place(&web.app.connect.connections(), id)?;
    allowed(web, call, &mut body, "UpdateNotification").await?;
    let id = id.to_string();
    let edit = move |connections: &mut Vec<Connection>| {
        let place = place(connections, &id)?;
        let mut connection = parse(&mut body, Some(&connections[place]))?;
        connection.id = connections[place].id;
        is_new(connections, &connection)?;
        connections[place] = connection.clone();
        Ok(connection)
    };
    let connection = save(web, call, edit, |by, Connection { name, .. }| {
        format!("UpdateNotification() {by} changed the connection '{name}'")
    });
    let connection = connection.await?;
    Ok(answer(StatusCode::OK, &resource(&connection)))
}

pub async fn remove(web: &Arc<Web>, call: &Call, id: &str, mut body: Body) -> Answer {
    valid(&body)?;
    place(&web.app.connect.connections(), id)?;
    allowed(web, call, &mut body, "DeleteNotification").await?;
    let id = id.to_string();
    let edit = move |connections: &mut Vec<Connection>| Ok(connections.remove(place(connections, &id)?));
    let removed = save(web, call, edit, |by, Connection { name, .. }| {
        format!("DeleteNotification() {by} deleted the connection '{name}'")
    });
    removed.await?;
    done()
}

/// Sends a test message with what is on the page, saved or not.
pub async fn test(web: &Web, call: &Call, mut body: Body) -> Answer {
    valid(&body)?;
    let id = body.number("id", 0, i32::MAX.into());
    valid(&body)?;
    let saved = web.app.connect.connections();
    let saved = saved.iter().find(|known| id == Some(known.id.into()) && known.id > 0);
    let connection = parse(&mut body, saved)?;
    if saved.is_some() {
        allowed(web, call, &mut body, "TestNotification").await?;
    }
    match web.app.connect.send(&connection, &Event::new(Kind::Test, "Test")).await {
        Ok(()) => Ok(answer(StatusCode::OK, &json!({}))),
        Err(error) => {
            warn(format!("TestNotification() '{}' failed: {error}", connection.name));
            Err(wrong(error))
        }
    }
}
