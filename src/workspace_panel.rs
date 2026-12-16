use crate::{
    bar_status::{self, BarStatus},
    panel::{Panel, color},
    scene::{Bounds, ImageAsset, Node, Scene, rect},
    text::Label,
    workspaces::WorkspaceSnapshot,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeSet, HashMap},
    sync::OnceLock,
};

const CONTROL_AREA_HEIGHT: f32 = 328.0;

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
    pub tray_items: Vec<TrayItemControl>,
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
    Battery,
    Tasks,
}

pub struct BarControl {
    pub kind: BarControlKind,
    pub bounds: Bounds,
}

pub struct TrayItemControl {
    pub bounds: Bounds,
    pub session: String,
    pub service: String,
    pub owner: String,
    pub path: String,
    pub item_is_menu: bool,
    /// The item exports a dbusmenu that the host must draw.
    pub has_menu: bool,
}

#[derive(Default)]
pub struct TrayImageCache {
    entries: HashMap<TrayIdentity, CachedTrayImage>,
    bytes: usize,
    clock: u64,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct TrayIdentity {
    session: String,
    service: String,
    owner: String,
    path: String,
}

struct CachedTrayImage {
    image: ImageAsset,
    last_used: u64,
    bytes: usize,
}

impl TrayImageCache {
    fn image(&mut self, identity: TrayIdentity, icon: &crate::tray::Icon) -> Result<ImageAsset> {
        self.clock = self.clock.saturating_add(1);
        if let Some(cached) = self.entries.get_mut(&identity)
            && cached.image.width() == icon.width
            && cached.image.height() == icon.height
            && cached.image.rgba() == icon.rgba.as_slice()
        {
            cached.last_used = self.clock;
            return Ok(cached.image.clone());
        }

        let image = ImageAsset::from_rgba(icon.width, icon.height, icon.rgba.clone())?;
        let bytes = icon.rgba.len();
        if bytes <= 1024 * 1024 {
            if let Some(old) = self.entries.remove(&identity) {
                self.bytes = self.bytes.saturating_sub(old.bytes);
            }
            while self.entries.len() >= 64 || self.bytes.saturating_add(bytes) > 1024 * 1024 {
                let Some(oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, cached)| cached.last_used)
                    .map(|(identity, _)| identity.clone())
                else {
                    break;
                };
                if let Some(old) = self.entries.remove(&oldest) {
                    self.bytes = self.bytes.saturating_sub(old.bytes);
                }
            }
            self.bytes += bytes;
            self.entries.insert(
                identity,
                CachedTrayImage {
                    image: image.clone(),
                    last_used: self.clock,
                    bytes,
                },
            );
        }
        Ok(image)
    }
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
    size: (u32, u32),
    shown: u32,
    clock: &Clock,
    status: &BarStatus,
    tray_images: &mut TrayImageCache,
) -> Result<WorkspacePanel> {
    let (width, height) = size;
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
    let tray_items = append_live_status(&mut nodes, status, w, tray_images)?;
    let controls = append_controls(&mut nodes, w, h, clock, status);
    Ok(WorkspacePanel {
        panel: Panel {
            scene: Scene::new(nodes)?,
            labels: Vec::new(),
        },
        slots,
        controls,
        tray_items,
    })
}

pub fn unavailable(
    width: u32,
    height: u32,
    message: &str,
    clock: &Clock,
    status: &BarStatus,
    tray_images: &mut TrayImageCache,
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
    let tray_items = append_live_status(&mut nodes, status, w, tray_images)?;
    let controls = append_controls(&mut nodes, w, h, clock, status);
    Ok(WorkspacePanel {
        panel: Panel {
            scene: Scene::new(nodes)?,
            labels: Vec::new(),
        },
        slots: Vec::new(),
        controls,
        tray_items,
    })
}

fn append_controls(
    nodes: &mut Vec<Node>,
    w: f32,
    h: f32,
    clock: &Clock,
    status: &BarStatus,
) -> Vec<BarControl> {
    let network = bar_status::available(&status.network)
        .and_then(|state| {
            state
                .active_connections
                .iter()
                .find(|connection| connection.state == crate::network::ActiveState::Activated)
        })
        .map_or_else(
            || {
                unavailable_or(
                    "Net",
                    status.network.status == crate::services::Status::Unavailable,
                )
            },
            |connection| compact(&connection.id, 10),
        );
    let audio = bar_status::available(&status.audio)
        .and_then(|state| {
            state.nodes.iter().find(|node| {
                node.kind == crate::audio::Kind::Sink
                    && node.ready
                    && Some(node.name.as_str()) == state.defaults.sink.as_deref()
            })
        })
        .map_or_else(
            || {
                unavailable_or(
                    "Audio",
                    status.audio.status == crate::services::Status::Unavailable,
                )
            },
            |node| {
                let volume = node
                    .channel_volumes_linear
                    .as_ref()
                    .filter(|values| !values.is_empty())
                    .map(|values| {
                        (values.iter().map(|value| value.cbrt()).sum::<f32>() / values.len() as f32
                            * 100.0)
                            .round() as u32
                    });
                match (node.mute, volume) {
                    (Some(true), _) => "Mute".into(),
                    (_, Some(value)) => format!("{value}%"),
                    _ => "Audio".into(),
                }
            },
        );
    let bluetooth = bar_status::available(&status.bluetooth)
        .map(|state| {
            format!(
                "BT {}",
                state
                    .devices
                    .iter()
                    .filter(|device| device.connected)
                    .count()
            )
        })
        .unwrap_or_else(|| {
            unavailable_or(
                "BT",
                status.bluetooth.status == crate::services::Status::Unavailable,
            )
        });
    let battery = bar_status::available(&status.power).map_or_else(
        || {
            unavailable_or(
                "Bat",
                status.power.status == crate::services::Status::Unavailable,
            )
        },
        |state| match &state.display {
            crate::upower::DisplayState::Absent => "AC".into(),
            crate::upower::DisplayState::Present {
                charge: crate::upower::Charge::Percentage { value },
                ..
            } => format!("{}%", value.round() as u32),
            crate::upower::DisplayState::Present {
                charge: crate::upower::Charge::Coarse { level },
                ..
            } => format!("{level:?}"),
            crate::upower::DisplayState::Present { .. } => "Battery ?".into(),
        },
    );
    let tray = bar_status::available(&status.tray).map_or_else(
        || {
            unavailable_or(
                "Tray",
                status.tray.status == crate::services::Status::Unavailable,
            )
        },
        |state| format!("Tray {}", state.items.len()),
    );
    let task_label = bar_status::available(&status.tasks).map_or_else(
        || "Tasks ?".to_owned(),
        |state| {
            if state.pomodoro.enabled && (state.pomodoro.clocked_in || state.pomodoro.on_break) {
                format_duration(std::time::Duration::from_secs(
                    status.task_remaining_seconds,
                ))
            } else {
                "Tasks".to_owned()
            }
        },
    );
    let controls = [
        (BarControlKind::Apps, "Apps".to_string()),
        (BarControlKind::Windows, "Win".to_string()),
        (BarControlKind::Network, network),
        (BarControlKind::Audio, audio),
        (BarControlKind::Media, "Media".into()),
        (BarControlKind::Bluetooth, bluetooth),
        (BarControlKind::Notifications, "Notif".into()),
        (BarControlKind::Tray, tray),
        (BarControlKind::Display, "Screen".into()),
        (BarControlKind::Capture, "Capture".into()),
        (BarControlKind::Battery, battery),
        (BarControlKind::Tasks, task_label),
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
        nodes.push(Node::Text(
            Label::new(
                label,
                [
                    bounds.x + 2.0,
                    bounds.y + 2.0,
                    bounds.width - 4.0,
                    bounds.height - 1.0,
                ],
                11.0,
                [243, 231, 201, 255],
            )
            .ellipsis(),
        ));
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

fn append_live_status(
    nodes: &mut Vec<Node>,
    status: &BarStatus,
    width: f32,
    tray_images: &mut TrayImageCache,
) -> Result<Vec<TrayItemControl>> {
    let mut y = 88.0;
    match bar_status::available(&status.active_window) {
        Some(state) => {
            nodes.push(Node::Text(
                Label::new(
                    compact(&state.title, 48),
                    [2.0, y, width - 4.0, 13.0],
                    8.0,
                    [243, 231, 201, 255],
                )
                .ellipsis(),
            ));
            y += 14.0;
        }
        None if status.active_window.status == crate::services::Status::Unavailable => {
            nodes.push(Node::Text(Label::new(
                "Window ?",
                [2.0, y, width - 4.0, 13.0],
                8.0,
                [217, 195, 145, 255],
            )));
            y += 14.0;
        }
        None => {}
    }
    let Some(tray) = bar_status::available(&status.tray) else {
        return Ok(Vec::new());
    };
    let max_items = ((width - 4.0) / 16.0).floor().max(0.0) as usize;
    let mut hits = Vec::new();
    for (index, item) in tray.items.iter().take(max_items.min(8)).enumerate() {
        let Some(icon) = item.icon.as_ref().or(item.attention_icon.as_ref()) else {
            continue;
        };
        let bounds = Bounds::new(2.0 + index as f32 * 16.0, y, 14.0, 14.0);
        let identity = TrayIdentity {
            session: tray.session.clone(),
            service: item.service.clone(),
            owner: item.owner.clone(),
            path: item.path.clone(),
        };
        nodes.push(Node::Image {
            bounds,
            image: tray_images.image(identity, icon)?,
            source: Bounds::new(0.0, 0.0, icon.width as f32, icon.height as f32),
            opacity: 1.0,
        });
        hits.push(TrayItemControl {
            bounds,
            session: tray.session.clone(),
            service: item.service.clone(),
            owner: item.owner.clone(),
            path: item.path.clone(),
            item_is_menu: item.item_is_menu,
            has_menu: item.menu.is_some(),
        });
    }
    Ok(hits)
}

fn compact(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn unavailable_or(label: &str, unavailable: bool) -> String {
    if unavailable {
        format!("{label} ?")
    } else {
        label.into()
    }
}

fn format_duration(duration: std::time::Duration) -> String {
    let seconds = duration.as_secs();
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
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
    use super::{TrayIdentity, TrayImageCache, build, contains, hit_test};
    use crate::bar_status::BarStatus;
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
    fn tray_image_cache_reuses_exact_pixels_and_replaces_changed_pixels() -> anyhow::Result<()> {
        let mut cache = TrayImageCache::default();
        let identity = TrayIdentity {
            session: "session".into(),
            service: ":1.20".into(),
            owner: ":1.20".into(),
            path: "/StatusNotifierItem".into(),
        };
        let icon = crate::tray::Icon {
            width: 1,
            height: 1,
            rgba: vec![10, 20, 30, 255],
        };
        let first = cache.image(identity.clone(), &icon)?;
        let unchanged = cache.image(identity.clone(), &icon)?;
        assert_eq!(first, unchanged);

        let changed_icon = crate::tray::Icon {
            rgba: vec![40, 50, 60, 255],
            ..icon
        };
        let changed = cache.image(identity, &changed_icon)?;
        assert_ne!(first, changed);
        assert_eq!(cache.entries.len(), 1);
        Ok(())
    }

    #[test]
    fn fixed_slots_keep_excess_active_and_special_workspaces_visible() {
        let view = build(
            &snapshot(),
            "DP-1",
            (120, 1200),
            7,
            &super::Clock {
                date: "Thu 3".into(),
                time: "12:34".into(),
            },
            &BarStatus::unavailable(),
            &mut TrayImageCache::default(),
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
                (120, 1200),
                7,
                &super::Clock {
                    date: "Thu 3".into(),
                    time: "12:34".into()
                },
                &BarStatus::unavailable(),
                &mut TrayImageCache::default(),
            )
            .is_err()
        );
        assert!(
            build(
                &snapshot(),
                "DP-1",
                (120, 240),
                7,
                &super::Clock {
                    date: "Thu 3".into(),
                    time: "12:34".into()
                },
                &BarStatus::unavailable(),
                &mut TrayImageCache::default(),
            )
            .is_err()
        );
        let mut state = snapshot();
        state.workspaces.clear();
        let view = build(
            &state,
            "DP-1",
            (120, 1200),
            7,
            &super::Clock {
                date: "Thu 3".into(),
                time: "12:34".into(),
            },
            &BarStatus::unavailable(),
            &mut TrayImageCache::default(),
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
            (120, 1200),
            7,
            &super::Clock {
                date: "Thu 3".into(),
                time: "12:34".into(),
            },
            &BarStatus::unavailable(),
            &mut TrayImageCache::default(),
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
            (120, 1200),
            7,
            &super::Clock {
                date: "Thu 3".into(),
                time: "12:34".into(),
            },
            &BarStatus::unavailable(),
            &mut TrayImageCache::default(),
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
            &BarStatus::unavailable(),
            &mut TrayImageCache::default(),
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
                super::BarControlKind::Capture,
                super::BarControlKind::Battery,
                super::BarControlKind::Tasks,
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
                (60, height),
                7,
                &super::Clock {
                    date: "Thu 3".into(),
                    time: "12:34".into(),
                },
                &BarStatus::unavailable(),
                &mut TrayImageCache::default(),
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
                    super::BarControlKind::Capture,
                    super::BarControlKind::Battery,
                    super::BarControlKind::Tasks,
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
