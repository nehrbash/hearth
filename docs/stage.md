# Stage controller

`scheme/stage-ui.scm` renders Weft's shared stage on v2 channel `stage` and relays owner input to the host. `scheme/stage.scm` holds validation, state and the request queue. The controller reflects the host's snapshot; Weft owns zones, kinds, leases, routes, layout and questions. The native surface is described in [stage-overlay.md](stage-overlay.md).

```
guile -L scheme scheme/stage-ui.scm SOCKET [--inspect HEARTH_BIN] [--text-layout HEARTH_BIN] [--bridge ARGV...]
```

`--inspect` and `--text-layout` require `--bridge`.

Colours come from the theme in `$XDG_CONFIG_HOME/hearth/active` and follow it live. Text uses that config's default font, and its `mono` family for code, logs and the REPL.

`ARGV` is the verbatim bridge command, for example `weft stage-bridge` or `weft stage-connect HOST`; no shell is involved. `HEARTH_BIN stage inspect --inline` supplies screenshots and zone crops.

## Bridge protocol

JSON lines over the child's stdio: `{id,method,params}` answered by exactly one `{id,ok,result|error:{code,message}}`. One request is in flight at a time; user actions queue ahead of the 100 ms `snapshot` poll.

| Method | Params from the controller |
| --- | --- |
| `hello` | `{protocol,renderable,viewport}` |
| `snapshot` | `{generation,revision}`; reply is a snapshot or `{unchanged:true}` |
| `act` | `{zone,revision,port,value}` |
| `layout` | `{epoch,layout:[{zone,x,y,width,height}]}` (whole list) |
| `route` | `{epoch,op:add\|remove,route,from?,to?}`; add id is `FZONE:FPORT:TZONE:TPORT` |
| `control` | `{op:take\|release\|lock\|unlock}` |
| `answer` | `{id,answer}`; owner channel only |
| `decide` | `{generation:SNAPSHOT.workspace,id,expected:"(TYPE PAYLOAD)",decision:approve\|reject}`; owner channel only |
| `image` | `{zone,sha256}`; fetches an image zone's bytes, only if the bridge offers it |
| `remove` | `{zone}`; owner channel only, if the bridge offers it |
| `evaluate` | `{code,scope:workspace\|trusted}`; owner channel only, if the bridge offers it |
| `evaluations` | `{cursor?}`; the evaluation log since the cursor, under the same conditions |
| `renderer-report` | per zone: `{generation,zone,revision,state,status,summary,errors,inspection?}` |

Mutating methods also carry the snapshot `generation`. Authority comes from the bridge channel (`hello` result `channel:"owner"`), never from a field the widget sends. A viewer connection gets no control, layout, route or answer buttons.

## Recovery

- `baseline-required`, `stale-generation`, `stale-zone` or `stale-revision` (on any method but `hello`) clears the baseline: queued work is dropped, a fresh `snapshot` is requested, and nothing is replayed. `stale-image` only triggers a fresh `snapshot`.
- Bridge EOF drops pending requests, respawns after one second, and sends `hello` then `snapshot` before any mutation is allowed.
- A snapshot of the same generation must have a higher revision; a new generation resets selection and UI state and keeps drafts only for zone ids that still exist.

## Reports

Sent per zone after a scene change, presented receipt, visibility change or reconnect, only when the zone's `(revision,state,status,summary,errors)` changed.

- `state`: `presented` (renderer confirmed this scene is on screen), `offscreen` (renderer holds it but it is hidden or unconfirmed), `unavailable` (no renderer connection).
- `status`: `error` when the zone failed to render, is fully covered, the renderer lacks an expected node, or the inspection has a stage-wide error (no baseline, no nodes).
- `inspection` is an offscreen render of the retained scene with its native `source` label, never a compositor capture. Image and graph zones attach a crop of their own acknowledged pixels (at most four crops per round, least recently served first); other zones attach the whole-stage PNG once. Neither is attached for `unavailable`.

## Zone kinds drawn

| Kind | Drawing | Ports used |
| --- | --- | --- |
| `text` | wrapped string | |
| `metric` | large number or string | |
| `stats` | all labelled values, 4 per row, paged | |
| `table` | header and rows; row click selects; the highlighted row is the zone's `outputs.selection`, a local pick only bridging its unanswered request | `selection` out |
| `form` | text, number, integer, choice, boolean fields; Return submits | `submit` out |
| `controls` | all buttons, paged | `press` out |
| `log`, `code` | last lines | |
| `diff` | `+`/`-` coloured lines | |
| `transcript`, `timeline` | speaker rows, dated rows | |
| `job` | title, state, progress bar | |
| `chart` | 12 bars per page, paged; negative values draw below a zero baseline in the danger colour | |
| `inspector`, `wiring` | key/value rows | |
| `image` | PNG (at most 94208 bytes, 1024 px per side) fetched by sha256 through `image`, alt text drawn beneath | |
| `graph` | layered drawing of native paths, or a paged adjacency list when it does not fit or the renderer lacks `path` | node selection |

Registered but unsupported, drawn as a labelled placard: `map`, `audio`, `video`, `pdf`, `terminal`, `canvas`, `shader`, `patcher`, `page`.

A zone's header has `···`, which opens its full `data`, `inputs` and `outputs` in a paged modal, and, for the owner, `×`, which asks once more before removing it. A zone without a saved position gets a size that fits its content and the first free place; **Tidy** lays every zone out again.

A form field type other than number, integer, choice or boolean/checkbox is drawn and submitted as a plain text field.

## REPL

The dock under the zones holds the REPL and the wiring list. It shows what the owner and the agents evaluated, with output, value or error, filtered by All, Mine or Errors.

- **Workspace** evaluates in the isolated shared workspace the agents use; **Trusted** evaluates in the owner's own Weft with full user authority.
- Return runs a complete expression and adds an indented line to an open one. Shift+Return always adds a line, Ctrl+Return always runs.
- Up and Down move between lines, then through history. PageUp and PageDown scroll the log.
- While the REPL shows, whole-stage pictures are withheld from agents, since the log can hold trusted results. Crops of a zone's own pixels are still sent.

## Effects and decisions

A pending `effects` entry appears under "Waiting for you". The owner opens it to see the type and the full printed payload; approve and reject send `decide` with `expected` built from exactly the displayed type and payload. A payload too long to show in full can only be rejected. A refused decision shows the host's reason and fetches a fresh snapshot; it is never retried.

Approval is review-gated: the modal shows total lines and bytes, and "Approve exactly this" appears only after the last page has been shown. Reject and Close are always available.

## Input

Node keys are per-scene counters, except zone drag handles, which are keyed by zone index so a drag keeps its pointer capture; actions resolve through a table rebuilt with each scene. Text entry uses renderer `text` and `keypress` events on the focused field; `Escape` and `Tab` are handled by the renderer. While a modal is open, nothing behind it is focusable. The Stage handle at the top left, Ctrl+` or Escape hides the console (header, sidebar and dock); zones and the handle then remain over the desktop and are the only input region. Modals take the whole surface again. On the arranging owner view, dragging a zone's header moves it and dragging its corner grip resizes it; the zone follows the pointer locally and one `layout` request is sent on release. Questions open only when the owner selects one under "Waiting for you".

Tables, form fields, choice lists, decision lists and effect payloads page through one pager keyed by string (`effect:ID`, `detail:ID`, zone ids). Page position is per key and survives re-renders.

A refused command keeps drafts and the open modal and shows the refusal until the next command is sent. A new generation keeps drafts only for zone ids that still exist.

Colours are authored in sRGB and converted to the renderer's linear space when a node is emitted. Hover raises RGB and keeps alpha, and the scrim has no hover state.

## Live panels

A table that follows a saved value refreshes without a credentialed turn and keeps its selection:

1. One credentialed call: `(saved-set! 'wx-table rows) (stage-follow! 'wx 'table 'wx-table)`.
2. A host scheduler then updates it, with no credential and no agent turn: `weft workspace-eval "(saved-set! 'wx-table '((station temp) (north 4) (south 9)))"`.

Each later change republishes the zone in the same evaluation under the binder's authority; an unchanged value does not. The sandbox has no clock-driven refresh, so the host's timer supplies time. A republish keeps the selection on the row with the same key (the `key` column of `{columns, rows, key}` data, else a unique first column) and re-delivers its row to routed inputs; a removed key clears them. `(stage-patch-rows! 'id #:upserts '(("north" 5)) #:deletes '("south"))` edits keyed rows in place.

`(whoami)` tells a participant whether its connection is a verified participant and why not; refused stage writes carry the same reason.

## Routed inputs

`zone.inputs` wins over `zone.data` for display: `inputs.value` for text and metric, `inputs.rows` for table. Form `inputs.values` are the effective field values for render, edit and submit; they are never auto-submitted, and a local draft overrides them.

## Tests

`guile -L scheme -L tests tests/stage.scm` runs the pure tests against `fixtures/stage-domain-snapshot.json`, a snapshot captured from the Weft domain; graph tests use `fixtures/stage-graph-snapshot.json`. `tests/stage_repl.scm` covers the REPL.
