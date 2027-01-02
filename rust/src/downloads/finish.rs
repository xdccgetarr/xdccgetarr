//! The move of a finished file from the Temporary Folder into the Download Folder. It never replaces a file,
//! and XG can stop at any point of it: the next start goes on.

use std::ffi::CString;
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::space;

/// The longest name of a file, in bytes.
const MAX_NAME: usize = 255;
/// How much is copied before XG looks whether it has to stop.
const COPY: u64 = 16 << 20;

#[derive(Debug, PartialEq)]
pub enum Moved {
    To(PathBuf),
    /// the other disk has no space for the copy now, and why
    NoSpace(String),
}

/// Moves `part`, which has `size` bytes, to `name` in `folder`, or next to it when the name is taken: where
/// it is now. NotFound when there is no such part and no trace of it. A copy leaves `minimum` bytes free.
pub fn move_part(
    part: &Path,
    size: u64,
    folder: &Path,
    name: &str,
    minimum: u64,
    stopping: &AtomicBool,
) -> io::Result<Moved> {
    let copy = folder.join(format!(
        ".{}.part",
        part.file_name().unwrap_or_default().to_string_lossy()
    ));
    if !has_size(part, size) {
        if has_size(&copy, size) {
            return rename_free(&copy, folder, name).map(Moved::To);
        }
        // XG stopped right after the move
        let path = names(name)
            .map(|name| folder.join(name))
            .take_while(|path| is_taken(path));
        return path
            .into_iter()
            .find(|path| has_size(path, size))
            .map(Moved::To)
            .ok_or(io::ErrorKind::NotFound.into());
    }
    // half of it: XG was killed while it copied
    let _ = fs::remove_file(&copy);
    fs::create_dir_all(folder)?;
    // a power cut after the move must not leave an empty file
    File::open(part)?.sync_all()?;
    match rename_free(part, folder, name) {
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {}
        done => return done.map(Moved::To),
    }
    if let Ok((free, _)) = space::bytes(folder)
        && size.saturating_add(minimum) > free
    {
        let (folder, [free, size, minimum]) = (folder.display(), [free, size, minimum].map(|bytes| bytes >> 20));
        return Ok(Moved::NoSpace(format!(
            "{folder} has {free} MB free, the file needs {size} MB and {minimum} MB stay free (Minimum Free Space)"
        )));
    }
    // another disk: under a name of its own until all of it is there
    let copied = copy_part(part, &copy, stopping)
        .and_then(|()| File::open(folder)?.sync_all())
        .and_then(|()| fs::remove_file(part));
    if let Err(error) = copied {
        let _ = fs::remove_file(&copy);
        // something else took the space meanwhile. A disk that tells no size would get a copy at every look
        if error.kind() == io::ErrorKind::StorageFull && space::bytes(folder).is_ok() {
            return Ok(Moved::NoSpace(format!("{}: {error}", folder.display())));
        }
        return Err(error);
    }
    rename_free(&copy, folder, name).map(Moved::To)
}

fn copy_part(from: &Path, to: &Path, stopping: &AtomicBool) -> io::Result<()> {
    let (from, mut to) = (File::open(from)?, File::create_new(to)?);
    while io::copy(&mut io::Read::take(&from, COPY), &mut to)? > 0 {
        if stopping.load(Ordering::Relaxed) {
            return Err(io::Error::other("XG stops"));
        }
    }
    to.sync_all()
}

pub fn has_size(path: &Path, size: u64) -> bool {
    path.symlink_metadata()
        .is_ok_and(|file| file.is_file() && file.len() == size)
}

fn is_taken(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// `name`, then `name_(1)` and so on before the extension, none longer than a name can be.
fn names(name: &str) -> impl Iterator<Item = String> {
    let dot = name.rfind('.').filter(|dot| name.len() - dot < MAX_NAME / 2);
    let (stem, extension) = name.split_at(dot.unwrap_or(name.len()));
    (0..).map(move |n| {
        let end = if n == 0 {
            extension.into()
        } else {
            format!("_({n}){extension}")
        };
        let mut cut = stem.len().min(MAX_NAME - end.len());
        while !stem.is_char_boundary(cut) {
            cut -= 1;
        }
        let mut name = format!("{}{end}", &stem[..cut]);
        // the letters may be what was cut
        if name.starts_with('.') && name.trim_matches('.').is_empty() {
            name.replace_range(..1, "_");
        }
        name
    })
}

/// The name that one of these was made from, none for the first.
pub fn first_name(name: &str) -> Option<String> {
    let (stem, extension) = name.split_at(name.rfind('.').unwrap_or(name.len()));
    let (first, number) = stem.strip_suffix(')')?.rsplit_once("_(")?;
    let is_number = !number.starts_with('0') && !number.is_empty() && number.bytes().all(|c| c.is_ascii_digit());
    is_number.then(|| format!("{first}{extension}"))
}

fn rename_free(from: &Path, folder: &Path, name: &str) -> io::Result<PathBuf> {
    for name in names(name) {
        let to = folder.join(name);
        match rename_new(from, &to) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            done => return done.map(|()| to),
        }
    }
    unreachable!("the names never end")
}

/// A rename that fails when there is something at `to`.
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    let c = |path: &Path| CString::new(path.as_os_str().as_bytes());
    let (old, new) = (c(from)?, c(to)?);
    // SAFETY: both are strings that end with a NUL and live until the call returns
    let done = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            old.as_ptr(),
            libc::AT_FDCWD,
            new.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if done == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    // some file systems can not do it in one step
    if !matches!(error.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS)) {
        return Err(error);
    }
    if is_taken(to) {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    fs::rename(from, to)
}
