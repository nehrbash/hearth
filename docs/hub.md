# Hub protocol

`hearth-hub` is one resident process per session that runs each shared service
worker once and relays it to every client: bars, the popout controller, `hearth
hub-cat` publishers and the volume OSD. It never evaluates anything and never
parses a worker line beyond the fields this document names. Secrets, challenges,
global cancels and workers bound to one requester never pass through it; those
stay private to the panel that spawns them.

```sh
hearth-hub [--config DIR] [--socket PATH] [--stall-timeout TIME]
hearth hub-cat SERVICE [--hub PATH]
```

`--config` follows the config-root rules: the default is
`$XDG_CONFIG_HOME/hearth/active`, canonicalized once at start. `--socket` and
`--hub` exist for tests and development.

## Socket

- Path: `$XDG_RUNTIME_DIR/hearth/hub.sock`. `XDG_RUNTIME_DIR` must be set; the
  hub does not fall back to `/run/user/UID`.
- The `hearth` directory is created with mode 0700 if missing. The hub refuses
  to start unless `lstat` shows a real directory, owned by the effective uid,
  with no group or other bits.
- Single instance: the hub takes an exclusive `flock` on `hearth/hub.lock`
  before touching the socket. A second hub exits with status 1. Only the lock
  holder may unlink a stale `hub.sock` and bind a new one, with mode 0600.
- Every accepted connection is checked with `SO_PEERCRED`. A peer with another
  uid is closed without a reply.
- Framing: UTF-8 JSON objects, one per line, terminated by `\n`. Unknown fields
  are ignored within a major version. An unknown client message type gets an
  `error` reply; the connection stays open.

## Handshake

The client speaks first, within 2 s of connecting:

```json
{"type":"hello","major":1,"client":"bar-DP-1"}
```

`client` is a label of 1–64 printable bytes, used only in logs. The hub replies:

```json
{"type":"hello","major":1,"instance":"9f2c…","subscriber":7,
 "services":[{"name":"audio","class":"shared-actions","policy":"resident",
              "generation":3,"state":"running"}]}
```

- `major` mismatch: the hub replies `{"type":"error","reason":"major"}` with its
  own `major` and closes.
- `instance` is 32 hex characters from the OS random source, fixed for the
  hub's lifetime. Generations are comparable only within one instance. A client
  that reconnects and sees a new instance must discard every generation it
  holds. Subscriptions and leases always belong to one connection, so a client
  resubscribes after any reconnect.
- `subscriber` is this connection's number `n`, unique within the instance and
  never reused. Numbers above 4294967295 are refused, which bounds the id prefix
  below to 12 bytes.
- Any message before `hello`, or no `hello` within 2 s, closes the connection.

## Service classes

Every service has exactly one class, which decides its routing:

| Class            | Worker mode                            | Client operations                          | Carries                          |
|------------------|----------------------------------------|--------------------------------------------|----------------------------------|
| `shared`         | `--observe`, or no stdin protocol      | `subscribe`, `unsubscribe`                 | observations                     |
| `shared-actions` | normal mode, stdin open                | `subscribe`, `unsubscribe`, `action`       | observations, results            |
| `lease`          | normal mode, stdin open                | `lease`, `release`, `line`                 | one lessee's ordered lines       |

## Message classes

Every frame the hub sends belongs to one delivery class:

| Message class   | Delivery                                                                                                                    |
|-----------------|-----------------------------------------------------------------------------------------------------------------------------|
| observation     | Latest only. One pending slot per subscriber and service; a newer one replaces the pending one. Replayed on subscribe.       |
| event           | Ordered and never dropped. Overflow disconnects the receiver rather than dropping one.                                      |
| result          | An event delivered only to the requester. Exactly one per request.                                                          |
| challenge       | Requester only, carries a secret or a prompt. Never carried by the hub; it exists only on a private worker's pipe.          |

Observations are coalescable because each one is a complete state. Everything
else is lossless. A client must not assume an order between a result and an
observation; the observation is the authority for current state.

## Shared services

```json
{"type":"subscribe","service":"network"}
{"type":"unsubscribe","service":"network"}
```

- On `subscribe` the hub at once sends the retained observation, if any, with
  `retained:true`. Otherwise it sends `unavailable`.

  ```json
  {"type":"observation","service":"network","generation":2,"retained":true,"body":{"version":1,"service":"network","status":"available","observed_at_ms":1765900000000,"state":{},"error":null}}
  {"type":"unavailable","service":"network","generation":2,"error":"No observation yet"}
  ```

- Later observations carry `retained:false`. `body` is the worker's line,
  spliced as received.
- A worker line is an observation only if it is a JSON object with a string
  `service`. Its value need not equal the hub service name: `audio` publishes
  `pipewire` envelopes. Clients subscribe by hub name.
- The hub retains the latest observation per service and generation. A worker
  `status:"unavailable"` envelope is an ordinary observation and is retained.
- Any other line from a `shared` worker is logged, at most once per service per
  10 s with a count, and dropped. It never stops the worker.
- Subscribing twice is idempotent and replays again. Unsubscribing forgets the
  slot and drops any results still owed to that subscriber for that service.

## Actions (`shared-actions`)

The client must be subscribed to the service.

```json
{"type":"action","service":"audio","request_id":"vol-41","body":{"node":57,"action":{"action":"volume","value":0.4}}}
```

- `request_id`: 1–116 bytes, no control characters, unique among this
  subscriber's outstanding requests for the service.
- `body`: a JSON object of at most 16 KiB, opaque to the hub.
- The hub writes one line to the worker's stdin. The hub owns `type` and
  `request_id`, so a client cannot inject `cancel`, `reply` or any other worker
  command:

  ```json
  {"type":"action","request_id":"s7:vol-41","request":{"node":57,"action":{"action":"volume","value":0.4}}}
  ```

- Prefix: `s<n>:`, where `n` is the subscriber number in decimal without
  leading zeros. Its characters are `[a-z0-9:]`, and it is at most 12 bytes, so
  the prefixed id stays within the workers' 128-byte limit.
- A worker line that is a JSON object with `type:"result"` and a string
  `request_id` is a result. The hub matches the prefix, replaces `request_id` in
  the body with the client's id, unicasts it, and forgets the id:

  ```json
  {"type":"result","service":"audio","generation":3,"request_id":"vol-41","body":{"type":"result","request_id":"vol-41","status":"applied","error":null}}
  ```

- A result whose id is unknown, already answered, or belongs to a gone
  subscriber is logged and dropped.
- The hub answers without dispatching, and only then uses `rejected`, when the
  request never reached the worker's stdin: unknown service or one without
  actions, not subscribed, invalid id, duplicate id, body too large, worker not
  running, or a cap below is reached. An id stays a duplicate until the worker
  answers it, even after `unsubscribe` or a reconnect, because the worker still
  holds it; it no longer counts toward the subscriber's cap.

  ```json
  {"type":"result","service":"audio","generation":3,"request_id":"vol-41","body":{"type":"result","request_id":"vol-41","status":"rejected","error":"In-flight limit reached"}}
  ```

- An action is never retried, by the hub or by `(hearth hub-client)`.

### Admission

A worker may be `shared-actions` only if all of these hold. Stage 1b tests each
admitted worker against them with a fake client.

| Rule                                                         | audio | tray |
|--------------------------------------------------------------|-------|------|
| Top-level `request_id` on every action and result            | yes   | yes  |
| Id validation accepts the prefix (≤128 bytes, no control)    | yes (`hearth-audio.rs:195`) | yes (`hearth-tray.rs:193`) |
| Exactly one result per id, including on PipeWire/bus loss    | yes (`audio_pipewire.rs:610`, `:738`) | yes (`tray.rs:1211`) |
| No secret in actions or results                              | yes   | yes  |
| No challenge, prompt or reply message                        | yes   | yes  |
| No global cancel, no cancel needed on requester loss         | yes   | yes  |
| No result without a request                                  | yes   | yes  |

Workers that fail a rule, with the rule they fail:

| Worker                     | Fails                                                                                          |
|----------------------------|-----------------------------------------------------------------------------------------------|
| `hearth-bluetooth` actions | challenges, `reply_rejected` with no id, global `cancel`, cancel on requester loss (ADR-006)   |
| `hearth-network` actions   | Wi-Fi password in the action                                                                   |
| `hearth-display`           | id nested in `request`; unsolicited `preview-timeout` result; revert on EOF                    |
| `hearth-capture`           | two results per id (`started`, then final); suspends one panel through `HEARTH_PANEL_CONTROL`  |
| `hearth-desktop`           | no `type` on replies (`{request_id,ok,result}`); replies up to 1 MiB; one requester's catalog  |
| `hearth-utilities`         | clipboard ids bound to the requester's last listing                                            |
| `hearth-guix`              | no ids; global `cancel`; `actions` sent once at start                                           |
| `hearth-wallpaper`         | `entry` stream sent once at start                                                               |
| `hearth-pam`               | prompts and secrets                                                                             |
| `hearth-service mpris --action` | one-shot process; reply `{status}` without an id                                          |

## Leased services (`lease`)

```json
{"type":"lease","service":"tailscale"}
{"type":"line","service":"tailscale","body":{"type":"toggle"}}
{"type":"release","service":"tailscale"}
```

- One lessee at a time. A second `lease` gets
  `{"type":"refused","service":"tailscale","reason":"leased"}`.
- A granted lease answers `{"type":"leased","service":"tailscale","generation":4}`,
  then replays: the retained line with `retained:true`, followed by the latest
  line if it is newer and different. A lessee that opens during a running action
  therefore sees both the last settled state and the busy state.
- Every worker line goes to the lessee in order as an event:
  `{"type":"line","service":"tailscale","generation":4,"retained":false,"body":{…}}`.
  With no lessee the hub still reads and retains, then drops the line.
- Client `line` bodies are JSON objects of at most 16 KiB, written to stdin as
  received. Lease lines carry no ids, so the hub does no matching and never
  synthesizes a result.
- `retain` in the entry chooses which lines are retained:
  `{"field":"busy","equals":false}` compares one top-level field with a JSON
  scalar. Without `retain`, the latest line is retained.
- Non-JSON or non-object worker lines are logged and dropped.
- `release` or connection loss frees the lease.
  An entry may name `release_line`, a JSON object written to stdin on release.
  No built-in entry sets one, so closing a panel never cancels a Tailscale or
  Syncthing action.
- The hub holds the worker's stdin open across leases. Both lease workers exit
  on stdin EOF.

## Hub frames for every class

| Frame                                                       | Class       | Sent to                         |
|-------------------------------------------------------------|-------------|---------------------------------|
| `hello`                                                     | event       | the connection                  |
| `observation{service,generation,retained,body}`             | observation | subscribers of the service      |
| `unavailable{service,generation,error}`                     | observation | subscribers of the service      |
| `result{service,generation,request_id,body}`                | result      | the requester                   |
| `worker{service,generation,state,error}`                    | event       | subscribers and the lessee      |
| `leased`, `refused`, `released{service,reason}`             | event       | the requester                   |
| `line{service,generation,retained,body}`                    | event       | the lessee                      |
| `error{reason,request_type?,service?}`                            | event       | the connection that caused it   |
| `pong`                                                      | event       | the connection (`{"type":"ping"}`) |

`worker.state` is `running` or `stopped`. `unavailable` occupies the same slot
as observations, so it replaces a pending one.

## Generations and restarts

- Each service has a `generation`, a u64 starting at 1 at the first spawn and
  incremented on every spawn. Every frame about a service carries it.
- When a worker exits, for any reason, the hub in this order:
  1. answers each outstanding request of that generation, written fully or in
     part to stdin, with `status:"unknown"` and
     `error:"Worker restarted; outcome unknown"`, and each queued but unwritten
     one with `rejected`;
  2. clears the retained observation or line and every subscriber's pending
     observation slot;
  3. queues `worker{state:"stopped",error}` behind those results, then
     `unavailable` to subscribers.
  No frame of the old generation follows its `stopped` event.
- The hub never resends an action to the new generation (ADR-004).
- The lessee keeps the lease across a restart. A lease action that was running
  is unknown; the lessee shows it so and does not repeat it.
- Backoff: 100 ms, doubling to 30 s, reset after 60 s of continuous running.
  A resident worker is restarted forever; each restart is logged with its count
  and exit status.

## Cancel addressing

- Hub services have no cancel. Audio and tray actions are short D-Bus or
  PipeWire calls with no cancel, so the `action` frame is the whole interface.
- Per-request cancel is reserved: a future admitted worker that cancels by
  `request_id` would get `{"type":"cancel","service","request_id"}`, which the
  hub forwards with the prefix and only for the requester's own outstanding ids.
  Major 1 rejects it with `error{reason:"unsupported"}`.
- A global cancel, one that stops whatever the worker is doing (Bluetooth
  `{"type":"cancel"}`, Guix `cancel`, a PAM session cancel), is never relayed.
  Through a shared worker one client could cancel another's action. These
  workers stay private, where the panel is the only requester.
- Disconnect, `unsubscribe` and `release` cancel nothing. Dispatched actions
  complete unobserved, which ADR-004 already reads as `unknown`.

## Popout close path

The hub plays no part in cancellation; ADR-006 is met by the panel's private
workers. Closing is triggered by a repeat toggle, Escape or click-outside from
the renderer, the panel asking to close, or the output going away:

1. `hearth panel` sends SIGTERM to the controller.
2. The controller runs each panel's `close!` hook. An active Bluetooth action
   sends `{"type":"cancel"}` to the private `hearth-bluetooth`; that cancel is
   global, but the worker has one requester.
3. The controller sends `hide`, closes every private worker's stdin, waits up to
   500 ms, then sends SIGTERM. EOF cancels pairing (`hearth-bluetooth.rs:369`,
   500 ms bound) and reverts a display preview.
4. The controller closes its hub connection and exits. The hub frees its leases
   and subscriptions; owed results are dropped when they arrive.
5. If the controller is alive 1 s after SIGTERM, `hearth panel` kills it through
   a pidfd and sends `hide` itself. The renderer's hide-on-disconnect and stall
   timeout cover a crash or a hang.

## Service table

The table is Hearth's built-ins plus `DIR/workers.json`, read once at hub start.
`argv[0]` of a built-in is resolved next to the `hearth-hub` executable.

| Service     | argv                          | Class            | Policy   | Retain               |
|-------------|-------------------------------|------------------|----------|----------------------|
| `hyprland`  | `hearth-service hyprland`     | `shared`         | resident |                      |
| `upower`    | `hearth-service upower`       | `shared`         | resident |                      |
| `mpris`     | `hearth-service mpris`        | `shared`         | resident |                      |
| `weather`   | `hearth-weather`              | `shared`         | resident |                      |
| `network`   | `hearth-network --observe`    | `shared`         | resident |                      |
| `bluetooth` | `hearth-bluetooth --observe`  | `shared`         | resident |                      |
| `tasks`     | `hearth-tasks --observe`      | `shared`         | resident |                      |
| `audio`     | `hearth-audio`                | `shared-actions` | resident |                      |
| `tray`      | `hearth-tray`                 | `shared-actions` | resident |                      |
| `tailscale` | `hearth-tailscale`            | `lease`          | resident | `busy` equals `false` |
| `syncthing` | `hearth-syncthing`            | `lease`          | resident | `busy` equals `false` |

`tasks` leaves the built-ins when ADR-017 item 11 moves it to Burl, which then
registers its Scheme worker in `workers.json`.

Policies:

- `resident`: spawned at hub start and kept running with no clients. This is
  what lets a panel open on retained data.
- `on-demand`: spawned at the first `subscribe` or `lease` and stopped
  `idle_ms` (default 60000) after the last client leaves. Stopping discards the
  retained state, so the next client starts on `unavailable`.
- `disabled`: never spawned; `subscribe` and `lease` get `unavailable` with
  `error:"disabled"`.

### `workers.json`

```json
{"version":1,
 "workers":{"tasks":{"argv":["/gnu/store/…-burl-hearth/libexec/burl/tasks-worker"],
                     "class":"shared","policy":"resident"}},
 "builtins":{"syncthing":{"policy":"disabled"}}}
```

- `workers`: new services. Fields: `argv` (required, 1–64 strings),
  `class` (required), `policy` (default `resident`), `idle_ms` (on-demand only,
  1000–3600000), `retain` and `release_line` (lease only).
- An entry without `class` is a private worker, run only by a panel controller
  and never by the hub: `argv` (required) and `oneshot` (boolean, default
  false) are its only fields. The hub, `hearth check` (`hub::check_workers`) and
  the panel host (`workers-from-config`) read the same file; the hub ignores
  private entries beyond validating them. The old unversioned
  `{name:{argv,...}}` form is rejected.
- `builtins`: may set only `policy` of a built-in, so a desktop without
  Syncthing can disable it. Every other built-in field is fixed.
- Names match `[a-z][a-z0-9-]{0,31}`. A `workers` name equal to a built-in is
  rejected: a config cannot replace a Hearth worker.
- `argv[0]` is absolute or relative to DIR, and must not contain `..`. No PATH
  lookup and no shell. Workers run with DIR as their working directory and the
  hub's environment; no variable names the config.
- At most 64 KiB and 64 entries. An invalid entry is logged and skipped; an
  unreadable or malformed file is logged and the hub runs the built-ins alone,
  so a config error never takes the bar's services down. `hearth check --config
  DIR` fails on both.

## Private to the panel

Never relayed. The panel controller spawns each lazily at first use and ends it
through the close path above.

| Worker                                  | Panel                    | Why it stays private                                 |
|-----------------------------------------|--------------------------|------------------------------------------------------|
| `hearth-network` (action child)         | network                  | Wi-Fi passwords                                      |
| `hearth-bluetooth` (normal mode)        | bluetooth, audio         | challenges, global cancel, cancel on UI loss          |
| `hearth-display`                        | display                  | nested id, unsolicited result, revert on EOF          |
| `hearth-capture`                        | capture                  | two results per id, panel suspension                  |
| `hearth-desktop`                        | launcher, session, cheatsheet, dashboard | untyped replies up to 1 MiB           |
| `hearth-utilities`                      | clipboard, emoji         | clipboard content, listing-bound ids                  |
| `hearth-wallpaper`                      | wallpaper                | one-time `entry` stream                               |
| `hearth-guix`                           | guix                     | global cancel, one-time `actions`                     |
| `hearth-service mpris --action`         | media                    | one-shot process                                      |
| `hearth-pam`                            | lock (via `hearth-lock`) | secrets                                               |
| notifications socket client             | notifications            | server with a 4-client cap; a slot is held only while open |

Not hub workers at all: `hearth-notifications` (its own server),
`hearth-idle` (its own Shepherd service, no stdio protocol), `hearth-lock` (the
session-lock client), `hearth-record` and `hearth-share-picker` (one-shot CLIs).

No production bar spawns a private worker.

## Worker message classes

`→` is worker output, `←` is worker input. Route is `hub` or `private`.

| Worker                       | Message                                          | Dir | Class       | Route   |
|------------------------------|--------------------------------------------------|-----|-------------|---------|
| `hearth-service hyprland`    | envelope (`service:"hyprland"`)                  | →   | observation | hub     |
| `hearth-service upower`      | envelope (`upower`)                              | →   | observation | hub     |
| `hearth-service mpris`       | envelope (`mpris`)                               | →   | observation | hub     |
| `hearth-service mpris --action` | `{name,owner,action}`                         | ←   | result request | private |
|                              | `{status:"executed"}` or exit status             | →   | result      | private |
| `hearth-weather`             | envelope (`weather`), 5 s heartbeat              | →   | observation | hub     |
| `hearth-tasks --observe`     | envelope (`tasks`), 5 s heartbeat                | →   | observation | hub     |
| `hearth-network --observe`   | envelope (`network`)                             | →   | observation | hub     |
| `hearth-network` (action)    | `action{request_id,request}` with password       | ←   | result request | private |
|                              | `result{request_id,status}`                      | →   | result      | private |
| `hearth-bluetooth --observe` | envelope (`bluetooth`)                           | →   | observation | hub     |
| `hearth-bluetooth`           | `action{request_id,request}`                     | ←   | result request | private |
|                              | `reply{challenge_id,reply}`                      | ←   | challenge   | private |
|                              | `cancel` (global)                                | ←   | event       | private |
|                              | envelope                                         | →   | observation | private |
|                              | `result{request_id,status}`                      | →   | result      | private |
|                              | `challenge{request_id,challenge_id,kind,…}`      | →   | challenge   | private |
|                              | `reply_rejected{challenge_id}` (no request id)   | →   | challenge   | private |
| `hearth-audio`               | `action{request_id,request}`                     | ←   | result request | hub  |
|                              | envelope (`service:"pipewire"`)                  | →   | observation | hub     |
|                              | `result{request_id,status,error}`                | →   | result      | hub     |
| `hearth-tray`                | `action{request_id,request}`                     | ←   | result request | hub  |
|                              | envelope (`tray`)                                | →   | observation | hub     |
|                              | `result{request_id,status,error}`                | →   | result      | hub     |
| `hearth-tailscale`           | `refresh`, `toggle`, `exit_node{ip}`             | ←   | event       | hub (lease) |
|                              | status line, no `type`, with `busy`, `action_error` | → | event (retained if `busy:false`) | hub (lease) |
| `hearth-syncthing`           | `refresh`, `scan_folder`, `pause_folder`, `pause_device` (`id`) | ← | event | hub (lease) |
|                              | `status{busy,action_error,…}`                    | →   | event (retained if `busy:false`) | hub (lease) |
| `hearth-display`             | `action{request{request_id,owner,generation,action}}` | ← | result request | private |
|                              | envelope (`display`)                             | →   | observation | private |
|                              | `result{request_id,status,deadline_ms}`, incl. unsolicited `preview-timeout` | → | result / event | private |
|                              | `error` (no id)                                  | →   | event       | private |
| `hearth-capture`             | `action{request_id,action,item_id}`              | ←   | result request | private |
|                              | envelope (`capture`)                             | →   | observation | private |
|                              | `result{status:"started"}`, then final `result`  | →   | result (×2) | private |
| `hearth-desktop`             | `list_apps`, `search_apps`, `get_app_icon`, `get_window_icon`, `launch_app`, `list_windows`, `list_keybinds`, `session_action`, `task_action`, `focus_window`, `close_window` | ← | result request | private |
|                              | `{request_id,ok,result\|error}`                  | →   | result      | private |
| `hearth-utilities`           | `{request_id,action,…}`                          | ←   | result request | private |
|                              | `result{request_id,status,entries,truncated}`    | →   | result      | private |
| `hearth-wallpaper`           | `entry{index,path,name,thumb}` ×N at start       | →   | event       | private |
|                              | `listing{current,count,truncated,status}`        | →   | event       | private |
|                              | `set{index}`                                     | ←   | event       | private |
| `hearth-guix`                | `actions{actions}` once at start                 | →   | event       | private |
|                              | `state{running,last,phase,log}`                  | →   | observation | private |
|                              | `error{message}` (no id)                         | →   | event       | private |
|                              | `run{id}`, `cancel` (global)                     | ←   | event       | private |
| `hearth-pam`                 | `authenticate`, `reply{value}`, `cancel`         | ←   | challenge   | private |
|                              | `ready`, `started`, `result`, `command_rejected` | →   | result      | private |
|                              | `prompt`                                         | →   | challenge   | private |
|                              | envelope (`pam`)                                 | →   | observation | private |
| `hearth-notifications` socket | `{request_id:u64,command}`                      | ←   | result request | private |
|                              | `{request_id,status,snapshot}`                   | →   | result      | private |
|                              | `state{snapshot}`                                | →   | observation | private |

The notifications server's integer ids cannot take a string prefix, another
reason it stays outside the hub.

## Bounds

| Bound                                                  | Value                                   | On breach                                        |
|--------------------------------------------------------|-----------------------------------------|--------------------------------------------------|
| Client line to hub                                     | 64 KiB                                  | disconnect (framing is lost)                     |
| `action` or lease `line` body                          | 16 KiB                                  | `rejected` result / `error`                      |
| Client `request_id`                                    | 1–116 bytes, no control characters      | `rejected`                                       |
| Worker stdout line                                     | 1 MiB including `\n`                    | skip to the next `\n`, log; the worker keeps running |
| Hub frame to client                                    | 1 MiB + 4 KiB                           | cannot occur; clients must accept this size      |
| Observation slots per subscriber                       | 1 per subscribed service                | coalesced                                        |
| Ordered queue per connection (events, results, lines)  | 256 frames or 4 MiB                     | disconnect, never drop                           |
| Outstanding actions per subscriber and service         | 64                                      | `rejected`                                       |
| In-flight actions per service, all subscribers         | 16                                      | `rejected`                                       |
| Worker stdin queue                                     | 16 lines or 256 KiB                     | `rejected` / `error`                             |
| Connections                                            | 64                                      | refuse the accept, log                           |
| Write stall: pending output with no progress           | 10 s, or `--stall-timeout`              | disconnect                                       |
| `hello` deadline                                       | 2 s                                     | disconnect                                       |
| Worker stderr                                          | 4 KiB per line, prefixed with the service | truncated                                      |
| Worker stop                                            | close stdin, 500 ms, SIGTERM, 1 s, SIGKILL |                                               |

Why the action caps: `hearth-audio` and `hearth-tray` queue commands in a
32-entry channel and exit when it is full (`audio_pipewire.rs:51`,
`tray.rs:1140`). They also exit when 32 output lines back up, which is why each
service has its own reader that never waits on a client.

## Failure behaviour

| Failure                               | Behaviour                                                                                                     |
|---------------------------------------|---------------------------------------------------------------------------------------------------------------|
| Hub absent at client start            | `(hearth hub-client)` reports every service `unavailable` and reconnects with backoff 100 ms to 5 s           |
| Hub dies                              | Clients see EOF, mark services `unavailable`, and answer their own outstanding requests `unknown`. Shepherd restarts the hub; clients see a new `instance` and resubscribe and re-lease. Lease workers re-poll once. |
| Worker exits or crashes               | Generations and restarts above. Other services are unaffected.                                                |
| Worker emits a non-envelope line      | Logged at a limited rate and dropped                                                                          |
| Malformed `action` body               | Forwarded: the hub does not parse it. `hearth-audio` and `hearth-tray` exit on a body they cannot decode, so every outstanding request on that service becomes `unknown`. |
| Slow client                           | Observations coalesce; ordered overflow or a 10 s write stall disconnects that client only                    |
| Client protocol error                 | `error` reply, connection kept; an oversize line disconnects                                                  |
| `workers.json` invalid                | Logged; built-ins run                                                                                         |
| Config root broken or without `config.scm` | Logged as `ERROR`; the hub ignores the config and serves the built-ins                                   |
| Worker binary missing                 | Spawn failure counts as an exit; `worker{state:"stopped",error}` and backoff                                   |
| SIGTERM to the hub                    | Stops accepting, closes clients, stops every worker with the worker stop sequence, then exits                  |

`hearth hub-cat SERVICE` subscribes and writes each observation `body` to
stdout, one per line. It writes nothing for `unavailable` or while
disconnected, reconnects with the client backoff, and exits only on SIGTERM or
a closed stdout. Downstream consumers already treat an old `observed_at_ms` as
stale.

## Open items

- A malformed `action` body takes down a shared worker. The fix is in the
  workers: answer an undecodable line with `rejected` instead of exiting.
- No worker reports the active window. The Rust bar polls it in process
  (`bar_runtime.rs:354`). The Scheme bar needs it in the `hyprland` envelope or
  a new shared service before ADR-017 S3b.
- Bar media buttons would need MPRIS actions, which are a private one-shot
  today. Either the bar has none, or `hearth-service mpris` gains an id-carrying
  normal mode that passes admission.
- `hearth-syncthing` emits an `available:false, busy:false` line before its
  first refresh. It is retained for that moment after each worker start only.
