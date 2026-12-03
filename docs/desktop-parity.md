# Desktop parity

Burl is the behavior and visual reference. Hearth must pass native interaction
checks at the user's display scale before it can replace the running shell.
Backend availability does not imply a usable desktop surface.

The host replacement gate covers the enabled features in
`dotfiles/files/burl-defaults.json` and the bindings in `dotfiles/files/hypr/`:

- Continuous agent chat and reliable native editing.
- Output-aware woodland bar, clock, live status, tray icons and menus, pomodoro.
- App/window launcher, audio and microphone, Bluetooth, NetworkManager, media.
- Notification popups, history, actions, DND and idle inhibition.
- Dashboard cards for tasks, battery, weather and performance.
- Display settings with preview/revert, brightness and wallpaper selection.
- Screenshot/area capture, screen-share picker, recording and color picker.
- Clipboard history, emoji, cheatsheet, reminders and session actions.
- Tailscale/Syncthing status and configured Guix maintenance actions.
- Compositor-enforced session locking with PAM authentication.

Quickshell retirement requires this gate, including native visual and lifecycle
checks. A panel implementation or successful package build closes only its
own acceptance work.

| Area | Available foundation | Remaining acceptance work |
| --- | --- | --- |
| Input | SCTK keyboard, system cursors, native clipboard, wheel/touchpad and captured drag input | IME composition, accessibility and physical input checks at each display scale |
| Workspace | Live participants, continuous private conversations, fixed composer, tail following, owner decisions | Verify typing and scrolling latency with long histories and slow helpers |
| Controls | Burl Nocturne palette and frame, shared scene buttons and grapheme-aware editor | Apply controls across every service panel; keyboard and pointer parity |
| Bar | Hyprland workspaces, output hotplug, clock and ten panel launchers | Active window, live status, icons and pomodoro |
| Launcher | App search, keyboard selection, GIO launch, guarded window focus | Icons, richer search ranking and physical selection checks |
| Audio | PipeWire controls and Bluetooth connection workflow | Compact popout, volume OSD and keyboard operation |
| Bluetooth | Discovery, pairing and device controls | Unified settings presentation and adapter lifecycle checks |
| Media | Native MPRIS panel and guarded transport, seek and volume | Dashboard composition and artwork |
| Notifications | Server, history, actions, images and fullscreen suppression | Popup lifecycle, center, DND, explicit handover from the running server |
| Tray | StatusNotifier and menu controllers | Bar integration and menus at each output scale |
| Dashboard | Battery, workspace and media observations | Weather, tasks, performance and composed cards |
| Network | Native NetworkManager inventory, paged access points and security-bound connection requests | Enterprise authentication, saved-profile editing and status in the bar |
| Display | Lossless declared settings, guarded preview/keep/revert, session recovery and asynchronous brightness inventory | Native mutation checks and wallpaper selection |
| Lock | PAM attempt service | Compositor session-lock protocol, secure lifecycle and independent security review |
| Capture | Screenshot/area/color workers, panel suspension, private history and save/delete confirmation | Native capture/clipboard action checks, share picker and recording |
| Utilities | Scene inspection and snapshots | Clipboard history, emoji, settings, reminders and cheatsheet |

Implementation is grouped into input/responsiveness, reusable controls,
desktop panels, bar/popups, and session services. Integrate each group before
running the shared build and review gate. Keep Quickshell available until the
replacement covers the enabled host features.

Display settings follow the [configuration ownership contract](display-settings.md).

Long permission requests remain readable and rejectable; approval requires the
complete request to fit in the reviewed view. Scroll-based approval review is
still part of the workspace acceptance work.

Acceptance includes a delayed-helper responsiveness test, exact private-frame
inspection fences, repeated open/close resource checks, cursor/focus behavior,
Unicode editing, and visual comparison with Burl at native scale. Mocked
service tests must not launch applications, focus real windows, approve agent
permissions or replace the session's notification server.

Source references: Burl's `components/controls`, `components/containers`,
`services/Colours.qml`, `plugin/src/Burl/Config/tokens`, and `modules`; Quickshell's
Wayland and desktop integration code. Retain license notices for copied code
and assets. Prefer the existing SCTK, text shaping and service APIs where they
already provide the required behavior.

Desktop entry visibility and localization follow the
[freedesktop desktop entry specification](https://specifications.freedesktop.org/desktop-entry/latest/recognized-keys.html).
Application execution is delegated to GIO, which owns desktop-entry command
expansion and activation.
