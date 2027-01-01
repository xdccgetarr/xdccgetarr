//! What `/api/v1` changes: networks, channels, packets, files, history, saved searches and API keys.
//! `server.rs` has checked the login. The settings are in `change.rs`, the connections in `connections.rs`.

use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use uuid::Uuid;

use crate::body::Body;
use crate::log::{Level, log};
use crate::login::{Call, internal_error};
use crate::model::{ApiKey, BotId, Choice, Common, Key, Model, Search, same_name};
use crate::networks::definition::{ENGINES, WRONG_SEASON, bare, is_season};
use crate::server::Web;
use crate::store::{Store, describe};
use crate::web::{Answer, answer, api_key, api_key_id, channel, error, find, packet_resource, search, server, wrong};
use crate::{App, change, connections, downloads, irc, system};

/// The answer to a route that changes something, none for one that is no route. `name` is the last
/// part of the path.
pub async fn write(web: &Arc<Web>, route: &str, name: &str, call: &Call) -> Option<Response> {
    let app = &web.app;
    let body = Body::new(&call.body);
    let answer = match route {
        "POST /servers" => add_server(app, body),
        "PUT /servers/{guid}" => change_server(app, name, body),
        "DELETE /servers/{guid}" => remove_server(app, name),
        "POST /channels" => add_channel(app, body),
        "PUT /channels/{guid}" => change_channel(app, name, body),
        "DELETE /channels/{guid}" => remove_channel(app, name),
        "PUT /packets/{guid}" => enable_packet(app, name, body),
        "POST /release" => download(app, body),
        "DELETE /files/{guid}" => remove_file(app, name).await,
        "DELETE /history" => clear_history(web).await,
        "POST /searches" => add_search(app, body),
        "PUT /searches/{guid}" => change_search(app, name, body),
        "DELETE /searches/{guid}" => remove(app, |model| search_of(model, name)),
        "POST /apikeys" => add_api_key(app, body),
        "PUT /apikeys/{id}" => enable_api_key(app, name, body),
        "DELETE /apikeys/{id}" => {
            let removed = remove(app, |model| api_key_of(model, name));
            app.hide_api_keys();
            removed
        }
        "DELETE /notifications" => clear_events(app),
        "POST /notification" => connections::add(web, call, body).await,
        "PUT /notification/{id}" => connections::change(web, call, name, body).await,
        "DELETE /notification/{id}" => connections::remove(web, call, name, body).await,
        "POST /notification/test" => connections::test(web, call, body).await,
        "PUT /config" => change::config(web, call, body).await,
        "PUT /config/filehandlers" => change::file_handlers(web, call, body).await,
        _ => return system::write(web, route, name, call, body).await,
    };
    Some(answer.unwrap_or_else(|error| *error))
}

pub fn valid(body: &Body) -> Result<(), Box<Response>> {
    match body.wrong.is_empty() {
        true => Ok(()),
        false => Err(wrong(body.wrong.join("; "))),
    }
}

/// Says what is missing, only when nothing else is wrong.
fn require(body: &mut Body, is_there: bool, message: &str) -> Result<(), Box<Response>> {
    if body.wrong.is_empty() && !is_there {
        body.wrong.push(message.into());
    }
    valid(body)
}

pub fn done() -> Answer {
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub fn log_info(message: &str) {
    log(Level::Info, "ApiV1Module", message);
}

// Where the object of a path is, as long as the model is locked.

fn server_of(model: &Model, guid: &str) -> Result<Uuid, Box<Response>> {
    find(guid, model.servers.iter(), |server| &server.common).map(|server| server.common.guid)
}

fn channel_of(model: &Model, guid: &str) -> Result<Uuid, Box<Response>> {
    let channels = model.servers.iter().flat_map(|server| &server.channels);
    find(guid, channels, |channel| &channel.common).map(|channel| channel.common.guid)
}

fn search_of(model: &Model, guid: &str) -> Result<Key, Box<Response>> {
    let searches = model.searches.iter().enumerate();
    find(guid, searches, |(_, search)| &search.common).map(|(s, _)| Key::Search(s))
}

/// By its ID: a URL ends up in the log of a proxy, and the GUID is the key itself.
fn api_key_of(model: &Model, id: &str) -> Result<Key, Box<Response>> {
    let id = id.trim().to_lowercase();
    let mut guids = model.api_keys.iter().map(|key| key.common.guid);
    match guids.position(|guid| api_key_id(guid) == id) {
        Some(k) => Ok(Key::ApiKey(k)),
        None => Err(Box::new(error(StatusCode::NOT_FOUND, "Unknown api key"))),
    }
}

fn packets(model: &Model) -> impl Iterator<Item = ((BotId, Uuid), &Common)> {
    model.servers.iter().flat_map(|server| {
        server.channels.iter().flat_map(|channel| {
            channel.bots.iter().flat_map(|bot| {
                let id = (server.common.guid, channel.common.guid, bot.common.guid);
                bot.packets
                    .iter()
                    .map(move |packet| ((id, packet.common.guid), &packet.common))
            })
        })
    })
}

fn remove(app: &App, place: impl FnOnce(&Model) -> Result<Key, Box<Response>>) -> Answer {
    let mut model = app.model.lock().unwrap();
    let key = place(&model)?;
    model.remove(key);
    done()
}

/// `{"enabled": …}`
fn enabled(mut body: Body) -> Result<bool, Box<Response>> {
    let enabled = body.flag("enabled");
    require(&mut body, enabled.is_some(), "enabled is required")?;
    Ok(enabled.unwrap_or_default())
}

/// A name of a network or a channel, which no blank may cut in two.
fn word(name: Option<&str>) -> &str {
    let name = name.unwrap_or_default().trim();
    if name.contains(char::is_whitespace) { "" } else { name }
}

/// What the user sets by hand: of the search engine and the season an empty text means none.
fn by_hand(body: &mut Body, old: Choice) -> Choice {
    let mut text = |name: &str, old, is_right: &dyn Fn(&str) -> bool, wrong: String| match body.text(name, 64) {
        None => old,
        Some(text) if text.is_empty() => None,
        Some(text) => {
            if !is_right(&text) {
                body.wrong.push(wrong);
            }
            Some(text.into())
        }
    };
    let is_engine = |engine: &str| ENGINES.contains(&engine);
    let wrong = format!("engine must be {} or empty", ENGINES.join(", "));
    Choice {
        definition: None,
        engine: text("engine", old.engine, &is_engine, wrong),
        season: text("season", old.season, &is_season, WRONG_SEASON.into()),
    }
}

/// With a `#` in front when it has none: `##lab` is another channel than `#lab`. None without a name.
fn with_hash(name: &str) -> Option<String> {
    match name.trim_start_matches('#') {
        "" => None,
        bare if bare == name => Some(format!("#{name}")),
        _ => Some(name.into()),
    }
}

fn channel_names(body: &mut Body) -> Option<Vec<String>> {
    let names = body.texts("channels", 100, 200)?;
    let names: Option<Vec<String>> = names
        .iter()
        .map(|name| with_hash(name.trim()).filter(|name| irc::is_channel_name(name)))
        .collect();
    if names.is_none() {
        body.wrong
            .push("channels must have names without spaces or commas".into());
    }
    names
}

/// From a definition, or by hand.
fn add_server(app: &Arc<App>, mut body: Body) -> Answer {
    let channels = channel_names(&mut body);
    let (name, port, choice, channels) = if let Some(id) = body.text("definition", 64) {
        valid(&body)?;
        let all = app.networks.all();
        let files = all.iter().filter(|network| !network.file.is_empty());
        let mut known = files.map(|file| &file.definition).chain(&app.networks.shipped);
        let definition = known.find(|definition| definition.id == id);
        let definition = definition.ok_or_else(|| wrong("There is no definition with this id"))?;
        let choice = Choice {
            definition: Some(id.into()),
            ..Choice::default()
        };
        let channels = channels.unwrap_or_else(|| definition.channels.clone());
        (definition.host(), definition.server.port, choice, channels)
    } else {
        let choice = by_hand(&mut body, Choice::default());
        let (name, port) = name_and_port(&mut body)?;
        (name, port, choice, channels.unwrap_or_default())
    };
    let added = irc::add_server(app, &name, port, choice, &channels);
    let guid = added.ok_or_else(name_is_taken)?;
    show_server(app, StatusCode::CREATED, guid)
}

fn name_and_port(body: &mut Body) -> Result<(String, i32), Box<Response>> {
    let (name, port) = (body.text("name", 255), body.number("port", 1, 65535));
    let name = word(name.as_deref());
    require(body, !name.is_empty(), "name is required, without spaces")?;
    let default = if bare(name) != name { 6697 } else { 6667 };
    Ok((name.into(), port.unwrap_or(default) as i32))
}

fn name_is_taken() -> Box<Response> {
    wrong("There is a server with this name already")
}

fn show_server(app: &App, status: StatusCode, guid: Uuid) -> Answer {
    let model = app.model.lock().unwrap();
    let s = model.find_server(guid).ok_or_else(gone)?;
    Ok(answer(status, &server(&model.servers[s])))
}

/// Another request removed it.
fn gone() -> Box<Response> {
    Box::new(error(StatusCode::NOT_FOUND, "Unknown guid"))
}

/// Switches a server on or off, or changes one that was set up by hand: with `name` all of it.
fn change_server(app: &Arc<App>, guid: &str, mut body: Body) -> Answer {
    let guid = server_of(&app.model.lock().unwrap(), guid)?;
    if body.has("name") {
        let old = {
            let model = app.model.lock().unwrap();
            let server = &model.servers[model.find_server(guid).ok_or_else(gone)?];
            if app.networks.is_defined(server) {
                return Err(wrong("The definition of the server says this"));
            }
            server.choice.clone().unwrap_or_default()
        };
        let choice = by_hand(&mut body, old);
        let (name, port) = name_and_port(&mut body)?;
        if !irc::change_server(app, guid, &name, port, choice) {
            return Err(name_is_taken());
        }
        return show_server(app, StatusCode::OK, guid);
    }
    irc::enable_server(app, guid, enabled(body)?);
    show_server(app, StatusCode::OK, guid)
}

fn remove_server(app: &Arc<App>, guid: &str) -> Answer {
    let guid = server_of(&app.model.lock().unwrap(), guid)?;
    irc::remove_server(app, guid);
    done()
}

/// The message that XG sends once it has joined: whether the body has one, and it, none when it is blank.
/// It goes into one IRC line.
fn message(body: &mut Body) -> (bool, Option<Box<str>>) {
    const NAME: &str = "messageAfterConnect";
    const MAX: usize = 400;
    let has = body.has(NAME);
    let message = body.text(NAME, MAX);
    if message.as_ref().is_some_and(|message| message.len() > MAX) {
        body.wrong.push(format!("{NAME} must be at most {MAX} bytes in UTF-8"));
    }
    let message = message.filter(|message| !message.trim().is_empty());
    (has, message.map(String::into_boxed_str))
}

fn add_channel(app: &App, mut body: Body) -> Answer {
    let guid = body.guid("serverGuid");
    let name = body.text("name", 200);
    let (_, message) = message(&mut body);
    require(&mut body, guid.is_some(), "serverGuid is required")?;
    let name = with_hash(word(name.as_deref()));
    require(&mut body, name.is_some(), "name is required, without spaces")?;
    let name = name.unwrap_or_default();
    let is_one = irc::is_channel_name(&name);
    require(&mut body, is_one, "name must not have commas")?;
    let server = guid.unwrap_or_default();
    if app.model.lock().unwrap().find_server(server).is_none() {
        return Err(Box::new(error(StatusCode::NOT_FOUND, "Unknown server")));
    }
    let added = irc::add_channel(app, server, &name, message);
    let guid = added.ok_or_else(|| wrong("The server has this channel already"))?;
    show_channel(app, StatusCode::CREATED, guid)
}

fn show_channel(app: &App, status: StatusCode, guid: Uuid) -> Answer {
    let model = app.model.lock().unwrap();
    let (s, c) = model.find_channel(guid).ok_or_else(gone)?;
    let parent = &model.servers[s];
    Ok(answer(status, &channel(parent, &parent.channels[c])))
}

fn change_channel(app: &App, guid: &str, mut body: Body) -> Answer {
    let guid = channel_of(&app.model.lock().unwrap(), guid)?;
    let (enabled, ask) = (body.flag("enabled"), body.flag("askForVersion"));
    let (has, message) = message(&mut body);
    let given = has || enabled.is_some() || ask.is_some();
    let missing = "enabled, askForVersion or messageAfterConnect is required";
    require(&mut body, given, missing)?;
    {
        let mut model = app.model.lock().unwrap();
        let (s, c) = model.find_channel(guid).ok_or_else(gone)?;
        let changed = &mut model.servers[s].channels[c];
        if let Some(ask) = ask {
            changed.ask_for_version = ask;
        }
        if has {
            changed.message_after_connect = message;
        }
        model.touch(Key::Channel(s, c));
    }
    if let Some(enabled) = enabled {
        irc::enable_channel(app, guid, enabled);
    }
    show_channel(app, StatusCode::OK, guid)
}

fn remove_channel(app: &Arc<App>, guid: &str) -> Answer {
    let guid = channel_of(&app.model.lock().unwrap(), guid)?;
    irc::remove_channel(app, guid);
    done()
}

fn enable_packet(app: &App, guid: &str, body: Body) -> Answer {
    let place = find(guid, packets(&app.model.lock().unwrap()), |packet| packet.1)?.0;
    switch_packet(app, place, enabled(body)?)
}

fn download(app: &App, mut body: Body) -> Answer {
    let guid = body.guid("guid");
    require(&mut body, guid.is_some(), "guid is required")?;
    let place = {
        let model = app.model.lock().unwrap();
        let place = packets(&model).find(|(_, common)| Some(common.guid) == guid);
        place.map(|(place, _)| place)
    };
    match place {
        Some(place) => switch_packet(app, place, true),
        None => Err(Box::new(error(StatusCode::NOT_FOUND, "Unknown packet"))),
    }
}

/// Asks for a packet, or stops its download.
fn switch_packet(app: &App, (bot, packet): (BotId, Uuid), enabled: bool) -> Answer {
    if enabled {
        downloads::enable(app, bot, packet);
    } else {
        downloads::cancel(app, bot, packet);
    }
    let model = app.model.lock().unwrap();
    let (((s, c, b), _), packet) = model.packet(bot, packet).ok_or_else(gone)?;
    let server = &model.servers[s];
    let channel = &server.channels[c];
    let resource = packet_resource(&model, server, channel, &channel.bots[b], packet);
    Ok(answer(StatusCode::OK, &resource))
}

/// A running download is stopped, a part that is kept for a resume goes.
async fn remove_file(app: &Arc<App>, guid: &str) -> Answer {
    let (guid, sender) = {
        let model = app.model.lock().unwrap();
        let file = find(guid, model.files.iter(), |file| &file.common)?;
        (file.common.guid, file.packet.map(|packet| (file.bot, packet)))
    };
    match sender {
        Some((bot, packet)) => downloads::cancel(app, bot, packet),
        None => downloads::remove(app, guid).await,
    }
    done()
}

async fn clear_history(web: &Web) -> Answer {
    let path = Store::path(&web.login.settings().folder);
    // a connection of its own: the store may be in the middle of a batch
    let cleared = tokio::task::spawn_blocking(move || Store::beside(&path)?.clear_downloads());
    let failed = |error: String| Box::new(internal_error(&error));
    let cleared = cleared.await.map_err(|error| failed(error.to_string()))?;
    let removed = cleared.map_err(|error| failed(describe(&error)))?;
    log_info(&format!("ClearHistory() removed {removed} downloads"));
    done()
}

fn clear_events(app: &App) -> Answer {
    log_info(&format!("ClearNotifications() removed {} events", app.events.clear()));
    done()
}

fn name_and_size(body: &mut Body) -> Result<(Option<String>, Option<i64>), Box<Response>> {
    let (name, size) = (body.text("name", 255), body.number("size", 0, i64::MAX));
    let name = name.map(|name| name.trim().to_string());
    require(body, name.as_deref() != Some(""), "name must not be empty")?;
    Ok((name, size))
}

fn same_search(model: &Model, name: &str, size: i64) -> Option<usize> {
    let mut searches = model.searches.iter();
    searches.position(|known| known.common.name.as_deref() == Some(name) && known.size == size)
}

fn add_search(app: &App, mut body: Body) -> Answer {
    let (name, size) = name_and_size(&mut body)?;
    require(&mut body, name.is_some(), "name is required")?;
    let (name, size) = (name.unwrap_or_default(), size.unwrap_or_default());
    let mut model = app.model.lock().unwrap();
    if let Some(s) = same_search(&model, &name, size) {
        return Ok(answer(StatusCode::OK, &search(&model.searches[s])));
    }
    let common = Common::new(&name);
    let added = Search { common, size };
    let created = answer(StatusCode::CREATED, &search(&added));
    model.searches.push(added);
    let key = Key::Search(model.searches.len() - 1);
    model.added(key);
    Ok(created)
}

fn change_search(app: &App, guid: &str, mut body: Body) -> Answer {
    let mut model = app.model.lock().unwrap();
    let key = search_of(&model, guid)?;
    let (name, size) = name_and_size(&mut body)?;
    require(&mut body, name.is_some() || size.is_some(), "name or size is required")?;
    let Key::Search(s) = key else { unreachable!() };
    let changed = &model.searches[s];
    let name = name.unwrap_or_else(|| changed.common.name().into());
    let size = size.unwrap_or(changed.size);
    if same_search(&model, &name, size).is_some_and(|other| other != s) {
        return Err(wrong("There is a saved search with this term and size already"));
    }
    let changed = &mut model.searches[s];
    changed.common.name = Some(name.into());
    changed.size = size;
    model.touch(key);
    Ok(answer(StatusCode::OK, &search(&model.searches[s])))
}

fn add_api_key(app: &App, mut body: Body) -> Answer {
    let name = body.text("name", 100).unwrap_or_default();
    let name = name.trim();
    require(&mut body, !name.is_empty(), "name is required")?;
    let mut model = app.model.lock().unwrap();
    if model.api_keys.iter().any(|known| same_name(known.common.name(), name)) {
        return Err(wrong("There is an api key with this name already"));
    }
    // the user switches it on
    let added = ApiKey {
        common: Common::new(name),
        error_count: 0,
        success_count: 0,
    };
    let created = answer(StatusCode::CREATED, &api_key(&added));
    model.api_keys.push(added);
    let key = Key::ApiKey(model.api_keys.len() - 1);
    model.added(key);
    drop(model);
    app.hide_api_keys();
    Ok(created)
}

fn enable_api_key(app: &App, id: &str, body: Body) -> Answer {
    let mut model = app.model.lock().unwrap();
    let key = api_key_of(&model, id)?;
    let enabled = enabled(body)?;
    let Key::ApiKey(k) = key else { unreachable!() };
    if model.api_keys[k].common.enable(enabled) {
        model.touch(key);
    }
    Ok(answer(StatusCode::OK, &api_key(&model.api_keys[k])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_channel_keeps_its_signs() {
        let names = |names: &str| {
            let mut body = Body::new(format!(r#"{{"channels": {names}}}"#).as_bytes());
            (channel_names(&mut body), body.wrong.len())
        };
        let right = ["#lab", "#lab", "##lab"].map(String::from).to_vec();
        assert_eq!(names(r###"["lab", " #lab ", "##lab"]"###), (Some(right), 0));
        for wrong in ["", "#", "##", "a b", "#a,b"] {
            assert_eq!(names(&format!(r#"["{wrong}"]"#)), (None, 1), "{wrong}");
        }
    }
}
