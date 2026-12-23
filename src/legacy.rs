//! The desktop that predates config roots read a few paths and one table
//! from fixed places. They are honoured only while no config root exists, so
//! an unconfigured session keeps working; a root replaces all of them.

use std::{collections::BTreeMap, ffi::OsString, path::PathBuf};

use crate::config::Settings;

const TASK_ACTIONS: [(&str, &str); 4] = [
    (
        "toggle-clock-in-reminders",
        "(sn-tasks/toggle-clock-in-reminders)",
    ),
    (
        "toggle-pomodoro-on-clock-in",
        "(sn-tasks/toggle-pomodoro-on-clock-in)",
    ),
    ("end-break", "(sn-tasks/end-break)"),
    ("clock-out", "(sn-tasks/clock-out)"),
];

fn nonempty(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

fn absolute_env(name: &str) -> Option<PathBuf> {
    nonempty(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// The settings of an unconfigured session.
pub fn deployed_settings() -> Settings {
    let home = absolute_env("HOME");
    let state = absolute_env("XDG_STATE_HOME")
        .or_else(|| home.as_ref().map(|home| home.join(".local/state")));
    let cache =
        absolute_env("XDG_CACHE_HOME").or_else(|| home.as_ref().map(|home| home.join(".cache")));
    Settings {
        keybinds: state.as_ref().map(|state| state.join("burl/keybinds.json")),
        task_actions: None,
        inline_task_actions: BTreeMap::from(
            TASK_ACTIONS.map(|(name, expression)| (name.to_owned(), expression.to_owned())),
        ),
        screenshot_cache: cache.map(|cache| cache.join("burl/screenshots")),
        screenshot_dir: None,
        wallpaper_fallback: state.map(|state| state.join("burl/wallpaper/path.txt")),
        guix_defaults: nonempty("BURL_DEFAULTS_FILE").map(PathBuf::from),
        asset_cache: None,
    }
}
