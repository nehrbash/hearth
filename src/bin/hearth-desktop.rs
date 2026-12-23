#[path = "../desktop_apps.rs"]
mod desktop_apps;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    env,
    fs::OpenOptions,
    io::{self, BufRead, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Mutex, OnceLock, mpsc},
    thread,
};

const MAX_KEYBINDS_FILE: usize = 512 * 1024;
const MAX_KEYBINDS_ENTRIES: usize = 1024;
const TASK_ACTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

// elogind provides power actions on Guix; there is no systemctl or logout executable.
const SESSION_ACTIONS: &[(&str, &[&str])] = &[
    ("lock", &["loginctl", "lock-session"]),
    ("suspend", &["loginctl", "suspend"]),
    ("reboot", &["loginctl", "reboot"]),
    ("poweroff", &["loginctl", "poweroff"]),
];

const MAX_TASK_ACTIONS_FILE: usize = 64 * 1024;

/// Where the worker reads its two optional data files, from flags the entry
/// point derives from the config root.
#[derive(Default)]
struct Sources {
    config: Option<PathBuf>,
    keybinds: Option<PathBuf>,
    task_actions: Option<PathBuf>,
    inline_task_actions: std::collections::BTreeMap<String, String>,
}

static SOURCES: OnceLock<Sources> = OnceLock::new();

fn sources() -> &'static Sources {
    SOURCES.get_or_init(Sources::default)
}

fn parse_sources(arguments: &[String]) -> Result<Sources> {
    let mut sources = Sources::default();
    let mut rest = arguments.iter();
    while let Some(flag) = rest.next() {
        let slot = match flag.as_str() {
            "--config" => &mut sources.config,
            "--keybinds" => &mut sources.keybinds,
            "--task-actions" => &mut sources.task_actions,
            _ => anyhow::bail!(
                "Usage: hearth-desktop [--config DIR] [--keybinds FILE] [--task-actions FILE]"
            ),
        };
        *slot = Some(PathBuf::from(
            rest.next()
                .with_context(|| format!("{flag} needs a file"))?,
        ));
    }
    Ok(sources)
}

/// Fills what the flags left unset from the config root's settings.
fn with_settings(mut sources: Sources) -> Result<Sources> {
    let settings = hearth::config::Config::resolve(sources.config.as_deref())?.settings()?;
    sources.keybinds = sources.keybinds.or(settings.keybinds);
    if sources.task_actions.is_none() {
        sources.task_actions = settings.task_actions;
        sources.inline_task_actions = settings.inline_task_actions;
    }
    Ok(sources)
}

/// Maps an action name to the Emacs expression the file binds it to; the panel
/// only names an action and never sends Lisp.
fn task_expression(
    file: Option<&PathBuf>,
    inline: &std::collections::BTreeMap<String, String>,
    action: &str,
) -> Result<String> {
    let Some(file) = file else {
        ensure!(!inline.is_empty(), "No task actions are configured");
        return inline.get(action).cloned().context("Unknown task action");
    };
    let handle = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(file)
        .with_context(|| format!("Cannot open {}", file.display()))?;
    ensure!(
        handle.metadata()?.file_type().is_file(),
        "Task actions file is not a regular file"
    );
    let mut bytes = Vec::new();
    handle
        .take((MAX_TASK_ACTIONS_FILE + 1) as u64)
        .read_to_end(&mut bytes)
        .with_context(|| format!("Cannot read {}", file.display()))?;
    ensure!(
        bytes.len() <= MAX_TASK_ACTIONS_FILE,
        "Task actions file exceeds 64 KiB"
    );
    let table: std::collections::HashMap<String, String> = serde_json::from_slice(&bytes)
        .context("Task actions file is not a JSON object of strings")?;
    table.get(action).cloned().context("Unknown task action")
}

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
    GetAppIcon {
        request_id: String,
        id: String,
        token: String,
    },
    GetWindowIcon {
        request_id: String,
        instance: String,
        address: String,
        pid: u32,
    },
    LaunchApp {
        request_id: String,
        id: String,
        token: String,
    },
    ListWindows {
        request_id: String,
    },
    ListKeybinds {
        request_id: String,
    },
    SessionAction {
        request_id: String,
        action: String,
    },
    TaskAction {
        request_id: String,
        action: String,
    },
    FocusWindow {
        request_id: String,
        instance: String,
        address: String,
        pid: u32,
    },
    CloseWindow {
        request_id: String,
        instance: String,
        address: String,
        pid: u32,
    },
}

#[derive(Serialize)]
struct Response {
    request_id: String,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

type AppCatalog = Arc<OnceLock<std::result::Result<Arc<Vec<desktop_apps::DesktopApp>>, String>>>;

fn run() -> Result<()> {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let (response_tx, response_rx) = mpsc::sync_channel::<Response>(16);
    let writer = thread::spawn(move || -> Result<()> {
        let stdout = io::stdout();
        let mut output = stdout.lock();
        for response in response_rx {
            serde_json::to_writer(&mut output, &response)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
        Ok(())
    });
    let (icon_tx, icon_rx) = mpsc::sync_channel::<(String, Request, AppCatalog)>(4);
    let icon_rx = Arc::new(Mutex::new(icon_rx));
    let catalog = Arc::new(OnceLock::new());
    let mut icon_workers = Vec::new();
    for _ in 0..2 {
        let requests = Arc::clone(&icon_rx);
        let responses = response_tx.clone();
        icon_workers.push(thread::spawn(move || -> Result<()> {
            loop {
                let request = requests
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Icon request queue poisoned"))?
                    .recv();
                let Ok((request_id, request, inventory)) = request else {
                    return Ok(());
                };
                let result = handle_icon(request, &inventory);
                let response = response(request_id, result);
                if responses.send(response).is_err() {
                    return Ok(());
                }
            }
        }));
    }
    while let Some(line) = read_bounded_line(&mut input)? {
        let parsed = serde_json::from_slice::<Request>(&line);
        let (request_id, result) = match parsed {
            Ok(request) => {
                let id = request_id(&request);
                if id.is_empty() {
                    (id, Some(Err(anyhow::anyhow!("Invalid request ID"))))
                } else if matches!(
                    &request,
                    Request::GetAppIcon { .. } | Request::GetWindowIcon { .. }
                ) {
                    match icon_tx.try_send((id.clone(), request, Arc::clone(&catalog))) {
                        Ok(()) => (id, None),
                        Err(mpsc::TrySendError::Full(_)) => {
                            (id, Some(Err(anyhow::anyhow!("Icon request queue is full"))))
                        }
                        Err(mpsc::TrySendError::Disconnected(_)) => {
                            (id, Some(Err(anyhow::anyhow!("Icon workers stopped"))))
                        }
                    }
                } else {
                    (id, Some(handle(request, &catalog)))
                }
            }
            Err(error) => (String::new(), Some(Err(error.into()))),
        };
        if let Some(result) = result {
            response_tx
                .send(response(request_id, result))
                .context("Desktop response writer stopped")?;
        }
    }
    drop(icon_tx);
    for worker in icon_workers {
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("Icon worker panicked"))??;
    }
    drop(response_tx);
    writer
        .join()
        .map_err(|_| anyhow::anyhow!("Desktop response writer panicked"))??;
    Ok(())
}

fn response(request_id: String, result: Result<Value>) -> Response {
    let result = result.and_then(|value| {
        let size = serde_json::to_vec(&value)?.len();
        ensure!(size < desktop_apps::MAX_RESPONSE, "Response exceeds 1 MiB");
        Ok(value)
    });
    match result {
        Ok(result) => Response {
            request_id,
            ok: true,
            result: Some(result),
            error: None,
        },
        Err(error) => Response {
            request_id,
            ok: false,
            result: None,
            error: Some(bounded_error(&format!("{error:#}"))),
        },
    }
}

fn load_catalog(catalog: &AppCatalog) -> Result<Arc<Vec<desktop_apps::DesktopApp>>> {
    catalog
        .get_or_init(|| {
            desktop_apps::apps()
                .map(Arc::new)
                .map_err(|error| format!("{error:#}"))
        })
        .clone()
        .map_err(|error| anyhow::anyhow!("{error}"))
}

fn handle_icon(request: Request, catalog: &AppCatalog) -> Result<Value> {
    let inventory = load_catalog(catalog)?;
    match request {
        Request::GetAppIcon { id, token, .. } => {
            let icon = desktop_apps::app_icon(&inventory, &id, &token)?;
            Ok(serde_json::json!({"icon_data": icon}))
        }
        Request::GetWindowIcon {
            instance,
            address,
            pid,
            ..
        } => {
            let icon = desktop_apps::window_icon(&inventory, &instance, &address, pid)?;
            Ok(serde_json::json!({"icon_data": icon}))
        }
        _ => anyhow::bail!("Not an icon request"),
    }
}

fn handle(request: Request, catalog: &AppCatalog) -> Result<Value> {
    if matches!(
        &request,
        Request::ListApps { .. } | Request::SearchApps { .. }
    ) && catalog.get().is_none()
    {
        load_catalog(catalog)?;
    }
    match request {
        Request::ListApps { .. } => {
            let apps = load_catalog(catalog)?.as_ref().clone();
            let truncated = apps.len() > 250;
            let apps = apps.into_iter().take(250).collect::<Vec<_>>();
            Ok(serde_json::json!({"apps": apps, "truncated": truncated}))
        }
        Request::SearchApps { query, .. } => {
            let inventory = load_catalog(catalog)?;
            Ok(serde_json::to_value(desktop_apps::search_apps(
                &inventory, &query,
            )?)?)
        }
        Request::GetAppIcon { .. } | Request::GetWindowIcon { .. } => {
            anyhow::bail!("Icon requests must use the bounded icon workers")
        }
        Request::LaunchApp { id, token, .. } => {
            desktop_apps::launch_app(&id, &token)?;
            Ok(serde_json::json!({"launched": id}))
        }
        Request::ListWindows { .. } => Ok(serde_json::to_value(desktop_apps::windows()?)?),
        Request::ListKeybinds { .. } => read_keybinds(),
        Request::SessionAction { action, .. } => run_session_action(&action),
        Request::TaskAction { action, .. } => run_task_action(&action),
        Request::FocusWindow {
            instance,
            address,
            pid,
            ..
        } => {
            desktop_apps::focus_window(&instance, &address, pid)?;
            Ok(serde_json::json!({"focused": address, "pid": pid}))
        }
        Request::CloseWindow {
            instance,
            address,
            pid,
            ..
        } => {
            desktop_apps::close_window(&instance, &address, pid)?;
            Ok(serde_json::json!({"closed": address, "pid": pid}))
        }
    }
}

fn request_id(request: &Request) -> String {
    let value = match request {
        Request::ListApps { request_id }
        | Request::SearchApps { request_id, .. }
        | Request::GetAppIcon { request_id, .. }
        | Request::GetWindowIcon { request_id, .. }
        | Request::LaunchApp { request_id, .. }
        | Request::ListWindows { request_id }
        | Request::ListKeybinds { request_id }
        | Request::SessionAction { request_id, .. }
        | Request::TaskAction { request_id, .. }
        | Request::FocusWindow { request_id, .. }
        | Request::CloseWindow { request_id, .. } => request_id,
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

fn run_session_action(action: &str) -> Result<Value> {
    if action == "logout" {
        hearth::hypr_dispatch::run(
            &desktop_apps::current_instance()?,
            &[hearth::hypr_dispatch::Dispatch::Exit],
        )?;
        return Ok(serde_json::json!({"action": action}));
    }
    let (_, argv) = SESSION_ACTIONS
        .iter()
        .find(|(name, _)| *name == action)
        .context("Unknown session action")?;
    let mut child = Command::new(argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Cannot run {}", argv[0]))?;
    // Power commands may outlive the panel; reap without blocking the request loop.
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(serde_json::json!({"action": action}))
}

fn run_task_action(action: &str) -> Result<Value> {
    let expression = task_expression(
        sources().task_actions.as_ref(),
        &sources().inline_task_actions,
        action,
    )?;
    let mut child = Command::new("emacsclient")
        .args(["--timeout=5", "-e", &expression])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Cannot run emacsclient")?;
    let deadline = std::time::Instant::now() + TASK_ACTION_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "Emacs rejected the task action");
            return Ok(serde_json::json!({"action": action}));
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("Emacs did not confirm; check the state");
        }
        thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn keybinds_path() -> Result<PathBuf> {
    if let Some(path) = &sources().keybinds {
        return Ok(path.clone());
    }
    if let Some(state_home) = env::var_os("XDG_STATE_HOME") {
        let path = PathBuf::from(state_home);
        if path.is_absolute() {
            return Ok(path.join("hearth/keybinds.json"));
        }
    }
    let home = env::var_os("HOME").context("HOME is not set")?;
    let home = PathBuf::from(home);
    ensure!(home.is_absolute(), "HOME must be an absolute path");
    Ok(home.join(".local/state/hearth/keybinds.json"))
}

fn read_keybinds() -> Result<Value> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(keybinds_path()?)
        .context("Cannot open keybind inventory")?;
    ensure!(
        file.metadata()?.file_type().is_file(),
        "Keybind inventory is not a regular file"
    );
    let mut bytes = Vec::new();
    file.take((MAX_KEYBINDS_FILE + 1) as u64)
        .read_to_end(&mut bytes)
        .context("Cannot read keybind inventory")?;
    ensure!(
        bytes.len() <= MAX_KEYBINDS_FILE,
        "Keybind inventory exceeds 512 KiB"
    );
    let value: Value = serde_json::from_slice(&bytes).context("Invalid keybind inventory JSON")?;
    let mut entries = value
        .as_array()
        .context("Keybind inventory must be a JSON array")?
        .clone();
    let truncated = entries.len() > MAX_KEYBINDS_ENTRIES;
    entries.truncate(MAX_KEYBINDS_ENTRIES);
    let result = serde_json::json!({"keybinds": entries, "truncated": truncated});
    ensure!(
        serde_json::to_vec(&result)?.len() < desktop_apps::MAX_RESPONSE,
        "Keybind inventory response exceeds 1 MiB"
    );
    Ok(result)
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
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if let [flag, address] = arguments.as_slice()
        && flag == "--focus-window"
    {
        if let Err(error) = desktop_apps::focus_window_when_free(address) {
            eprintln!("hearth-desktop: {error:#}");
            std::process::exit(1);
        }
        return;
    }
    if let [flag, class] = arguments.as_slice()
        && flag == "--class-icon"
    {
        match desktop_apps::class_icon(class) {
            Ok(icon) => println!("{}", serde_json::json!({ "icon": icon })),
            Err(error) => {
                eprintln!("hearth-desktop: {error:#}");
                std::process::exit(1);
            }
        }
        return;
    }
    match parse_sources(&arguments).and_then(with_settings) {
        Ok(parsed) => {
            let _ = SOURCES.set(parsed);
        }
        Err(error) => {
            eprintln!("hearth-desktop: {error:#}");
            std::process::exit(2);
        }
    }
    if let Err(error) = run() {
        eprintln!("hearth-desktop: {error:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn data_files_come_from_flags() {
        let none = parse_sources(&[]).expect("no flags");
        assert_eq!((none.keybinds, none.task_actions), (None, None));
        let flagged = parse_sources(&args(&[
            "--task-actions",
            "/c/tasks.json",
            "--keybinds",
            "/c/keys.json",
        ]))
        .expect("flags");
        assert_eq!(flagged.keybinds, Some(PathBuf::from("/c/keys.json")));
        assert_eq!(flagged.task_actions, Some(PathBuf::from("/c/tasks.json")));
        assert!(parse_sources(&args(&["--keybinds"])).is_err());
        assert!(parse_sources(&args(&["--bogus"])).is_err());
    }

    #[test]
    fn task_actions_come_from_the_configured_file_only() {
        let directory =
            env::temp_dir().join(format!("hearth-desktop-tasks-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("create directory");
        let file = directory.join("tasks.json");
        std::fs::write(&file, r#"{"stop":"(my/stop)"}"#).expect("write");
        assert_eq!(
            task_expression(Some(&file), &Default::default(), "stop").expect("known"),
            "(my/stop)"
        );
        assert!(task_expression(Some(&file), &Default::default(), "other").is_err());
        assert!(task_expression(None, &Default::default(), "stop").is_err());
        std::fs::write(&file, "[1]").expect("write");
        assert!(task_expression(Some(&file), &Default::default(), "stop").is_err());
        let padded = format!(
            r#"{{"stop":"(my/stop)"}}{}"#,
            " ".repeat(MAX_TASK_ACTIONS_FILE)
        );
        std::fs::write(&file, padded).expect("write");
        assert!(task_expression(Some(&file), &Default::default(), "stop").is_err());
        assert!(task_expression(Some(&directory), &Default::default(), "stop").is_err());
        let _ = std::fs::remove_dir_all(&directory);
    }
}
