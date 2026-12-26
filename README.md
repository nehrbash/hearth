# Hearth

A native Rust scene graph and Weft workspace UI. Rust owns rendering and
animation; Scheme supplies scene and workspace changes outside the frame loop.

```sh
guix shell -m manifest.scm
cargo run -- --frames 120
cargo clippy --all-targets -- -D warnings
scripts/test
```

Development and test builds keep line-number backtraces and incremental caches;
`cargo clean` reclaims the disk they use. Use `CARGO_PROFILE_DEV_DEBUG=2` when variable
inspection is needed. Run `cargo clean` after toolchain or build-profile changes
to remove obsolete artifacts.
`scripts/test` runs the Rust programs and Guile suites in parallel, but at most two
that open a Vulkan device, since concurrent initialization can stall. A failed
test runs again alone and is listed as flaky if it then passes. `--only TEXT`
selects tests by name. `cargo test` still works and runs serially.

Prefer one test of a behaviour that could plausibly break over several of its
details. A test that waits on a clock takes a short deadline as a parameter.

The demo opens a nonexclusive 480×320 layer-shell surface named `hearth` at
the top right. Without `--frames`, it remains open and redraws on configure;
finite runs use compositor frame callbacks. It reports the Vulkan adapter and
presented frame count. Quickshell remains running.

The manifest supplies Cargo, Clippy, rustfmt, GCC, Wayland and Vulkan loader.
`.cargo/config.toml` selects GCC; do not use `-Zbuild-std` on Guix. The host must
supply its matching GPU driver and a Vulkan ICD. On Guix System the default
profile already exposes these. If Vulkan cannot find the NVIDIA ICD, set
`VK_DRIVER_FILES` to the host profile's `share/vulkan/icd.d/nvidia_icd.x86_64.json`.

Retained scenes support ordered Rect, Text and Path nodes, translated Group and nested Clip nodes.
[Vector paths](docs/paths.md) use bounded cached Lyon fill/stroke meshes.
`Scene::replace` validates an entire update before applying it; identical updates
stay clean. Colors are linear RGBA and both native and snapshot targets use sRGB.

```sh
cargo run -- --scene
cargo run -- --snapshot artifacts/scene.png
cargo test --test snapshots
```

Static surfaces wait for compositor events without requesting frame callbacks.
`--frames COUNT` explicitly enables repeated rendering for a finite benchmark.
The GPU snapshot test compares decoded RGBA pixels exactly with
`snapshots/m1-scene.png`; a failure writes `artifacts/m1-scene-actual.png`.
Update a baseline explicitly with `cargo run -- --snapshot snapshots/m1-scene.png`
and inspect it at 1× before committing. GPU tests fail if Vulkan is unavailable.

`Prop<T>` supports immediate, eased tween and analytic spring transitions, with
`Px`, `Rgba`, `Seconds` and `Phase` units. Retargeting preserves spring velocity.

```sh
cargo run -- --animate
cargo run -- --animate --frames 180 2> artifacts/frame-times.log
cargo run -- --animation-snapshots snapshots
```

The animated demo advances from Rust's monotonic clock on compositor callbacks.
It stops requesting frames when its spring settles. The finite benchmark keeps
rendering to its explicit frame count and logs each actual interval. Animation
snapshots sample the same spring at 60 Hz at 0, 0.15, 0.5 and 2 seconds; the GPU
tests compare all four PNGs exactly.

## Interactive Scheme widget

Use `hearth --window "Title" --size 744x784 --min-size 360x240 --ui-socket SOCKET
--channel NAME --stage-control CONTROL_SOCKET` for a compositor-managed window. Window and
fullscreen stage presentations share scene updates, native input, clipboard,
frame inspection and suspension. The compositor owns window placement and
resizing; Escape or a window-close request ends the window process. Service
panels declare a 744×784 minimum to keep text and controls readable.

`hearth panel NAME` opens a desktop service window. Application and window
launchers use fullscreen overlays. Another panel invocation dismisses the
current panel. The shared workspace stage has separate sockets and lifecycle.

Run the renderer and the dedicated UI process in separate terminals:

```sh
mkdir -p -m 700 "$XDG_RUNTIME_DIR/hearth"
cargo run -- --ui-socket "$XDG_RUNTIME_DIR/hearth/ui.sock" --channel widget
```

```sh
guile --no-auto-compile -L scheme scheme/widget.scm \
  "$XDG_RUNTIME_DIR/hearth/ui.sock" --control "$XDG_RUNTIME_DIR/hearth/control.sock"
```

Click Increment or Toggle. Scheme owns their behavior; Rust owns hover/press
transitions and the frame loop. The persistent connection carries keyed patches,
acknowledgments, inspection, input and GPU submission receipts. `--listen` is an
alias for `--ui-socket`; its default channel is `widget`.

The optional control socket evaluates one expression in the dedicated widget
process. For example, change the counter and publish its nodes:

```sh
guile --no-auto-compile -L scheme -c '
(use-modules (ui))
(let ((port (socket AF_UNIX SOCK_STREAM 0)))
  (connect port AF_UNIX (cadr (command-line)))
  (ui-write-json! port (list (cons "code"
    "(begin (set! counter 10) (publish-widget!))")))
  (write (ui-read-json (ui-reader port))) (newline)
  (close-port port))' "$XDG_RUNTIME_DIR/hearth/control.sock"
```

The same entry point can redefine `on-activate` or wrap it with advice. This
socket is private and separate from both Weft and the renderer's data protocol.
The [protocol reference](docs/protocol.md) defines the wire contract;
[validation results](docs/validation.md) record the native interaction and latency
checks. The [ADR review](docs/adr-002-review.md) records the critique that motivated
the protocol acceptance tests.

## Weft zones

```sh
cargo run -- --zones fixtures/weft-zones.json --snapshot artifacts/zones.png
mkdir -p -m 700 "$XDG_RUNTIME_DIR/hearth"
cargo run -- --listen "$XDG_RUNTIME_DIR/hearth/ui.sock" --channel weft
# In another terminal, outside the render process:
guile -L scheme scheme/live.scm "$XDG_RUNTIME_DIR/hearth/ui.sock"
```

The panel shows typed text, metric, table and wiring data. Text uses Glyphon and
Cosmic Text, with bundled licensed DejaVu and Noto Color Emoji fonts for
consistent native measurement and deterministic snapshots.
Long tables and excess zones have explicit preview limits. The socket wakes the
Wayland loop only when data arrives; Scheme never runs in a frame callback.
SIGINT/SIGTERM close the surface and remove the owned socket. Existing sockets
are never overwritten. See [the protocol](docs/protocol.md) for limits and bindings.

`cargo test --test zones_snapshot` compares `snapshots/w0-zones.png` exactly.
Regenerate it explicitly with the fixture command above targeting that path,
then inspect the PNG at 1×. The live producer needs Guile, guile-json and the
installed Weft CLI. It reads application data and installs temporary trusted watch/advice hooks,
which it removes on shutdown. The panel does not approve effects or claim
terminal leases.

The producer waits for persisted-state inotify changes and consults trusted
Weft watches/notices. This is a persistence adapter, not a native stream from
the isolated broker. Socket replacement triggers a new baseline. To mirror a
renderer channel back into Weft, run a separate best-effort subscriber:

```sh
guile -L scheme scheme/mirror.scm "$XDG_RUNTIME_DIR/hearth/ui.sock" widget
```

It stores the latest update as `hearth-mirror-widget`, including observation time
and availability. Oversized updates become an unavailable summary; later bounded
updates recover. A blocked Weft evaluator does not block the widget process.

Animated inputs have magnitude at most 1e12. Spring frequency (Hz) and damping
ratio must each lie in 1e-6..=1e6; tolerance is finite and positive. Scene updates
validate accumulated translations and extents before replacing the visible tree.

## Activity

```sh
cargo run -- --state fixtures/weft-activity.json --view activity --snapshot artifacts/activity.png
cargo run -- --view activity --listen "$XDG_RUNTIME_DIR/hearth/ui.sock" --channel weft
guile -L scheme scheme/live.scm "$XDG_RUNTIME_DIR/hearth/ui.sock" --activity
```

Activity shows session host and delivery, watch targets, retained notices and
terminal lease holders. Missing host information is explicit; lease expiry is
unavailable in the current Weft API. Notices cover current watch subscribers
within Weft's bounded history. An inspection warning is not an empty inventory.
The snapshot carries separate generations for trusted activity and owner effects.
Previewed collections report hidden rows with `+N more`; diagnostics preserve
relevant failures without displaying raw Scheme records. Run exporter checks with
`guile -L scheme tests/activity_export.scm`.

## Owner decisions

```sh
cargo run -- --state fixtures/weft-owner.json --view owner --snapshot artifacts/owner.png
cargo run -- --view owner --legacy-listen "$XDG_RUNTIME_DIR/hearth/owner.sock" --owner-controls
```

Owner views default to read-only. The control example requires a v1 producer
using `(hearth-send! socket snapshot)` from `scheme/hearth.scm`, with fresh
`activity` from `(hearth-activity)` and increasing revisions. `scheme/live.scm`
uses v2 and cannot feed this legacy socket. To inspect live proposals without
controls, use `--view owner --listen SOCKET --channel weft` with `live.scm --activity`.

`--owner-controls` enables explicit pointer
press/release decisions through `weft owner`; render updates cannot issue commands.
Proposals use escaped text so control characters remain visible. Approval is
disabled when the complete proposal does not fit. Rejection remains available
for pending proposals. Interrupted proposals require a fresh proposal in Weft.

The UI checks the displayed broker generation, exact content and pending state,
and allows one request at a time with no automatic retry. Weft checks generation
and exact content atomically at the decision boundary. This requires a matching
Weft CLI and broker with `decide-generation`; older deployments fail closed and
must be upgraded by the owner. Hearth never retries through the legacy unguarded
route. Closing the view does not revoke a submitted request. Broker responses are not proof of successful external effects; receipts
arrive through subsequent state snapshots. Tests use mocked executors only.

Text nodes preserve painter order across rectangle and text batches. Labels support
clipping, word wrapping, and single-line ellipsis at shaped grapheme boundaries.
Bundled fonts cover the mixed-script fixtures; system-font fallback is an explicit
TextSystem option. `tests/text_scene_snapshot.rs` exercises translation, nested
clipping, Arabic/Hebrew, combining marks, and overpainting at native resolution.

Retained Shader and Layer nodes render at local bounds, obey ancestor clips,
and compose in scene order. Layers render their children into transparent targets;
blur uses two GPU passes. Shader uniforms are Rust data. Invalid nested WGSL is
rejected before clearing the previous frame. Resource limits, the custom fragment
contract, and Burl asset provenance are in [effects](docs/effects.md).

## Workspace bar

```sh
cargo run -- --workspaces
cargo run -- --workspaces --monitor DP-1
cargo run -- --workspace-state fixtures/workspaces.json --monitor DP-1 --snapshot artifacts/workspaces.png
```

The vertical bar follows Hyprland workspace events on a worker thread.
It shows fixed slots 1–7, occupancy, the active workspace on its actual output,
other-monitor markers, and additional named/special workspaces. Empty input
regions pass pointer events through. A 60-pixel exclusive zone reserves its full
height at the right edge, alongside Burl’s existing left bar. Click a slot to
focus its workspace. Existing workspaces stay on their current monitor; empty
slots open on the bar's output. Dispatch revalidates the compositor and workspace.

Compositor discovery matches the current Wayland display. An ambiguous match
requires `--hyprland-instance SIGNATURE`. Snapshot requests are bounded; a lost
connection is shown explicitly while reconnecting to the same instance. Monitor
selection with `--monitor NAME` works for native bars and headless snapshots.
A native bar binds the named Wayland output and fails if it is missing; without
`--monitor`, the compositor chooses placement. Run one process per output to
show independent bars. The workspace strip uses Burl’s tarot atlas, graded bark and branch ornaments.
Occupied sockets show window counts; application-specific icons and popout
behavior remain separate integrations. Asset provenance and QML capture recipes
are in [woodland assets](assets/woodland/README.md).

## Scheme scenes and reactive widgets

```sh
cargo run -- --view scene --legacy-listen "$XDG_RUNTIME_DIR/hearth/scene.sock"
guile -L scheme scheme/scene-demo.scm "$XDG_RUNTIME_DIR/hearth/scene.sock"
cargo run -- --view scene --state fixtures/scheme-scene.json --snapshot artifacts/scheme-scene.png
```

The `(scene)` module constructs retained scene data for the legacy v1 socket.
The dedicated widget above uses the v2 keyed protocol. `--view scene` uses a 640×400 demo surface.
The Rust `SceneBuilder` composes nodes; `BoundScene` connects signals to validated
scenes. Signals coalesce, unchanged values stay clean, and disposing an owner
releases its computations. A panicking computation is disposed before unwinding.
The fixture proves identical Scheme/Rust trees for status, metric and session
widgets; two PNGs verify a signal-driven update without manual invalidation.

## Workspace conversations

The shared stage controller and its overlay are described in
[docs/stage.md](docs/stage.md) and [docs/stage-overlay.md](docs/stage-overlay.md).

Click an agent in the stage's participant list to open its existing conversation
in an independent native window. History, tool activity, drafts and permission
requests stay private. A busy conversation controlled elsewhere is read-only;
an idle one can receive a prompt. The controlling window can cancel its turn
and answer its permission requests.

Close, Escape, and the compositor close button hide a conversation that has a
draft, an outstanding request, or an owned running turn. Its controller keeps
polling; clicking the participant or **Open chat** reopens the same conversation.
**Chat needs you** identifies retained permission requests. Approvals require a
fresh visible frame after reopening. Hidden idle windows without drafts detach
and exit. Up to four visible or hidden windows are retained; opening another
never evicts a draft or abandons a running turn. If the stage disconnects, a
hidden retained window reappears so its conversation remains accessible.
Connection loss preserves the draft and offers **Reconnect** for the same session.
A prompt whose outcome is uncertain is restored for review and never resent
automatically. **Discard draft** clears only the local composer.

Conversation content is excluded from shared stage data, agent inspection,
renderer exports and screenshots. Stage inspection resumes after the renderer
acknowledges a public frame.

## Host services

`hearth panel apps` opens application search; `hearth panel windows` opens the
window switcher. Type to filter, use the arrow keys to select, and press Enter
to open the selection. The same panel host provides `audio`, `bluetooth`,
`media`, `tray`, `notifications`, `network`, `display`, `capture`, `dashboard`,
`cheatsheet`, `reminders` and `session` views. `reminders` acts through
`emacsclient`; `session` asks for confirmation before logout, suspend, reboot or
power off. `hearth panel clipboard` filters clipboard history locally; `hearth panel
emoji` searches the bundled catalog. Enter copies the selected entry. Clipboard
deletion and clearing require confirmation.
Escape closes the panel. Invoking another panel command while one is open dismisses it.

The notification view connects to an existing Hearth notification server; it
does not replace the session's notification owner. Quickshell can remain
running alongside these panels. The [parity checklist](docs/desktop-parity.md)
tracks the remaining desktop replacement work.

Native text inputs support Ctrl+V through Wayland. Paste is bounded to 256 KiB
and discarded if the destination changes before it arrives. The conversation
composer and launcher support native selection geometry, clipboard copy/cut,
and grapheme-aware cursor movement. IME composition remains incomplete.

The [service adapter](docs/services.md) publishes read-only Hyprland monitor/workspace
state and UPower battery state to Weft, independently of the frame loop.

The [Bluetooth controller](docs/bluetooth.md) adds native device controls and
explicit pairing prompts, backed by a persistent BlueZ worker and Scheme UI.
