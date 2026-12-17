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
| Controls | Burl Nocturne palette and frame, shared service buttons, native focus feedback and grapheme-aware editor | Physical keyboard and pointer checks at both output scales |
| Windows | Shared renderer and controller transport for service panels, overlays and independent agent chat windows | Multi-window resource checks and responsive panel layout |
| Bar | Hyprland workspaces, active window, clock, service status, tray icons with right-click dbusmenus, Emacs task countdown and [popouts](panels.md) beside the clicked control | Native visual comparison and status interaction checks |
| Launcher | Weighted fuzzy search, private usage ranking, bounded lazy icons, GIO launch and guarded window focus; the windows mode is the window switcher (most recent first with the previous window selected, type to filter, Ctrl+W closes) | Additional scoped providers, configurable search preferences and physical selection checks |
| Audio | PipeWire controls, Bluetooth connection workflow, pass-through volume OSD and bar popout | Popout layout sized for its content, keyboard operation |
| Bluetooth | Discovery, pairing and device controls | Unified settings presentation and adapter lifecycle checks |
| Media | Native MPRIS panel and guarded transport, seek and volume | Dashboard composition and artwork |
| Notifications | Server, history, actions, images, fullscreen suppression and click-through popup toasts | Center, DND, explicit handover from the running server |
| Tray | StatusNotifier and menu controllers | Bar integration and menus at each output scale |
| Dashboard | Battery, workspace, media, authoritative Emacs task cards, a System tab (CPU, memory, load, uptime from `/proc`) and an Open-Meteo Weather tab for a configured location | Artwork and explicit task actions |
| Network | Native NetworkManager inventory, paged access points, security-bound connection requests and bar status | Enterprise authentication and saved-profile editing |
| Display | Lossless declared settings, guarded preview/keep/revert, session recovery and asynchronous brightness inventory | Native mutation checks |
| Wallpaper | [`hearth-wallpaper`](wallpaper.md) paints the selection on every output and follows Burl's until set; `hearth panel wallpaper` picks from thumbnails | Video wallpapers |
| Tailscale, Syncthing, Guix | [Panels](services.md#tailscale) for Tailscale status, connection and exit node; Syncthing folders and devices; and detached Guix maintenance actions from Burl's configuration | Bar status indicators and native interaction checks |
| Lock | `hearth-lock`: ext-session-lock on every output, PAM supervisor unlock, nested-compositor unlock test; `hearth-idle` idle stages and lock-before-sleep | Woodland visual parity, fingerprint and physical checks at both output scales |
| Capture | Screenshot/area/color workers, panel suspension, private history and save/delete confirmation, screen and region recording, screen-share picker | Native capture/clipboard action checks |
| Utilities | Clipboard history and emoji reuse launcher editing and selection; catalog glyphs use bundled font fallback; read-only keybind cheatsheet; reminders panel over the Emacs task observer; session panel with confirmed logout, suspend, reboot and power off | |

Implementation is grouped into input/responsiveness, reusable controls,
desktop panels, bar/popups, and session services. Integrate each group before
running the shared build and review gate. Keep Quickshell available until the
replacement covers the enabled host features.

Independent agent windows and launcher utilities share the native host and
existing conversation and launcher models. Clipboard history uses `cliphist`;
emoji search uses Burl's catalog. Window startup, shutdown and permission-target
identity remain part of their integration gate.

The keybind cheatsheet reads the file named by `--keybinds FILE` (or `keybinds`
in the config root's `settings.json`; `$XDG_STATE_HOME/hearth/keybinds.json`
otherwise), which the compositor configuration generates, since Lua callbacks
do not retain descriptions in `hyprctl binds`. It never executes a binding.

The reminders panel renders the Emacs task observer (`hearth-tasks --observe`)
and offers four actions, each a fixed `emacsclient -e` call into the Emacs task
API: toggle clock-in reminders, toggle Pomodoro on clock-in, end break and clock
out. Rendering never advances a task phase or changes its preferences.

The session panel offers lock, logout, suspend, reboot and power off through
`hearth-desktop`, which maps each action name to a fixed command: `loginctl
lock-session`, Hyprland's exit dispatcher, and `loginctl suspend`, `reboot` and
`poweroff` through elogind. Everything except lock requires
an explicit Confirm step; Escape or Cancel abandons it.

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
