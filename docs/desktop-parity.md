# Desktop parity

Burl is the behavior and visual reference. Hearth must pass native interaction
checks at the user's display scale before it can replace the running shell.
Backend availability does not imply a usable desktop surface.

| Area | Available foundation | Remaining acceptance work |
| --- | --- | --- |
| Input | SCTK keyboard, system cursors, native paste, retained hit testing | Clipboard copy/cut, IME composition, native selection geometry, accessibility |
| Workspace | Live participants, private conversations, owner decisions | Verify typing and scrolling latency with long histories and slow helpers |
| Controls | Shared woodland tokens, buttons and editor model | Apply controls across every service panel; keyboard and pointer parity |
| Bar | Hyprland workspaces and woodland assets | Output hotplug, active window, status, clock and popouts |
| Launcher | App search, keyboard selection, GIO launch, guarded window focus | Icons, native cursor geometry, richer search ranking |
| Audio | PipeWire controls and Bluetooth connection workflow | Compact popout, volume OSD and keyboard operation |
| Bluetooth | Discovery, pairing and device controls | Unified settings presentation and adapter lifecycle checks |
| Media | Native MPRIS panel and guarded transport, seek and volume | Dashboard composition and artwork |
| Notifications | Server, history, actions, images and fullscreen suppression | Popup lifecycle, center, DND, explicit handover from the running server |
| Tray | StatusNotifier and menu controllers | Bar integration and menus at each output scale |
| Dashboard | Battery, workspace and media observations | Weather, tasks, performance and composed cards |
| Network and display | Host commands and compositor services | NetworkManager UI, brightness, display settings |
| Lock | PAM attempt service | Compositor session-lock protocol, secure lifecycle and independent security review |
| Utilities | Scene inspection and snapshots | Screenshot/area picker, share picker, settings and cheatsheet |

Implementation is grouped into input/responsiveness, reusable controls,
desktop panels, bar/popups, and session services. Integrate each group before
running the shared build and review gate. Keep Quickshell available until the
replacement covers the enabled host features.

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
