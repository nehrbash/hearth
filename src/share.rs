//! Reply helpers for `hearth-share-picker`, xdg-desktop-portal-hyprland's
//! `custom_picker_binary`.

use anyhow::{Context, Result};
use serde_json::Value;

fn monitors(json: &str) -> Result<Vec<Value>> {
    let value: Value = serde_json::from_str(json).context("Invalid hyprctl monitors JSON")?;
    Ok(value.as_array().cloned().unwrap_or_default())
}

fn output_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

pub fn screen_names(json: &str) -> Result<Vec<String>> {
    Ok(monitors(json)?
        .iter()
        .filter(|monitor| monitor["disabled"] != true)
        .filter_map(|monitor| monitor["name"].as_str())
        .filter(|name| output_name(name))
        .map(str::to_string)
        .collect())
}

/// Converts slurp's `%o %x %y %w %h`, in global logical coordinates, to the
/// output-relative `region:` target XDPH expects.
pub fn region_target(monitors_json: &str, slurp: &str) -> Option<String> {
    let fields: Vec<&str> = slurp.split_whitespace().collect();
    let [name, x, y, w, h] = fields.as_slice() else {
        return None;
    };
    let [x, y, w, h] = [x, y, w, h].map(|value| value.parse::<i64>().ok());
    let (x, y, w, h) = (x?, y?, w?, h?);
    if w <= 0 || h <= 0 || !output_name(name) {
        return None;
    }
    let monitor = monitors(monitors_json)
        .ok()?
        .into_iter()
        .find(|monitor| monitor["name"].as_str() == Some(name))?;
    let left = monitor["x"].as_i64()?;
    let top = monitor["y"].as_i64()?;
    Some(format!("region:{name}@{},{},{w},{h}", x - left, y - top))
}

fn valid_target(target: &str) -> bool {
    if let Some(name) = target.strip_prefix("screen:") {
        return output_name(name);
    }
    if let Some(handle) = target.strip_prefix("window:") {
        return !handle.is_empty() && handle.chars().all(|c| c.is_ascii_digit());
    }
    target.strip_prefix("region:").is_some_and(|region| {
        region.split_once('@').is_some_and(|(name, rect)| {
            output_name(name)
                && rect.split(',').count() == 4
                && rect.split(',').all(|part| part.parse::<i64>().is_ok())
        })
    })
}

/// XDPH's reply line; `None` cancels, which XDPH reads from a reply without
/// the `[SELECTION]` marker.
pub fn selection(target: &str, allow_token: bool) -> Option<String> {
    valid_target(target).then(|| {
        let flags = if allow_token { "r" } else { "" };
        format!("[SELECTION]{flags}/{target}\n")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MONITORS: &str = r#"[
        {"name":"DP-1","x":0,"y":0},
        {"name":"HDMI-A-1","x":2560,"y":-200},
        {"name":"bad name","x":0,"y":0},
        {"name":"DP-2","x":0,"y":0,"disabled":true}
    ]"#;

    #[test]
    fn lists_enabled_well_named_screens() {
        assert_eq!(
            screen_names(MONITORS).ok(),
            Some(vec!["DP-1".to_string(), "HDMI-A-1".to_string()])
        );
    }

    #[test]
    fn regions_become_output_relative() {
        assert_eq!(
            region_target(MONITORS, "HDMI-A-1 2600 -100 640 480\n").as_deref(),
            Some("region:HDMI-A-1@40,100,640,480")
        );
        assert_eq!(region_target(MONITORS, ""), None);
        assert_eq!(region_target(MONITORS, "DP-9 0 0 10 10"), None);
        assert_eq!(region_target(MONITORS, "DP-1 0 0 0 10"), None);
    }

    #[test]
    fn selections_carry_the_token_flag_and_reject_junk() {
        assert_eq!(
            selection("screen:DP-1", true).as_deref(),
            Some("[SELECTION]r/screen:DP-1\n")
        );
        assert_eq!(
            selection("window:42", false).as_deref(),
            Some("[SELECTION]/window:42\n")
        );
        assert!(selection("region:DP-1@0,0,10,10", false).is_some());
        assert_eq!(selection("", true), None);
        assert_eq!(selection("window:4a", true), None);
        assert_eq!(selection("screen:DP-1\n[SELECTION]", true), None);
        assert_eq!(selection("region:DP-1@0,0,10", true), None);
    }
}
