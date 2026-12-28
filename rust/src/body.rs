//! The JSON body of a request to `/api/v1`: its fields, and what is wrong with them.

use serde_json::{Map, Value};
use uuid::Uuid;

use crate::newznab::guid;

const MAX_BODY: usize = 64 * 1024;

#[derive(Clone, Default)]
pub struct Body {
    pub fields: Map<String, Value>,
    pub wrong: Vec<String>,
}

impl Body {
    /// `body` is cut one byte after the longest one.
    pub fn new(body: &[u8]) -> Body {
        let text = String::from_utf8_lossy(body);
        let (fields, wrong) = match serde_json::from_str(&text) {
            _ if body.len() > MAX_BODY => (Map::new(), Some("The body is too large")),
            _ if text.trim().is_empty() => (Map::new(), None),
            Ok(Value::Object(fields)) => (fields, None),
            Ok(_) => (Map::new(), Some("The body must be a JSON object")),
            Err(_) => (Map::new(), Some("The body is not valid JSON")),
        };
        Body {
            fields,
            wrong: wrong.map(String::from).into_iter().collect(),
        }
    }

    /// Of an object in a body.
    pub fn of(fields: Map<String, Value>) -> Body {
        Body {
            fields,
            wrong: Vec::new(),
        }
    }

    /// Null is as good as missing.
    pub fn has(&self, name: &str) -> bool {
        self.fields.get(name).is_some_and(|value| !value.is_null())
    }

    pub fn field(&mut self, name: &str) -> Option<Value> {
        self.fields.remove(name).filter(|value| !value.is_null())
    }

    pub fn text(&mut self, name: &str, length: usize) -> Option<String> {
        match self.field(name)? {
            Value::String(text) if is_plain(&text, length) => return Some(text),
            Value::String(_) => self.wrong.push(format!(
                "{name} must be at most {length} characters, without control characters"
            )),
            _ => self.wrong.push(format!("{name} must be a string")),
        }
        None
    }

    pub fn flag(&mut self, name: &str) -> Option<bool> {
        let value = self.field(name)?;
        if !value.is_boolean() {
            self.wrong.push(format!("{name} must be true or false"));
        }
        value.as_bool()
    }

    pub fn number(&mut self, name: &str, from: i64, to: i64) -> Option<i64> {
        let value = self.field(name)?;
        let number = value.as_i64().filter(|number| (from..=to).contains(number));
        if number.is_none() {
            self.wrong
                .push(format!("{name} must be a whole number from {from} to {to}"));
        }
        number
    }

    pub fn texts(&mut self, name: &str, count: usize, length: usize) -> Option<Vec<String>> {
        let value = self.field(name)?;
        let texts = value.as_array().filter(|texts| texts.len() <= count);
        let texts: Option<Vec<String>> =
            texts.and_then(|texts| texts.iter().map(|t| t.as_str().map(Into::into)).collect());
        if texts.is_none() {
            self.wrong
                .push(format!("{name} must be a list of at most {count} strings"));
        } else if texts.iter().flatten().any(|text| !is_plain(text, length)) {
            self.wrong.push(format!(
                "{name} must have strings of at most {length} characters, without control characters"
            ));
            return None;
        }
        texts
    }

    pub fn guid(&mut self, name: &str) -> Option<Uuid> {
        let text = self.text(name, 64)?;
        let guid = guid(&text);
        if guid.is_none() {
            self.wrong.push(format!("{name} must be a guid"));
        }
        guid
    }
}

fn is_plain(text: &str, length: usize) -> bool {
    text.encode_utf16().count() <= length && !text.contains(char::is_control)
}
