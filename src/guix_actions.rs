//! Configured Guix maintenance actions, the detached runner's state files and
//! the log handling shared by `hearth-guix serve` and `hearth-guix run`.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const MAX_ACTIONS: usize = 8;
pub const LOG_TAIL_BYTES: u64 = 64 * 1024;
pub const LOG_LINES: usize = 14;
const LINE_CHARS: usize = 160;
const MAX_LABEL_CHARS: usize = 40;
const MAX_ID_CHARS: usize = 32;

pub type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

pub fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Action {
    pub id: String,
    pub label: String,
    pub command: Vec<String>,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default, rename = "guixSystemOnly")]
    pub guix_system_only: bool,
}

fn valid_id(id: &str) -> bool {
    (1..=MAX_ID_CHARS).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// Validates the `actions` array of `value` and drops `guixSystemOnly`
/// actions when `guix_system` is false.
pub fn parse_actions(value: &Value, guix_system: bool) -> Result<Vec<Action>> {
    let list = match value.get("actions") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(list)) => list,
        Some(_) => bail!("\"actions\" must be an array"),
    };
    ensure!(
        list.len() <= MAX_ACTIONS,
        "At most {MAX_ACTIONS} actions are allowed"
    );
    let mut actions: Vec<Action> = Vec::new();
    for (index, item) in list.iter().enumerate() {
        let action: Action = serde_json::from_value(item.clone())
            .with_context(|| format!("Invalid action #{}", index + 1))?;
        ensure!(valid_id(&action.id), "Invalid action id {:?}", action.id);
        ensure!(
            actions.iter().all(|other| other.id != action.id),
            "Duplicate action id {:?}",
            action.id
        );
        let label_chars = action.label.chars().count();
        ensure!(
            (1..=MAX_LABEL_CHARS).contains(&label_chars),
            "Action {:?} needs a label of 1-{MAX_LABEL_CHARS} characters",
            action.id
        );
        ensure!(
            !action.command.is_empty(),
            "Action {:?} has an empty command",
            action.id
        );
        actions.push(action);
    }
    actions.retain(|action| guix_system || !action.guix_system_only);
    Ok(actions)
}

/// Actions from `own` (hearth's guix.json), else the `guix` object of
/// `defaults`, a desktop-wide defaults file.
pub fn actions_from_texts(
    own: Option<&str>,
    defaults: Option<&str>,
    guix_system: bool,
) -> Result<Vec<Action>> {
    if let Some(text) = own {
        let value: Value = serde_json::from_str(text).context("guix.json is not valid JSON")?;
        return parse_actions(&value, guix_system);
    }
    if let Some(text) = defaults {
        let value: Value = serde_json::from_str(text).context("Defaults file is not valid JSON")?;
        return match value.get("guix") {
            Some(guix) => parse_actions(guix, guix_system),
            None => Ok(Vec::new()),
        };
    }
    Ok(Vec::new())
}

fn nonempty(env: Env, name: &str) -> Option<String> {
    env(name).filter(|value| !value.is_empty())
}

/// Read after `HEARTH_DEFAULTS_FILE` so a desktop that still exports it keeps
/// its actions.
const LEGACY_DEFAULTS_ENV: &str = "BURL_DEFAULTS_FILE";

pub fn config_file(env: Env) -> Result<PathBuf> {
    let base = match nonempty(env, "XDG_CONFIG_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => {
            PathBuf::from(nonempty(env, "HOME").context("Neither XDG_CONFIG_HOME nor HOME is set")?)
                .join(".config")
        }
    };
    Ok(base.join("hearth/guix.json"))
}

pub fn state_dir(env: Env) -> Result<PathBuf> {
    let base = match nonempty(env, "XDG_STATE_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => {
            PathBuf::from(nonempty(env, "HOME").context("Neither XDG_STATE_HOME nor HOME is set")?)
                .join(".local/state")
        }
    };
    Ok(base.join("hearth/guix"))
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Cannot read {}", path.display())),
    }
}

/// The configured actions and the config path to name when there are none.
pub fn load_actions(env: Env, guix_system: bool) -> Result<(Vec<Action>, PathBuf)> {
    let file = config_file(env)?;
    let own = read_optional(&file)?;
    let defaults_file =
        nonempty(env, "HEARTH_DEFAULTS_FILE").or_else(|| nonempty(env, LEGACY_DEFAULTS_ENV));
    let defaults = match (&own, defaults_file) {
        (None, Some(path)) => read_optional(Path::new(&path))?,
        _ => None,
    };
    let actions = actions_from_texts(own.as_deref(), defaults.as_deref(), guix_system)?;
    Ok((actions, file))
}

fn is_word(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_'
}

/// Expands a leading `~` and `$VAR`/`${VAR}`; unset variables become "".
pub fn expand_arg(arg: &str, env: Env) -> String {
    let home_expanded = match arg.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            format!("{}{rest}", env("HOME").unwrap_or_default())
        }
        _ => arg.to_string(),
    };
    let chars: Vec<char> = home_expanded.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '$' {
            let braced = chars.get(index + 1) == Some(&'{');
            let start = index + if braced { 2 } else { 1 };
            let end = start
                + chars[start.min(chars.len())..]
                    .iter()
                    .take_while(|character| is_word(**character))
                    .count();
            let closed = !braced || chars.get(end) == Some(&'}');
            if end > start && closed {
                let name: String = chars[start..end].iter().collect();
                out.push_str(&env(&name).unwrap_or_default());
                index = end + usize::from(braced);
                continue;
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

pub fn phase_of(line: &str) -> &'static str {
    if line.contains("Computing Guix derivation") {
        "computing derivation"
    } else if line.contains("Updating channel") {
        "updating channels"
    } else if line.contains("building /gnu/store") {
        "building"
    } else if line.starts_with("downloading ") || line.contains(" downloading ") {
        "downloading"
    } else if line.contains("grafting") {
        "grafting"
    } else {
        ""
    }
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '\u{1b}' {
            out.push(character);
        } else if chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        }
    }
    out
}

fn clean_line(raw: &str) -> String {
    let raw = raw.trim_end_matches('\r');
    let shown = raw.rsplit('\r').next().unwrap_or(raw);
    strip_ansi(shown).chars().take(LINE_CHARS).collect()
}

/// Every non-blank line as the terminal would finally show it.
pub fn clean_lines(bytes: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(bytes)
        .split('\n')
        .map(clean_line)
        .filter(|line| !line.trim().is_empty())
        .collect()
}

pub fn tail_lines(bytes: &[u8], count: usize) -> Vec<String> {
    let mut lines = clean_lines(bytes);
    let skip = lines.len().saturating_sub(count);
    lines.split_off(skip)
}

/// The phase of the newest line that names one.
pub fn phase_of_lines(lines: &[String]) -> &'static str {
    lines
        .iter()
        .rev()
        .map(|line| phase_of(line))
        .find(|phase| !phase.is_empty())
        .unwrap_or("")
}

/// The last `LOG_TAIL_BYTES` of the log, starting on a line boundary.
pub fn read_log_tail(path: &Path) -> Vec<u8> {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = File::open(path)?;
        let start = file.metadata()?.len().saturating_sub(LOG_TAIL_BYTES);
        file.seek(SeekFrom::Start(start))?;
        let mut buffer = Vec::new();
        file.take(LOG_TAIL_BYTES).read_to_end(&mut buffer)?;
        if start > 0 {
            buffer = match buffer.iter().position(|byte| *byte == b'\n') {
                Some(newline) => buffer.split_off(newline + 1),
                None => Vec::new(),
            };
        }
        Ok(buffer)
    };
    read().unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub id: String,
    pub label: String,
    pub runner_pid: i32,
    pub child_pid: Option<i32>,
    pub started_ms: u64,
    pub finished_ms: Option<u64>,
    pub exit: Option<i32>,
    pub cancelled: bool,
}

pub fn status_file(dir: &Path) -> PathBuf {
    dir.join("status.json")
}

pub fn log_file(dir: &Path) -> PathBuf {
    dir.join("log")
}

pub fn cancel_marker(dir: &Path) -> PathBuf {
    dir.join("cancel")
}

pub fn read_status(dir: &Path) -> Option<Status> {
    serde_json::from_str(&fs::read_to_string(status_file(dir)).ok()?).ok()
}

pub fn write_status(dir: &Path, status: &Status) -> Result<()> {
    fs::create_dir_all(dir)?;
    let temporary = dir.join(format!(".status.json.{}", std::process::id()));
    fs::write(&temporary, serde_json::to_vec(status)?)?;
    fs::rename(&temporary, status_file(dir))?;
    Ok(())
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    pid > 0 && unsafe { libc::kill(pid, 0) } == 0
}

/// Whether `status` describes an action that is still running.
pub fn is_running(status: &Status, alive: bool) -> bool {
    status.exit.is_none() && alive
}

/// The `running` and `last` fields of a state message. A runner that died
/// without recording an exit is reported as interrupted.
pub fn derive(status: Option<&Status>, alive: bool, now: u64) -> (Value, Value) {
    let Some(status) = status else {
        return (Value::Null, Value::Null);
    };
    if is_running(status, alive) {
        let elapsed = now.saturating_sub(status.started_ms) / 1000;
        return (
            json!({"id": status.id, "label": status.label, "elapsed_s": elapsed}),
            Value::Null,
        );
    }
    let last = json!({
        "id": status.id,
        "label": status.label,
        "exit": status.exit.unwrap_or(-1),
        "cancelled": status.cancelled,
        "finished_ms": status.finished_ms.unwrap_or(status.started_ms),
    });
    (Value::Null, last)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(name: &str) -> Option<String> {
        match name {
            "HOME" => Some("/home/u".into()),
            "NAME" => Some("guix".into()),
            _ => None,
        }
    }

    fn status(exit: Option<i32>) -> Status {
        Status {
            id: "pull".into(),
            label: "Pull".into(),
            runner_pid: 10,
            child_pid: Some(11),
            started_ms: 5_000,
            finished_ms: exit.map(|_| 9_000),
            exit,
            cancelled: false,
        }
    }

    #[test]
    fn expands_home_and_variables() {
        assert_eq!(expand_arg("~/src", &env), "/home/u/src");
        assert_eq!(expand_arg("~", &env), "/home/u");
        assert_eq!(expand_arg("~other/x", &env), "~other/x");
        assert_eq!(expand_arg("$NAME-${NAME}x", &env), "guix-guixx");
        assert_eq!(expand_arg("a$MISSING/b", &env), "a/b");
        assert_eq!(expand_arg("${NAME", &env), "${NAME");
        assert_eq!(expand_arg("cost $ 5 $", &env), "cost $ 5 $");
        assert_eq!(expand_arg("é$NAME", &env), "éguix");
    }

    #[test]
    fn parses_and_validates_actions() {
        let ok = json!({"actions": [
            {"id": "pull", "label": "Pull", "command": ["guix", "pull"]},
            {"id": "home-2", "label": "Home", "command": ["x"], "confirm": true,
             "guixSystemOnly": true}]});
        let actions = parse_actions(&ok, true).unwrap_or_default();
        assert_eq!(actions.len(), 2);
        assert!(actions[1].confirm && actions[1].guix_system_only);
        assert_eq!(parse_actions(&ok, false).unwrap_or_default().len(), 1);
        assert!(
            parse_actions(&json!({}), true)
                .unwrap_or_default()
                .is_empty()
        );

        let bad = |action: Value| parse_actions(&json!({"actions": [action]}), true).is_err();
        assert!(bad(json!({"id": "Up", "label": "L", "command": ["x"]})));
        assert!(bad(json!({"id": "", "label": "L", "command": ["x"]})));
        assert!(bad(json!({"id": "a", "label": "", "command": ["x"]})));
        assert!(bad(
            json!({"id": "a", "label": "x".repeat(41), "command": ["x"]})
        ));
        assert!(bad(json!({"id": "a", "label": "L", "command": []})));
        assert!(bad(json!({"id": "a", "label": "L", "command": [1]})));
        assert!(bad(
            json!({"id": "a".repeat(33), "label": "L", "command": ["x"]})
        ));

        let duplicate = json!({"actions": [
            {"id": "a", "label": "L", "command": ["x"]},
            {"id": "a", "label": "M", "command": ["x"]}]});
        assert!(parse_actions(&duplicate, true).is_err());
        let many: Vec<Value> = (0..9)
            .map(|n| json!({"id": format!("a{n}"), "label": "L", "command": ["x"]}))
            .collect();
        assert!(parse_actions(&json!({"actions": many}), true).is_err());
    }

    #[test]
    fn defaults_file_is_found_by_either_environment_name() {
        let root =
            std::env::temp_dir().join(format!("hearth-guix-defaults-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create root");
        let write = |name: &str, id: &str| {
            let path = root.join(name);
            fs::write(
                &path,
                format!(
                    r#"{{"guix":{{"actions":[{{"id":"{id}","label":"L","command":["x"]}}]}}}}"#
                ),
            )
            .expect("write defaults");
            path.display().to_string()
        };
        let (new, legacy) = (write("new.json", "new"), write("legacy.json", "legacy"));
        let home = root.display().to_string();
        let load = |new: Option<&str>, legacy: Option<&str>| {
            let (new, legacy, home) = (
                new.map(String::from),
                legacy.map(String::from),
                home.clone(),
            );
            let env = move |name: &str| match name {
                "HOME" => Some(home.clone()),
                "HEARTH_DEFAULTS_FILE" => new.clone(),
                "BURL_DEFAULTS_FILE" => legacy.clone(),
                _ => None,
            };
            load_actions(&env, true).map(|(actions, _)| actions)
        };
        assert_eq!(load(Some(&new), Some(&legacy)).expect("both")[0].id, "new");
        assert_eq!(load(None, Some(&legacy)).expect("legacy")[0].id, "legacy");
        assert!(load(None, None).expect("neither").is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn falls_back_to_the_defaults_file() {
        let own = r#"{"actions":[{"id":"a","label":"A","command":["x"]}]}"#;
        let defaults = r#"{"other":1,"guix":{"actions":[{"id":"b","label":"B","command":["y"]}]}}"#;
        let from_own = actions_from_texts(Some(own), Some(defaults), true).unwrap_or_default();
        assert_eq!(from_own[0].id, "a");
        let from_defaults = actions_from_texts(None, Some(defaults), true).unwrap_or_default();
        assert_eq!(from_defaults[0].id, "b");
        assert!(
            actions_from_texts(None, Some("{}"), true)
                .unwrap_or_default()
                .is_empty()
        );
        assert!(
            actions_from_texts(None, None, true)
                .unwrap_or_default()
                .is_empty()
        );
        assert!(actions_from_texts(Some("nope"), None, true).is_err());
    }

    #[test]
    fn tails_handle_carriage_returns_and_ansi() {
        let log = b"first\nprogress 10%\rprogress 100%\n\x1b[1;32mgreen\x1b[0m\r\n\n\x1b[Kdone";
        assert_eq!(
            tail_lines(log, 14),
            vec!["first", "progress 100%", "green", "done"]
        );
        assert_eq!(tail_lines(log, 2), vec!["green", "done"]);
        assert_eq!(tail_lines(&[b'a'; 400], 1)[0].chars().count(), LINE_CHARS);
        assert!(tail_lines(b"", 14).is_empty());
    }

    #[test]
    fn finds_phases() {
        assert_eq!(
            phase_of("Computing Guix derivation for 'x86_64'"),
            "computing derivation"
        );
        assert_eq!(phase_of("Updating channel 'guix'"), "updating channels");
        assert_eq!(phase_of("building /gnu/store/abc.drv..."), "building");
        assert_eq!(phase_of("downloading https://x"), "downloading");
        assert_eq!(phase_of("  Substitute downloading y"), "downloading");
        assert_eq!(phase_of("grafting '/gnu/store/x'"), "grafting");
        assert_eq!(phase_of("hello"), "");
        let lines: Vec<String> = [
            "Updating channel",
            "hello",
            "building /gnu/store/x",
            "noise",
        ]
        .iter()
        .map(|line| line.to_string())
        .collect();
        assert_eq!(phase_of_lines(&lines), "building");
        assert_eq!(phase_of_lines(&[]), "");
    }

    #[test]
    fn derives_running_and_last() {
        let (running, last) = derive(Some(&status(None)), true, 8_500);
        assert_eq!(running["elapsed_s"], 3);
        assert!(last.is_null());

        let (running, last) = derive(Some(&status(None)), false, 8_500);
        assert!(running.is_null());
        assert_eq!(last["exit"], -1);
        assert_eq!(last["finished_ms"], 5_000);

        let (running, last) = derive(Some(&status(Some(2))), true, 9_999);
        assert!(running.is_null());
        assert_eq!(last["exit"], 2);
        assert_eq!(last["finished_ms"], 9_000);

        let (running, last) = derive(None, false, 0);
        assert!(running.is_null() && last.is_null());
    }

    #[test]
    fn reads_and_writes_status_atomically() {
        let dir = std::env::temp_dir().join(format!("hearth-guix-test-{}", std::process::id()));
        let written = status(Some(0));
        assert!(write_status(&dir, &written).is_ok());
        assert_eq!(read_status(&dir), Some(written));
        let _ = fs::remove_dir_all(&dir);
    }
}
