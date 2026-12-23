use anyhow::{Context, Result, ensure};
use hearth::hypr_dispatch::Dispatch;
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet, hash_map::DefaultHasher},
    env, fs,
    hash::{Hash, Hasher},
    io::Read,
    os::unix::{
        fs::{OpenOptionsExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub const MAX_REQUEST: usize = 16 * 1024;
pub const MAX_RESPONSE: usize = 1024 * 1024;
const MAX_DESKTOP_FILE: usize = 256 * 1024;
const MAX_ENTRIES: usize = 4096;
const MAX_RESULTS: usize = 250;
const MAX_HISTORY_ENTRIES: usize = 4096;
const MAX_HISTORY_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct DesktopApp {
    pub id: String,
    pub token: String,
    pub name: String,
    pub generic_name: Option<String>,
    pub comment: Option<String>,
    pub categories: Vec<String>,
    pub keywords: Vec<String>,
    pub exec_string: Option<String>,
    pub terminal: bool,
    #[serde(skip_serializing)]
    frequency: u32,
    pub icon: Option<String>,
    #[serde(skip_serializing)]
    startup_wm_class: Option<String>,
    pub icon_data: Option<hearth::icons::Icon>,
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
    pub icon_data: Option<hearth::icons::Icon>,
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
    let frequencies = usage_history().unwrap_or_default();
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
            let frequency = frequencies.get(&id).copied().unwrap_or_default();
            result.push(DesktopApp {
                id,
                token,
                name,
                generic_name: localized_value(&fields, "GenericName"),
                comment: localized_value(&fields, "Comment"),
                categories: list_value(fields.get("Categories")),
                keywords: localized_list_value(&fields, "Keywords"),
                exec_string: fields.get("Exec").cloned(),
                terminal: is_true(fields.get("Terminal")),
                frequency,
                icon: fields.get("Icon").cloned(),
                startup_wm_class: fields.get("StartupWMClass").cloned(),
                icon_data: None,
                desktop_file: absolute,
            });
            ensure!(
                result.len() <= MAX_ENTRIES,
                "Desktop inventory exceeds limit"
            );
        }
    }
    result.sort_by(|left, right| {
        right
            .frequency
            .cmp(&left.frequency)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.id.cmp(&right.id))
    });
    Ok(result)
}

pub fn search_apps(inventory: &[DesktopApp], query: &str) -> Result<AppResult> {
    ensure!(query.len() <= 4096, "Search query exceeds 4 KiB");
    let (query, fields, terminal_only) = search_mode(query);
    let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut ranked: Vec<(i64, &DesktopApp)> = inventory
        .iter()
        .filter_map(|app| {
            if terminal_only && !app.terminal {
                return None;
            }
            if terms.is_empty() {
                return Some((0, app));
            }
            score_app(app, &terms, fields).map(|score| (score, app))
        })
        .collect();
    ranked.sort_by(|(left_score, left), (right_score, right)| {
        right_score
            .cmp(left_score)
            .then_with(|| right.frequency.cmp(&left.frequency))
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.id.cmp(&right.id))
    });
    let truncated = ranked.len() > MAX_RESULTS;
    ranked.truncate(MAX_RESULTS);
    let apps = ranked
        .into_iter()
        .map(|(_, app)| app.clone())
        .collect::<Vec<_>>();
    Ok(AppResult { apps, truncated })
}

fn search_mode(query: &str) -> (&str, &'static [(&'static str, i64)], bool) {
    const DEFAULT: &[(&str, i64)] = &[
        ("name", 60),
        ("generic", 12),
        ("keywords", 10),
        ("categories", 8),
        ("comment", 5),
        ("id", 5),
    ];
    const NAME: &[(&str, i64)] = &[("name", 100)];
    const ID: &[(&str, i64)] = &[("id", 90), ("name", 10)];
    const CATEGORIES: &[(&str, i64)] = &[("categories", 90), ("name", 10)];
    const COMMENT: &[(&str, i64)] = &[("comment", 90), ("name", 10)];
    const EXEC: &[(&str, i64)] = &[("exec", 90), ("name", 10)];
    const STARTUP: &[(&str, i64)] = &[("startup_class", 90), ("name", 10)];
    const GENERIC: &[(&str, i64)] = &[("generic", 90), ("name", 10)];
    const KEYWORDS: &[(&str, i64)] = &[("keywords", 90), ("name", 10)];
    for (prefix, fields, terminal_only) in [
        ("@i ", ID, false),
        ("@c ", CATEGORIES, false),
        ("@d ", COMMENT, false),
        ("@e ", EXEC, false),
        ("@w ", STARTUP, false),
        ("@g ", GENERIC, false),
        ("@k ", KEYWORDS, false),
        ("@t ", NAME, true),
    ] {
        if let Some(query) = query.strip_prefix(prefix) {
            return (query, fields, terminal_only);
        }
    }
    (query, DEFAULT, false)
}

fn score_app(app: &DesktopApp, terms: &[String], fields: &[(&str, i64)]) -> Option<i64> {
    let name = app.name.to_lowercase();
    let generic = app.generic_name.as_deref().unwrap_or("").to_lowercase();
    let comment = app.comment.as_deref().unwrap_or("").to_lowercase();
    let categories = app.categories.join(" ").to_lowercase();
    let keywords = app.keywords.join(" ").to_lowercase();
    let id = app.id.to_lowercase().replace(['-', '_'], " ");
    let exec = app.exec_string.as_deref().unwrap_or("").to_lowercase();
    let startup_class = app.startup_wm_class.as_deref().unwrap_or("").to_lowercase();
    let mut score = 0;
    for term in terms {
        let mut term_score = 0;
        for (field, weight) in fields {
            let value = match *field {
                "name" => &name,
                "id" => &id,
                "generic" => &generic,
                "keywords" => &keywords,
                "categories" => &categories,
                "comment" => &comment,
                "exec" => &exec,
                "startup_class" => &startup_class,
                _ => continue,
            };
            if let Some(field_score) = fuzzy_score(term, value) {
                term_score += field_score * weight / 100;
            }
        }
        if term_score <= 0 {
            return None;
        }
        score += term_score;
    }
    Some(score)
}

fn fuzzy_score(query: &str, candidate: &str) -> Option<i64> {
    subsequence_score(query, candidate).or_else(|| {
        let query: Vec<_> = query.chars().take(49).collect();
        if !(3..=48).contains(&query.len()) {
            return None;
        }
        candidate
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| single_edit(&query, &word.chars().take(50).collect::<Vec<_>>()))
            .then_some(250)
    })
}

fn single_edit(left: &[char], right: &[char]) -> bool {
    if left.len().abs_diff(right.len()) > 1 {
        return false;
    }
    let mut index = 0;
    while index < left.len().min(right.len()) && left[index] == right[index] {
        index += 1;
    }
    if index == left.len().min(right.len()) {
        return true;
    }
    match left.len().cmp(&right.len()) {
        std::cmp::Ordering::Less => left[index..] == right[index + 1..],
        std::cmp::Ordering::Greater => left[index + 1..] == right[index..],
        std::cmp::Ordering::Equal => {
            left[index + 1..] == right[index + 1..]
                || (index + 1 < left.len()
                    && left[index] == right[index + 1]
                    && left[index + 1] == right[index]
                    && left[index + 2..] == right[index + 2..])
        }
    }
}

fn subsequence_score(query: &str, candidate: &str) -> Option<i64> {
    let chars: Vec<char> = candidate.chars().collect();
    let mut first = None;
    let mut previous = 0;
    let mut gaps = 0usize;
    let mut matched = 0usize;
    for query_char in query.chars() {
        let index = (previous..chars.len())
            .find(|index| chars[*index].eq_ignore_ascii_case(&query_char))?;
        if first.is_some() {
            gaps += index.saturating_sub(previous);
        } else {
            first = Some(index);
        }
        previous = index + 1;
        matched += 1;
    }
    let first = first?;
    let prefix = first == 0;
    let word_start = prefix || !chars[first - 1].is_alphanumeric();
    let contiguous = gaps == 0 && matched == query.chars().count();
    let penalty = i64::try_from(gaps).ok()?.saturating_mul(24);
    let exact = candidate.eq_ignore_ascii_case(query);
    Some(
        500 + if exact { 200 } else { 0 }
            + if contiguous { 200 } else { 0 }
            + if prefix {
                300
            } else if word_start {
                150
            } else {
                0
            }
            - penalty,
    )
}

fn small_icon(icon: hearth::icons::Icon) -> hearth::icons::Icon {
    let scale = (32.0 / icon.width.max(icon.height) as f64).min(1.0);
    let width = ((icon.width as f64 * scale).round() as u32).max(1);
    let height = ((icon.height as f64 * scale).round() as u32).max(1);
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let from =
                (((y * icon.height / height) * icon.width + x * icon.width / width) * 4) as usize;
            rgba.extend_from_slice(&icon.rgba[from..from + 4]);
        }
    }
    hearth::icons::Icon {
        width,
        height,
        rgba,
    }
}

fn state_base() -> Result<PathBuf> {
    let base = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(|home| PathBuf::from(home).join(".local/state"))
                .filter(|path| path.is_absolute())
        })
        .context("No absolute state directory is available")?;
    Ok(base)
}

fn history_directory() -> Result<PathBuf> {
    let directory = state_base()?.join("hearth");
    fs::create_dir_all(&directory)?;
    let metadata = fs::symlink_metadata(&directory)?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "Usage history directory must be a real directory"
    );
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    Ok(directory)
}

fn usage_history() -> Result<BTreeMap<String, u32>> {
    let directory = state_base()?.join("hearth");
    let directory_metadata = match fs::symlink_metadata(&directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        directory_metadata.is_dir() && !directory_metadata.file_type().is_symlink(),
        "Usage history directory must be a real directory"
    );
    ensure!(
        directory_metadata.permissions().mode() & 0o077 == 0,
        "Usage history directory permissions are not private"
    );
    let path = directory.join("app-usage.json");
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "Usage history must be a regular file");
    ensure!(
        metadata.permissions().mode() & 0o077 == 0,
        "Usage history permissions are not private"
    );
    ensure!(
        metadata.len() <= MAX_HISTORY_BYTES as u64,
        "Usage history exceeds its size limit"
    );
    let mut bytes = Vec::new();
    file.take((MAX_HISTORY_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_HISTORY_BYTES,
        "Usage history exceeds its size limit"
    );
    parse_usage_history(&bytes)
}

fn parse_usage_history(bytes: &[u8]) -> Result<BTreeMap<String, u32>> {
    ensure!(
        bytes.len() <= MAX_HISTORY_BYTES,
        "Usage history exceeds its size limit"
    );
    let history: BTreeMap<String, u32> = serde_json::from_slice(bytes)?;
    ensure!(
        history.len() <= MAX_HISTORY_ENTRIES,
        "Usage history exceeds its entry limit"
    );
    ensure!(
        history.keys().all(|id| !id.is_empty() && id.len() <= 512),
        "Usage history contains an invalid desktop ID"
    );
    Ok(history)
}

fn record_launch_frequency(id: &str) -> Result<()> {
    let mut history = usage_history()?;
    let count = history.entry(id.to_owned()).or_default();
    *count = count.saturating_add(1);
    if history.len() > MAX_HISTORY_ENTRIES
        && let Some(oldest) = history
            .iter()
            .min_by_key(|(key, count)| (**count, key.as_str()))
            .map(|(key, _)| key.clone())
    {
        history.remove(&oldest);
    }
    while serde_json::to_vec(&history)?.len() > MAX_HISTORY_BYTES {
        let Some(oldest) = history
            .iter()
            .min_by_key(|(key, count)| (**count, key.as_str()))
            .map(|(key, _)| key.clone())
        else {
            anyhow::bail!("Usage history exceeds its size limit");
        };
        history.remove(&oldest);
    }
    let bytes = serde_json::to_vec(&history)?;
    let directory = history_directory()?;
    let path = directory.join(format!("app-usage.{}.tmp", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(&path)?;
    let write_result = (|| -> Result<()> {
        use std::io::Write;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&path, directory.join("app-usage.json"))?;
        fs::File::open(&directory)?.sync_all()?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(path);
    }
    write_result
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
    let inventory = apps()?;
    let app = find_app_identity(&inventory, id, token)?;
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
            let _ = record_launch_frequency(id);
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
    let mut raw: Vec<RawWindow> = serde_json::from_slice(&output)?;
    ensure!(raw.len() <= 512, "Window inventory exceeds limit");
    // Most recently focused first; Hyprland reports never-focused windows as -1.
    raw.sort_by_key(|window| {
        if window.focus_history_id < 0 {
            i64::MAX
        } else {
            window.focus_history_id
        }
    });
    let focused = raw.first().map(|w| w.address.clone());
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
            icon_data: None,
        });
    }
    Ok(WindowResult {
        instance: instance.signature,
        windows,
        truncated: false,
    })
}

pub fn app_icon(
    inventory: &[DesktopApp],
    id: &str,
    token: &str,
) -> Result<Option<hearth::icons::Icon>> {
    ensure!(
        !id.is_empty() && id.len() <= 512,
        "Invalid desktop entry ID"
    );
    ensure!(
        !token.is_empty() && token.len() <= 64,
        "Invalid desktop entry token"
    );
    let app = find_app_identity(inventory, id, token)?;
    let Some(name) = verified_icon_name(app, token)? else {
        return Ok(None);
    };
    Ok(hearth::icons::resolve(&name, None)?.map(small_icon))
}

fn verified_icon_name(app: &DesktopApp, token: &str) -> Result<Option<String>> {
    let path = fs::canonicalize(&app.desktop_file)?;
    ensure!(path == app.desktop_file, "Desktop entry path changed");
    let source = desktop_source(&path)?;
    let mut hasher = DefaultHasher::new();
    app.id.hash(&mut hasher);
    path.hash(&mut hasher);
    source.hash(&mut hasher);
    ensure!(
        format!("{:016x}", hasher.finish()) == token,
        "Desktop entry changed"
    );
    let fields = parse_desktop_entry(&source)?;
    ensure!(
        fields.get("Type").map(String::as_str) == Some("Application")
            && !is_true(fields.get("Hidden"))
            && !is_true(fields.get("NoDisplay")),
        "Desktop entry is no longer available"
    );
    Ok(fields.get("Icon").cloned())
}

pub fn window_icon(
    inventory: &[DesktopApp],
    instance: &str,
    address: &str,
    pid: u32,
) -> Result<Option<hearth::icons::Icon>> {
    ensure!(pid != 0, "Invalid window process ID");
    let address = normalize_address(address)?;
    let current = windows()?;
    let window = find_window_identity(&current, instance, &address, pid)?;
    let matched = inventory.iter().find(|app| {
        let classes = [
            normalize_app_class(&app.id),
            app.startup_wm_class
                .as_deref()
                .map(normalize_app_class)
                .unwrap_or_default(),
        ];
        [window.class.as_str(), window.initial_class.as_str()]
            .iter()
            .any(|class| {
                !class.is_empty()
                    && classes
                        .iter()
                        .any(|value| value == &normalize_app_class(class))
            })
    });
    let app_icon = matched.and_then(|app| verified_icon_name(app, &app.token).ok().flatten());
    let candidates = app_icon
        .as_deref()
        .into_iter()
        .chain([window.class.as_str(), window.initial_class.as_str()]);
    Ok(candidates
        .filter(|name| !name.is_empty())
        .find_map(|name| hearth::icons::resolve(name, None).ok().flatten())
        .map(small_icon))
}

/// The icon of the application whose desktop entry claims window class `class`.
pub fn class_icon(class: &str) -> Result<Option<hearth::icons::Icon>> {
    ensure!(
        !class.is_empty() && class.len() <= 256,
        "Invalid window class"
    );
    let inventory = apps()?;
    let wanted = normalize_app_class(class);
    let named = inventory
        .iter()
        .find(|app| {
            normalize_app_class(&app.id) == wanted
                || app
                    .startup_wm_class
                    .as_deref()
                    .is_some_and(|value| normalize_app_class(value) == wanted)
        })
        .and_then(|app| app.icon.clone());
    let lower = class.to_lowercase();
    Ok(named
        .as_deref()
        .into_iter()
        .chain([class, lower.as_str(), "application-x-executable"])
        .find_map(|name| hearth::icons::resolve(name, None).ok().flatten())
        .map(small_icon))
}

fn find_app_identity<'a>(
    inventory: &'a [DesktopApp],
    id: &str,
    token: &str,
) -> Result<&'a DesktopApp> {
    inventory
        .iter()
        .find(|app| app.id == id && app.token == token)
        .context("Desktop entry changed or is no longer available")
}

fn find_window_identity<'a>(
    current: &'a WindowResult,
    instance: &str,
    address: &str,
    pid: u32,
) -> Result<&'a Window> {
    ensure!(current.instance == instance, "Compositor instance changed");
    current
        .windows
        .iter()
        .find(|window| window.address == address && window.pid == pid)
        .context("Window is no longer available")
}

fn normalize_app_class(value: &str) -> String {
    value
        .strip_suffix(".desktop")
        .unwrap_or(value)
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

pub fn focus_window(instance: &str, address: &str, pid: u32) -> Result<()> {
    let (_, address) = live_window(instance, address, pid)?;
    // The launcher closes after this reply; the helper focuses once it has.
    let mut command = Command::new(env::current_exe()?);
    command
        .args(["--focus-window", &address])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe; the helper must outlive the panel.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

pub fn focus_window_when_free(address: &str) -> Result<()> {
    let address = normalize_address(address)?;
    hearth::hypr_dispatch::focus_when_free(&current_instance()?, &address, Duration::from_secs(2))
}

pub fn close_window(instance: &str, address: &str, pid: u32) -> Result<()> {
    let (current, address) = live_window(instance, address, pid)?;
    hearth::hypr_dispatch::run(&current, &[Dispatch::CloseWindow(address)])
}

fn live_window(
    instance: &str,
    address: &str,
    pid: u32,
) -> Result<(hearth::workspaces::Instance, String)> {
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
    Ok((current, address))
}

pub fn current_instance() -> Result<hearth::workspaces::Instance> {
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

    fn fixture_app(
        id: &str,
        name: &str,
        generic_name: Option<&str>,
        keywords: &[&str],
    ) -> DesktopApp {
        DesktopApp {
            id: id.to_owned(),
            token: format!("{id}-token"),
            name: name.to_owned(),
            generic_name: generic_name.map(str::to_owned),
            comment: None,
            categories: Vec::new(),
            keywords: keywords.iter().map(|value| (*value).to_owned()).collect(),
            exec_string: None,
            terminal: false,
            frequency: 0,
            icon: None,
            startup_wm_class: None,
            icon_data: None,
            desktop_file: PathBuf::from(format!("/{id}.desktop")),
        }
    }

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

    #[test]
    fn search_ranks_name_matches_ahead_of_metadata_and_orders_ties() -> Result<()> {
        let mut zeta = fixture_app(
            "org-zeta.desktop",
            "Firefox Tools",
            Some("Web Browser"),
            &["internet"],
        );
        zeta.comment = Some("Web browser for Internet".to_owned());
        zeta.categories = vec!["Network".to_owned()];
        zeta.exec_string = Some("firefox --new-window".to_owned());
        zeta.startup_wm_class = Some("Firefox".to_owned());
        zeta.terminal = true;
        let inventory = vec![
            zeta,
            fixture_app("org-beta.desktop", "Firefox", None, &[]),
            fixture_app("org-alpha.desktop", "Firefox", None, &[]),
        ];

        let exact = search_apps(&inventory, "firefox")?;
        assert_eq!(
            exact
                .apps
                .iter()
                .map(|app| app.id.as_str())
                .collect::<Vec<_>>(),
            ["org-alpha.desktop", "org-beta.desktop", "org-zeta.desktop"]
        );
        let metadata = search_apps(&inventory, "browser")?;
        assert_eq!(metadata.apps[0].id, "org-zeta.desktop");
        assert_eq!(
            search_apps(&inventory, "internet")?.apps[0].id,
            "org-zeta.desktop"
        );
        let keyword = search_apps(&inventory, "@k internet")?;
        assert_eq!(keyword.apps[0].id, "org-zeta.desktop");
        assert_eq!(
            search_apps(&inventory, "@g browser")?.apps[0].id,
            "org-zeta.desktop"
        );
        assert_eq!(
            search_apps(&inventory, "@k internet")?.apps[0].id,
            "org-zeta.desktop"
        );
        assert_eq!(
            search_apps(&inventory, "@c network")?.apps[0].id,
            "org-zeta.desktop"
        );
        assert_eq!(
            search_apps(&inventory, "@d browser")?.apps[0].id,
            "org-zeta.desktop"
        );
        assert_eq!(
            search_apps(&inventory, "@e new-window")?.apps[0].id,
            "org-zeta.desktop"
        );
        assert_eq!(
            search_apps(&inventory, "@w firefox")?.apps[0].id,
            "org-zeta.desktop"
        );
        assert_eq!(
            search_apps(&inventory, "@i zeta")?.apps[0].id,
            "org-zeta.desktop"
        );
        assert_eq!(
            search_apps(&inventory, "@t firefox")?.apps[0].id,
            "org-zeta.desktop"
        );
        assert!(
            search_apps(&inventory, "@t firefox")?
                .apps
                .iter()
                .all(|app| app.terminal)
        );
        assert!(
            search_apps(&inventory, "fierfox")?
                .apps
                .iter()
                .any(|app| app.id == "org-zeta.desktop")
        );
        assert!(search_apps(&inventory, "missing")?.apps.is_empty());
        Ok(())
    }

    #[test]
    fn app_class_matching_ignores_desktop_separators() {
        assert_eq!(
            normalize_app_class("org.gnome.Terminal"),
            "orggnometerminal"
        );
        assert_eq!(
            normalize_app_class("org-gnome-terminal.desktop"),
            "orggnometerminal"
        );
    }

    #[test]
    fn icon_identity_checks_reject_stale_apps_and_windows() -> Result<()> {
        let app = fixture_app("org.example.App.desktop", "App", None, &[]);
        assert!(find_app_identity(std::slice::from_ref(&app), &app.id, "old-token").is_err());
        assert!(find_app_identity(std::slice::from_ref(&app), &app.id, &app.token).is_ok());

        let window = Window {
            instance: "current".to_owned(),
            address: "0x1234".to_owned(),
            pid: 42,
            title: "Editor".to_owned(),
            class: "editor".to_owned(),
            initial_class: "editor".to_owned(),
            workspace: "1".to_owned(),
            focused: false,
            icon_data: None,
        };
        let windows = WindowResult {
            instance: "current".to_owned(),
            windows: vec![window],
            truncated: false,
        };
        assert!(find_window_identity(&windows, "old", "0x1234", 42).is_err());
        assert!(find_window_identity(&windows, "current", "0x1234", 41).is_err());
        assert!(find_window_identity(&windows, "current", "0x1234", 42).is_ok());
        Ok(())
    }

    #[test]
    fn empty_search_orders_by_private_launch_frequency() -> Result<()> {
        let mut beta = fixture_app("org-beta.desktop", "Same name", None, &[]);
        beta.frequency = 5;
        let alpha = fixture_app("org-alpha.desktop", "Same name", None, &[]);
        let ranked = search_apps(&[alpha, beta], "")?;
        assert_eq!(ranked.apps[0].id, "org-beta.desktop");
        Ok(())
    }

    #[test]
    fn icon_thumbnails_stay_within_row_dimensions() {
        let icon = hearth::icons::Icon {
            width: 64,
            height: 32,
            rgba: vec![127; 64 * 32 * 4],
        };
        let thumbnail = small_icon(icon);
        assert_eq!((thumbnail.width, thumbnail.height), (32, 16));
        assert_eq!(thumbnail.rgba.len(), 32 * 16 * 4);
    }

    #[test]
    fn usage_history_parser_enforces_private_data_limits() -> Result<()> {
        assert_eq!(
            parse_usage_history(br#"{"app.desktop":3}"#)?["app.desktop"],
            3
        );
        assert!(parse_usage_history(br#"{"":1}"#).is_err());
        assert!(parse_usage_history(br#"{"app.desktop":"3"}"#).is_err());
        Ok(())
    }
}
