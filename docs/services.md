# Service state

Hearth service workers inspect the host outside the frame loop. `hearth-service`
emits bounded JSON lines; the Scheme adapter publishes data into the isolated
Weft workspace. Rendering never dispatches compositor actions.

```sh
cargo build --bins
target/debug/hearth-service hyprland --once | guile -L scheme scheme/services.scm --once
target/debug/hearth-service hyprland | guile -L scheme scheme/services.scm
```

Run inside `guix shell -m manifest.scm`. The installed `weft` CLI is required.
Continuous Hyprland observations follow workspace events and refresh every five
seconds, rediscovering the compositor for the current Wayland display. Fresh
heartbeats retry publication after a broker outage or restart. This command does
not install or manage a desktop service.

Each version-1 envelope contains `service`, `status`, `observed_at_ms`, `state`
and `error`. Available state contains the compositor instance, monitors and
workspaces. Unavailable state is null and has a diagnostic; it never represents
an empty desktop. Observation times are Unix milliseconds, not a liveness lease.
Consumers must check age if the publisher disappears unexpectedly.

The adapter validates data, quotes it as a Scheme value and writes
`(saved-ref 'hearth-hyprland)`, with symbol keys and lists. A table zone of the
same name presents a compact preview. The saved value retains the full inventory.
Ordinary stream EOF publishes an unavailable observation; `--once` leaves the
single timestamped observation. Killing the adapter prevents that final update.
No service data is evaluated as code. Input is bounded to 1 MiB; publication is
bounded to 120 KiB after Scheme serialization because the Weft CLI accepts its
expression as one OS argument. Oversize publication fails explicitly. Each Weft
command has a ten-second deadline and a one-second forced-stop grace period.

```sh
guile -L scheme tests/services_export.scm
cargo test --test service_stream
```

## Surfaces on every output

`hearth-outputs SPEC.json [--only OUTPUT]...` runs a set of commands on each
connected output, starting them when an output appears and stopping them when it
goes. `--only` limits it to the named outputs.

```json
{"commands": [
  {"name": "bar", "argv": ["hearth", "bar", "--monitor", "{output}"]},
  {"name": "clock", "argv": ["hearth", "run", "clock.scm", "--monitor", "{output}"], "delay_ms": 300}
]}
```

`{output}` becomes the output's name and must appear in every `argv`. Layer
surfaces of one level stack in the order they are mapped, so `delay_ms` puts a
command's surface above an earlier one's. A command that ends is started again
after a wait that grows from one second to thirty.

## UPower

```sh
target/debug/hearth-service upower --once | guile -L scheme scheme/services.scm --once
target/debug/hearth-service upower | guile -L scheme scheme/services.scm
```

UPower is sampled every five seconds through zbus. Each observation runs in a
probe process with a 2.5-second deadline, so a stalled bus connection cannot
trap the publisher. D-Bus method calls also have a 400-millisecond deadline.
Calls target the daemon’s unique bus owner; querying does not activate an absent
daemon. The service publishes `hearth-upower` as saved data and a table zone.

An available daemon with no display battery reports `presence: absent`. A
present display battery carries its kind, charging state, percentage or coarse
charge level, and remaining times. Zero remaining time means unknown; it does
not imply full or empty. Raw enum values preserve unknown future states. A
missing daemon or failed probe reports unavailable with no retained battery data.

The [UPower device contract](https://upower.freedesktop.org/docs/Device.html)
defines percentage as 0–100 and distinguishes coarse levels. The
[root interface](https://upower.freedesktop.org/docs/UPower.html) supplies
`OnBattery` separately from charging state. Power-profile controls and peripheral
battery enumeration are separate extensions.

## MPRIS

```sh
target/debug/hearth-service mpris --once | guile -L scheme scheme/services.scm --once
target/debug/hearth-service mpris | guile -L scheme scheme/services.scm
```

The session-bus adapter discovers existing players without activation and reads
each player's unique owner, identity, metadata, playback status, position,
volume, rate, optional shuffle/loop state and capabilities. An empty player list
is available state; a failed bus or invalid player is unavailable. Snapshots
refresh one second after each observation, with a 2.5-second whole-probe deadline.
State is saved as `hearth-mpris` and shown as a bounded table preview in Weft.

`hearth-service mpris --action` reads one JSON request from stdin. Copy the name
and unique owner from the latest observation:

```json
{"name":"org.mpris.MediaPlayer2.example","owner":":1.42","action":{"action":"play_pause"}}
```

Supported actions are `play`, `pause`, `play_pause`, `stop`, `next`, `previous`,
`seek` (`offset_us`), `set_position` (`track_id`, `position_us`), `volume`
(`value`), `shuffle` (`value`), and `loop` (`value`: `none`, `track`, `playlist`).
Capabilities and owner identity are checked before dispatch; absolute seeking
also binds the current track. Observation never dispatches these actions.

Input is bounded to 16 KiB and 2.5 seconds, execution to another 2.5 seconds.
Cancellation kills and reaps the child; timeout can leave the action's outcome
unknown. Never retry automatically. The command reports execution separately
from subsequent observed playback. Media control tests use private
buses; no real player is changed by tests.

Five private-bus tests cover the eleven actions, owner replacement/loss,
optional and malformed properties, disabled capabilities and empty discovery.
The media PNG is a preview fixture, including its explicit overflow marker.
[MPRIS player specification](https://specifications.freedesktop.org/mpris/latest/Player_Interface.html).

## Bluetooth

The [persistent Bluetooth service and native controller](bluetooth.md) provide
BlueZ observations, discovery ownership, explicit controls and pairing prompts.
Use `hearth-bluetooth --observe` for read-only Weft publication; normal mode
accepts typed UI commands and keeps credentials out of shared state.

## Notifications

`hearth-notifications --socket CONTROL --state HISTORY` starts an independent
notification server. Both paths require private, owned parent directories. It
requests the standard bus name only when free: it neither replaces an incumbent
nor queues for later takeover. `--bus-address ADDRESS` selects a private test bus.

Run `guile -L scheme scheme/notifications-ui.scm RENDERER CONTROL` for the native
720×760 panel on channel `notifications`. Popups, active notifications and history
have separate counts and paging. Controls include actions, dismissal, clearing
groups/history, DND and manual popup pause. A separate native worker follows
Hyprland events and checks active normal workspaces; maximized and hidden-workspace
clients do not count as fullscreen. Manual pause adds to automatic suppression.
An unavailable compositor source conservatively suppresses popups and is shown
explicitly in the panel and Weft. Use `--no-hyprland-fullscreen` on other desktops. Mutation keys bind the
server generation and revision; rejected or uncertain actions are never retried.

A five-second popup lifetime hides the popup without expiring an active item.
Each application keeps its ten newest undismissed notifications; critical ones are never
closed to make room.
Client expiry and dismissal emit closure reasons; resident actions preserve the
item. History is bounded and atomically saved with mode 0600. Restored records
have no actionable callbacks. Transient records are not persisted.

Run `guile -L scheme scheme/notifications-ui.scm --publish CONTROL` separately
for Weft observations. It omits transient records, image bytes and image paths,
limits text and record counts, and exposes withheld/overflow counts. The native
channel is sensitive and excluded from generic scene mirroring. Image precedence
is RGBA image-data, image-path, app_icon, then deprecated icon_data. Absolute
local paths, local file URIs and themed names use the shared tray icon loader:
256 KiB encoded files, bounded PNG/SVG decoding and at most 64×64 output. Missing
or invalid references fall back; remote URLs are never fetched. Inline RGBA
keeps its existing 512×512 bound and is downsampled for the scene.
Only the implemented `body` and `actions` capabilities are advertised.

Popups render as toasts in a stage overlay on channel `notification-popups`:
`hearth --stage --channel notification-popups --ui-socket UI --stage-control OVERLAY`,
then `guile -L scheme scheme/notification-popups.scm UI CONTROL OVERLAY`. Up to four
380×112 toasts stack at the top right; only their bounds take input, and the
overlay is hidden while none show. A click invokes the `default` action or
dismisses; × dismisses; up to two labelled actions get buttons. The channel is
sensitive, so stage inspection refuses it. `tests/notification-popups.sh` runs the
lifecycle in a nested Hyprland.

Private-bus tests cover name refusal, replacement, stale actions, signals,
expiry, persistence, slow subscribers, restart and shutdown. They never acquire
the notification name on the user's session bus.

## PipeWire

The [native audio worker and Scheme controls](audio.md) expose bounded device,
node, volume, mute and default state. Weft observations use `hearth-pipewire`.
Controls bind the current connection and node identity; tests use an isolated
PipeWire daemon with synthetic input/output nodes.

`hearth-audio --observe | guile -L scheme scheme/volume-osd.scm UI OVERLAY` flashes
the default sink's level and mute for 1.5 s on a stage overlay started with
`--channel volume-osd`. The first observation only primes it. The overlay sends
`input_region` `"none"`, so it takes neither pointer nor keyboard input.
`tests/volume-osd.sh` checks it in a nested Hyprland.

## Weather

`hearth-weather` emits `weather` envelopes for the dashboard's Weather tab. It
reads only `$XDG_CONFIG_HOME/hearth/weather.json`
(`{"latitude": 51.5, "longitude": -0.12, "name": "Home", "unit": "celsius"}`;
`unit` may be `fahrenheit`) and never geolocates. It fetches Open-Meteo with
`curl` (`HEARTH_CURL` overrides the path) every 15 minutes, retries after two on
failure, and repeats the last envelope every five seconds so the dashboard does
not mark it stale. Without the file it reports the missing path as unavailable.

## Screen recording

`hearth-record start [--select | --region WxH+X+Y] [--audio]` runs
`gpu-screen-recorder` at 60 fps on the focused monitor, or on a `slurp`
selection, and saves `~/Videos/Recordings/recording-YYYYmmdd-HHMMSS.mp4`.
`--audio` adds the default output. `stop` sends SIGINT and waits for the file
to finish; `status` prints the running recording as JSON. The state file is
`$XDG_RUNTIME_DIR/hearth/recording.json` (`HEARTH_RECORD_STATE` overrides it),
and `stop` signals the PID only while its command line is still the recorder.
The recorder's stderr goes to `recording.log` beside it, and an early exit
reports its error line. On Guix System the recorder needs
`/run/current-system/profile/lib` for NVIDIA's `libcuda`; `hearth-record` adds
it when `libcuda.so.1` is there.

The capture panel's Record screen and Record region buttons call it with
`--audio`, and switch to Stop recording while one runs.

## Screen sharing

`hearth-share-picker` is an xdg-desktop-portal-hyprland picker:

```
screencopy {
    custom_picker_binary = hearth-share-picker
}
```

It opens the `share` panel with the outputs from `hyprctl -j monitors` and up
to eight windows from `XDPH_WINDOW_SHARING_LIST`, then prints XDPH's
`[SELECTION]/screen:NAME`, `window:HANDLE` or `region:NAME@X,Y,W,H` reply, with
the `r` flag when XDPH passed `--allow-token`. Region runs `slurp` after the
panel closes and converts its global coordinates to the output's. Escape,
closing the window, or five minutes without an answer prints nothing, which
XDPH treats as a cancel. If the panel cannot start, the picker runs the stock
`hyprland-share-picker` with the same arguments.

The panel controller creates the empty reply file named by `HEARTH_SHARE_REPLY`
as it starts and replaces it with the choice; the picker reads it after the
panel exits.

## Tailscale

`hearth panel tailscale` shows the backend state, this node's name, address
and tailnet, health warnings and the peers (online first, eight per page).
Connect/Disconnect runs `tailscale up --timeout=15s` or `tailscale down`; an
exit-node button runs `tailscale set --exit-node=IP`, and only for a peer that
advertises one. `hearth-tailscale` polls `tailscale status --json` every 15
seconds and after each action (`HEARTH_TAILSCALE` overrides the program).

## Syncthing

`hearth panel syncthing` lists folders (state, progress, Scan, Pause/Resume)
and remote devices (connection, last seen, completion, Pause/Resume) on two
tabs. `hearth-syncthing` reads the API key and GUI address from
`$XDG_STATE_HOME/syncthing/config.xml` (`HEARTH_SYNCTHING_CONFIG` overrides the
file, `HEARTH_SYNCTHING_URL` the address) and talks plain HTTP to a loopback
address only, so a GUI with TLS needs the URL override. It refreshes every 30
seconds and after each action.

## Guix maintenance

`hearth panel guix` runs the actions in `$XDG_CONFIG_HOME/hearth/guix.json`,
or, without that file, the `guix` object of the file named by `--defaults FILE`
(or `guix_defaults` in the config root's `settings.json`):

```json
{"actions": [{"id": "home", "label": "Rebuild home",
              "command": ["maak", "-C", "$DOTFILES_DIR", "update-home"],
              "confirm": false, "guixSystemOnly": false}]}
```

Arguments expand a leading `~` and `$VAR`; no shell runs. `confirm` asks
first, and `guixSystemOnly` actions appear only on Guix System. The panel
names an action by id; `hearth-guix run ID` runs it detached, so it outlives
the panel, writing `$XDG_STATE_HOME/hearth/guix/status.json` and `log`.
Reopening the panel shows the running action, its phase and the log tail.
Cancel sends SIGTERM to the action's process group. One action runs at a
time. `tests/guix-panel.sh` runs a harmless action in a nested session.

## SystemTray

The [tray worker and Scheme controls](tray.md) cooperate with an existing
StatusNotifier watcher and acquire ownership only when free. Separate native
item/menu controls and sanitized Weft publication share bounded observations.
Use the tray publisher to remove icon bytes before storing `hearth-tray`.

## Tasks

`hearth-tasks --observe` reads the Emacs task snapshot at
`$XDG_CACHE_HOME/sn-tasks-state.json`, falling back to `~/.cache`. The publisher
replaces the file atomically on task and break transitions. Its `generated_at`
timestamp can be old while the state remains valid; the observer emits its own
five-second heartbeat and reports missing or malformed files as unavailable.

Emacs owns task clocks and pomodoro phases. Hearth subtracts elapsed time from
an active countdown and clamps it to zero without advancing the phase. Every
bar output and the dashboard read the same state. Opening the dashboard does
not refresh Emacs, start a clock, or change a break.

## Clipboard and emoji

`hearth-utilities --serve` accepts newline-delimited JSON requests with a
`request_id` and `action`. Clipboard actions are `clipboard-list`,
`clipboard-copy`, `clipboard-delete`, and `clipboard-wipe`; copy and delete
require an `id` from the last emitted inventory. A fresh backend read must still
match that entry before either action runs. Listing and mutations use
`cliphist`; copying pipes decoded bytes directly to `wl-copy`.

`emoji-search` accepts `query` or a `queries` array; `emoji-copy` accepts a
catalog `glyph`. The bundled catalog and its license are in `assets/data/`.
Neither picker publishes its content to Weft or permits renderer screenshots.

Replies carry `type: "result"`, the request ID and a status of `applied`,
`rejected`, or `unknown`. Listings include `entries` and `truncated`; mutation
results never include decoded clipboard contents. Requests cap at 64 KiB,
clipboard listings at 200 entries, and emoji results at 40. Helpers have a
five-second deadline. An uncertain mutation is never retried automatically.
