//! What happened to downloads, bots and networks, the newest thousand: System › Events. Only in memory.

use std::collections::VecDeque;
use std::sync::Mutex;

use axum::http::StatusCode;
use serde::Serialize;
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};
use uuid::Uuid;

use crate::App;
use crate::connect;
use crate::log::redacted;
use crate::model::{BotAt, Common, Model, NetDate};
use crate::web::{ASCENDING, Answer, DESCENDING, Page, answer, choice, paging};

const MAX: usize = 1000;
const MAX_REASON: usize = 2000;

#[derive(Default)]
pub struct Events(Mutex<VecDeque<Event>>);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    guid: String,
    #[serde(rename = "type")]
    kind: &'static str,
    level: &'static str,
    #[serde(skip)]
    at: i64,
    time: Option<String>,
    object_name1: Option<String>,
    parent_name1: Option<String>,
    object_name2: Option<String>,
    parent_name2: Option<String>,
    reason: Option<String>,
}

fn level(kind: &str) -> &'static str {
    match kind {
        "packetCompleted" | "packetRequested" | "fileCompleted" | "serverConnected" | "channelJoined"
        | "botConnected" | "downloadsResumed" => "info",
        "packetIncomplete" | "packetNameDifferent" | "packetRemoved" | "downloadsPaused" => "warning",
        "packetBroken"
        | "packetFileMismatch"
        | "fileFinishFailed"
        | "serverConnectFailed"
        | "channelJoinFailed"
        | "channelBanned"
        | "channelKicked"
        | "botConnectFailed"
        | "botSubmittedWrongData"
        | "packetTooBig" => "error",
        _ => "debug",
    }
}

/// Something the user may want to know of, on its way to `App::happened()`: the objects it is about, each with
/// what it is in, and why.
#[derive(Debug)]
pub struct News {
    pub kind: &'static str,
    objects: [(Option<String>, Option<String>); 2],
    reason: Option<String>,
    /// for the connections, when a packet failed for good
    failure: Option<connect::Event>,
}

impl News {
    pub fn new(kind: &'static str, reason: Option<&str>) -> News {
        News {
            kind,
            objects: Default::default(),
            reason: reason.map(Into::into),
            failure: None,
        }
    }

    pub fn of(kind: &'static str, object: &Common, parent: Option<&Common>, reason: Option<&str>) -> News {
        let name = |common: &Common| common.name.as_deref().map(Into::into);
        News {
            // a server is in nothing
            objects: [(name(object), parent.map_or(Some(String::new()), name)), (None, None)],
            ..News::new(kind, reason)
        }
    }

    pub fn of_packet(kind: &'static str, model: &Model, (at, p): (BotAt, usize), reason: Option<&str>) -> News {
        let (server, bot) = (&model.servers[at.0], model.bot(at));
        let packet = &bot.packets[p];
        let failure = match kind {
            "botConnectFailed" => Some("XG could not connect to the bot"),
            "botSubmittedWrongData" => Some("The bot sent wrong data"),
            "packetFileMismatch" => Some("The bot sent another file than the packet"),
            "packetTooBig" => Some("The file does not fit on XG's disk"),
            _ => None,
        };
        let failure = failure.map(|message| connect::Event {
            message: Some(message.into()),
            ..connect::Event::of_packet(connect::Kind::Failure, server, &server.channels[at.1], bot, packet)
        });
        News {
            failure,
            ..News::of(kind, &packet.common, Some(&bot.common), reason)
        }
    }

    pub fn and(mut self, object: &Common) -> News {
        self.objects[1] = (object.name.as_deref().map(Into::into), Some(String::new()));
        self
    }
}

impl App {
    pub fn happened(&self, news: News) {
        let News {
            kind,
            objects,
            reason,
            failure,
        } = news;
        if let Some(failure) = failure {
            self.connect.publish(failure);
        }
        let reason = reason.map(|reason| reason.chars().filter(|c| !is_format(*c)).collect::<String>());
        let reason = reason.map(|reason| redacted(&reason));
        let [(object_name1, parent_name1), (object_name2, parent_name2)] = objects;
        let now = NetDate::now();
        let event = Event {
            guid: Uuid::new_v4().to_string(),
            kind,
            level: level(kind),
            at: now.ticks(),
            time: now.iso(),
            object_name1,
            parent_name1,
            object_name2,
            parent_name2,
            reason: reason
                .filter(|reason| !reason.trim().is_empty())
                .map(|reason| shortened(reason, MAX_REASON)),
        };
        self.hub.send("notification", "added", &event);
        let mut events = self.events.0.lock().unwrap();
        events.push_back(event);
        if events.len() > MAX {
            events.pop_front();
        }
    }
}

/// Bidi and zero-width characters, `\p{Cf}`: the reason shows what the log means.
fn is_format(c: char) -> bool {
    c.general_category() == GeneralCategory::Format
}

/// `text` when it is not longer than `max`, in UTF-16 units; else its start and `…`.
fn shortened(text: String, max: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= max {
        return text;
    }
    // a pair that is cut in two goes
    let start: String = char::decode_utf16(units[..max - 1].iter().copied())
        .map_while(Result::ok)
        .collect();
    start + "…"
}

impl Events {
    pub fn list(&self, query: impl Fn(&str) -> Option<String>) -> Answer {
        let (page, page_size) = paging(&query)?;
        let sort_direction = choice(&query, "sortDirection", DESCENDING, &[ASCENDING, DESCENDING])?;
        let level = choice(&query, "level", "all", &["all", "info", "warning", "error"])?;
        let events = self.0.lock().unwrap();
        let mut events: Vec<&Event> = events
            .iter()
            .filter(|event| level == "all" || event.level == level)
            .collect();
        // of two at the same time the first one stays first
        match sort_direction {
            DESCENDING => events.sort_by_key(|event| std::cmp::Reverse(event.at)),
            _ => events.sort_by_key(|event| event.at),
        }
        let skip = (page as usize - 1) * page_size as usize;
        Ok(answer(
            StatusCode::OK,
            &Page {
                page,
                page_size,
                sort_key: "time",
                sort_direction,
                total_records: events.len(),
                records: events.into_iter().skip(skip).take(page_size as usize).collect(),
            },
        ))
    }

    /// How many there were.
    pub fn clear(&self) -> usize {
        std::mem::take(&mut *self.0.lock().unwrap()).len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_reason_is_cut() {
        assert_eq!(shortened("é".repeat(5), 5), "é".repeat(5));
        assert_eq!(shortened("é".repeat(6), 5), "é".repeat(4) + "…");
        assert_eq!(shortened("abc🎬d".into(), 5), "abc…");
    }

    #[tokio::test]
    async fn the_newest_thousand() {
        let app = App::of_a_test();
        app.happened(News::of("serverConnected", &Common::new("irc.lab"), None, None));
        for n in 0..MAX {
            let reason = format!("\u{202e}{n}");
            let (packet, bot) = (Common::new("a.mkv"), Common::new("bot"));
            app.happened(News::of("packetBroken", &packet, Some(&bot), Some(&reason)));
        }
        app.happened(News::new("downloadsPaused", Some(" \u{200b}")));
        let list = async |query: &[(&str, &str)]| {
            let find = |name: &str| {
                query
                    .iter()
                    .find(|field| field.0 == name)
                    .map(|field| field.1.to_string())
            };
            let answer = app.events.list(find).unwrap();
            let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()
        };
        let all = list(&[]).await;
        assert_eq!(
            (&all["totalRecords"], &all["records"][0]["level"]),
            (&MAX.into(), &"warning".into())
        );
        assert!(all["records"][0]["reason"].is_null());
        assert_eq!(list(&[("level", "info")]).await["totalRecords"], 0);
        let errors = list(&[("level", "error"), ("sortDirection", "ascending"), ("pageSize", "1")]).await;
        assert_eq!(
            (&errors["totalRecords"], &errors["records"][0]["reason"]),
            (&(MAX - 1).into(), &"1".into())
        );
        assert_eq!(app.events.clear(), MAX);
    }
}
