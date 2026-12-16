//! Hyprland dispatchers in the Lua form that Lua-configured compositors
//! require, with the legacy form as a fallback for hyprlang configurations.

use crate::workspaces::{Instance, request};
use anyhow::{Result, ensure};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dispatch {
    FocusMonitor(String),
    Workspace(i64),
    ToggleSpecial(String),
    FocusWindow(String),
    CloseWindow(String),
    Exit,
}

fn quoted(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

impl Dispatch {
    pub fn lua(&self) -> String {
        match self {
            Self::FocusMonitor(name) => format!("hl.dsp.focus({{ monitor = {} }})", quoted(name)),
            Self::Workspace(id) => format!("hl.dsp.focus({{ workspace = \"{id}\" }})"),
            Self::ToggleSpecial(name) => {
                format!("hl.dsp.workspace.toggle_special({})", quoted(name))
            }
            Self::FocusWindow(address) => format!(
                "hl.dsp.focus({{ window = {} }})",
                quoted(&format!("address:{address}"))
            ),
            Self::CloseWindow(address) => format!(
                "hl.dsp.window.kill({{ window = {} }})",
                quoted(&format!("address:{address}"))
            ),
            Self::Exit => "hl.dsp.exit()".into(),
        }
    }

    pub fn legacy(&self) -> String {
        match self {
            Self::FocusMonitor(name) => format!("focusmonitor {name}"),
            Self::Workspace(id) => format!("workspace {id}"),
            Self::ToggleSpecial(name) => format!("togglespecialworkspace {name}"),
            Self::FocusWindow(address) => format!("focuswindow address:{address}"),
            Self::CloseWindow(address) => format!("killwindow address:{address}"),
            Self::Exit => "exit".into(),
        }
    }
}

/// One socket request running every dispatch in order.
pub fn batch(dispatches: &[Dispatch], lua: bool) -> Vec<u8> {
    let commands: Vec<String> = dispatches
        .iter()
        .map(|dispatch| {
            format!(
                "dispatch {}",
                if lua {
                    dispatch.lua()
                } else {
                    dispatch.legacy()
                }
            )
        })
        .collect();
    format!("[[BATCH]]{}", commands.join(";")).into_bytes()
}

pub fn accepted(reply: &str) -> bool {
    reply.contains("ok")
        && reply
            .lines()
            .all(|line| line.trim().is_empty() || line.trim() == "ok")
}

// A hyprlang compositor rejects the Lua form before running anything.
fn wants_legacy(reply: &str) -> bool {
    reply.contains("Invalid dispatcher")
}

pub fn run(instance: &Instance, dispatches: &[Dispatch]) -> Result<()> {
    let socket = instance.directory.join(".socket.sock");
    let reply = String::from_utf8(request(&socket, &batch(dispatches, true))?)?;
    if accepted(&reply) {
        return Ok(());
    }
    ensure!(
        wants_legacy(&reply),
        "Compositor rejected dispatch: {}",
        reply.trim()
    );
    let reply = String::from_utf8(request(&socket, &batch(dispatches, false))?)?;
    ensure!(
        accepted(&reply),
        "Compositor rejected dispatch: {}",
        reply.trim()
    );
    Ok(())
}

fn active_address(instance: &Instance) -> Result<Option<String>> {
    #[derive(serde::Deserialize)]
    struct Active {
        #[serde(default)]
        address: String,
    }
    let reply = request(&instance.directory.join(".socket.sock"), b"j/activewindow")?;
    let active: Active = serde_json::from_slice(&reply)?;
    Ok((!active.address.is_empty()).then(|| active.address.to_ascii_lowercase()))
}

/// Focuses a window once nothing holds the keyboard: Hyprland ignores focus
/// changes while a keyboard-exclusive layer, such as a closing panel, is mapped.
pub fn focus_when_free(instance: &Instance, address: &str, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let target = address.to_ascii_lowercase();
    loop {
        run(instance, &[Dispatch::FocusWindow(target.clone())])?;
        if active_address(instance)?.as_deref() == Some(target.as_str()) {
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "Window did not take focus");
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_switch_batches_both_forms() {
        let dispatches = [
            Dispatch::FocusMonitor("DP-1".into()),
            Dispatch::Workspace(12),
        ];
        assert_eq!(
            batch(&dispatches, true),
            b"[[BATCH]]dispatch hl.dsp.focus({ monitor = \"DP-1\" });dispatch hl.dsp.focus({ workspace = \"12\" })"
        );
        assert_eq!(
            batch(&dispatches, false),
            b"[[BATCH]]dispatch focusmonitor DP-1;dispatch workspace 12"
        );
    }

    #[test]
    fn window_and_session_dispatchers() {
        assert_eq!(
            Dispatch::FocusWindow("0x1a2b".into()).lua(),
            "hl.dsp.focus({ window = \"address:0x1a2b\" })"
        );
        assert_eq!(
            Dispatch::CloseWindow("0x1a2b".into()).legacy(),
            "killwindow address:0x1a2b"
        );
        assert_eq!(
            Dispatch::ToggleSpecial("mini".into()).lua(),
            "hl.dsp.workspace.toggle_special(\"mini\")"
        );
        assert_eq!(Dispatch::Exit.lua(), "hl.dsp.exit()");
    }

    #[test]
    fn quoting_cannot_escape_the_string() {
        assert_eq!(
            Dispatch::FocusMonitor("a\") os.exit(\"".into()).lua(),
            "hl.dsp.focus({ monitor = \"a\\\") os.exit(\\\"\" })"
        );
    }

    #[test]
    fn replies() {
        assert!(accepted("ok"));
        assert!(accepted("ok\n\nok"));
        assert!(!accepted("ok\n\nerror: x"));
        assert!(!accepted(""));
        assert!(wants_legacy("Invalid dispatcher"));
        assert!(!wants_legacy("error: [string] attempt to call a nil value"));
    }
}
