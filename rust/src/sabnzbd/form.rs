//! The forms that the *arr apps send: fields, and the NZB as an upload.

/// An NZB of XG has a few hundred bytes.
pub const MAX_NZB: usize = 64 * 1024;
/// How much of a form XG keeps: an NZB with its fields before it.
pub const MAX_FORM: usize = 4 * MAX_NZB;
/// How many fields of a form XG reads. The apps send about ten.
const MAX_FIELDS: usize = 100;

/// What the content type says of a body.
pub enum Kind {
    Fields,
    /// with what is between the parts
    Parts(String),
}

#[derive(Debug, Default, PartialEq)]
pub struct Form {
    pub fields: Vec<(String, String)>,
    /// what is called `name` or `nzbfile` as in SABnzbd, else the first file; of one that is too large
    /// only the start
    pub file: Option<Vec<u8>>,
}

/// The value of a header without its parameters, and a parameter of it.
fn parameter<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = header.split_once(';')?.1;
    loop {
        let (found, value) = rest.split_once('=')?;
        let value = value.trim_start();
        let (value, after) = match value.strip_prefix('"') {
            Some(value) => value.split_once('"')?,
            None => {
                let end = value.find(';').unwrap_or(value.len());
                (value[..end].trim_end(), &value[end..])
            }
        };
        if found.trim_matches([' ', '\t', ';']).eq_ignore_ascii_case(name) {
            return Some(value);
        }
        rest = after;
    }
}

fn is_type(header: &str, kind: &str) -> bool {
    header
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case(kind)
}

fn find(data: &[u8], what: &[u8]) -> Option<usize> {
    data.windows(what.len()).position(|part| part == what)
}

impl Kind {
    pub fn of(content_type: &str) -> Option<Kind> {
        if is_type(content_type, "application/x-www-form-urlencoded") {
            return Some(Kind::Fields);
        }
        let boundary = parameter(content_type, "boundary").filter(|boundary| (1..=128).contains(&boundary.len()));
        is_type(content_type, "multipart/form-data").then(|| Kind::Parts(boundary.unwrap_or_default().into()))
    }

    /// None for a broken form.
    pub fn read(&self, body: &[u8]) -> Option<Form> {
        let boundary = match self {
            Kind::Fields => {
                let text = String::from_utf8_lossy(body);
                let fields = crate::server::pairs(&text).take(MAX_FIELDS).collect();
                return Some(Form { fields, file: None });
            }
            Kind::Parts(boundary) if boundary.is_empty() => return None,
            Kind::Parts(boundary) => format!("\r\n--{boundary}"),
        };
        let mut form = Form::default();
        // whether it is the one that SABnzbd takes
        let mut is_named = false;
        let first = &boundary.as_bytes()[2..];
        let mut rest = match body.starts_with(first) {
            true => &body[first.len()..],
            false => &body[find(body, boundary.as_bytes())? + boundary.len()..],
        };
        for _ in 0..MAX_FIELDS {
            if rest.starts_with(b"--") {
                break;
            }
            let end_of_line = find(rest, b"\r\n")?;
            let part = &rest[end_of_line..];
            let head = find(part, b"\r\n\r\n")?;
            let data = &part[head + 4..];
            let end = find(data, boundary.as_bytes());
            // the end was cut off
            let is_cut = end.is_none() && body.len() == MAX_FORM;
            let value = &data[..end.or(is_cut.then_some(data.len()))?];
            let head = String::from_utf8_lossy(&part[..head]);
            let disposition = head.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim().eq_ignore_ascii_case("content-disposition").then_some(value)
            });
            let disposition = disposition.filter(|value| is_type(value, "form-data"));
            if let Some(name) = disposition.and_then(|disposition| parameter(disposition, "name")) {
                let file =
                    ["filename", "filename*"].map(|name| parameter(disposition?, name).filter(|file| !file.is_empty()));
                if file.iter().all(Option::is_none) {
                    form.fields.push((name.into(), String::from_utf8_lossy(value).into()));
                } else if form.file.is_none() || !is_named && matches!(name, "name" | "nzbfile") {
                    form.file = Some(value.to_vec());
                    is_named = matches!(name, "name" | "nzbfile");
                }
            }
            match end {
                Some(end) => rest = &data[end + boundary.len()..],
                None => break,
            }
        }
        Some(form)
    }
}

/// The app that asks: `Sonarr` of `Sonarr/4.0.11 (ubuntu 22.04)`.
pub fn client(user_agent: &str) -> Option<String> {
    let name = user_agent
        .trim()
        .split(|c: char| c == '/' || c.is_whitespace())
        .next()?;
    let kept = name.chars().filter(|c| c.is_ascii_alphanumeric() || ".-_".contains(*c));
    let name: String = kept.take(32).collect();
    (!name.is_empty()).then_some(name)
}
