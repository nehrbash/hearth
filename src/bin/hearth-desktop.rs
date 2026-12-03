#[path = "../desktop_apps.rs"]
mod desktop_apps;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{self, BufRead, Write};

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    ListApps {
        request_id: String,
    },
    SearchApps {
        request_id: String,
        query: String,
    },
    LaunchApp {
        request_id: String,
        id: String,
        token: String,
    },
    ListWindows {
        request_id: String,
    },
    FocusWindow {
        request_id: String,
        instance: String,
        address: String,
        pid: u32,
    },
}

#[derive(Serialize)]
struct Response<'a> {
    request_id: &'a str,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn run() -> Result<()> {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let stdout = io::stdout();
    let mut output = stdout.lock();
    let mut catalog = None;
    loop {
        let Some(line) = read_bounded_line(&mut input)? else {
            return Ok(());
        };
        let request = serde_json::from_slice::<Request>(&line);
        let (request_id, result) = match request {
            Ok(request) => {
                let id = request_id(&request);
                let result = if id.is_empty() {
                    Err(anyhow::anyhow!("Invalid request ID"))
                } else {
                    handle(request, &mut catalog)
                }
                .and_then(|value| {
                    ensure!(
                        serde_json::to_vec(&value)?.len() < desktop_apps::MAX_RESPONSE,
                        "Response exceeds 1 MiB"
                    );
                    Ok(value)
                });
                (id, result)
            }
            Err(error) => (String::new(), Err(error.into())),
        };
        let response = match result {
            Ok(result) => Response {
                request_id: &request_id,
                ok: true,
                result: Some(result),
                error: None,
            },
            Err(error) => Response {
                request_id: &request_id,
                ok: false,
                result: None,
                error: Some(bounded_error(&format!("{error:#}"))),
            },
        };
        serde_json::to_writer(&mut output, &response)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
}

fn handle(request: Request, catalog: &mut Option<Vec<desktop_apps::DesktopApp>>) -> Result<Value> {
    if matches!(
        &request,
        Request::ListApps { .. } | Request::SearchApps { .. }
    ) && catalog.is_none()
    {
        *catalog = Some(desktop_apps::apps()?);
    }
    match request {
        Request::ListApps { .. } => {
            let mut apps = catalog
                .as_ref()
                .context("Application catalog unavailable")?
                .clone();
            let truncated = apps.len() > 250;
            apps.truncate(250);
            Ok(serde_json::json!({"apps": apps, "truncated": truncated}))
        }
        Request::SearchApps { query, .. } => Ok(serde_json::to_value(desktop_apps::search_apps(
            catalog
                .as_deref()
                .context("Application catalog unavailable")?,
            &query,
        )?)?),
        Request::LaunchApp { id, token, .. } => {
            desktop_apps::launch_app(&id, &token)?;
            Ok(serde_json::json!({"launched": id}))
        }
        Request::ListWindows { .. } => Ok(serde_json::to_value(desktop_apps::windows()?)?),
        Request::FocusWindow {
            instance,
            address,
            pid,
            ..
        } => {
            desktop_apps::focus_window(&instance, &address, pid)?;
            Ok(serde_json::json!({"focused": address, "pid": pid}))
        }
    }
}

fn request_id(request: &Request) -> String {
    let value = match request {
        Request::ListApps { request_id }
        | Request::SearchApps { request_id, .. }
        | Request::LaunchApp { request_id, .. }
        | Request::ListWindows { request_id }
        | Request::FocusWindow { request_id, .. } => request_id,
    };
    if !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        value.clone()
    } else {
        String::new()
    }
}

fn read_bounded_line<R: BufRead>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Ok(Some(line))
            };
        }
        let length = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        if line.len() + length > desktop_apps::MAX_REQUEST {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Request exceeds 16 KiB",
            ));
        }
        let ended = available.get(length.saturating_sub(1)) == Some(&b'\n');
        line.extend_from_slice(&available[..length]);
        reader.consume(length);
        if ended {
            line.pop();
            return Ok(Some(line));
        }
    }
}

fn bounded_error(error: &str) -> String {
    let mut end = error.len().min(1024);
    while !error.is_char_boundary(end) {
        end -= 1;
    }
    error[..end].to_owned()
}

fn main() {
    if let Err(error) = run() {
        eprintln!("hearth-desktop: {error:#}");
        std::process::exit(1);
    }
}
