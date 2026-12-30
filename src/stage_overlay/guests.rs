//! Guest panels of a host stage: which view gets an event, and how the views become one frame.

use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use smithay_client_toolkit::shell::wlr_layer::KeyboardInteractivity;

use super::{
    Command, PointerKind, Rendered, Stage, SuspensionAck, follows_nodes, input_rects, keyboard_for,
    mpsc, suspension_token,
};
use crate::{
    animation::Seconds,
    channels::{ChannelSnapshot, ChannelsSnapshot},
    interactive::InteractiveScene,
    resources::AssetRoots,
    scene::Scene,
    shell::{Motion, Pose, Reveal},
    wayland::Edge,
};

/// How long a guest that draws its own way out may take before it is closed regardless.
const LEAVE_LIMIT: Duration = Duration::from_secs(2);

/// One channel's scene on the surface.
pub(super) struct View {
    id: u64,
    /// The guest's channel; empty for the surface's own scene.
    channel: String,
    pub(super) state: Option<Arc<ChannelSnapshot>>,
    pub(super) interactive: InteractiveScene,
    pub(super) presented: Option<Rendered>,
    /// Where it takes input; `None` is the whole surface.
    region: Option<Vec<[i32; 4]>>,
    guest: Option<Guest>,
}

struct Guest {
    reveal: Option<Reveal>,
    motion: Motion,
    suspended: Option<String>,
    /// When the guest was asked to leave.
    asked: Option<Instant>,
}

impl Guest {
    fn usable(&self) -> bool {
        !self.motion.closing() && self.suspended.is_none() && self.asked.is_none()
    }
}

impl View {
    pub(super) fn new(
        id: u64,
        channel: String,
        assets: Option<Arc<AssetRoots>>,
        scale: f32,
    ) -> Self {
        let mut interactive = InteractiveScene::with_assets(assets);
        interactive.enable_focus();
        interactive.set_scale(scale);
        Self {
            id,
            channel,
            state: None,
            interactive,
            presented: None,
            region: None,
            guest: None,
        }
    }

    pub(super) fn data(&self) -> Option<&Value> {
        self.state.as_ref().and_then(|state| state.data.as_ref())
    }

    fn closing(&self) -> bool {
        self.guest
            .as_ref()
            .is_some_and(|guest| guest.motion.closing())
    }

    /// Whether it takes input now.
    fn usable(&self) -> bool {
        self.guest.as_ref().is_none_or(Guest::usable)
    }

    fn drawn(&self) -> bool {
        self.guest
            .as_ref()
            .is_none_or(|guest| guest.suspended.is_none())
    }

    /// Its producer's state, while the producer still has a say in it.
    pub(super) fn live_state(&self) -> Option<&Arc<ChannelSnapshot>> {
        self.state.as_ref().filter(|_| !self.closing())
    }

    pub(super) fn advance(&mut self, delta: Seconds) -> Result<()> {
        self.interactive.advance(delta);
        if let Some(guest) = &mut self.guest {
            guest.motion.advance(delta.get());
        }
        Ok(())
    }

    /// Whether the next frame differs because of time alone.
    pub(super) fn animating(&self) -> bool {
        self.guest
            .as_ref()
            .is_some_and(|guest| guest.motion.moving())
            || self.interactive.idle_interval().is_none() && self.interactive.is_active()
    }

    pub(super) fn refresh_region(&mut self, logical: (u32, u32)) {
        self.region = if !self.usable() {
            Some(Vec::new())
        } else if follows_nodes(self.data()) {
            Some(
                self.interactive
                    .input_rects()
                    .into_iter()
                    .filter_map(crate::wayland::region_rect)
                    .map(|(x, y, width, height)| [x, y, width, height])
                    .collect(),
            )
        } else {
            input_rects(self.data(), logical)
        };
    }

    fn takes(&self, (x, y): (f64, f64)) -> bool {
        self.usable() && contains(self.region.as_deref(), (x, y))
    }

    fn keyboard(&self) -> KeyboardInteractivity {
        keyboard_for(self.data(), self.region.as_ref())
    }

    /// Whether it gives up its exclusive claim once it has had the keyboard.
    fn shares_keyboard(&self) -> bool {
        self.data()
            .and_then(|data| data.get("keyboard"))
            .and_then(Value::as_str)
            == Some("shared")
    }

    /// Whether it draws its own way out.
    fn takes_leave(&self) -> bool {
        self.data().is_some_and(|data| data["leave"] == true)
    }

    fn leave_deadline(&self) -> Option<Instant> {
        let guest = self.guest.as_ref().filter(|_| !self.closing())?;
        guest.asked.map(|asked| asked + LEAVE_LIMIT)
    }
}

fn contains(region: Option<&[[i32; 4]]>, (x, y): (f64, f64)) -> bool {
    region.is_none_or(|rects| {
        rects.iter().any(|&[left, top, width, height]| {
            x >= f64::from(left)
                && y >= f64::from(top)
                && x < f64::from(left + width)
                && y < f64::from(top + height)
        })
    })
}

/// The topmost view that takes input at `position`, or the surface's own scene.
pub(super) fn view_at(views: &[View], position: (f64, f64)) -> usize {
    (1..views.len())
        .rev()
        .find(|&index| views[index].takes(position))
        .unwrap_or(0)
}

fn strength(keyboard: KeyboardInteractivity) -> u8 {
    match keyboard {
        KeyboardInteractivity::Exclusive => 2,
        KeyboardInteractivity::OnDemand => 1,
        _ => 0,
    }
}

/// The guest that gets keys: the `owner`, else the topmost of those with the strongest
/// claim, else the surface's own scene.
fn key_view(views: &[View], owner: Option<u64>) -> usize {
    (1..views.len())
        .filter(|&index| views[index].usable() && strength(views[index].keyboard()) > 0)
        .max_by_key(|&index| {
            let view = &views[index];
            (Some(view.id) == owner, strength(view.keyboard()), index)
        })
        .unwrap_or(0)
}

/// The strongest claim of any guest, or that of the surface's own scene.
pub(super) fn keyboard(views: &[View]) -> KeyboardInteractivity {
    views[key_view(views, None)].keyboard()
}

/// The surface's claim on the keyboard, given whether it has it now and the view that has
/// `taken` it.
pub(super) fn claim(
    views: &[View],
    focused: bool,
    taken: &mut Option<u64>,
) -> KeyboardInteractivity {
    let view = &views[key_view(views, None)];
    let sharing = view.shares_keyboard().then_some(view.id);
    share(keyboard(views), sharing, focused, taken)
}

/// A `sharing` view claims the keyboard exclusively until it has had it, then on demand, so
/// that windows on other outputs can take it.
fn share(
    keyboard: KeyboardInteractivity,
    sharing: Option<u64>,
    focused: bool,
    taken: &mut Option<u64>,
) -> KeyboardInteractivity {
    if keyboard != KeyboardInteractivity::Exclusive
        || sharing.is_none()
        || !focused && *taken != sharing
    {
        *taken = None;
        return keyboard;
    }
    *taken = sharing;
    KeyboardInteractivity::OnDemand
}

/// Every view's input region together; `None` as soon as one takes the whole surface.
pub(super) fn region(views: &[View]) -> Option<Vec<[i32; 4]>> {
    let mut all = Vec::new();
    for view in views {
        all.extend(view.region.as_ref()?);
    }
    Some(all)
}

/// A panel's rectangle continued past the edge it hangs from, so that its rounded corners
/// there are inside the border.
fn rooted([x, y, width, height]: [f32; 4], edge: Option<Edge>) -> [f32; 4] {
    let (across, down) = (width * 0.2, height * 0.2);
    match edge {
        None => [x, y, width, height],
        Some(Edge::Left) => [x - across, y, width + across, height],
        Some(Edge::Right) => [x, y, width + across, height],
        Some(Edge::Top) => [x, y - down, width, height + down],
        Some(Edge::Bottom) => [x, y, width, height + down],
    }
}

/// The views as one scene, each guest where its motion puts it. Panels that name a blob of
/// the surface's own scene have their background merged into it.
pub(super) fn compose(views: &mut [View], size: [f32; 2]) -> Result<Scene> {
    let mut blobs = BTreeMap::<String, Vec<([f32; 4], f32)>>::new();
    let mut layers = Vec::new();
    for view in views.iter_mut() {
        view.interactive.set_room(size);
    }
    for view in views.iter_mut().skip(1) {
        let Some(guest) = &view.guest else {
            continue;
        };
        let reveal = guest.reveal.as_ref();
        let panel = reveal
            .and_then(|reveal| reveal.key.as_deref())
            .and_then(|key| view.interactive.node_rect(key));
        let pose = reveal.map_or(Pose::REST, |reveal| {
            Pose::of(reveal, panel, size, guest.motion.shown() as f32)
        });
        if let (Some((key, radius)), Some([x, y, width, height])) =
            (reveal.and_then(|reveal| reveal.blob.as_ref()), panel)
        {
            let rects = blobs.entry(key.clone()).or_default();
            if view.drawn() {
                let [dx, dy] = pose.offset;
                let edge = reveal.and_then(|reveal| reveal.edge).map(|(edge, _)| edge);
                rects.push((rooted([x + dx, y + dy, width, height], edge), *radius));
            }
        }
        if view.drawn() {
            layers.push(if pose == Pose::REST {
                view.interactive.scene()?
            } else {
                view.interactive
                    .scene_offset_clip(pose.offset, pose.clip, pose.opacity)?
            });
        }
    }
    let Some(base) = views.first_mut() else {
        bail!("A stage has its own scene");
    };
    for (key, rects) in &blobs {
        base.interactive.set_blob_rects(key, rects);
    }
    let own = base.interactive.scene()?;
    if layers.is_empty() {
        return Ok(own);
    }
    layers.insert(0, own);
    Scene::stack(layers)
}

impl Stage {
    fn guest_index(&self, channel: &str) -> Option<usize> {
        (1..self.views.len())
            .find(|&index| self.views[index].channel == channel && !self.views[index].closing())
    }

    pub(super) fn guest_names(&self) -> Vec<&str> {
        self.views
            .iter()
            .skip(1)
            .filter(|view| !view.closing())
            .map(|view| view.channel.as_str())
            .collect()
    }

    pub(super) fn guest_suspension(&self, channel: &str) -> Option<&str> {
        let view = &self.views[self.guest_index(channel)?];
        view.guest.as_ref()?.suspended.as_deref()
    }

    /// Opens, updates and closes guests to match the connected channels.
    pub(super) fn apply_guests(&mut self, all: &ChannelsSnapshot) -> Result<()> {
        let mut changed = false;
        self.forgotten.retain(|(channel, connection)| {
            all.channels
                .get(channel)
                .is_some_and(|state| state.connection() == *connection)
        });
        for index in (1..self.views.len()).rev() {
            let view = &self.views[index];
            let same = all.channels.get(&view.channel).is_some_and(|state| {
                state.connected
                    && view
                        .state
                        .as_ref()
                        .is_some_and(|old| old.connection() == state.connection())
            });
            if !same && !view.closing() {
                self.begin_close(index);
                changed = true;
            }
        }
        for (channel, state) in &all.channels {
            if *channel == self.channel {
                continue;
            }
            if self
                .forgotten
                .contains(&(channel.clone(), state.connection()))
            {
                continue;
            }
            if !state.connected {
                self.channel_listener.forget(channel, state.connection());
                continue;
            }
            let known = self.guest_index(channel);
            if known.is_some_and(|index| {
                self.views[index]
                    .state
                    .as_ref()
                    .is_some_and(|old| old.epoch == state.epoch && old.seq == state.seq)
            }) {
                continue;
            }
            self.advance()?;
            let index = known.unwrap_or(self.views.len());
            if known.is_none() {
                self.views.push(View::new(
                    self.next_view,
                    channel.clone(),
                    self.assets.clone(),
                    self.scale,
                ));
                self.next_view += 1;
            }
            let view = &mut self.views[index];
            if let Err(error) = view.interactive.apply(&state.nodes) {
                self.record_error(format!("guest {channel} nodes rejected: {error}"));
                if known.is_none() {
                    self.views.truncate(index);
                }
                continue;
            }
            view.state = Some(state.clone());
            let reveal = Reveal::parse(state.data.as_ref());
            match &mut view.guest {
                Some(guest) => guest.reveal = reveal,
                None => {
                    view.guest = Some(Guest {
                        reveal,
                        motion: Motion::open(),
                        suspended: None,
                        asked: None,
                    });
                    self.send_viewport_to(index);
                }
            }
            changed = true;
        }
        if changed {
            self.apply_input_region();
            self.redraw();
        }
        Ok(())
    }

    fn send_viewport_to(&self, index: usize) {
        if let Some(state) = self.views[index].live_state() {
            let size = self.logical_size();
            self.channel_listener
                .send_viewport(state, size, self.scale, self.is_visible());
        }
    }

    /// Starts the way out: the producer is let go at once and its last scene stays to move.
    fn begin_close(&mut self, index: usize) {
        let view = &mut self.views[index];
        if let Some(state) = &view.state {
            self.channel_listener
                .forget(&view.channel, state.connection());
            self.forgotten
                .insert((view.channel.clone(), state.connection()));
        }
        view.interactive.pointer(PointerKind::Leave, 0.0, 0.0);
        if let Some(guest) = &mut view.guest {
            guest.motion.close();
        }
        if view.id == self.pointer_view {
            self.pressed = false;
        }
        if view.id == self.key_view {
            self.repeater.clear();
        }
        if Some(view.id) == self.key_owner {
            self.key_owner = None;
        }
    }

    /// Closes a guest, or asks one that draws its own way out to go; asking twice closes it.
    pub(super) fn close_guest(&mut self, index: usize) {
        if self.ask_to_leave(index) {
            self.apply_input_region();
            return;
        }
        self.begin_close(index);
        self.last_frame = Some(std::time::Instant::now());
        self.apply_input_region();
        self.draw();
    }

    fn ask_to_leave(&mut self, index: usize) -> bool {
        let view = &self.views[index];
        let asked = view
            .guest
            .as_ref()
            .is_some_and(|guest| guest.asked.is_some());
        let Some(state) = view.live_state().filter(|_| view.takes_leave() && !asked) else {
            return false;
        };
        let sent = self.channel_listener.send_input_event(
            state,
            // The channel delivers input only to a node it holds.
            state
                .nodes
                .first()
                .and_then(|node| node["key"].as_str())
                .unwrap_or_default(),
            "leave",
            (0.0, 0.0),
            &json!({}),
        );
        if let Some(guest) = self.views[index].guest.as_mut().filter(|_| sent) {
            guest.asked = Some(Instant::now());
        }
        sent
    }

    pub(super) fn leave_deadline(&self) -> Option<Instant> {
        self.views.iter().filter_map(View::leave_deadline).min()
    }

    pub(super) fn close_overdue_guests(&mut self) {
        let now = Instant::now();
        for index in (1..self.views.len()).rev() {
            if self.views[index]
                .leave_deadline()
                .is_some_and(|at| at <= now)
            {
                self.close_guest(index);
            }
        }
    }

    pub(super) fn drop_finished_guests(&mut self) {
        let count = self.views.len();
        self.views.retain(|view| {
            view.guest.as_ref().is_none_or(|guest| {
                !(guest.motion.finished() || guest.motion.closing() && guest.reveal.is_none())
            })
        });
        if self.views.len() != count {
            self.at = 0;
        }
    }

    /// Makes the view that owns the keyboard current.
    pub(super) fn route_keys(&mut self) {
        self.at = key_view(&self.views, self.key_owner);
        let id = self.views[self.at].id;
        if self.key_view != id {
            self.key_view = id;
            self.invalidate_focus_epoch();
        }
    }

    /// Makes the view under the pointer current, telling the one it left. A held button
    /// keeps its view.
    pub(super) fn route_pointer(&mut self, kind: PointerKind, position: (f64, f64)) {
        let current = self
            .views
            .iter()
            .position(|view| view.id == self.pointer_view)
            .unwrap_or(0);
        let target = match kind {
            PointerKind::Leave | PointerKind::Release => current,
            _ if self.pressed => current,
            _ => view_at(&self.views, position),
        };
        match kind {
            PointerKind::Press => self.pressed = true,
            PointerKind::Leave | PointerKind::Release => self.pressed = false,
            _ => {}
        }
        if target != current {
            let entered = self.views[target].id;
            self.at = current;
            self.deliver_pointer(PointerKind::Leave, (0.0, 0.0));
            self.graph_cursor = None;
            self.pointer_view = entered;
        }
        self.at = self
            .views
            .iter()
            .position(|view| view.id == self.pointer_view)
            .unwrap_or(0);
        self.pointer_view = self.views[self.at].id;
        if kind == PointerKind::Press && self.at > 0 {
            self.key_owner = Some(self.pointer_view);
        }
    }

    fn guest_status(&self, channel: &str) -> Value {
        let index = self.guest_index(channel);
        let view = index.map(|index| &self.views[index]);
        let (width, height) = self.logical_size();
        let panel = view.and_then(|view| {
            let key = view.guest.as_ref()?.reveal.as_ref()?.key.as_deref()?;
            view.interactive.node_rect(key)
        });
        json!({
            "ok": true,
            "protocol": "hearth-stage/1",
            "presentation": "guest",
            "guest": channel,
            "panel": panel,
            "visible": view.is_some_and(|view| view.drawn() && view.presented.is_some()),
            "suspended": view.is_some_and(|view| !view.drawn()),
            "leaving": view.is_some_and(|view| view.leave_deadline().is_some()),
            "output": self.monitor,
            "size": [width, height],
            "scale": self.scale,
            "pointer": self.pointer_inside && view.is_some_and(|view| view.id == self.pointer_view),
            "focus": view.and_then(|view| view.interactive.focused()),
            "presented": view.and_then(|view| view.presented.as_ref()).map(Rendered::json),
        })
    }

    pub(super) fn guest_command(
        &mut self,
        channel: String,
        command: Command,
        reply: mpsc::SyncSender<Value>,
    ) -> Result<Option<Value>> {
        if command == Command::Status {
            return Ok(Some(self.guest_status(&channel)));
        }
        let index = self
            .guest_index(&channel)
            .with_context(|| format!("No guest {channel}"))?;
        match command {
            Command::Hide => self.close_guest(index),
            Command::Suspend => {
                let token = suspension_token()?;
                if let Some(guest) = &mut self.views[index].guest {
                    anyhow::ensure!(guest.suspended.is_none(), "Guest is already suspended");
                    guest.suspended = Some(token.clone());
                }
                self.apply_input_region();
                if !self.draw() {
                    if let Some(guest) = &mut self.views[index].guest {
                        guest.suspended = None;
                    }
                    self.apply_input_region();
                    bail!("The frame without the guest could not be drawn");
                }
                // The compositor answers once it holds the frame without the guest.
                self._connection.display().sync(
                    &self.qh,
                    SuspensionAck {
                        token,
                        guest: Some(channel),
                        reply,
                    },
                );
                return Ok(None);
            }
            Command::Resume { token } => {
                if let Some(guest) = &mut self.views[index].guest {
                    anyhow::ensure!(
                        guest.suspended.as_deref() == Some(&token),
                        "Suspension is no longer current"
                    );
                    guest.suspended = None;
                }
                self.apply_input_region();
                self.draw();
            }
            _ => bail!("A guest takes status, hide, suspend and resume"),
        }
        Ok(Some(self.guest_status(&channel)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(id: u64, region: Option<Vec<[i32; 4]>>) -> View {
        let mut view = View::new(id, format!("guest-{id}"), None, 1.0);
        view.region = region;
        view.guest = (id > 0).then(|| Guest {
            reveal: None,
            motion: Motion::open(),
            suspended: None,
            asked: None,
        });
        view
    }

    #[test]
    fn input_goes_to_the_topmost_view_under_the_pointer() {
        let mut views = vec![
            view(0, Some(vec![[0, 0, 10, 100]])),
            view(1, Some(vec![[20, 20, 50, 50]])),
            view(2, Some(vec![[40, 40, 50, 50]])),
        ];
        assert_eq!(view_at(&views, (45.0, 45.0)), 2);
        assert_eq!(view_at(&views, (25.0, 25.0)), 1);
        assert_eq!(view_at(&views, (5.0, 5.0)), 0);
        assert_eq!(region(&views).map(|rects| rects.len()), Some(3));
        views[2].region = None;
        assert_eq!(view_at(&views, (5.0, 5.0)), 2);
        assert_eq!(region(&views), None);
        if let Some(guest) = &mut views[2].guest {
            guest.motion.close();
        }
        views[2].refresh_region((100, 100));
        assert_eq!(view_at(&views, (45.0, 45.0)), 1, "a leaving guest is inert");
    }

    #[test]
    fn the_keyboard_follows_the_front_guest_that_wants_it() {
        let mut views = vec![view(0, Some(Vec::new()))];
        assert_eq!(keyboard(&views), KeyboardInteractivity::None);
        views.push(view(1, None));
        assert_eq!(keyboard(&views), KeyboardInteractivity::Exclusive);
        views.push(view(2, Some(vec![[0, 0, 5, 5]])));
        assert_eq!(keyboard(&views), KeyboardInteractivity::Exclusive);
        assert_eq!(key_view(&views, None), 1, "the strongest claim wins");
        assert_eq!(key_view(&views, Some(2)), 2, "a clicked guest gets keys");
        if let Some(guest) = &mut views[2].guest {
            guest.suspended = Some("token".into());
        }
        assert_eq!(key_view(&views, Some(2)), 1, "a suspended guest is skipped");
        if let Some(guest) = &mut views[1].guest {
            guest.asked = Some(Instant::now());
        }
        assert_eq!(key_view(&views, None), 0, "a guest on its way out lets go");
    }

    #[test]
    fn a_sharing_view_holds_the_keyboard_only_until_it_has_it() {
        use KeyboardInteractivity::{Exclusive, OnDemand};
        let mut taken = None;
        assert_eq!(share(Exclusive, None, true, &mut taken), Exclusive);
        assert_eq!(share(Exclusive, Some(1), false, &mut taken), Exclusive);
        assert_eq!(share(Exclusive, Some(1), true, &mut taken), OnDemand);
        assert_eq!(share(Exclusive, Some(1), false, &mut taken), OnDemand);
        assert_eq!(
            share(Exclusive, Some(2), false, &mut taken),
            Exclusive,
            "the next panel claims it anew"
        );
    }
}
