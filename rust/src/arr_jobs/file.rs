//! A job, and the file that keeps the jobs next to the store: arr-jobs.json.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::log::{Level, log};
use crate::model::NetDate;
use crate::names;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum State {
    #[default]
    Active,
    Completed,
    Failed,
}

/// A download that an *arr app asked for. What it has no value for is `null` in the file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Job {
    pub id: Option<String>,
    /// the packet it gets the file from
    pub packet_guid: Uuid,
    /// the same file on other bots: asked when the bot fails
    pub other_packets: Option<Vec<Uuid>>,
    /// those it had asked for and left: no free bot any more, only one of the others
    pub left_packets: Option<Vec<Uuid>>,
    /// the packet was started by hand: the job stays on its bot
    pub keeps_bot: bool,
    pub title: Option<String>,
    pub category: Option<String>,
    /// the app, from its User-Agent
    pub client: Option<String>,
    pub priority: i32,
    #[serde(with = "date")]
    pub added: NetDate,
    pub state: State,
    /// the file is complete and on its way to the Download Folder
    pub finishing: bool,
    pub file_name: Option<String>,
    /// of the packet, and of the file once it is complete
    pub size: i64,
    pub storage_path: Option<String>,
    /// the folder that XG made for the file
    pub job_folder: Option<String>,
    /// where that was, without links: it is only deleted there
    pub job_folder_real_path: Option<String>,
    #[serde(with = "optional_date")]
    pub finished: Option<NetDate>,
    pub fail_message: Option<String>,
}

impl Job {
    pub fn id(&self) -> &str {
        self.id.as_deref().unwrap_or_default()
    }

    pub fn title(&self) -> &str {
        self.title.as_deref().unwrap_or_default()
    }

    pub fn category(&self) -> &str {
        self.category.as_deref().unwrap_or_default()
    }

    pub fn is_active(&self) -> bool {
        self.state == State::Active
    }
}

mod date {
    use super::*;
    use serde::de::Error;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(date: &NetDate, to: S) -> Result<S::Ok, S::Error> {
        to.serialize_str(&date.json())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<NetDate, D::Error> {
        let text = String::deserialize(from)?;
        NetDate::from_json(&text).ok_or_else(|| D::Error::custom(format!("'{text}' is no date")))
    }
}

mod optional_date {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(date: &Option<NetDate>, to: S) -> Result<S::Ok, S::Error> {
        date.map(NetDate::json).serialize(to)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Option<NetDate>, D::Error> {
        #[derive(Deserialize)]
        struct Date(#[serde(with = "date")] NetDate);
        Ok(Option::<Date>::deserialize(from)?.map(|date| date.0))
    }
}

fn next_to(path: &Path, extension: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(extension);
    path.into()
}

/// The jobs of the file, or of the one before it. One that can't be read is kept under another name.
pub fn load(path: &Path) -> Vec<Job> {
    let say = |level, message: String| log(level, "CompatJobStore", &message);
    for file in [path.to_path_buf(), next_to(path, ".bak")] {
        let shown = file.display();
        let read = fs::read_to_string(&file).and_then(|text| match text.trim_start_matches('\u{feff}').trim() {
            "" => Ok(None),
            text => Ok(serde_json::from_str::<Option<Vec<Option<Job>>>>(text)?),
        });
        match read {
            Ok(Some(jobs)) => {
                if file != path {
                    say(Level::Warn, format!("Load() restored compatibility jobs from {shown}"));
                }
                let jobs = jobs.into_iter().flatten().filter(|job| !job.id().is_empty());
                // the name is put behind the folders of the job
                let checked = jobs.map(|mut job| {
                    job.file_name = job.file_name.filter(|name| names::is_plain(name));
                    job
                });
                return checked.collect();
            }
            Ok(None) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                say(
                    Level::Error,
                    format!("Load() can not read compatibility jobs from {shown}: {error}"),
                );
                let now: String = NetDate::now().json().chars().filter(char::is_ascii_digit).collect();
                if let Err(error) = fs::rename(&file, next_to(&file, &format!(".broken-{}", &now[..14]))) {
                    say(
                        Level::Error,
                        format!("PreserveBrokenFile() can not move {shown}: {error}"),
                    );
                }
            }
        }
    }
    Vec::new()
}

/// Writes another file first: whenever XG stops, one of them is whole.
pub fn save(path: &Path, json: &[u8]) -> io::Result<()> {
    let new = next_to(path, ".tmp");
    let mut file = File::create(&new)?;
    file.write_all(json)?;
    file.sync_all()?;
    if path.exists() {
        fs::rename(path, next_to(path, ".bak"))?;
    }
    fs::rename(new, path)
}

pub fn to_json(jobs: &[Job]) -> Vec<u8> {
    serde_json::to_vec_pretty(jobs).expect("a job has only texts for keys")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_of_a_file_is_a_name_only() {
        let path = std::env::temp_dir().join(format!("xg-jobs-{}.json", Uuid::new_v4()));
        let names = ["a.mkv", "../a.mkv", "/etc/passwd", "", ".."];
        let jobs = names.map(|name| Job {
            id: Some("one".into()),
            file_name: Some(name.into()),
            ..Job::default()
        });
        save(&path, &to_json(&jobs)).unwrap();
        let loaded: Vec<_> = load(&path).into_iter().map(|job| job.file_name).collect();
        assert_eq!(loaded, [Some("a.mkv".to_string()), None, None, None, None]);
        fs::remove_file(path).unwrap();
    }
}
