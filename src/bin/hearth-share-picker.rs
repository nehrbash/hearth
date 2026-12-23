//! xdg-desktop-portal-hyprland `custom_picker_binary`: opens the Hearth share
//! panel and prints XDPH's `[SELECTION]` reply, or nothing to cancel. Without
//! a working panel it hands the request to the stock `hyprland-share-picker`.

use anyhow::{Context, Result, bail};
use hearth::share;
use std::{
    fs::{self, DirBuilder},
    io::Write,
    os::unix::{fs::DirBuilderExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    thread,
    time::{Duration, Instant},
};

/// An unanswered request would hold XDPH's portal call open.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(300);
enum Outcome {
    Reply(String),
    Unanswered,
    /// `hearth panel` found another panel open, dismissed it and exited.
    Dismissed,
}

fn hyprctl_monitors() -> Option<String> {
    let output = Command::new("hyprctl")
        .args(["-j", "monitors"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn reply_directory() -> Result<PathBuf> {
    let runtime =
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?);
    let directory = runtime.join(format!("hearth-share-{}", std::process::id()));
    DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .with_context(|| format!("Cannot create {}", directory.display()))?;
    Ok(directory)
}

/// The panel's reply: the target, then `remember` or `forget` when its switch
/// overrides what the application asked for.
fn parse_reply(text: &str, allow_token: bool) -> (String, bool) {
    let mut lines = text.lines();
    let target = lines.next().unwrap_or_default().to_owned();
    let allow_token = match lines.next() {
        Some("remember") => true,
        Some("forget") => false,
        _ => allow_token,
    };
    (target, allow_token)
}

fn open_panel(hearth: &Path, reply: &Path, screens: &str, allow_token: bool) -> Result<Outcome> {
    let mut child = Command::new(hearth)
        .args(["panel", "share"])
        .env("HEARTH_SHARE_REPLY", reply)
        .env("HEARTH_SHARE_SCREENS", screens)
        .env("HEARTH_SHARE_TOKEN", if allow_token { "1" } else { "0" })
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .context("Cannot start the share panel")?;
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            if let Ok(text) = fs::read_to_string(reply) {
                return Ok(Outcome::Reply(text));
            }
            // The controller creates an empty reply as it starts, so a missing
            // file means the panel never opened; Escape ends the renderer with a
            // failure status even after it did.
            if !status.success() {
                bail!("Share panel exited with {status}");
            }
            return Ok(Outcome::Dismissed);
        }
        if started.elapsed() > ANSWER_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(Outcome::Unanswered);
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn pick(directory: &Path, allow_token: bool) -> Result<Option<String>> {
    let executable = std::env::current_exe()?;
    let hearth = executable
        .parent()
        .context("Cannot locate Hearth binaries")?
        .join("hearth");
    let monitors = hyprctl_monitors().context("Cannot list monitors")?;
    let screens = share::screen_names(&monitors)?.join("\n");
    let reply = directory.join("reply");
    let mut outcome = open_panel(&hearth, &reply, &screens, allow_token)?;
    if matches!(outcome, Outcome::Dismissed) {
        outcome = open_panel(&hearth, &reply, &screens, allow_token)?;
    }
    let (target, allow_token) = match outcome {
        Outcome::Reply(text) => parse_reply(&text, allow_token),
        Outcome::Unanswered | Outcome::Dismissed => (String::new(), allow_token),
    };
    let target = if target == "region" {
        let output = Command::new("slurp")
            .args(["-f", "%o %x %y %w %h"])
            .stderr(Stdio::null())
            .output()
            .context("Cannot start slurp")?;
        share::region_target(&monitors, &String::from_utf8_lossy(&output.stdout))
    } else {
        Some(target)
    };
    Ok(target.and_then(|target| share::selection(&target, allow_token)))
}

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let allow_token = arguments.iter().any(|argument| argument == "--allow-token");
    let result = reply_directory().and_then(|directory| {
        let result = pick(&directory, allow_token);
        let _ = fs::remove_dir_all(&directory);
        result
    });
    match result {
        Ok(Some(line)) => {
            let mut stdout = std::io::stdout();
            if stdout
                .write_all(line.as_bytes())
                .and_then(|()| stdout.flush())
                .is_err()
            {
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Ok(None) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("hearth-share-picker: {error:#}; using hyprland-share-picker");
            let error = Command::new("hyprland-share-picker")
                .args(&arguments)
                .exec();
            eprintln!("hearth-share-picker: cannot run hyprland-share-picker: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_overrides_what_the_application_asked_for() {
        assert_eq!(
            parse_reply("window:4\nforget", true),
            ("window:4".into(), false)
        );
        assert_eq!(
            parse_reply("screen:DP-1\nremember", false),
            ("screen:DP-1".into(), true)
        );
        assert_eq!(
            parse_reply("screen:DP-1", true),
            ("screen:DP-1".into(), true)
        );
        assert_eq!(parse_reply("", false), (String::new(), false));
    }
}
