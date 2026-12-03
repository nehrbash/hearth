use crate::{
    panel::{Panel, color},
    scene::{Bounds, ImageAsset, Node, Scene, rect},
    text::Label,
    workspaces::WorkspaceSnapshot,
};
use anyhow::{Context, Result, ensure};
use std::{collections::BTreeSet, sync::OnceLock};

const CONTROL_AREA_HEIGHT: f32 = 284.0;

pub struct Clock {
    pub date: String,
    pub time: String,
}

impl Clock {
    pub fn now() -> Self {
        let (weekday, day, hour, minute) = local_clock();
        Self {
            date: format!("{weekday} {day}"),
            time: format!("{hour}:{minute}"),
        }
    }
}

pub struct WorkspaceSlot {
    pub id: i64,
    pub name: String,
    pub bounds: Bounds,
    pub active: bool,
    pub occupied: Option<bool>,
    pub other_monitor: bool,
}

pub struct WorkspacePanel {
    pub panel: Panel,
    pub slots: Vec<WorkspaceSlot>,
    pub controls: Vec<BarControl>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarControlKind {
    Apps,
    Windows,
    Network,
    Audio,
    Media,
    Bluetooth,
    Notifications,
    Tray,
    Display,
    Capture,
}

pub struct BarControl {
    pub kind: BarControlKind,
    pub bounds: Bounds,
}

pub fn hit_test(slots: &[WorkspaceSlot], x: f32, y: f32) -> Option<i64> {
    slots
        .iter()
        .find(|slot| {
            x >= slot.bounds.x
                && y >= slot.bounds.y
                && x < slot.bounds.x + slot.bounds.width
                && y < slot.bounds.y + slot.bounds.height
        })
        .map(|slot| slot.id)
}

pub fn control_hit_test(controls: &[BarControl], x: f32, y: f32) -> Option<BarControlKind> {
    controls
        .iter()
        .find(|control| contains(control.bounds, x, y))
        .map(|control| control.kind)
}

fn contains(bounds: Bounds, x: f32, y: f32) -> bool {
    x >= bounds.x && y >= bounds.y && x < bounds.x + bounds.width && y < bounds.y + bounds.height
}

pub fn build(
    snapshot: &WorkspaceSnapshot,
    monitor_name: &str,
    width: u32,
    height: u32,
    shown: u32,
    clock: &Clock,
) -> Result<WorkspacePanel> {
    snapshot.validate()?;
    ensure!(
        (60..=512).contains(&width) && height >= 240 && (1..=32).contains(&shown),
        "Invalid workspace bar dimensions or slot count"
    );
    let monitor = snapshot
        .monitors
        .iter()
        .find(|m| m.name == monitor_name)
        .context("Selected monitor is not present; workspace state is unavailable")?;
    let mut ids: Vec<i64> = (1..=i64::from(shown)).collect();
    let active_ids: BTreeSet<_> = snapshot
        .monitors
        .iter()
        .flat_map(|m| [Some(m.active_workspace), m.special_workspace])
        .flatten()
        .collect();
    let mut extra: BTreeSet<_> = active_ids
        .iter()
        .copied()
        .filter(|id| *id < 1 || *id > i64::from(shown))
        .collect();
    for workspace in &snapshot.workspaces {
        if (workspace.id < 1 || workspace.id > i64::from(shown))
            && (workspace.monitor == monitor_name
                || !workspace.name.chars().all(|c| c.is_ascii_digit()))
        {
            extra.insert(workspace.id);
        }
    }
    ids.extend(extra);
    let art = artwork()?;
    let w = width as f32;
    let h = height as f32;
    let start_y = 125.0;
    let controls_top = h - CONTROL_AREA_HEIGHT;
    let required = ids.iter().map(|id| slot_extent(snapshot, *id)).sum::<f32>();
    let slot_scale = ((controls_top - start_y) / required.max(1.0)).min(1.0);
    ensure!(
        slot_scale >= 0.35,
        "Workspace bar is too short to show every workspace"
    );
    let x = w / 2.0 - 20.0 * slot_scale;
    let mut nodes = vec![
        rect(0.0, 0.0, w, h, color([15, 11, 8])),
        image(&art.trunk, Bounds::new(0.0, 0.0, w, h)),
    ];
    nodes.push(Node::Image {
        bounds: Bounds::new(w / 2.0 - 15.3, 30.0, 34.6, 53.04),
        image: art.companions.clone(),
        source: Bounds::new(0.0, 140.0, 313.5, 480.0),
        opacity: 1.0,
    });
    let mut slots = Vec::new();
    let mut y = start_y;
    for id in ids {
        let workspace = snapshot.workspaces.iter().find(|ws| ws.id == id);
        let active = monitor.active_workspace == id || monitor.special_workspace == Some(id);
        let other_monitor = snapshot.monitors.iter().any(|m| {
            m.name != monitor_name && (m.active_workspace == id || m.special_workspace == Some(id))
        });
        let occupied = workspace
            .map(|ws| ws.windows > 0)
            .or_else(|| (!active_ids.contains(&id)).then_some(false));
        let name = workspace.map_or_else(|| id.to_string(), |ws| ws.name.clone());
        let card_height = (if id < 0 { 40.0 } else { 60.0 }) * slot_scale;
        let card_width = 40.0 * slot_scale;
        let bounds = Bounds::new(x, y, card_width, card_height);
        if id >= 0 {
            nodes.push(image(
                if active {
                    &art.cradle_active
                } else {
                    &art.cradle_idle
                },
                Bounds::new(
                    x - 8.0 * slot_scale,
                    y - 3.0 * slot_scale,
                    56.0 * slot_scale,
                    72.0 * slot_scale,
                ),
            ));
            let scale = slot_scale * if active { 1.0 } else { 0.94 };
            let bx = x + (card_width - 40.0 * scale) / 2.0;
            let by = y + (card_height - 60.0 * scale) / 2.0;
            let cw = art.deck.width() as f32 / 5.0;
            let ch = art.deck.height() as f32 / 2.0;
            let index = (id - 1).rem_euclid(10) as u32;
            nodes.push(rect(
                bx,
                by,
                40.0 * scale,
                60.0 * scale,
                color([47, 33, 23]),
            ));
            nodes.push(Node::Image {
                bounds: Bounds::new(bx, by, 40.0 * scale, 60.0 * scale),
                image: art.deck.clone(),
                source: Bounds::new((index % 5) as f32 * cw, (index / 5) as f32 * ch, cw, ch),
                opacity: 1.0,
            });
            nodes.push(image(
                if active {
                    &art.mount_active
                } else {
                    &art.mount_idle
                },
                Bounds::new(
                    bx - 5.0 * scale,
                    by - 5.0 * scale,
                    50.0 * scale,
                    70.0 * scale,
                ),
            ));
            if other_monitor {
                nodes.push(rect(
                    bx + 36.0 * scale,
                    by + 18.0 * scale,
                    2.0 * scale,
                    24.0 * scale,
                    color([217, 195, 145]),
                ));
            }
            let tag_width = (11.0 * scale).max(12.0);
            let tag_height = (12.0 * scale).max(12.0);
            let label_width = (18.0 * scale).max(16.0);
            let label_height = (15.0 * scale).max(13.0);
            let tag_x = bx + 40.0 * scale - tag_width;
            let tag_y = by + 60.0 * scale - tag_height;
            nodes.push(rect(
                tag_x,
                tag_y,
                tag_width,
                tag_height,
                [0.008, 0.006, 0.012, 0.87],
            ));
            nodes.push(Node::Text(
                Label::new(
                    id.to_string(),
                    [tag_x, tag_y, label_width, label_height],
                    (10.0 * scale).max(9.0),
                    if active {
                        [255, 240, 190, 255]
                    } else {
                        [232, 200, 125, 255]
                    },
                )
                .bold(),
            ));
            if active && monitor.focused {
                nodes.push(image(
                    &art.eye,
                    Bounds::new(
                        x + 5.0 * slot_scale,
                        y - 7.0 * slot_scale,
                        30.0 * slot_scale,
                        19.0 * slot_scale,
                    ),
                ));
            }
        } else {
            nodes.push(image(
                &art.socket,
                Bounds::new(
                    x + 5.6 * slot_scale,
                    y + 5.6 * slot_scale,
                    28.8 * slot_scale,
                    28.8 * slot_scale,
                ),
            ));
            nodes.push(image(
                if active {
                    &art.special_active
                } else {
                    &art.special_idle
                },
                Bounds::new(x, y, card_width, card_height),
            ));
            let letter = name
                .trim_start_matches("special:")
                .chars()
                .next()
                .unwrap_or('?')
                .to_uppercase()
                .to_string();
            nodes.push(Node::Text(Label::new(
                letter,
                [
                    x + 12.0 * slot_scale,
                    y + 8.0 * slot_scale,
                    24.0 * slot_scale,
                    28.0 * slot_scale,
                ],
                (20.0 * slot_scale).max(14.0),
                [243, 231, 201, 255],
            )));
        }
        if occupied == Some(true) {
            nodes.push(image(
                &art.socket,
                Bounds::new(
                    x + 9.0 * slot_scale,
                    y + card_height - 9.9 * slot_scale,
                    (22.0 * slot_scale).max(14.0),
                    (22.0 * slot_scale).max(14.0),
                ),
            ));
            nodes.push(Node::Text(Label::new(
                workspace.map_or(0, |ws| ws.windows).to_string(),
                [
                    x + 16.0 * slot_scale,
                    y + card_height - 5.0 * slot_scale,
                    (18.0 * slot_scale).max(14.0),
                    (16.0 * slot_scale).max(13.0),
                ],
                (10.0 * slot_scale).max(8.0),
                [243, 231, 201, 255],
            )));
        }
        slots.push(WorkspaceSlot {
            id,
            name,
            bounds,
            active,
            occupied,
            other_monitor,
        });
        y += card_height + (if occupied == Some(true) { 25.0 } else { 12.0 }) * slot_scale;
    }
    let controls = append_controls(&mut nodes, w, h, clock);
    Ok(WorkspacePanel {
        panel: Panel {
            scene: Scene::new(nodes)?,
            labels: Vec::new(),
        },
        slots,
        controls,
    })
}

pub fn unavailable(
    width: u32,
    height: u32,
    message: &str,
    clock: &Clock,
) -> Result<WorkspacePanel> {
    let w = width as f32;
    let h = height as f32;
    let mut nodes = vec![
        rect(0.0, 0.0, w, h, color([15, 11, 8])),
        image(&artwork()?.trunk, Bounds::new(0.0, 0.0, w, h)),
        Node::Text(
            Label::new(
                "Unavailable",
                [4.0, 18.0, w - 8.0, 24.0],
                11.0,
                [235, 195, 130, 255],
            )
            .wrap(),
        ),
        Node::Text(
            Label::new(
                message,
                [4.0, 44.0, w - 8.0, 96.0],
                9.0,
                [226, 214, 191, 255],
            )
            .wrap(),
        ),
    ];
    let controls = append_controls(&mut nodes, w, h, clock);
    Ok(WorkspacePanel {
        panel: Panel {
            scene: Scene::new(nodes)?,
            labels: Vec::new(),
        },
        slots: Vec::new(),
        controls,
    })
}

fn append_controls(nodes: &mut Vec<Node>, w: f32, h: f32, clock: &Clock) -> Vec<BarControl> {
    let controls = [
        (BarControlKind::Apps, "Apps"),
        (BarControlKind::Windows, "Win"),
        (BarControlKind::Network, "Net"),
        (BarControlKind::Audio, "Audio"),
        (BarControlKind::Media, "Media"),
        (BarControlKind::Bluetooth, "BT"),
        (BarControlKind::Notifications, "Notif"),
        (BarControlKind::Tray, "Tray"),
        (BarControlKind::Display, "Screen"),
        (BarControlKind::Capture, "Capture"),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (kind, label))| {
        let y = h - CONTROL_AREA_HEIGHT + index as f32 * 22.0;
        let bounds = Bounds::new(2.0, y, w - 4.0, 20.0);
        nodes.push(rect(
            bounds.x,
            bounds.y,
            bounds.width,
            bounds.height,
            [0.08, 0.06, 0.045, 0.88],
        ));
        nodes.push(rect(
            bounds.x,
            bounds.y,
            bounds.width,
            1.0,
            [0.52, 0.42, 0.29, 0.55],
        ));
        nodes.push(Node::Text(Label::new(
            label,
            [
                bounds.x + 2.0,
                bounds.y + 2.0,
                bounds.width - 4.0,
                bounds.height - 1.0,
            ],
            11.0,
            [243, 231, 201, 255],
        )));
        BarControl { kind, bounds }
    })
    .collect::<Vec<_>>();
    let clock_y = h - 48.0;
    nodes.push(rect(2.0, clock_y, w - 4.0, 30.0, [0.08, 0.06, 0.045, 0.88]));
    nodes.push(Node::Text(Label::new(
        clock.date.clone(),
        [2.0, clock_y, w - 4.0, 14.0],
        10.0,
        [217, 195, 145, 255],
    )));
    nodes.push(Node::Text(Label::new(
        clock.time.clone(),
        [2.0, clock_y + 14.0, w - 4.0, 15.0],
        10.0,
        [243, 231, 201, 255],
    )));
    controls
}

fn slot_extent(snapshot: &WorkspaceSnapshot, id: i64) -> f32 {
    let occupied = snapshot
        .workspaces
        .iter()
        .any(|workspace| workspace.id == id && workspace.windows > 0);
    (if id < 0 { 40.0 } else { 60.0 }) + if occupied { 25.0 } else { 12.0 }
}

fn local_clock() -> (String, String, String, String) {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut local = std::mem::MaybeUninit::<libc::tm>::uninit();
    let valid = unsafe { !libc::localtime_r(&now, local.as_mut_ptr()).is_null() };
    if !valid {
        return ("---".into(), "--".into(), "--".into(), "--".into());
    }
    let local = unsafe { local.assume_init() };
    let weekdays = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    (
        weekdays
            .get(local.tm_wday.clamp(0, 6) as usize)
            .unwrap_or(&"---")
            .to_string(),
        local.tm_mday.to_string(),
        format!("{:02}", local.tm_hour),
        format!("{:02}", local.tm_min),
    )
}

struct Artwork {
    trunk: ImageAsset,
    deck: ImageAsset,
    companions: ImageAsset,
    cradle_idle: ImageAsset,
    cradle_active: ImageAsset,
    mount_idle: ImageAsset,
    mount_active: ImageAsset,
    eye: ImageAsset,
    socket: ImageAsset,
    special_idle: ImageAsset,
    special_active: ImageAsset,
}
fn artwork() -> Result<&'static Artwork> {
    static ART: OnceLock<Result<Artwork, String>> = OnceLock::new();
    ART.get_or_init(|| load_artwork().map_err(|error| error.to_string()))
        .as_ref()
        .map_err(|error| anyhow::anyhow!(error.clone()))
}
fn load_artwork() -> Result<Artwork> {
    Ok(Artwork {
        trunk: ImageAsset::from_png(include_bytes!("../assets/woodland/trunk-60x1440.png"))?,
        deck: ImageAsset::from_png(include_bytes!("../assets/woodland/deck.png"))?,
        companions: ImageAsset::from_png(include_bytes!("../assets/woodland/companions.png"))?,
        cradle_idle: ImageAsset::from_png(include_bytes!(
            "../assets/woodland/BranchCradle-idle.png"
        ))?,
        cradle_active: ImageAsset::from_png(include_bytes!(
            "../assets/woodland/BranchCradle-selected.png"
        ))?,
        mount_idle: ImageAsset::from_png(include_bytes!(
            "../assets/woodland/BranchMount-idle.png"
        ))?,
        mount_active: ImageAsset::from_png(include_bytes!(
            "../assets/woodland/BranchMount-selected.png"
        ))?,
        eye: ImageAsset::from_png(include_bytes!("../assets/woodland/focused-eye.png"))?,
        special_idle: ImageAsset::from_png(include_bytes!(
            "../assets/woodland/special-seal-idle.png"
        ))?,
        special_active: ImageAsset::from_png(include_bytes!(
            "../assets/woodland/special-seal-active.png"
        ))?,
        socket: ImageAsset::from_png(include_bytes!("../assets/woodland/socket.png"))?,
    })
}
fn image(asset: &ImageAsset, bounds: Bounds) -> Node {
    Node::Image {
        bounds,
        image: asset.clone(),
        source: Bounds::new(0.0, 0.0, asset.width() as f32, asset.height() as f32),
        opacity: 1.0,
    }
}

#[cfg(test)]
mod tests {
    use super::{build, contains, hit_test};
    use crate::workspaces::{Monitor, Workspace, WorkspaceSnapshot};

    fn snapshot() -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            instance: "current".into(),
            monitors: vec![
                Monitor {
                    name: "DP-1".into(),
                    focused: true,
                    active_workspace: 12,
                    special_workspace: Some(-98),
                },
                Monitor {
                    name: "DP-2".into(),
                    focused: false,
                    active_workspace: 4,
                    special_workspace: None,
                },
            ],
            workspaces: vec![
                Workspace {
                    id: 12,
                    name: "writing".into(),
                    monitor: "DP-1".into(),
                    windows: 2,
                },
                Workspace {
                    id: -98,
                    name: "special:mini".into(),
                    monitor: "DP-1".into(),
                    windows: 1,
                },
                Workspace {
                    id: 4,
                    name: "4".into(),
                    monitor: "DP-2".into(),
                    windows: 1,
                },
            ],
        }
    }

    #[test]
    fn fixed_slots_keep_excess_active_and_special_workspaces_visible() {
        let view = build(
            &snapshot(),
            "DP-1",
            120,
            1200,
            7,
            &super::Clock {
                date: "Thu 3".into(),
                time: "12:34".into(),
            },
        )
        .expect("panel");
        assert_eq!(
            view.slots.iter().take(7).map(|s| s.id).collect::<Vec<_>>(),
            (1..=7).collect::<Vec<_>>()
        );
        assert!(
            view.slots
                .iter()
                .any(|s| s.id == 12 && s.active && s.name == "writing")
        );
        assert!(view.slots.iter().any(|s| s.id == -98 && s.active));
        assert!(
            view.slots
                .iter()
                .any(|s| s.id == 4 && s.other_monitor && s.occupied == Some(true))
        );
    }

    #[test]
    fn missing_monitor_and_insufficient_height_are_explicit_errors() {
        assert!(
            build(
                &snapshot(),
                "missing",
                120,
                1200,
                7,
                &super::Clock {
                    date: "Thu 3".into(),
                    time: "12:34".into()
                }
            )
            .is_err()
        );
        assert!(
            build(
                &snapshot(),
                "DP-1",
                120,
                240,
                7,
                &super::Clock {
                    date: "Thu 3".into(),
                    time: "12:34".into()
                }
            )
            .is_err()
        );
        let mut state = snapshot();
        state.workspaces.clear();
        let view = build(
            &state,
            "DP-1",
            120,
            1200,
            7,
            &super::Clock {
                date: "Thu 3".into(),
                time: "12:34".into(),
            },
        )
        .expect("unknown workspace");
        assert!(
            view.slots
                .iter()
                .any(|s| s.id == 12 && s.occupied.is_none())
        );
    }

    #[test]
    fn hit_testing_uses_slot_bounds_and_excludes_gaps_and_edges() {
        let view = build(
            &snapshot(),
            "DP-1",
            120,
            1200,
            7,
            &super::Clock {
                date: "Thu 3".into(),
                time: "12:34".into(),
            },
        )
        .expect("panel");
        let first = &view.slots[0].bounds;
        assert_eq!(hit_test(&view.slots, first.x, first.y), Some(1));
        assert_eq!(hit_test(&view.slots, first.x + first.width, first.y), None);
        assert_eq!(hit_test(&view.slots, 0.0, first.y), None);
        let special = view
            .slots
            .iter()
            .find(|slot| slot.id == -98)
            .expect("special");
        assert_eq!(
            hit_test(&view.slots, special.bounds.x + 1.0, special.bounds.y + 1.0),
            Some(-98)
        );
    }

    #[test]
    fn controls_have_independent_bounded_hit_regions() {
        let view = build(
            &snapshot(),
            "DP-1",
            120,
            1200,
            7,
            &super::Clock {
                date: "Thu 3".into(),
                time: "12:34".into(),
            },
        )
        .expect("panel");
        let audio = view
            .controls
            .iter()
            .find(|control| control.kind == super::BarControlKind::Audio)
            .expect("audio control");
        assert_eq!(
            super::control_hit_test(
                &view.controls,
                audio.bounds.x + audio.bounds.width / 2.0,
                audio.bounds.y + audio.bounds.height / 2.0
            ),
            Some(super::BarControlKind::Audio)
        );
        assert_eq!(
            super::control_hit_test(&view.controls, 0.0, audio.bounds.y),
            None
        );
        assert_eq!(
            super::control_hit_test(
                &view.controls,
                audio.bounds.x + audio.bounds.width,
                audio.bounds.y
            ),
            None
        );
        assert!(view.controls.iter().all(|control| !contains(
            control.bounds,
            30.0,
            view.slots[0].bounds.y
        )));
    }

    #[test]
    fn unavailable_output_keeps_only_control_targets() {
        let view = super::unavailable(
            60,
            1440,
            "output removed",
            &super::Clock {
                date: "Thu 3".into(),
                time: "12:34".into(),
            },
        )
        .expect("status panel");
        assert!(view.slots.is_empty());
        assert_eq!(
            view.controls
                .iter()
                .map(|control| control.kind)
                .collect::<Vec<_>>(),
            vec![
                super::BarControlKind::Apps,
                super::BarControlKind::Windows,
                super::BarControlKind::Network,
                super::BarControlKind::Audio,
                super::BarControlKind::Media,
                super::BarControlKind::Bluetooth,
                super::BarControlKind::Notifications,
                super::BarControlKind::Tray,
                super::BarControlKind::Display,
                super::BarControlKind::Capture
            ]
        );
        assert_eq!(
            super::control_hit_test(&view.controls, 30.0, view.controls[0].bounds.y + 4.0),
            Some(super::BarControlKind::Apps)
        );
    }

    #[test]
    fn workspace_cards_fit_common_logical_heights() {
        for height in [720, 1080, 2160] {
            let view = build(
                &snapshot(),
                "DP-1",
                60,
                height,
                7,
                &super::Clock {
                    date: "Thu 3".into(),
                    time: "12:34".into(),
                },
            )
            .expect("responsive bar");
            let controls_top = view.controls[0].bounds.y;
            assert!(
                view.slots
                    .windows(2)
                    .all(|pair| pair[0].bounds.y + pair[0].bounds.height < pair[1].bounds.y)
            );
            assert!(
                view.slots
                    .iter()
                    .all(|slot| slot.bounds.y + slot.bounds.height <= controls_top)
            );
            assert!(view.controls.iter().all(|control| {
                control.bounds.y >= controls_top
                    && control.bounds.y + control.bounds.height <= height as f32 - 56.0
            }));
            assert_eq!(view.slots.len(), 9);
            assert_eq!(
                view.controls
                    .iter()
                    .map(|control| control.kind)
                    .collect::<Vec<_>>(),
                vec![
                    super::BarControlKind::Apps,
                    super::BarControlKind::Windows,
                    super::BarControlKind::Network,
                    super::BarControlKind::Audio,
                    super::BarControlKind::Media,
                    super::BarControlKind::Bluetooth,
                    super::BarControlKind::Notifications,
                    super::BarControlKind::Tray,
                    super::BarControlKind::Display,
                    super::BarControlKind::Capture
                ]
            );
            assert!(
                view.controls
                    .iter()
                    .any(|control| control.kind == super::BarControlKind::Network)
            );
        }
    }
}
