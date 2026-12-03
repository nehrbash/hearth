use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet, hash_map::DefaultHasher},
    env, fs,
    hash::{Hash, Hasher},
    io::Read,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub const MAX_REQUEST: usize = 16 * 1024;
pub const MAX_RESPONSE: usize = 1024 * 1024;
const MAX_DESKTOP_FILE: usize = 256 * 1024;
const MAX_ENTRIES: usize = 4096;
const MAX_RESULTS: usize = 250;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct DesktopApp {
    pub id: String,
    pub token: String,
    pub name: String,
    pub generic_name: Option<String>,
    pub comment: Option<String>,
    pub categories: Vec<String>,
    pub keywords: Vec<String>,
    pub icon: Option<String>,
    pub desktop_file: PathBuf,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Window {
    pub instance: String,
    pub address: String,
    pub pid: u32,
    pub title: String,
    pub class: String,
    pub initial_class: String,
    pub workspace: String,
    pub focused: bool,
}

#[derive(Serialize)]
pub struct AppResult {
    pub apps: Vec<DesktopApp>,
    pub truncated: bool,
}

#[derive(Serialize)]
pub struct WindowResult {
    pub instance: String,
    pub windows: Vec<Window>,
    pub truncated: bool,
}

pub fn apps() -> Result<Vec<DesktopApp>> {
    let roots = data_roots()?;
    let mut chosen = HashSet::new();
    let mut result = Vec::new();
    for root in roots {
        let applications = root.join("applications");
        let mut files = Vec::new();
        collect_desktop_files(&applications, &mut files, 0)?;
        files.sort();
        for path in files {
            let Some(id) = desktop_id(&applications, &path) else {
                continue;
            };
            if !chosen.insert(id.clone()) {
                continue;
            }
            let source = match desktop_source(&path) {
                Ok(bytes) => bytes,
                Err(_) => continue,
            };
            let Ok(fields) = parse_desktop_entry(&source) else {
                continue;
            };
            if fields.get("Type").map(String::as_str) != Some("Application")
                || is_true(fields.get("Hidden"))
                || is_true(fields.get("NoDisplay"))
                || !try_exec_available(fields.get("TryExec"))
                || !show_in_desktop(
                    &fields,
                    &env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
                )
            {
                continue;
            }
            let Some(name) = localized_value(&fields, "Name") else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            let absolute = fs::canonicalize(&path).unwrap_or(path);
            let mut hasher = DefaultHasher::new();
            id.hash(&mut hasher);
            absolute.hash(&mut hasher);
            source.hash(&mut hasher);
            let token = format!("{:016x}", hasher.finish());
            result.push(DesktopApp {
                id,
                token,
                name,
                generic_name: localized_value(&fields, "GenericName"),
                comment: localized_value(&fields, "Comment"),
                categories: list_value(fields.get("Categories")),
                keywords: localized_list_value(&fields, "Keywords"),
                icon: fields.get("Icon").cloned(),
                desktop_file: absolute,
            });
            ensure!(
                result.len() <= MAX_ENTRIES,
                "Desktop inventory exceeds limit"
            );
        }
    }
    result.sort_by_cached_key(|app| (app.name.to_lowercase(), app.id.clone()));
    Ok(result)
}

pub fn search_apps(inventory: &[DesktopApp], query: &str) -> Result<AppResult> {
    ensure!(query.len() <= 4096, "Search query exceeds 4 KiB");
    let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut ranked: Vec<(i64, &DesktopApp)> = inventory
        .iter()
        .filter_map(|app| {
            if terms.is_empty() {
                return Some((0, app));
            }
            let name = app.name.to_lowercase();
            let generic = app.generic_name.as_deref().unwrap_or("").to_lowercase();
            let comment = app.comment.as_deref().unwrap_or("").to_lowercase();
            let categories = app.categories.join(" ").to_lowercase();
            let keywords = app.keywords.join(" ").to_lowercase();
            let mut score = 0;
            for term in &terms {
                let field_score = if name == *term {
                    100
                } else if name.starts_with(term) {
                    80
                } else if name.contains(term) {
                    60
                } else if generic.contains(term) {
                    35
                } else if categories.contains(term) || keywords.contains(term) {
                    30
                } else if comment.contains(term) {
                    20
                } else {
                    return None;
                };
                score += field_score;
            }
            Some((score, app))
        })
        .collect();
    ranked.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    let truncated = ranked.len() > MAX_RESULTS;
    ranked.truncate(MAX_RESULTS);
    Ok(AppResult {
        apps: ranked.into_iter().map(|(_, app)| app.clone()).collect(),
        truncated,
    })
}

pub fn launch_app(id: &str, token: &str) -> Result<()> {
    ensure!(
        !id.is_empty() && id.len() <= 512,
        "Invalid desktop entry ID"
    );
    ensure!(
        !token.is_empty() && token.len() <= 64,
        "Invalid desktop entry token"
    );
    let app = apps()?
        .into_iter()
        .find(|app| app.id == id && app.token == token)
        .context("Desktop entry changed or is no longer available")?;
    let path = app
        .desktop_file
        .to_str()
        .context("Desktop file path is not UTF-8")?;
    let mut child = Command::new("gio")
        .args(["launch", path])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Cannot start application launcher")?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "Application launcher rejected this entry");
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("Launch outcome unknown; check applications before retrying");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

pub fn windows() -> Result<WindowResult> {
    let instance = current_instance()?;
    let args = ["-i", &instance.signature, "-j", "clients"];
    let output = run_bounded("hyprctl", &args, Duration::from_millis(800), MAX_RESPONSE)?;
    #[derive(serde::Deserialize)]
    struct RawWindow {
        address: String,
        pid: u32,
        title: String,
        class: String,
        #[serde(rename = "initialClass", default)]
        initial_class: String,
        workspace: RawWorkspace,
        #[serde(rename = "focusHistoryID", default)]
        focus_history_id: i64,
    }
    #[derive(serde::Deserialize)]
    struct RawWorkspace {
        name: String,
    }
    let raw: Vec<RawWindow> = serde_json::from_slice(&output)?;
    ensure!(raw.len() <= 512, "Window inventory exceeds limit");
    let focused = raw
        .iter()
        .min_by_key(|window| window.focus_history_id)
        .map(|w| w.address.clone());
    let mut windows = Vec::new();
    for window in raw {
        let address = normalize_address(&window.address)?;
        if window.pid == 0 || window.title.len() > 4096 || window.class.len() > 1024 {
            continue;
        }
        windows.push(Window {
            instance: instance.signature.clone(),
            focused: focused.as_deref() == Some(window.address.as_str()),
            address,
            pid: window.pid,
            title: window.title,
            class: window.class,
            initial_class: window.initial_class,
            workspace: window.workspace.name,
        });
    }
    Ok(WindowResult {
        instance: instance.signature,
        windows,
        truncated: false,
    })
}

pub fn focus_window(instance: &str, address: &str, pid: u32) -> Result<()> {
    ensure!(pid != 0, "Invalid window process ID");
    ensure!(instance.len() <= 256, "Invalid compositor instance");
    let current = current_instance()?;
    ensure!(current.signature == instance, "Compositor instance changed");
    let address = normalize_address(address)?;
    let args = ["-i", &current.signature, "-j", "clients"];
    let output = run_bounded("hyprctl", &args, Duration::from_millis(800), MAX_RESPONSE)?;
    #[derive(serde::Deserialize)]
    struct LiveWindow {
        address: String,
        pid: u32,
    }
    let live: Vec<LiveWindow> = serde_json::from_slice(&output)?;
    ensure!(
        live.iter().any(|window| {
            normalize_address(&window.address).ok().as_deref() == Some(address.as_str())
                && window.pid == pid
        }),
        "Window is no longer available"
    );
    let dispatch = format!("address:{address}");
    let args = [
        "-i",
        &current.signature,
        "dispatch",
        "focuswindow",
        &dispatch,
    ];
    let result = run_bounded("hyprctl", &args, Duration::from_millis(800), 64 * 1024)?;
    let result = String::from_utf8_lossy(&result);
    ensure!(
        result.trim().is_empty() || result.trim().eq_ignore_ascii_case("ok"),
        "Compositor rejected window focus"
    );
    Ok(())
}

fn current_instance() -> Result<hearth::workspaces::Instance> {
    let runtime = env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is missing")?;
    let display = env::var("WAYLAND_DISPLAY").context("WAYLAND_DISPLAY is missing")?;
    let instances = run_bounded(
        "hyprctl",
        &["instances", "-j"],
        Duration::from_millis(800),
        MAX_RESPONSE,
    )?;
    hearth::workspaces::Instance::from_instances_json(
        Path::new(&runtime),
        &display,
        None,
        &instances,
    )
}

fn normalize_address(value: &str) -> Result<String> {
    let digits = value.strip_prefix("0x").unwrap_or(value);
    ensure!(
        !digits.is_empty()
            && digits.len() <= 16
            && digits.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Invalid compositor window address"
    );
    Ok(format!("0x{}", digits.to_ascii_lowercase()))
}

fn run_bounded(
    program: &str,
    args: &[&str],
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    use std::{io::Read, os::fd::AsRawFd};
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Start {program}"))?;
    let result = (|| -> Result<Vec<u8>> {
        let mut stdout = child.stdout.take().context("Missing command output")?;
        let fd = stdout.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        ensure!(
            flags >= 0 && unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0,
            "Cannot configure command output"
        );
        let deadline = Instant::now() + timeout;
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            match stdout.read(&mut buffer) {
                Ok(0) => {
                    if let Some(status) = child.try_wait()? {
                        ensure!(status.success(), "{program} command failed");
                        return Ok(bytes);
                    }
                }
                Ok(count) => {
                    ensure!(
                        bytes.len() + count <= max_bytes,
                        "{program} output exceeds limit"
                    );
                    bytes.extend_from_slice(&buffer[..count]);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error.into()),
            }
            ensure!(
                Instant::now() < deadline,
                "{program} command deadline exceeded"
            );
            let mut poll = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut poll, 1, 10) };
            ensure!(ready >= 0, "Cannot wait for {program} output");
        }
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

fn desktop_source(path: &Path) -> Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_DESKTOP_FILE as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_DESKTOP_FILE,
        "Desktop entry exceeds limit"
    );
    Ok(bytes)
}

fn show_in_desktop(fields: &HashMap<String, String>, current: &str) -> bool {
    let only = list_value(fields.get("OnlyShowIn"));
    let excluded = list_value(fields.get("NotShowIn"));
    for desktop in current.split(':').filter(|value| !value.is_empty()) {
        if only.iter().any(|name| name == desktop) {
            return true;
        }
        if excluded.iter().any(|name| name == desktop) {
            return false;
        }
    }
    !fields.contains_key("OnlyShowIn")
}

fn data_roots() -> Result<Vec<PathBuf>> {
    let home = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .context("Neither XDG_DATA_HOME nor HOME is set")?;
    let system = env::var_os("XDG_DATA_DIRS")
        .map(|value| {
            env::split_paths(&value)
                .filter(|path| path.is_absolute())
                .collect::<Vec<_>>()
        })
        .filter(|paths| !paths.is_empty())
        .unwrap_or_else(|| {
            vec![
                PathBuf::from("/usr/local/share"),
                PathBuf::from("/usr/share"),
            ]
        });
    Ok(std::iter::once(home).chain(system).collect())
}

fn collect_desktop_files(directory: &Path, output: &mut Vec<PathBuf>, depth: usize) -> Result<()> {
    ensure!(depth <= 64, "Desktop entry directory tree is too deep");
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_dir() || file_type.is_symlink() && entry.path().is_dir() {
            collect_desktop_files(&entry.path(), output, depth + 1)?;
        } else if (file_type.is_file() || file_type.is_symlink() && entry.path().is_file())
            && entry.path().extension().is_some_and(|ext| ext == "desktop")
        {
            output.push(entry.path());
            ensure!(
                output.len() <= MAX_ENTRIES * 4,
                "Desktop file scan exceeds limit"
            );
        }
    }
    Ok(())
}

fn desktop_id(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let components = relative.components();
    let mut id = String::new();
    for component in components {
        if !id.is_empty() {
            id.push('-');
        }
        id.push_str(component.as_os_str().to_str()?);
    }
    id.strip_suffix(".desktop").map(str::to_owned)
}

fn parse_desktop_entry(bytes: &[u8]) -> Result<HashMap<String, String>> {
    let text = std::str::from_utf8(bytes).context("Desktop entry is not UTF-8")?;
    let mut in_group = false;
    let mut values = HashMap::new();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_group = line == "[Desktop Entry]";
            continue;
        }
        if !in_group {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            values.insert(key.to_owned(), unescape(value)?);
        }
    }
    ensure!(
        in_group || text.contains("[Desktop Entry]"),
        "Missing Desktop Entry group"
    );
    Ok(values)
}

fn unescape(value: &str) -> Result<String> {
    let mut result = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            result.push(ch);
            continue;
        }
        match chars.next() {
            Some('s') => result.push(' '),
            Some('n') => result.push('\n'),
            Some('t') => result.push('\t'),
            Some('r') => result.push('\r'),
            Some('\\') => result.push('\\'),
            Some(';') => result.push_str("\\;"),
            _ => anyhow::bail!("Invalid desktop entry escape"),
        }
    }
    Ok(result)
}

fn is_true(value: Option<&String>) -> bool {
    value.is_some_and(|value| value.eq_ignore_ascii_case("true"))
}

fn try_exec_available(value: Option<&String>) -> bool {
    let Some(value) = value else {
        return true;
    };
    if value.is_empty() {
        return false;
    }
    let path = Path::new(value);
    if path.is_absolute() {
        return executable(path);
    }
    if path.components().count() > 1 {
        return false;
    }
    env::var_os("PATH").is_some_and(|paths| {
        env::split_paths(&paths).any(|directory| executable(&directory.join(value)))
    })
}

fn executable(path: &Path) -> bool {
    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

fn localized_value(values: &HashMap<String, String>, key: &str) -> Option<String> {
    let lang = env::var("LC_ALL")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            env::var("LC_MESSAGES")
                .ok()
                .filter(|value| !value.is_empty())
        })
        .or_else(|| env::var("LANG").ok());
    let mut variants = Vec::new();
    if let Some(lang) = lang {
        let (base, modifier) = lang
            .split_once('@')
            .map_or((lang.as_str(), None), |(base, modifier)| {
                (base, Some(modifier))
            });
        let base = base.split('.').next().unwrap_or(base);
        let language = base.split('_').next().unwrap_or(base);
        if let Some(modifier) = modifier {
            variants.push(format!("{base}@{modifier}"));
        }
        variants.push(base.to_owned());
        if let Some(modifier) = modifier {
            variants.push(format!("{language}@{modifier}"));
        }
        variants.push(language.to_owned());
    }
    variants.dedup();
    variants
        .into_iter()
        .find_map(|locale| values.get(&format!("{key}[{locale}]")).cloned())
        .or_else(|| values.get(key).cloned())
}

fn localized_list_value(values: &HashMap<String, String>, key: &str) -> Vec<String> {
    localized_value(values, key).map_or_else(Vec::new, |value| list_string(&value))
}

fn list_value(value: Option<&String>) -> Vec<String> {
    value.map_or_else(Vec::new, |value| list_string(value))
}

fn list_string(value: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut part = String::new();
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\\' && characters.peek() == Some(&';') {
            characters.next();
            part.push(';');
        } else if character == ';' {
            if !part.is_empty() {
                values.push(std::mem::take(&mut part));
            }
        } else {
            part.push(character);
        }
    }
    if !part.is_empty() {
        values.push(part);
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_ids_flatten_nested_paths_and_validate_addresses() -> Result<()> {
        assert_eq!(
            desktop_id(Path::new("/apps"), Path::new("/apps/org/demo.desktop")).as_deref(),
            Some("org-demo")
        );
        assert_eq!(normalize_address("0xAbC")?, "0xabc");
        assert!(normalize_address("address:0xabc").is_err());
        Ok(())
    }

    #[test]
    fn parses_only_desktop_entry_and_unescapes_values() -> Result<()> {
        let parsed = parse_desktop_entry(b"[Other]\nName=ignored\n[Desktop Entry]\nName=Hello\\sWorld\nName[fr]=Bonjour\nCategories=Office;Utility;\n")?;
        assert_eq!(parsed.get("Name").map(String::as_str), Some("Hello World"));
        assert_eq!(
            list_value(parsed.get("Categories")),
            vec!["Office".to_owned(), "Utility".to_owned()]
        );
        Ok(())
    }
}
