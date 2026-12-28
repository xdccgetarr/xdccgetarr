//! Where the file of a job goes: the Download Folder, the folder of its category, or one of its own. And
//! what of it is deleted: only what XG made, and never what others look for.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf, absolute};
use std::sync::{Arc, Mutex};

use tokio::task::spawn_blocking;

use super::Job;
use crate::environment::{Categories, category};
use crate::log::{Level, log};
use crate::names::{Kind, file_name, kind_of, not_only_dots};

/// These are always there: an *arr app tests its category.
pub const DEFAULT_CATEGORIES: [&str; 5] = ["tv", "movies", "music", "xg", "prowlarr"];

/// The longest name of a job's folder in bytes: a number may follow.
const MAX_NAME: usize = 200;

#[derive(Clone, Default)]
pub struct Folders {
    /// the Download Folder
    pub ready: PathBuf,
    /// anyone can read the files in it
    pub ui: PathBuf,
    pub categories: Categories,
    /// the categories whose files get a folder each
    pub own: Categories,
    /// said already: the apps ask again and again
    warned: Arc<Mutex<HashSet<String>>>,
}

fn say(level: Level, message: &str) {
    log(level, "CompatJobTracker", message);
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into()
}

/// The path without links; what does not exist stays as it is. An error for `..`.
fn real(path: &Path) -> io::Result<PathBuf> {
    let path = absolute(path)?;
    if path.components().any(|part| part == Component::ParentDir) {
        return Err(io::Error::other("a path with .."));
    }
    match (fs::canonicalize(&path), path.parent(), path.file_name()) {
        (Err(error), Some(parent), Some(name))
            if error.kind() == io::ErrorKind::NotFound && path.symlink_metadata().is_err() =>
        {
            Ok(real(parent)?.join(name))
        }
        (path, ..) => path,
    }
}

/// Whether it is that folder or in it, in any case of the letters.
fn is_in(path: &Path, folder: &Path) -> bool {
    let lower = |path: &Path| PathBuf::from(text(path).to_lowercase());
    lower(path).starts_with(lower(folder))
}

/// Whether one of these folders is at or below this one, also where links lead.
pub fn holds(folder: &Path, others: &[PathBuf]) -> bool {
    let is_real =
        |other: &Path| matches!((real(other), real(folder)), (Ok(other), Ok(folder)) if is_in(&other, &folder));
    others.iter().any(|other| is_in(other, folder) || is_real(other))
}

fn is_same(a: &Path, b: &Path) -> bool {
    matches!((absolute(a), absolute(b)), (Ok(a), Ok(b)) if a.components().eq(b.components()))
}

impl Folders {
    pub fn new(ready: PathBuf, ui: PathBuf, categories: Categories, own: Categories) -> Folders {
        Folders {
            ready,
            ui,
            categories,
            own,
            warned: Arc::default(),
        }
    }

    fn warn_once(&self, message: String) {
        let mut warned = self.warned.lock().unwrap();
        if !warned.contains(&message) {
            say(Level::Warn, &message);
            warned.insert(message);
        }
    }

    /// True also for what can't be told.
    fn is_in_ui(&self, folder: &Path) -> bool {
        !matches!((real(folder), real(&self.ui)), (Ok(folder), Ok(ui)) if !is_in(&folder, &ui))
    }

    /// The folder of a category below the Download Folder. None when it has none, or a forbidden one.
    pub fn of_category(&self, category: &str) -> Option<String> {
        let folder = self.categories.folder(category)?.to_string();
        // looked at now: the Download Folder or a link may have changed since it was set
        if self.is_in_ui(&self.ready.join(&folder)) {
            self.warn_once(format!(
                "CategoryFolderName({category}) the download folder instead: the folder '{folder}' must not be inside \
                 XG's ui folder, whose files are served to anyone"
            ));
            return None;
        }
        Some(folder)
    }

    /// Where the file of a job goes now. The folder is there then, and the job knows its own.
    pub fn of_job(&self, job: &mut Job) -> PathBuf {
        let mut base = self.ready.clone();
        if let Some(folder) = self.of_category(job.category()) {
            let folder = self.ready.join(folder);
            match fs::create_dir_all(&folder) {
                Ok(()) => base = folder,
                Err(error) => log(
                    Level::Error,
                    "FileActions",
                    &format!("ReadyFolder({}) using the ready folder: {error}", folder.display()),
                ),
            }
        }
        if self.own.folder(job.category()).is_none() {
            return base;
        }
        // the same again after a stop, or when the file had to wait
        if let Some(folder) = job.job_folder.as_ref().map(PathBuf::from)
            && folder.is_dir()
            && folder.parent().is_some_and(|parent| is_same(parent, &base))
        {
            return folder;
        }
        let path = base.join(folder_name(job.title(), job.file_name.as_deref().unwrap_or_default()));
        let instead = |why: String| format!("JobFolderOf() {} the folder of its category instead: {why}", job.id());
        if self.is_in_ui(&path) {
            let why = "would be inside XG's ui folder, whose files are served to anyone";
            self.warn_once(instead(format!("{} {why}", path.display())));
            return base;
        }
        match new_folder(&path).and_then(|folder| Ok((fs::canonicalize(&folder)?, folder))) {
            Ok((real, folder)) => {
                say(
                    Level::Info,
                    &format!("JobFolderOf() {} goes into {}", job.id(), folder.display()),
                );
                job.job_folder = Some(text(&folder));
                job.job_folder_real_path = Some(text(&real));
                folder
            }
            // a name that the file system refuses
            Err(error) => {
                self.warn_once(instead(format!("can not make {}: {error}", path.display())));
                base
            }
        }
    }

    /// The complete file of a job, where XG puts them, and its size. `names` are those it can have.
    pub fn find(&self, job: &Job, names: &[String]) -> Option<(PathBuf, i64)> {
        let mut folders: Vec<PathBuf> = job.job_folder.iter().map(PathBuf::from).collect();
        folders.extend(self.of_category(job.category()).map(|folder| self.ready.join(folder)));
        // also when it no longer has one
        folders.extend(category(job.category()).ok().map(|category| self.ready.join(category)));
        folders.push(self.ready.clone());
        let paths = folders
            .iter()
            .flat_map(|folder| names.iter().map(|name| folder.join(name)));
        let is_it = |path: PathBuf| {
            let file = path.metadata().ok().filter(fs::Metadata::is_file)?;
            let size = file.len() as i64;
            (job.size <= 0 || size == job.size).then_some((path, size))
        };
        paths.into_iter().find_map(is_it)
    }

    /// Deletes the file of a job that an app removed, with its folder. `used` are the categories of all jobs,
    /// `left` those jobs that ended and are not removed.
    pub fn delete(&self, job: &Job, used: &[String], left: &[Job]) {
        let Some(path) = job.storage_path.as_ref().filter(|path| !path.is_empty()) else {
            return;
        };
        let say = |level, text: String| say(level, &format!("DeleteJobFile() {} {text}", job.id()));
        // two apps asked for one file, or the same release came again after an import
        if let Some(other) = left.iter().find(|other| other.storage_path == job.storage_path) {
            return say(
                Level::Info,
                format!("keeps {path}, which is also that of {}", other.id()),
            );
        }
        if let Some(folder) = &job.job_folder {
            let folder = Path::new(folder);
            if folder.symlink_metadata().is_err() {
                return;
            }
            let shown = folder.display();
            if let Some(why) = self.not_of_job(job, folder, used) {
                return say(Level::Warn, format!("refusing to delete {shown}: {why}"));
            }
            return match fs::remove_dir_all(folder) {
                Ok(()) => say(Level::Info, format!("deleted the folder {shown}")),
                Err(error) => say(Level::Error, format!("can not delete {shown}: {error}")),
            };
        }
        let path = Path::new(path);
        if path.components().any(|part| part == Component::ParentDir)
            || !matches!((absolute(path), absolute(&self.ready)), (Ok(path), Ok(ready)) if path.starts_with(&ready))
        {
            return say(
                Level::Warn,
                "refusing to delete a file outside of the ready folder".into(),
            );
        }
        let is_it = |file: fs::Metadata| file.is_file() && (job.size <= 0 || file.len() == job.size as u64);
        if path.metadata().is_ok_and(is_it) {
            match fs::remove_file(path) {
                Ok(()) => say(Level::Info, format!("deleted {}", path.display())),
                Err(error) => say(Level::Error, format!("can not delete {}: {error}", path.display())),
            }
        }
    }

    fn known<'a>(&'a self, used: &'a [String]) -> impl Iterator<Item = &'a str> {
        let configured = self.categories.folders.iter().map(|(category, _)| &**category);
        let used = used.iter().map(String::as_str);
        DEFAULT_CATEGORIES.into_iter().chain(configured).chain(used)
    }

    /// The folders of the categories now. `used` are the categories of all jobs.
    fn of_categories(&self, used: &[String]) -> Vec<PathBuf> {
        let folders = self.known(used).filter_map(|category| self.of_category(category));
        folders.map(|folder| self.ready.join(folder)).collect()
    }

    /// Whether the folder of a category is at or below this one, also one named as the category: find() looks
    /// there too.
    pub fn holds_category(&self, folder: &Path, used: &[String]) -> bool {
        let named = self.known(used).filter_map(|name| category(name).ok());
        let named = named.map(|category| self.ready.join(category));
        named
            .chain(self.of_categories(used))
            .any(|category| is_in(&category, folder))
    }

    /// Why a folder is not the one that XG made for the job.
    fn not_of_job(&self, job: &Job, folder: &Path, used: &[String]) -> Option<&'static str> {
        let ready = self.ready.clone();
        if folder.components().any(|part| part == Component::ParentDir)
            || !folder.starts_with(&ready)
            || is_same(folder, &ready)
        {
            return Some("outside of the download folder");
        }
        let current = self.of_categories(used);
        let parent = folder.parent().unwrap_or(folder);
        if !is_same(parent, &ready) && !current.iter().any(|category| is_same(parent, category)) {
            return Some("not in the download folder or a category's folder");
        }
        if self.holds_category(folder, used) {
            return Some("a category's folder is at or below it");
        }
        if job.job_folder_real_path.as_deref().unwrap_or_default().is_empty() {
            return Some("a folder XG made before it stored where its folders really are");
        }
        if !is_where_it_was(folder, job.job_folder_real_path.as_deref()) {
            return Some("a symbolic link, or a folder on its way swapped for one since XG made it");
        }
        let holds_ui = || matches!((real(folder), real(&self.ui)), (Ok(folder), Ok(ui)) if is_in(&ui, &folder));
        (self.is_in_ui(folder) || holds_ui()).then_some("XG's ui folder")
    }
}

/// Whether the folder of a job is no link, and there where XG made it.
fn is_where_it_was(folder: &Path, was: Option<&str>) -> bool {
    fs::symlink_metadata(folder).is_ok_and(|folder| folder.is_dir())
        && fs::canonicalize(folder).is_ok_and(|now| was.is_some_and(|was| now == Path::new(was)))
}

/// The folder of a job whose file did not come. It goes in the background: a disk may sleep.
pub fn remove_empty(job: &mut Job) {
    let was = job.job_folder_real_path.take();
    let Some(folder) = job.job_folder.take() else { return };
    let id = job.id().to_string();
    spawn_blocking(move || {
        if is_where_it_was(Path::new(&folder), was.as_deref())
            // it fails for one that is not empty
            && let Err(error) = fs::remove_dir(&folder)
            && error.kind() != io::ErrorKind::DirectoryNotEmpty
        {
            say(Level::Warn, &format!("RemoveEmptyJobFolder() {id}: {error}"));
        }
    });
}

/// Whether a file is in the folder of its job.
pub fn is_in_its_folder(job: &Job, path: &Path) -> bool {
    let (folder, parent) = (job.job_folder.as_ref(), path.parent());
    folder.is_some_and(|folder| parent.is_some_and(|parent| is_same(parent, Path::new(folder))))
}

/// Makes a folder that was not there: with a number at the end when the name is taken.
fn new_folder(path: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(path.parent().unwrap_or(path))?;
    let mut free = path.to_path_buf();
    for number in 1.. {
        match fs::create_dir(&free) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                free = format!("{}_({number})", path.display()).into();
            }
            made => return made.map(|()| free),
        }
    }
    unreachable!("the numbers never end")
}

/// The name of a job's folder: its title, without the extension of a file.
pub fn folder_name(title: &str, file: &str) -> String {
    let extension = |name: &str| match name.rfind(['.', '/']) {
        Some(at) if name[at..].starts_with('.') => name[at..].to_string(),
        _ => String::new(),
    };
    let of_title = extension(title);
    let is_file = of_title.len() > 1
        && of_title.len() < title.len()
        && (of_title.to_lowercase() == extension(file).to_lowercase()
            || matches!(kind_of(title), Kind::Archive | Kind::Audio));
    let stem = if is_file {
        &title[..title.len() - of_title.len()]
    } else {
        title
    };
    let mut name = String::new();
    for c in file_name(stem).chars() {
        if name.len() + c.len_utf8() > MAX_NAME {
            break;
        }
        name.push(c);
    }
    not_only_dots(name)
}
