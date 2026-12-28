//! File handlers: the user's commands for every finished file whose path matches. The name of the file comes
//! from a stranger, so no shell is involved, and a name is never more than a part of one argument.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use fancy_regex::{Regex, RegexBuilder};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::task::spawn_blocking;

use crate::log::{Level, USERS_TIME_ZONE, log};
use crate::login::RESET_VARIABLE;
use crate::names::not_only_dots;

/// How much of what a command prints is kept, its end.
const MAX_OUTPUT: usize = 64 * 1024;

pub struct Handler {
    /// for the whole path, in upper or lower case
    regex: Regex,
    /// each one runs when the one before it went well
    commands: Vec<Program>,
}

struct Program {
    command: String,
    /// as they are in the settings
    arguments: String,
}

/// The handlers of the settings. One that is wrong is logged and left out.
pub fn read(json: &str) -> Vec<Handler> {
    #[derive(Deserialize)]
    struct Row {
        #[serde(alias = "regex", rename = "Regex")]
        regex: Option<String>,
        #[serde(alias = "process", rename = "Process")]
        process: Option<Process>,
    }
    #[derive(Deserialize)]
    struct Process {
        #[serde(alias = "command", rename = "Command")]
        command: Option<String>,
        #[serde(alias = "arguments", rename = "Arguments")]
        arguments: Option<String>,
        #[serde(alias = "next", rename = "Next")]
        next: Option<Box<Process>>,
    }
    let wrong = |message: String| log(Level::Error, "FileActions", &format!("FileHandlers {message}"));
    let rows: Vec<Row> = serde_json::from_str(json).unwrap_or_else(|error| {
        wrong(format!("can not be read, none runs: {error}"));
        Vec::new()
    });
    let handler = |row: Row| {
        let regex = row.regex.unwrap_or_default();
        let built = RegexBuilder::new(&regex).case_insensitive(true).build();
        let regex = built.map_err(|error| wrong(format!("Regex Error ({regex}), this one does not run: {error}")));
        let mut commands = Vec::new();
        let mut next = row.process.map(Box::new);
        while let Some(process) = next {
            // one without arguments does not run, nor what follows it
            let command = process.command.filter(|text| !text.is_empty());
            let arguments = process.arguments.filter(|text| !text.is_empty());
            let (Some(command), Some(arguments)) = (command, arguments) else {
                break;
            };
            commands.push(Program { command, arguments });
            next = process.next;
        }
        Some(Handler {
            regex: regex.ok()?,
            commands,
        })
    };
    rows.into_iter().filter_map(handler).collect()
}

/// Runs what matches on a finished file, one after the other. `is_own` tells of a folder whether it is
/// that of a category or another one of XG, or has one in it.
pub async fn run(handlers: Arc<Vec<Handler>>, file: PathBuf, is_own: impl Fn(&Path) -> bool + Send + 'static) {
    if handlers.is_empty() {
        return;
    }
    // a disk may sleep, a share hang
    let named = file.clone();
    let Ok(stem) = spawn_blocking(move || stem_of(&named, is_own)).await else {
        return;
    };
    let path = file.to_string_lossy();
    for Handler { regex, commands } in handlers.iter() {
        match regex.is_match(&*path) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                let message = format!("RunFileHandler({path}) Regex Error ({regex}): {error}");
                log(Level::Fatal, "FileActions", &message);
                continue;
            }
        }
        for Program { command, arguments } in commands {
            if !execute(command, &fill(arguments, &file, &stem)).await {
                break;
            }
        }
    }
}

/// Whether it ended without an error.
async fn execute(command: &str, arguments: &[String]) -> bool {
    let shown = format!("Run({command}, {})", arguments.join(" "));
    let say = |level, text: &str| log(level, "Process", &format!("{shown}{text}"));
    say(Level::Info, "");
    let started = Command::new(command)
        .args(arguments)
        .env_remove(RESET_VARIABLE)
        .envs(USERS_TIME_ZONE.get().map(|zone| ("TZ", zone)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match started {
        Ok(child) => child,
        Err(error) => {
            say(Level::Fatal, &format!(" {error}"));
            return false;
        }
    };
    let (output, errors) = (child.stdout.take(), child.stderr.take());
    let (output, errors, status) = tokio::join!(end_of(output), end_of(errors), child.wait());
    let is_good = match status {
        Ok(status) => {
            if !status.success() {
                say(Level::Error, &format!(" {status}"));
            }
            status.success()
        }
        Err(error) => {
            say(Level::Fatal, &format!(" {error}"));
            false
        }
    };
    for (level, name, text) in [(Level::Info, "Output", output), (Level::Error, "Error", errors)] {
        if !text.trim().is_empty() {
            say(level, &format!(" {name}: {}", text.trim()));
        }
    }
    is_good
}

/// The last of what a command prints.
async fn end_of(output: Option<impl AsyncRead + Unpin>) -> String {
    let mut kept = Vec::new();
    if let Some(mut output) = output {
        while let Ok(1..) = output.read_buf(&mut kept).await {
            if kept.len() > 2 * MAX_OUTPUT {
                kept.drain(..kept.len() - MAX_OUTPUT);
            }
        }
    }
    let start = kept.len().saturating_sub(MAX_OUTPUT);
    String::from_utf8_lossy(&kept[start..]).into_owned()
}

/// The name of a file without its extension, as the commands get it.
fn stem_of(file: &Path, is_own: impl Fn(&Path) -> bool) -> String {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let mut stem = not_only_dots(name.rsplit_once('.').map_or(&*name, |(stem, _)| stem).into());
    while is_own(&file.with_file_name(&stem)) {
        stem.insert(0, '_');
    }
    stem
}

/// The arguments for a file. They are split before the name comes in.
fn fill(arguments: &str, file: &Path, stem: &str) -> Vec<String> {
    let path = file.to_string_lossy();
    let (folder, name) = path.rsplit_once('/').unwrap_or(("", &path));
    let extension = name.rsplit_once('.').map_or("", |(_, extension)| extension);
    let folder = if folder.is_empty() { "/" } else { folder };
    let values = [
        ("%PATH%", &*path),
        ("%FOLDER%", folder),
        ("%FILE%", name),
        ("%FILENAME%", stem),
        ("%EXTENSION%", extension),
    ];
    let fill = |argument: String| {
        let (mut filled, mut rest) = (String::new(), argument.as_str());
        while let Some(at) = rest.find('%') {
            filled += &rest[..at];
            rest = &rest[at..];
            match values.iter().find(|(name, _)| rest.starts_with(name)) {
                Some((name, value)) => {
                    filled += value;
                    rest = &rest[name.len()..];
                }
                None => {
                    filled.push('%');
                    rest = &rest[1..];
                }
            }
        }
        filled += rest;
        // only the user's own text can make an option
        if filled.starts_with('-') && !argument.starts_with('-') {
            filled.replace_range(..1, "_");
        }
        filled
    };
    split(arguments).into_iter().map(fill).collect()
}

/// Splits a line at blanks and tabs that are not in double quotes. A quote after a backslash, or two
/// of them inside quotes, are the sign itself.
fn split(line: &str) -> Vec<String> {
    let mut arguments = Vec::new();
    let mut argument: Option<String> = None;
    let mut in_quotes = false;
    let mut rest = line.chars().peekable();
    while let Some(c) = rest.next() {
        match c {
            ' ' | '\t' if !in_quotes => {
                arguments.extend(argument.take());
                continue;
            }
            _ => {}
        }
        let argument = argument.get_or_insert_default();
        match c {
            '\\' => {
                let mut count = 1;
                while rest.next_if_eq(&'\\').is_some() {
                    count += 1;
                }
                if rest.peek() == Some(&'"') {
                    if count % 2 == 1 {
                        rest.next();
                    }
                    argument.extend(std::iter::repeat_n('\\', count / 2));
                    argument.extend((count % 2 == 1).then_some('"'));
                } else {
                    argument.extend(std::iter::repeat_n('\\', count));
                }
            }
            '"' if in_quotes && rest.next_if_eq(&'"').is_some() => argument.push('"'),
            '"' => in_quotes = !in_quotes,
            c => argument.push(c),
        }
    }
    arguments.extend(argument);
    arguments
}

#[cfg(test)]
mod tests {
    //! Which files match, the arguments, and commands that run.

    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::arr_jobs::folders::Folders;
    use crate::environment::Categories;
    use crate::store::tests::Folder;

    fn fill(arguments: &str, file: &Path) -> Vec<String> {
        super::fill(arguments, file, &stem_of(file, |_| false))
    }

    async fn run(handlers: Arc<Vec<Handler>>, file: PathBuf) {
        super::run(handlers, file, |_| false).await;
    }

    /// The names as XG keeps them, and some that it would not.
    const NAMES: [&str; 14] = [
        "Some.Show.S01E01_(1).mkv",
        "-rf",
        "--help",
        "a.-x",
        "-.-",
        "a b.mkv",
        "a\tb\nc.mkv",
        "\"",
        "a\" -x \"b.mkv",
        "it's.mkv",
        "$(touch x)`id`;&|>x.mkv",
        "a\\",
        "%FILE%%PATH%.%FOLDER%",
        "*",
    ];

    #[test]
    fn arguments_are_split_at_blanks() {
        for (line, arguments) in [
            ("x \"/a b/c d\" e", vec!["x", "/a b/c d", "e"]),
            ("  x a\tb ", vec!["x", "a", "b"]),
            ("x a\"b c", vec!["x", "ab c"]),
            ("x a\nb'c", vec!["x", "a\nb'c"]),
            (r#"\\a \\\"b \\" c\" \"""#, vec![r"\\a", r#"\"b"#, r#"\ c" ""#]),
            (r#""a""b" "" x"#, vec!["a\"b", "", "x"]),
            ("", vec![]),
        ] {
            assert_eq!(split(line), arguments, "{line}");
        }
    }

    #[test]
    fn a_name_is_one_argument_and_no_option() {
        for name in NAMES {
            for folder in ["/downloads/my tv", "/downloads/-x", "/\"a\\"] {
                let path = format!("{folder}/{name}");
                let filled = |arguments| fill(arguments, Path::new(&path));
                for arguments in ["-x \"%PATH%\" \"%FOLDER%/\"", "-x %PATH% %FOLDER%/"] {
                    assert_eq!(filled(arguments), ["-x", &path, &format!("{folder}/")], "{name}");
                }
                for placeholder in ["%FILE%", "%FILENAME%", "%EXTENSION%", "%FILENAME%%EXTENSION%"] {
                    let filled = filled(placeholder);
                    assert!(filled.len() == 1 && !filled[0].starts_with('-'), "{filled:?}");
                }
                assert_eq!(filled("--name=%FILE%"), [format!("--name={name}")]);
            }
        }
        let filled = fill("%FILENAME% %EXTENSION% %FOLDER% 100% %x%", Path::new("/a.b.mkv"));
        assert_eq!(filled, ["a.b", "mkv", "/", "100%", "%x%"]);
    }

    #[test]
    fn a_name_without_extension_is_never_empty_or_only_dots() {
        for (name, stem) in [
            (".rar", "_"),
            ("..rar", "_."),
            ("...rar", "_.."),
            ("....rar", "_..."),
            (".a.rar", ".a"),
            ("a..rar", "a."),
        ] {
            let filled = fill("%FOLDER%/%FILENAME% %FILE% %EXTENSION%", &Path::new("/dl").join(name));
            assert_eq!(filled, [&format!("/dl/{stem}"), name, "rar"]);
        }
    }

    #[test]
    fn a_name_without_extension_is_never_the_folder_of_a_category() {
        let categories = Categories {
            folders: vec![("anime".into(), "Video/Cartoni".into()), ("_xg".into(), String::new())],
            ..Categories::default()
        };
        let folders = Folders::new("/dl".into(), "/ui".into(), categories, Categories::default());
        let used = ["books".to_string()];
        for (path, name) in [
            ("/dl/tv.rar", "_tv"),
            ("/dl/TV.rar", "_TV"),
            ("/dl/tv", "_tv"),
            ("/dl/video.rar", "_video"),
            ("/dl/Video/cartoni.rar", "_cartoni"),
            ("/dl/anime.rar", "_anime"),
            ("/dl/books.rar", "_books"),
            ("/dl/xg.rar", "__xg"),
            ("/dl/tv2.rar", "tv2"),
            ("/dl/tv/tv.rar", "tv"),
            ("/dl/Video/tv.rar", "tv"),
        ] {
            let stem = stem_of(Path::new(path), |folder| folders.holds_category(folder, &used));
            assert_eq!(stem, name, "{path}");
        }
    }

    /// The folders are looked at once, and not on XG's only thread.
    #[tokio::test]
    async fn a_slow_disk_stops_only_the_handlers() {
        let folder = Folder::new();
        let file = folder.0.join("a.rar");
        fs::write(&file, "").unwrap();
        let rows = handlers(&[("", &[("touch", "%PATH%.1"), ("touch", "%PATH%.2")])]);
        let looks = Arc::new(AtomicUsize::new(0));
        let (looked, here) = (looks.clone(), std::thread::current().id());
        let is_own = move |_: &Path| {
            assert_ne!(std::thread::current().id(), here);
            looked.fetch_add(1, Ordering::Relaxed);
            false
        };
        super::run(rows, file, is_own).await;
        assert_eq!(looks.load(Ordering::Relaxed), 1);
        assert!(folder.0.join("a.rar.2").exists());
    }

    fn handlers(rows: &[(&str, &[(&str, &str)])]) -> Arc<Vec<Handler>> {
        let row = |(regex, commands): &(&str, &[(&str, &str)])| {
            let next = |next, (command, arguments): &(&str, &str)| serde_json::json!({"Command": command, "Arguments": arguments, "Next": next});
            let process = commands.iter().rev().fold(serde_json::Value::Null, next);
            serde_json::json!({"Regex": regex, "Process": process})
        };
        let rows: Vec<_> = rows.iter().map(row).collect();
        read(&serde_json::to_string(&rows).unwrap()).into()
    }

    #[tokio::test]
    async fn what_runs() {
        let folder = Folder::new();
        let path = |name: &str| folder.0.join(name);
        fs::write(path("Some.Show.RAR"), "").unwrap();
        let handlers = handlers(&[
            (
                r"^/.*/some\.show\.rar$",
                &[("touch", "%PATH%.1"), ("false", "x"), ("touch", "%PATH%.2")],
            ),
            // what one prints is no error, and one that can not start ends its own row only
            (
                "show",
                &[
                    ("sh", "-c \"echo no >&2; cat\""),
                    ("touch", "%PATH%.3"),
                    ("/nowhere", "x"),
                    ("touch", "%PATH%.4"),
                ],
            ),
            ("(", &[("touch", "%PATH%.5")]),
            (r"\.mkv$", &[("touch", "%PATH%.6")]),
            // one without arguments ends the row
            ("", &[("touch", "%PATH%.7"), ("true", ""), ("touch", "%PATH%.8")]),
        ]);
        assert_eq!(handlers.len(), 4);
        run(handlers, path("Some.Show.RAR")).await;
        let mut files: Vec<_> = fs::read_dir(&folder.0)
            .unwrap()
            .map(|file| file.unwrap().file_name())
            .collect();
        files.sort();
        assert_eq!(
            files,
            ["Some.Show.RAR", "Some.Show.RAR.1", "Some.Show.RAR.3", "Some.Show.RAR.7"]
        );
    }

    /// No shell sees a name.
    #[tokio::test]
    async fn names_of_strangers() {
        for name in NAMES {
            let folder = Folder::new();
            let rows = handlers(&[(
                "(?s).",
                &[
                    ("cp", "%PATH% %FOLDER%/copy"),
                    ("mv", "\"%PATH%\" \"%FOLDER%/moved\""),
                    ("rm", "%FILE%"),
                ],
            )]);
            fs::write(folder.0.join(name), name).unwrap();
            run(rows, folder.0.join(name)).await;
            for file in ["copy", "moved"] {
                assert_eq!(fs::read_to_string(folder.0.join(file)).unwrap(), name);
            }
            assert_eq!(fs::read_dir(&folder.0).unwrap().count(), 2, "{name}");
        }
    }

    #[tokio::test]
    async fn the_environment() {
        let folder = Folder::new();
        let said = folder.0.join("said");
        // SAFETY: no other test needs these two
        unsafe {
            std::env::set_var(RESET_VARIABLE, "0123456789-0123456789");
            std::env::set_var("XG_TEST_HANDLER", "kept");
        }
        let script = format!("env > '{}'", said.display());
        assert!(execute("sh", &["-c".into(), script]).await);
        let said = fs::read_to_string(said).unwrap();
        assert!(said.contains("XG_TEST_HANDLER=kept\n") && !said.contains(RESET_VARIABLE));
    }

    #[tokio::test]
    async fn much_output() {
        assert!(
            execute(
                "sh",
                &[
                    "-c".into(),
                    "head -c 50000000 /dev/zero; head -c 50000000 /dev/zero >&2".into()
                ]
            )
            .await
        );
        let long = [vec![b'a'; 1 << 20], vec![b'b'; MAX_OUTPUT]].concat();
        assert_eq!(end_of(Some(&long[..])).await, "b".repeat(MAX_OUTPUT));
    }

    #[test]
    fn settings_that_are_wrong() {
        for json in ["", "[]", "{}", "[{\"Regex\": 1}]", "null", "[{\"Regex\": \"(\"}]"] {
            assert!(read(json).is_empty(), "{json}");
        }
        assert!(read("[{}]")[0].commands.is_empty());
    }

    /// The limit of the regular expression ends it.
    #[tokio::test]
    async fn a_regex_without_an_end() {
        let rows = handlers(&[(r"^/(a+)+\1$", &[("touch", "x")])]);
        let started = std::time::Instant::now();
        run(rows, PathBuf::from(format!("/{}!", "a".repeat(64)))).await;
        assert!(started.elapsed().as_secs() < 10);
    }
}
