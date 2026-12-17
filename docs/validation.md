# Validation evidence

## Native desktop integration

The desktop integration gate covers ordinary service windows, shared native
button focus, launcher icons and search ranking, the service stream supervisor,
bar status and the Emacs task observer. Strict all-target Clippy passed. The
Rust suite passed 377 tests, including utility cancellation, stale selections,
emoji shaping and exact snapshots. The added retained-window lifecycle check
also passed with all eleven native stage checks.

Ten desktop panels presented and closed on the owner's live compositor, as a
manual check. Renderer loss
ends their controllers; shutdown signals are recorded outside callback error
handlers so cleanup cannot be swallowed as a backend failure. This check opened
read-only views and performed no service actions. The ordinary-window fixture
also preserved its scene across suspend/resume and closed cleanly.

Dashboard workspace and task fixtures were inspected at 720×760, scale 1.
Their shared synthetic envelopes are in `tests/dashboard-fixtures.scm`; generate
nodes with `tests/dashboard_fixture.scm` and render with `hearth stage snapshot`.
The task countdown follows the Emacs snapshot timestamp without changing its
phase. These renders establish layout coverage, not complete Burl visual parity.

All six review scopes ran. Verified findings addressed worker exit/result races,
bounded shutdown, icon lookup work on the request path, native focus redraws,
stale typing during cosmetic patches, tray image reuse and authoritative task
state. The integration does not retire Quickshell; the remaining gate is in
[desktop parity](desktop-parity.md).

Scheme suites use a fresh `XDG_CACHE_HOME` and disable automatic compilation in
fixture subprocesses. `--no-auto-compile` alone still permits old cached record
accessors, and compilation inside a timed fixture obscures the behavior it tests.

Clipboard and emoji fixtures were inspected at 720×760, scale 1; generate them
with `tests/launcher_fixture.scm`. The synthetic clipboard view also presented
and closed on the compositor. The clipboard backend was replaced with a fixture;
no real clipboard contents or history were changed.

The additional review pass found and fixed stale clipboard row identities,
cross-provider failure handling, helper descendant cleanup, repeated JSON
encoding, and permission controls whose keys survived a changed request.
Conversation controls share one adapter and reject activations from a frame
whose replacement is still awaiting acknowledgment. Text layout and process
launching use Guile's native spawn API, including calls from worker threads.

| Review scope | Verified findings | Coverage limit |
| --- | ---: | --- |
| Correctness | 7 | Real agent prompts and permissions were not exercised |
| Security | 1 | Synthetic clipboard and conversation data only |
| Architecture | 1 | Per-window resource lifetime needs native checks |
| Simplification | 2 | No long-running performance benchmark |
| Tests | 2 | Focused fixtures and cleanup assertions |
| Design | 1 | Retained controller design requires lifecycle evidence |

The design review rejected terminating a controlling chat on window close:
Weft would abandon its controller and decline subsequent permissions. Window
visibility must remain separate from draft and broker attachment lifetime.

Latency targets and the final-state soak passed using `target/release/hearth`
on the local NVIDIA GeForce RTX 3070 Ti/Vulkan renderer, on output DP-3 at 60 Hz.
The widget and Weft push proofs used the debug binary. Measurements time receipt
of GPU submission reports, not physical display scanout or input-to-photon
latency. They describe this run, not a cross-machine performance guarantee.

## Persistent channel latency

[Raw results](../artifacts/channel-latency.jsonl) contain 200 samples per payload
size. The producer changes one rectangle and carries padding in `data`; this
measures transport, parsing and submission with large messages, **not complex
node-tree layout or text shaping**.

| Actual JSON bytes | Scheme change → submit receipt p50 | p99 | Decode/validate p99 |
| ---: | ---: | ---: | ---: |
| 4,096 | 0.387 ms | 10.522 ms | 0.018 ms |
| 65,536 | 3.612 ms | 4.627 ms | 0.103 ms |
| 1,046,528 | 50.110 ms | 55.529 ms | 1.067 ms |

The 64 KiB p99 of 4.627 ms is below the 21.67 ms acceptance threshold
(one 60 Hz frame plus 5 ms). The near-1 MiB decode/validate p99 of 1.067 ms is
below its 10 ms threshold. The near-1 MiB end-to-end submit-receipt p99 is 55.529 ms; it does
not meet the smaller-message latency target. This payload reserves space below
the 1 MiB protocol ceiling for message and channel-state overhead.

The timer starts in the dedicated Scheme producer before constructing and
serializing each patch. It ends when that producer receives the matching
`presented` receipt, including the return IPC trip. This conservatively measures
change-to-submit-receipt, not the exact GPU submission instant. Renderer-side timing starts on the I/O worker and ends at
submission reporting. An `applied` acknowledgment alone is not presentation.

Reproduce with the native renderer and producer in separate terminals:

```sh
mkdir -p -m 700 "$XDG_RUNTIME_DIR/hearth"
cargo run --release -- --ui-socket "$XDG_RUNTIME_DIR/hearth/bench.sock" --channel bench
```

```sh
guile --no-auto-compile -L scheme tests/channel_latency.scm \
  "$XDG_RUNTIME_DIR/hearth/bench.sock" bench 200 60
```

The script reports results without asserting a latency threshold, so a slow run
still produces evidence for investigation. It does assert final-state delivery.

## Three-channel soak and memory

Three independent producer connections sent 60 updates per second per channel
for 60 seconds: 3,600 updates each. There were zero missed sender deadlines.
Final inspection matched every channel's sequence and data, and the displayed
channel's final submission receipt matched. Intermediate renderer states may
coalesce; this test does not require every accepted state to become a frame.

[RSS samples](../artifacts/channel-benchmark-memory.json) show 256,232 KiB from
14 seconds through the final sample at 71.02 seconds. The observed warmup peak
was 262,212 KiB. This is a bounded-duration stability observation, not proof of
unlimited-runtime memory behavior.

## Dedicated Scheme behavior and Rust animation

[Native interaction evidence](../artifacts/widget-live-proof.json) records the
counter changing from 0 to 1 after a click, then to 11 after redefining its
activation handler, followed by a toggle from false to true. The same producer
epoch remained connected throughout. The native before/after PNGs were inspected
at 1×: [before](../artifacts/widget-native-before.png),
[after](../artifacts/widget-native-after.png).

With the Scheme process deliberately sleeping for two seconds, the renderer's
frame count advanced from 145 to 193: 48 additional frames. The counter stayed
at 11 while Scheme was blocked and became 21 after it resumed. This verifies
that local Rust transitions do not wait for Scheme; application behavior still
waits for its Scheme handler. See [blocked-process evidence](../artifacts/widget-blocked-scheme.json).

## Weft persistence adapter

[Push/restart evidence](../artifacts/weft-push-proof.json) records a real workspace
mutation reaching the renderer in 346.230 ms total, including the 72.707 ms
mutation command; the remaining interval after that command returned was
273.523 ms. Idle observation produced no updates before or after the mutation.
A renderer restart changed session identity and received a new baseline with the
marker restored. Marker removal also propagated.

The adapter exited cleanly and removed its four watches, one advice, two saved
entries and two bindings; all final registration counts were zero. Both renderer
runs exited successfully and their socket was removed. The separate
[activity-view proof](../artifacts/weft-activity-push-proof.json) also passed
automatic push, idle silence, restart baseline recovery and registration cleanup.

This path uses inotify on persisted state plus trusted watches/notices. The
isolated broker has no native notification hook; these numbers do not establish
performance for a native Weft event stream, nor do the direct 64 KiB channel
numbers include Weft inspection subprocesses.

## Best-effort Weft mirror

[Mirror evidence](../artifacts/mirror-proof.json) verifies observation timestamps,
startup unavailability and recovery. An oversized sequence-2 update produced a
bounded unavailable summary preserving its identity and reason; the subscriber
stayed connected, and the smaller sequence-3 update restored available state.
Renderer EOF and mirror shutdown marked the saved state unavailable while
preserving the last observation timestamp. The publication budget is 120 KiB.

## Layout timing

`cargo test --release --lib layout::tests::timing -- --ignored --nocapture` lays
out a 501-node panel: 125 rows, each a row group with a fixed square and two
measured text leaves. On the Ryzen 7 7700X host (release build; layout is CPU-only), 200
samples gave cold 5.0 ms including font loading, warm full layout p99 0.61 ms,
and one changed leaf p99 0.65 ms. The full-layout budget of 2 ms passes. The
one-leaf budget of 0.5 ms does not: each commit rebuilds the Taffy tree, so only
text measurement is cached. A persistent tree that marks changed nodes dirty is
the incremental-update work that follows.

## Automated checks

The recorded final check run passed strict Clippy, 220 Rust tests including GPU
snapshot comparisons, and ten Guile suites: activity export, service export,
UI client, Weft watches, mirror, Bluetooth UI, Notifications UI, Audio UI, Tray UI and PAM UI. Focused checks cover atomic invalid updates,
producer ownership, disconnect/reconnect, more than 64 epochs, optional fields,
partial input, bounded clients/queues, input routing and presentation identity.
The UI client suite includes live handler redefinition/advice and 70 renderer
reconnects. The [retained ADR critique](adr-002-review.md) remains the historical
review, not a claim that its original deficiencies still describe the current API.


## Notifications

Twelve private-bus backend tests cover ownership refusal, replacement, actions,
expiry, bounded persistence, slow clients and process cleanup. Scheme tests
exercise generation-bound controls, retired button keys, paging and privacy.
Four new PNGs cover active/history/DND layouts and retained RGBA images; all
were inspected at 1× and compared exactly by the GPU tests.

The [native smoke evidence](../artifacts/notifications-native-proof.json) records
an actual private-bus notification reaching the native 720×760 Scheme panel and
Weft publisher. Renderer, controller and server exited successfully and removed
their sockets. The test made no notification-name request on the host bus.

## PipeWire

The private daemon fixture supplies synthetic sink/source nodes and default
metadata without hardware or session-manager modules. Tests independently read
back volume, mute and configured defaults; reject stale session/serials; reconnect
after server loss; and stop with partial input or blocked output. State tests
cover perceptual scaling, bounds, capabilities and identity checks.

Four Scheme-generated PNGs cover outputs, inputs, applications and unavailable
state. All were inspected at 1×. Effective and requested defaults are distinct,
and inventories show paging counts. The [native smoke evidence](../artifacts/audio-native-proof.json)
records two private audio nodes reaching the 720×760 panel and Weft publisher,
with clean process and socket teardown and no host audio mutations. Physical
hardware route controls are implemented but were not exercised on the owner's
audio devices during this validation.

## SystemTray

Private-bus tests cover watcher coexistence, registration/removal, owner-pinned
controls, both KDE and freedesktop interfaces, ARGB conversion, menu revision
and content-epoch guards, reconnects and blocked-output shutdown. Icon tests
exercise PNG normalization, SVG alpha, disabled resource references and bounds.

The item, menu and unavailable PNGs are generated by the Scheme controller and
compared exactly. They were inspected at 1×, including overflow counts and
check/radio/separator/disabled menu entries. The [native smoke evidence](../artifacts/tray-native-proof.json)
records an empty private tray reaching the 720×760 panel, a second observer
preserving watcher ownership, Weft publication and clean socket teardown.
Item actions and menus are exercised by separate private-bus mocks; no watcher
ownership was requested on the host bus.


## PAM

Eight private-policy tests compile a synthetic PAM module without touching host
policy. They exercise all conversation styles, authentication/account denial,
PAM_USER changes, stale/duplicate replies, deadlines, crash/cancel, parent death,
backpressure and helper-process cleanup. A permissive private `other` policy
cannot authorize a missing explicitly selected service. Three model tests cover
bounds and identity, and Scheme tests cover masked input, privacy, prompt replay,
publication filtering and SIGTERM/SIGINT cleanup.

Three Scheme-generated PNGs show idle, masked response and account denial.
They were inspected at 1× and pass exact comparisons. The
[native smoke evidence](../artifacts/pam-native-proof.json) records the idle
720×760 panel, sensitive-channel metadata, Weft publication and unavailability
on clean shutdown. No authentication attempt or compositor lock change occurred.
The [security review](pam-security.md) records the checked boundary and fixes;
[PAM usage](pam.md) documents the ASCII-only keyboard and separate session-lock
integration. ADR-011 remains Proposed for owner review.


## Notification desktop integration

Three fake-Hyprland tests cover visible normal workspaces (including negative
named IDs), maximized/hidden/special exclusions, fragmented events, disconnect,
reconnect and suppression that manual controls cannot override. Source loss
suppresses popups and reports unavailability; a valid observation restores the
automatic state. Existing worker shutdown fixtures disable compositor discovery.

Four image-resolution tests cover inline precedence, alpha, local file URIs,
private theme paths, remote-resource refusal and malformed/oversized/FIFO
fallback. A private-bus delivery test verifies modern image hints override local
references, which override deprecated icon_data. Four Scheme-generated notification
PNGs were compared exactly and inspected at 1×, including automatic suppression.

The [native integration evidence](../artifacts/notifications-integration-proof.json)
records a local PNG reaching the 720×760 panel, live read-only Hyprland discovery,
sanitized Weft publication and clean controller/renderer/server teardown. The
notification bus was private; no host notification ownership or compositor
mutation occurred. The implementation review found no blocking issues.
ADR-012 remains Proposed for owner review.


## Real-window gate

`tests/real-window.sh` runs the suites that open native windows
(`stage_overlay`, `conversation_host`, `conversation_window_lifecycle`) inside a
private nested Hyprland whose window is hidden from the owner's outputs. Any
other command can run the same way:

```sh
tests/nested-hyprland.sh cargo test --release --test stage_overlay
```

The harness starts Home's `Hyprland` (Cellar builds lack the host GPU
transformation) on the Wayland backend with a private `XDG_RUNTIME_DIR` under
`/tmp`. Aquamarine has no headless primary backend, so a parent session is
required. The parent window has class `aquamarine`; a parent window rule sends it
to a special workspace without focus, and the harness also moves it there by PID
(`HEARTH_NESTED_WORKSPACE`, default `special:hearth-tests`). It waits for the
control and Wayland sockets and exports `WAYLAND_DISPLAY`,
`HYPRLAND_INSTANCE_SIGNATURE` and `HEARTH_REQUIRE_DISPLAY=1` to the command
only. `DISPLAY` and `DBUS_SESSION_BUS_ADDRESS` are unset. A trap kills the
compositor's process group and removes the runtime directory on any exit.
`HEARTH_REQUIRE_DISPLAY` makes the `stage_overlay` Rust tests fail instead of skip
when `WAYLAND_DISPLAY` is missing; the Guile suites ignore it.
`HEARTH_NESTED_KEEP_LOG=PATH` keeps the compositor log of a failed run.

Not covered: the real compositor's multi-monitor layout, the owner's window
rules and plugins, real focus and input devices, scanout and physical
latency, and the NVIDIA direct-scanout path. Ten-panel presentation against
the owner's live session remains a manual check.

## Panel open latency

`tests/bench-panel-open.sh [--runs N]` (N >= 10, default 15) re-runs itself
inside `tests/nested-hyprland.sh` and times the Tailscale and audio popouts on
the real spawn path (`hearth panel NAME` with `HEARTH_PANEL_ANCHOR` set, so the
panel pops out). Click-to-first-presented is measured from just before the spawn
to the first stage `status` reply that reports a presented frame with panel
content, polled over the control socket every millisecond. It reads Scheme from
`git archive HEAD` (override with `HEARTH_SCHEME_PATH`), uses an empty
`XDG_CACHE_HOME` so Guile's ccache cannot compile the uncompiled runs, and
discards one warm-up run per measurement.

Measured on the owner's host (nested Hyprland, 1280x800, NVIDIA, 20 runs, ms):

| stage | p50 | p99 |
|---|---|---|
| Guile load `desktop-ui` (all panels), uncompiled, as spawned | 344.5 | 383.2 |
| Guile load `desktop-ui`, compiled | 20.7 | 25.3 |
| Guile load `(tailscale-ui)` only, uncompiled / compiled | 43.3 / 13.9 | 47.1 / 15.5 |
| Guile load `(audio-ui)` only, uncompiled / compiled | 94.4 / 14.8 | 99.0 / 16.0 |
| Renderer cold start to first frame, no producer | 231.4 | 250.6 |
| End to end, `hearth panel tailscale` | 379.4 | 403.4 |
| End to end, `hearth panel audio` | 593.7 | 1257.6 |

Findings:

- The renderer and controller start in parallel, so end to end is roughly
  `max(renderer, controller) + first frame`. Uncompiled `desktop-ui` load
  (about 345 ms) is the critical path; the renderer (about 230 ms) hides behind it.
- Compiling cuts the full-module load by 94% (345 to 21 ms). After that the
  renderer's 230 ms becomes the floor, so compiled modules would put the
  Tailscale popout near 250 ms.
- `desktop-ui` imports every panel module, so a panel pays for all of them:
  loading only `(tailscale-ui)` is 8x faster uncompiled than `desktop-ui`.
- The audio end-to-end tail (p99 1.26 s, min 389 ms) comes from its workers
  (`hearth-audio`, Bluetooth) starting in the nested session with no PipeWire
  or system bus; the Tailscale spread is 40 ms. Treat the audio p99 as
  worker-startup noise, not renderer or Guile cost.

Resident set of one panel controller, `guile` after `use-modules` of only that
panel's modules (no workers, no connection), against the full `desktop-ui`:

| controller | uncompiled | compiled |
|---|---|---|
| `(tailscale-ui)` only | 19.7 MiB | 17.6 MiB |
| `(audio-ui)` only | 23.7 MiB | 18.3 MiB |
| `desktop-ui` (what spawns today) | 44.5 MiB | 24.2 MiB |

The live controller for either panel is 45 MiB RSS, matching the uncompiled
`desktop-ui` row, so per-panel module loading would roughly halve it. The
renderer is 340 to 350 MiB RSS (wgpu and fonts).

Limits: the nested compositor presents through a parent window, so absolute
present time differs from the owner's outputs; compare runs of this script, not
against wall-clock human latency. Numbers carry the load of the host at run
time.
