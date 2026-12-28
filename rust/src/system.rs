//! What /api/v1 shows of the scheduler, the backups, the log files, the statistics and the health, and what
//! it does with them.

use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body as Stream;
use axum::http::header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

use crate::backups::{Backup, Kind, MAX_UPLOAD};
use crate::body::Body;
use crate::log::Level;
use crate::login::{Call, MAX_PASSWORD, header, internal_error};
use crate::model::iso;
use crate::scheduler::RunNow;
use crate::server::{BodyReader, TOO_LARGE, Web, parameters};
use crate::web::{Answer, answer, blocking, error, wrong};
use crate::write::{done, log_info, valid};
use crate::{backups, health, log, stats};

/// None for a route of another part. What waits for the disk or the store does it on a thread of its own.
pub async fn read(web: &Arc<Web>, route: &str, uri: &Uri, call: &Call) -> Option<Response> {
    let app = web.app.clone();
    let last = uri.path().trim_end_matches('/').rsplit('/').next().unwrap_or_default();
    let number = last.parse::<i32>().ok();
    let ok = |body: Value| answer(StatusCode::OK, &body);
    Some(match route {
        "GET /health" => {
            let web = web.clone();
            let check = move || json!(health::now(&web));
            blocking(check).await.map_or_else(|error| *error, ok)
        }
        "GET /stats" => {
            let parameter = parameters(uri);
            let range = stats::range(&parameter("from"), &parameter("to"), std::time::SystemTime::now());
            let (from, to) = match range {
                Ok(range) => range,
                Err(message) => return Some(error(StatusCode::BAD_REQUEST, &message)),
            };
            match blocking(move || stats::samples(&app, from, to)).await {
                Ok(Ok(stats)) => answer(StatusCode::OK, &stats),
                Ok(Err(error)) => internal_error(&error),
                Err(error) => *error,
            }
        }
        "GET /system/task" => match blocking(move || app.scheduler.tasks()).await {
            Ok(tasks) => answer(StatusCode::OK, &tasks),
            Err(error) => *error,
        },
        "GET /system/task/{id}" => match blocking(move || app.scheduler.tasks()).await {
            Ok(tasks) => match tasks.iter().find(|task| Some(task.id) == number) {
                Some(task) => answer(StatusCode::OK, task),
                None => error(StatusCode::NOT_FOUND, "Unknown task"),
            },
            Err(error) => *error,
        },
        "GET /command" => answer(StatusCode::OK, &app.scheduler.commands()),
        "GET /command/{id}" => match number.and_then(|id| app.scheduler.command(id)) {
            Some(command) => answer(StatusCode::OK, &command),
            None => error(StatusCode::NOT_FOUND, "Unknown command"),
        },
        "GET /system/backup" => match blocking(move || backups::list(&app)).await {
            Ok(list) => {
                let list: Vec<_> = list.into_iter().map(backups::Backup::resource).collect();
                answer(StatusCode::OK, &list)
            }
            Err(error) => *error,
        },
        "GET /system/backup/{id}/file" => {
            let id = uri.path().trim_end_matches('/').rsplit('/').nth(1);
            download(web, id.unwrap_or_default(), call)
                .await
                .unwrap_or_else(|error| *error)
        }
        "GET /log/file" => {
            let file = |file: log::About| json!({ "filename": file.name, "lastWriteTime": iso(file.modified), "size": file.size });
            let files = move || log::files().into_iter().map(file).collect();
            blocking(files).await.map_or_else(|error| *error, ok)
        }
        "GET /log/file/{filename}" => {
            // whole: XG goes on writing while it is sent, and it has 10 MB at most
            let name = last.to_string();
            let read = move || match log::path_of(&name) {
                Some(path) => std::fs::read(path),
                None => Err(ErrorKind::NotFound.into()),
            };
            let read = match blocking(read).await {
                Ok(read) => read,
                Err(error) => return Some(*error),
            };
            match read {
                Ok(text) => {
                    let headers = [(CONTENT_TYPE, "text/plain; charset=utf-8"), (CACHE_CONTROL, "no-store")];
                    (headers, text).into_response()
                }
                Err(error) if error.kind() != ErrorKind::NotFound => internal_error(&error.to_string()),
                Err(_) => error(StatusCode::NOT_FOUND, "no such log file"),
            }
        }
        _ => return None,
    })
}

/// None for a route of another part.
pub async fn write(web: &Arc<Web>, route: &str, name: &str, call: &Call, body: Body) -> Option<Response> {
    let written = match route {
        "POST /command" => run_command(web, call, body),
        "POST /system/backup" => create_backup(web, call).await,
        "POST /system/backup/restore/{id}" => restore_backup(web, name, call, body).await,
        "DELETE /system/backup/{id}" => delete_backup(web, name).await,
        "DELETE /log/file" => clear_log_files(call).await,
        _ => return None,
    };
    Some(written.unwrap_or_else(|error| *error))
}

/// `{"name": "Backup"}`, the `taskName` of a task
fn run_command(web: &Web, call: &Call, mut body: Body) -> Answer {
    valid(&body)?;
    let name = body.field("name");
    let name = name.as_ref().and_then(Value::as_str).unwrap_or_default();
    if name.trim().is_empty() {
        return Err(wrong("name is required: the taskName of a task"));
    }
    match web.app.scheduler.run_now(name) {
        RunNow::Started(command) => {
            log_info(&format!("RunCommand() {} runs {}", call.caller.text, command.name));
            Ok(answer(StatusCode::CREATED, &command))
        }
        RunNow::Running(command) => Ok(answer(StatusCode::OK, &command)),
        RunNow::NotOnDemand => Err(wrong("This task can not be run on demand")),
        RunNow::Unknown => Err(Box::new(error(StatusCode::NOT_FOUND, "Unknown task"))),
    }
}

async fn create_backup(web: &Arc<Web>, call: &Call) -> Answer {
    let (app, by) = (web.app.clone(), call.caller.text.clone());
    let made = blocking(move || {
        let backup = backups::create(&app, Kind::Manual)?;
        log_info(&format!("CreateBackup() {by} made {}", backup.name));
        Ok::<_, String>(backup)
    });
    let backup = made.await?.map_err(|error| Box::new(internal_error(&error)))?;
    Ok(answer(StatusCode::CREATED, &backup.resource()))
}

fn no_backup() -> Box<Response> {
    Box::new(error(StatusCode::NOT_FOUND, "no such backup"))
}

async fn find(web: &Arc<Web>, id: &str) -> Result<Backup, Box<Response>> {
    let id = id.parse().map_err(|_| no_backup())?;
    let app = web.app.clone();
    blocking(move || backups::find(&app, id)).await?.ok_or_else(no_backup)
}

async fn delete_backup(web: &Arc<Web>, id: &str) -> Answer {
    let (app, backup) = (web.app.clone(), find(web, id).await?);
    match blocking(move || backups::remove(&app, &backup)).await? {
        Ok(()) => done(),
        Err(error) if error.kind() == ErrorKind::NotFound => Err(no_backup()),
        Err(error) => Err(Box::new(internal_error(&error.to_string()))),
    }
}

/// The web password that comes with a zip: percent-encoded in a header, never in the query, which proxies log.
fn header_password(call: &Call) -> Option<String> {
    let password = header(&call.headers, "x-xg-password");
    let decoded = || percent_decode_str(password).decode_utf8_lossy().into();
    (password.len() <= 3 * MAX_PASSWORD).then(decoded)
}

/// The zip holds the API keys and the passwords of XG.
async fn download(web: &Arc<Web>, id: &str, call: &Call) -> Answer {
    let needed = "The web password is needed to download a backup";
    let asked = ["GetBackupFile", needed, "nothing is served"];
    let denied = web.login.password_denied(&call.caller, header_password(call), asked);
    if let Some(denied) = denied.await {
        return Err(Box::new(denied));
    }
    let backup = find(web, id).await?;
    let opened = async {
        let file = tokio::fs::File::open(&backup.path).await?;
        Ok::<_, std::io::Error>((file.metadata().await?.len(), file))
    };
    let (length, file) = opened
        .await
        .map_err(|error| Box::new(internal_error(&error.to_string())))?;
    let headers = [
        (CONTENT_TYPE, "application/zip".to_string()),
        (CONTENT_LENGTH, length.to_string()),
        (CONTENT_DISPOSITION, format!("attachment; filename=\"{}\"", backup.name)),
        (CACHE_CONTROL, "no-store".into()),
    ];
    Ok((headers, Stream::from_stream(ReaderStream::new(file))).into_response())
}

/// A restore replaces the file handlers too, which run command lines: it asks for the password every time.
async fn restore_denied(web: &Web, call: &Call, password: Option<String>) -> Option<Response> {
    let asked = [
        "Restore",
        "The web password is needed to restore a backup",
        "nothing is restored",
    ];
    web.login.password_denied(&call.caller, password, asked).await
}

/// `{"password": …}`
async fn restore_backup(web: &Arc<Web>, id: &str, call: &Call, mut body: Body) -> Answer {
    let password = body.text("password", MAX_PASSWORD);
    valid(&body)?;
    if let Some(denied) = restore_denied(web, call, password).await {
        return Err(Box::new(denied));
    }
    let backup = find(web, id).await?;
    let path = backup.path.clone();
    restore(web, call, path, backup.name, None).await
}

/// The zip is the body, which goes to a file: the password comes before a byte of it is read.
pub async fn restore_upload(web: &Arc<Web>, call: &Call, mut body: BodyReader) -> Response {
    if let Some(denied) = restore_denied(web, call, header_password(call)).await {
        body.ignore();
        return denied;
    }
    let received = async {
        let app = web.app.clone();
        let made = blocking(move || backups::Upload::new(&app)).await;
        let (upload, file) = made.map_err(|_| "XG is stopping")?.map_err(|error| error.to_string())?;
        let mut file = tokio::fs::File::from_std(file);
        while let Some(part) = body.next(MAX_UPLOAD).await? {
            file.write_all(&part).await.map_err(|error| error.to_string())?;
        }
        file.flush().await.map_err(|error| error.to_string())?;
        Ok::<_, String>(upload)
    };
    match received.await {
        Ok(upload) => {
            let path = upload.0.clone();
            restore(web, call, path, "an upload".into(), Some(upload))
                .await
                .unwrap_or_else(|error| *error)
        }
        Err(why) => {
            body.ignore();
            if why == TOO_LARGE {
                let message = format!("A backup to restore may have at most {} MB", MAX_UPLOAD >> 20);
                return error(StatusCode::PAYLOAD_TOO_LARGE, &message);
            }
            log_warn(&format!("Upload() {}: {why}", call.caller.text));
            error(StatusCode::BAD_REQUEST, &format!("The upload failed: {why}"))
        }
    }
}

fn log_warn(message: &str) {
    log::log(Level::Warn, "ApiV1Module", message);
}

/// `kept` stays until the zip is read.
async fn restore(web: &Arc<Web>, call: &Call, zip: PathBuf, name: String, kept: Option<backups::Upload>) -> Answer {
    let (app, by) = (web.app.clone(), call.caller.text.clone());
    // to its end also when the client leaves: what is put beside XG's files needs the restart
    let prepared = blocking(move || {
        let prepared = backups::prepare_restore(&app, &zip);
        drop(kept);
        match &prepared {
            Ok(()) => {
                log_warn(&format!("Restore() {by} restored {name}: XG restarts"));
                app.restart_soon();
            }
            Err(error) => log_warn(&format!("Restore() {by} {name}: {error}")),
        }
        prepared
    });
    prepared.await?.map_err(wrong)?;
    Ok(answer(StatusCode::OK, &json!({ "restartRequired": true })))
}

async fn clear_log_files(call: &Call) -> Answer {
    let deleted = blocking(log::clear).await?;
    log_info(&format!(
        "ClearLogFiles() {} deleted {deleted} log files",
        call.caller.text
    ));
    done()
}
