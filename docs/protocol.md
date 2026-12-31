# Renderer protocol

`--listen SOCKET` and `--ui-socket SOCKET` select the persistent, bidirectional
v2 protocol. `--channel NAME` selects the displayed channel; the default is
`widget`. Other channels remain independently available for inspection and
subscription. `--legacy-listen` selects the separate v1 receiver.

Both sockets require a parent directory owned by the user with mode 0700. The
socket is created with mode 0600; existing paths are never overwritten. Messages
are UTF-8 JSON objects terminated by a newline. A worker handles socket I/O and
validates complete candidate states before publication. Rust handles input and
animation; the renderer never evaluates Scheme or executes received source.

## Handshake and ordering

A connection begins with:

```json
{"type":"hello","major":2,"capabilities":["channels","patch","inspect","input"],"required_capabilities":["patch"]}
```

The response contains `type:"hello"`, `major:2`, a renderer-lifetime `session_id`,
and capabilities `channels`, `patch`, `inspect`, `input`, `presented`, `subscribe`,
`path`, `document`, `layout`, `flow_order`, `image_source`, `image_tone`, `input_region`, `font`, `letter_spacing`, `context`, `motion`, `size_motion`, `tooltip`,
and `asset` when the renderer has an asset root.
An unsupported major or an unsupported entry in optional `required_capabilities`
receives a rejected hello and the connection closes. The `capabilities` list is
an optional advertisement; unknown entries there do not reject the handshake.
Unknown optional fields are ignored within major 2, including node fields.
Unknown message types or node kinds are rejected.

Each channel has unsigned 64-bit `epoch` and `seq` watermarks. Within an epoch,
sequence numbers must strictly increase. A higher epoch requires a baseline and
may reset the sequence. It explicitly transfers ownership to the sending
connection. A different connection cannot update an actively owned channel in
the same epoch. After disconnect, a new baseline may resume that epoch with a
higher sequence. Patches require the current owning connection.

Watermarks survive producer disconnects for the renderer's lifetime, without a
retired-generation list or 64-restart limit. Renderer restart changes
`session_id`; producers must reconnect and send full baselines. The Guile client
uses a higher epoch on every reconnect and retains only acknowledged state for
its reconnect baseline.

## Baselines and keyed patches

```json
{"type":"baseline","channel":"widget","epoch":1,"seq":1,"nodes":[{"key":"button","kind":"rect","bounds":[20,20,160,48],"input":true,"color":[0.1,0.2,0.3,1]}],"data":{"enabled":false}}
{"type":"patch","channel":"widget","epoch":1,"seq":2,"upsert":[{"key":"button","kind":"rect","bounds":[20,20,160,48],"input":true,"color":[0.1,0.6,0.3,1]}],"remove":[],"data":{"enabled":true}}
```

`nodes` and `upsert` are arrays of complete node objects. Upserts replace existing
keys in place or append new keys. `remove` is an array of keys. A key in both arrays
moves to the end of the paint order. Duplicate upserts and duplicate removals are
rejected. Omitted patch
`data` preserves existing data; a supplied value, including null, replaces it.
Baseline data is optional. Data does not execute code.

Validation covers the resulting whole channel, including hierarchy and resource
limits. A rejected transaction changes neither state nor watermarks. Other
channels are unaffected. Every transaction receives:

```json
{"type":"ack","status":"applied","channel":"widget","epoch":1,"seq":2,"reason":null}
```

Rejection uses `status:"rejected"` and a diagnostic `reason`. **Applied means
validated and committed to the channel store; it does not mean displayed.**
Renderer updates coalesce to the latest accepted state per channel.

## Interactive nodes

Nodes form a flat keyed hierarchy. Parents must exist and be groups; cycles are
invalid. Siblings paint in ascending `order`, preserving array order for ties.

| Field | Meaning and default |
| --- | --- |
| `key`, `kind` | Required identity and `rect`, `text`, `group`, `image` or `path`, or a kind under Graphs, shapes and shaders |
| `parent` | Parent key, default null |
| `order` | Signed 32-bit ordering value, default 0 |
| `bounds` | Local `[x,y,width,height]`, default `[0,0,0,0]` |
| `offset` | Translation `[x,y]`, default `[0,0]` |
| `scale` | Drawn size, 0 to 2 about the centre of the node's bounds, children included; default 1. Hit testing ignores it, and it does not reach graphs or groups anchored to one (capability `motion`) |
| `leave` | Milliseconds the node takes to fade where it was, moving with its parent, once a scene drops it but keeps that parent; default none. It takes no input meanwhile, and a node that returns under its key replaces it (capability `motion`) |
| `color` | Linear float RGBA, default `[1,1,1,1]` |
| `enter` | `{"ms","offset":[x,y]}`: a node that a scene adds under a parent that was already there fades in over `ms` while it moves from `offset` to its place; default none (capability `enter`) |
| `text`, `font_size` | Text content and pixel size, defaults `""` and 16 |
| `markup`, `format`, `palette` | Source, syntax and colours of a `document` node; see Documents |
| `font_family`, `font_weight` | Text font, defaults the config root's default family (`DejaVu Sans` without one) and 400. A family is a bundled one or one in the config root's `fonts/` directory; an unknown family falls back to a bundled one, and a weight the family lacks to its nearest. Opaque dark text is drawn up to 200 heavier, at most 700, since linear blending thins it. Producers using either list `font` in `required_capabilities` |
| `letter_spacing` | Extra logical pixels after each glyph, -100 to 100, default 0; counted when measuring. Producers using it list `letter_spacing` in `required_capabilities` |
| `overflow` | Text past `bounds`: `clip` (default), `wrap` at word or glyph boundaries, or `ellipsis` on one line at the shaped pixel width |
| `input` | `true`, `false`, `"auto"`, `"press"`, `"block"`, `"wheel"` or `"none"`, default `false`. `true` enables hit testing; `false` and `"auto"` do not, though a scrolling group still takes the wheel. `"press"` reports only `press`, without hover, focus or activation (capability `carry`). `"block"` takes pointer events from what is beneath without reporting them. `"wheel"` reports only `scroll` events. `"none"` passes all pointer input through, even a scrolling group's wheel. `"press"`, `"block"` and `"wheel"` are rejected on path nodes. Producers using `"block"`, `"wheel"` or `"none"` list `input_region` in `required_capabilities` |
| `carry` | `{"nodes":[KEY…],"x":[MIN,MAX],"y":[MIN,MAX],"serial":N}` on an input node: while it is dragged the renderer moves those nodes with the pointer, within that travel, and sends no `drag` events. After `release` they stay put until a scene changes `serial` or drops `carry`; `cancel` returns them at once (capability `carry`) |
| `input_role` | `generic` (default) or `button`; buttons receive Space as `keypress` instead of text |
| `tooltip` | Label an input node, other than a graph or document, shows below itself (above without room) after the pointer rests on it for half a second or Tab reaches it: `{"text"}`, at most 512 bytes, and optionally `color`, `background`, `border`, `radius`, `font_size` and `font_family`. A press, a scroll or leaving hides it. It takes no input and may cover what surrounds the panel, but stays on the surface (capability `tooltip`) |
| `autofocus` | Request initial keyboard focus for an input node, default false; at most one per channel |
| `clipboard_text` | Current selection of an input node, capped at 256 KiB; native Ctrl+C copies it and Ctrl+X copies then sends `keypress` named `Cut` |
| `state` | Producer-selected state name, default `""` |
| `states` | Name-to-style map; styles may override `color`, `offset`, `scale` and, on a rect, `border`, which switches without a transition |
| `transition_ms` | Default transition duration, 150 ms |
| `transitions` | Optional per-property durations: `color`, `offset`, `scale`, `place` and `size`. `place`, default 0, glides the node to where a new scene's layout or `bounds` put it within the same parent. `size`, default 0, grows or shrinks the node to its new width and height, a scrolling group's clip included; everything else is laid out for the final size at once, so give what moves a `place`. `easing` (`linear`, `in_cubic`, `out_cubic`, `in_out_cubic` or `out_back`, which overshoots) shapes all but the colour's (capabilities `transition_easing`, `motion` for `scale`, `place` and `out_back`, and `size_motion` for `size`) |
| `scroll` | Optional one-shot offset request for a scrolling group; see Scrolling |
| `layout` | Optional flex style; see Layout below. Requires the `layout` capability |
| `source` | Optional `[x,y,w,h]` image-pixel crop of an image node; see Source rectangle. Requires the `image_source` capability |
| `tone` | Optional `{shade, light, strength}` recolouring of an image node; see Tone. Requires the `image_tone` capability |
| `children` | Optional flow order of a laid-out group's children; see Flow order. Requires the `flow_order` capability |

### Documents

A `document` node typesets `markup`, at most 64 KiB, and wraps it to the width it gets
(capability `document`). Under Layout it measures itself; otherwise `bounds` gives the
width. `font_size`, `font_family` and `color` set the body text.

| Field | Meaning and default |
| --- | --- |
| `format` | `markdown` (default), `org`, or `notification`: Markdown whose line breaks count, whose indentation makes no code, and whose block tags (`br`, `p`, `div`, `li`, `pre`) are honoured |
| `palette` | Optional linear RGBA for `muted`, `link`, `accent`, `code`, `rule` and `surface`; each defaults to a shade of `color` |

Headings, nested lists, checkboxes, quotes, code, tables, rules and inline styles are drawn;
Org also shows TODO states, tags and planning lines, and hides drawers and keywords.
Unknown syntax stays as written. An image shows its alt text; nothing is fetched. Past 2048
blocks the text ends in "…". Links past 512, and table columns past 32, are plain or left out.

With `input: true` only the links take the pointer, and Tab stops at each. Their events carry
the document's `key` and the target as `link`. The renderer never opens a target; the
producer decides which to open.

### Layout

A node with `layout` is placed by the renderer instead of by its `bounds`. A group
with `layout` is a flex container; its children with `layout` flow inside it, and
a child without one stays at its own `bounds`, measured from the container's
padding corner. A laid-out node whose parent has no `layout` is a layout root: it
sits at its `bounds` origin, a positive `bounds` width or height is the space it
fills, and zero sizes that axis to its content. Text leaves are measured with the
shaping that draws them, honouring `overflow`; ellipsized text may shrink below
its content width. An absolute child with all four insets at 0 fills its
container, which is how a laid-out group gets a background. Layout runs when a patch commits, never per
frame; an invalid style rejects the patch. Items flow in array order unless the
group carries `children` (see Flow order); `order` changes painting only. `offset` and state offsets apply after
layout and never move siblings.

| Field | Meaning and default |
| --- | --- |
| `direction` | `column` (default) or `row` |
| `wrap` | Wrap items onto further lines, default false |
| `gap` | Pixels between items, default 0 |
| `padding` | Pixels on every edge, or `[top,right,bottom,left]`, default 0 |
| `align` | Cross-axis placement of items: `start`, `center`, `end`, `stretch` (default) |
| `self` | This item's own `align`, overriding its container's |
| `justify` | Main-axis distribution: `start` (default), `center`, `end`, `between`, `around` |
| `grow`, `shrink`, `basis` | Flex factors and basis; defaults 0, 1 and `auto` |
| `width`, `height` | Pixels, `"auto"` (default) or `"N%"` of the container |
| `min_width`, `min_height`, `max_width`, `max_height` | Limits in the same units |
| `position` | `flow` (default) or `absolute`, placed by `left`, `top`, `right`, `bottom` |
| `anchor` | Roots only: `{"point":[x,y],"align":[fx,fy],"within":[x,y,w,h]}` puts the root's point at fractions `align` of its resolved size on `point`, then moves it inside `within` |
| `overflow` | `visible` (default) or `scroll`; see Scrolling |

#### Flow order

A laid-out group may carry `"children":[key,...]`, which fixes the order its children flow
in, whatever their array positions. The list names every flow child of the group exactly once:
a child with `layout` whose `position` is `flow`. Absolute children (backgrounds, frames) and
children without `layout` stay out of it. A key listed twice, a key that is not a flow child
of the group, or a flow child missing from the list rejects the patch.

The check runs on the channel after each patch is applied, so a patch that adds, removes,
reparents or restyles a flow child must resend its parent with the new list. Reordering rows
resends only the parent. Painting ties and Tab order between siblings of equal `order` follow
flow order. A group without `children` flows in array order.

A producer that sends `children` must list `flow_order` in `required_capabilities`: a renderer
without it would ignore the field and flow in array order.

#### Scrolling

A group with `"overflow":"scroll"` (a column; rows are rejected) lays its children out at their
intrinsic height, clips them to its own box and scrolls them vertically. It needs a bounded
height from `height`, `max_height`, `grow` in a sized parent, or a root `bounds` height; otherwise
it sizes to its content and has nothing to scroll. Its flow children never shrink.

Rust owns the offset: the mouse wheel over the container moves it by 48 px per notch, clamped to
`0..content height - container height`, and the offset survives patches (re-clamped when the content
changes). Scheme sends no offsets. The innermost container under the pointer that can still move
takes the wheel; when none can, the `scroll` input event goes to the producer as usual. Clipped
rows neither draw nor take hover or presses. Put a background on an enclosing group, since an
absolute child of the scrolling group scrolls with its content. The container is advertised by the
`layout` capability.

A `--layer` surface takes pointer input only inside the union of the resolved bounds of nodes
with `input: true` or `"block"` and of scrolling groups, each cut to its scroll clips; the
region is replaced in the commit that applies the layout and follows nodes while they move. A
stale or baseline-less surface takes none. Advertised by `input_region`.

A `--layer` surface sends `viewport` when its producer connects and when its size or scale
changes, and draws at the output's integer scale. One without `--exclusive` floats over other
content: it clears to transparent and draws no producer status. `--level background|bottom|top`
(default `top`) picks its layer. An `--exclusive` surface whose channel data holds
`exclusive_zone: N`, smaller than its thickness, reserves only N pixels and clears to
transparent, so it can hide without being unmapped.

Tab (focus cycling) scrolls the newly focused node into view in every scrolling ancestor; a
pointer press does not, so a click never moves the row under the cursor.

The offset persists across hide and show, and across patches, for as long as the container's
`key` is stable; a container whose key disappears forgets it. To move the offset, set
`"scroll":{"to":T,"id":N}` on the container, where `T` is `top`, `bottom`, `page_up`,
`page_down` (viewport height less one 48 px step) or `offset` with `"pixels":P`. The hint
applies once, when it differs from the previous patch's hint for that key or the container
is new; bump `id` to repeat an identical target, for example to return to the top on every
reopen. Results clamp like the wheel. `scroll` on a node that is not a scrolling group is
rejected. `hearth stage snapshot NODES.json OUT.png --scroll KEY=PIXELS` renders a scrolled
state offline; it fails when `KEY` is not a scrolling container.

Rust applies base properties, then the selected state, then `focus`, local `hover` and
`pressed` overrides. Transitions use Rust's frame clock and continue while the
Scheme process is blocked. Zero duration applies immediately. Input follows the
animated hierarchy and painter order. Arbitrary WGSL, Image, Layer and Clip nodes
are native APIs, not v2 interactive node kinds.

On keyboard-enabled surfaces, a newly introduced `autofocus` node receives
focus only when no valid focus remains. Ordinary patches preserve the user's
pointer and Tab selection. Keep editor keys stable while their content changes.
The native `focus` style reaches decorative descendants of the focused node,
stopping at nested input controls. Shared buttons use this for keyboard feedback
without a producer round trip. Button handlers must reject repeated or modified
activation keys; generic inputs retain typed spaces.

## Input and presentation

Only the owning producer receives node-key events:

```json
{"type":"input","channel":"widget","epoch":1,"seq":2,"key":"button","event":"activate","x":30,"y":35}
```

Events are `hover_enter`, `hover_leave`, `press`, `release`, `activate`, and
`cancel`. A `--layer` surface also sends `context` when the secondary button is
released over an input node (capability `context`). Coordinates are surface
coordinates; `within` gives them as fractions of the node's width and height,
outside 0 to 1 once a drag leaves it (capability `within`). Input must match the
channel's current epoch and sequence, with two
exceptions. Keys, focus changes, hover changes and wheel steps may lag as long as
their node exists, and so may `drag`, `release` and `cancel`, which continue an
accepted press and are delivered with the current sequence. With `late_gestures: true` in the
channel data so may a pointer gesture whose target shows the same text, or
without text the same image, as when it was made; it is delivered with the
current sequence. Leave it out where a click approves something shown elsewhere
in the scene. Other stale or disconnected input is rejected. Disconnect
revokes routing and publishes `connected:false` while retaining the last state.
Reconnection does not replay queued input.

Pointer wheels and touchpads send `event: "scroll"` to the input node under the
pointer without changing keyboard focus. `delta_x` and `delta_y` are logical
pixels; `steps_x` and `steps_y` are wheel steps, including fractional high
resolution steps, or zero for a pixel-only device. Positive values mean right
and down. Consumers prefer nonzero steps and otherwise use pixels, accumulating
fractional movement rather than dropping small touchpad events.

Dragging sends `press`, then `drag` events to the captured input node until
`release` or `cancel`. Pointer events include logical coordinates and lowercase
modifier names. A scene update that removes the target cancels its capture.

After rendering a selected channel, Hearth can send:

```json
{"type":"presented","channel":"widget","epoch":1,"seq":2,"frame_ms":0.4,"validation_us":80,"change_to_presented_ms":1.2}
```

This records **GPU submission, not physical scanout**. `validation_us` measures
worker decode/validation work. `change_to_presented_ms` runs from worker receipt
to the submission report; `frame_ms` is the renderer's frame-work duration.
A receipt can identify an older sequence that was actually rendered while a
newer state was accepted. It remains scoped to the same epoch and producer
connection. Retained but undisplayed channels receive no presentation receipt.

## Inspection and subscriptions

```json
{"type":"inspect","channel":"widget","request_id":"read-1"}
{"type":"subscribe","channel":"widget"}
```

Inspection returns `type:"inspect"`, the echoed `request_id`, `channel`, `epoch`,
`seq`, `nodes`, `data`, and `connected`. Request IDs may be null, numbers, or
strings up to 128 bytes. Unknown channels produce a rejected acknowledgment.

A subscription immediately returns the latest full state as
`type:"channel_update"` with those channel-state fields, excluding `request_id`.
For an unknown channel it returns `type:"subscribed",channel`; future creation
then produces an update. Pending subscription updates coalesce per channel;
partially transmitted messages finish intact. Subscribers do not gain ownership.

## Bounds and backpressure

- At most 16 clients and 32 retained channels; channel watermarks are not evicted.
- Channel names are nonempty, at most 128 bytes, and contain no control characters.
- Each JSON message is at most 1 MiB, excluding its newline. Encoded channel
  `nodes` plus `data` must fit within 1 MiB minus 1024 bytes; all channels together
  are limited to 4 MiB.
- At most 4096 nodes, 64 parent levels, 128-byte keys, 4096-byte text, and 32 states
  per node. State names are at most 128 bytes. Geometry is finite with magnitude
  at most 1,000,000; sizes are nonnegative. Font size is positive and at most 512.
  Colors lie in 0..1; transition durations lie in 0..10000 ms.
- Each client has at most 32 subscriptions and 256 queued outbound messages,
  bounded to 2 MiB. The renderer-to-worker queue holds at most 256 messages.
  Queue failures are reported; input is not silently treated as delivered.

## Weft and Scheme processes

`scheme/widget.scm` owns widget behavior in a dedicated Guile process. Its optional
private control socket evaluates one expression in that process for inspection,
redefinition and advice. Scheme source never travels over the renderer socket.

`scheme/live.scm SOCKET [--activity] [--once]` publishes the `weft` channel with
empty `nodes` and a typed workspace snapshot in `data`. Use `--channel weft` and
`--view zones`, `activity`, or read-only `owner`. Snapshot data includes typed
zones and optional sessions, watches, notices, terminal leases and owner proposals.
Missing information remains explicit.

The adapter waits on inotify changes to persisted workspace state and renderer
socket identity, including broker socket replacement on restart. It consults
trusted Weft watches/notices and refreshes baselines
after notice gaps or generation changes. The isolated broker lacks native
notification hooks, so its persisted-state wakeup is translated into a trusted
notice. This is an adapter over persistence, not a native Weft socket stream.
The waiting loop has a 30-second timeout; persisted-state fingerprints are
compared when filesystem notifications arrive.

`scheme/mirror.scm SOCKET CHANNEL` subscribes and stores the latest channel update
as `hearth-mirror-CHANNEL` in isolated Weft, with `observed_at_ms`, `status`
(`available` or `unavailable`) and `error` (null or a reason). This mirror is
best-effort; broker availability cannot block rendering or widget input. It
reconnects and resubscribes after failure. Startup waiting is unavailable with
no observation timestamp. Renderer EOF or mirror shutdown marks the saved state
unavailable while preserving its last observation timestamp.

Publications exceeding the 120 KiB command budget become a small unavailable
summary preserving channel, epoch, sequence, timestamp and reason, without
`nodes` or `data`. The subscription stays active; the next bounded update can
restore available state.

Channels marked `data.sensitive:true` are excluded from Weft mirroring. The
mirror publishes an unavailable summary containing identity and reason, without
node text or semantic data. Pairing controllers use this for ephemeral prompts.

## Interactive images

An image node's `image` names exactly one pixel source:

| Source | Form | Limits |
| --- | --- | --- |
| Raw | `{width,height,rgba:[...]}` RGBA8 bytes | 1–256 px per side, exactly `width*height*4` bytes |
| Inline PNG | `{width,height,png:"<base64>"}` | at most 94,208 bytes and 1024 px per side |
| Asset | `{asset:"<name>"}` | see Asset roots; `width` and `height` must be absent |

Bounds scale the image; parent offsets and sibling ordering apply. A laid-out image
(one with `layout`) needs no `bounds`: it measures as its pixel size (the `source`
rectangle's size when there is one), an explicit `width` or `height` scales the other
axis by the aspect ratio, and both stretch it. It does not stretch across its
container's cross axis unless `self` says `stretch`. Color alpha sets opacity; RGB does
not tint pixels. Validation and decoding occur outside the frame loop. Unchanged pixel
data reuses native texture identity.

A channel's images together decode to at most 96 MiB and reference at most 128 distinct
images, counted over its committed nodes plus the pending patch. Raw RGBA keeps its
own 1 MiB budget and inline PNG its 8 MiB one inside that total; the 1 MiB JSON message
limit still applies.

### Source rectangle

`source:[x,y,w,h]` on an image node, in image pixels, draws that part of the image into
the node's bounds. It applies to every image source. `w` and `h` must be positive and
the rectangle must lie inside the image (for an asset, the size in its PNG header);
otherwise the patch is rejected. Without `source` the whole image is drawn. A node of
another kind with `source` is rejected. Requires the `image_source` capability.

### Tone

`tone:{shade:[r,g,b], light:[r,g,b], strength}` moves an image towards two linear colours
while each pixel keeps its luminance and alpha, so shading and texture survive. Dark
pixels take the hue of `shade` and bright ones that of `light`; only the hue and
saturation of either count. `strength`, 0 to 1, is how far. A node of another kind with
`tone` is rejected. Requires the `image_tone` capability.

### Asset roots

An asset image names a PNG in an asset root, a directory the renderer was started with.
This is the only place a node causes a file to be read; no node loads a URL or any other
path. Requires the `asset` capability. A renderer started without an asset root does not
advertise it, rejects asset nodes, and behaves as before for every other node.

- Roots. Each root is one real directory, opened once and held as a descriptor, never
  a union of directories. The first root is addressed by a bare name (`"frame.png"`,
  `"cards/atlas.png"`); each further root by `"<directory name>:<name>"`.
- Names. Each `/`-separated component matches `[A-Za-z0-9._-]+` and is not `.` or
  `..`; no leading or empty component; at most 255 bytes and 8 components.
- Containment. Every lookup is `openat2` beneath the root descriptor with symlinks and
  magic links refused, so a symlink anywhere in the path, even one that stays inside
  the root, fails. The target must be a regular file of at most 16 MiB.
- Validation reads only the PNG signature and IHDR (33 bytes) and requires each side to
  be 1–4096 px, then counts the decoded size against the channel caps. It does not
  decode.
- Decoding runs on a worker thread. A patch that needs assets still decoding is held:
  it gets no ack, later updates to the same channel queue behind it, and other channels
  keep applying. It is acked `applied` when its assets are ready, or `rejected` if a
  decode fails or takes longer than 30 s. A held patch is never partly applied. A
  client may have at most 32 updates held; further ones are rejected.
- Cache. Decoded images are shared by every channel under `(root, name)` and replaced if
  the file changes. A channel's committed state keeps its images alive; the renderer
  evicts unreferenced ones, least recently used first, beyond 256 MiB.

Producers using `asset` or `source` list `asset` or `image_source` in
`required_capabilities`: a renderer without them rejects the hello instead of drawing
nodes it would misread.

## Producer liveness

A renderer started with `--layer` watches the owner of its channel. The owner
sends `{"type":"ping"}` (no reply) at least every 250 ms; any baseline or patch
also counts. After `--stall-timeout` (default 2 s, `off` disables it) of
silence the renderer marks the channel stale, kills the producer through a pidfd
taken from the owner's baseline connection, and after a further 500 ms dims the
scene and draws a stale marker. Other renderers accept and ignore `ping`.

## Graphs, shapes and shaders

Capabilities `graph`, `shapes` and `key_capture`; `shader` only with a shader root.
Positions are logical pixels and colours are `[r,g,b,a]` in 0..1. A `line` is
`[width,color]` or `{"width":w,"color":c}`.

### `graph_model`

`{"kind":"graph_model","model":{...}}` draws nothing; it is the static half of a graph.

| Field | Meaning |
| --- | --- |
| `styles` | ≤64 of `{fill, glyph, font_family, glyph_color, glyph_size, image: "contain"\|"cover"}` |
| `ids` | ≤2048 unique ids of 1..256 bytes |
| `style`, `radius`, `glow`, `label` | One per id: style index, radius in 1/16 px, idle glow ×100, label ≤512 bytes |
| `image`, `hires`, `glyph` | Optional, one per id or empty: asset names and a glyph overriding the style's |
| `edges` | Flat index pairs, ≤8192; duplicates merge, self edges are rejected |

An asset that cannot be read leaves the glyph in its place; it never rejects the patch.

### `graph`

`{"kind":"graph","bounds":[...],"input":true,"graph":{...}}` lays out and draws a model.
The renderer owns positions, camera, hover and drags; they survive patches by id.

| Field | Meaning |
| --- | --- |
| `model` | Key of a `graph_model` node |
| `classes`, `class` | ≤64 of `{radius:[mul,add], cap, opacity, attract, z, glow, border: line, image_opacity, rank: 0..4, pickable}` and one index per node |
| `place` | `[index, x, y, radius×16, attract×1000]` rows, world origin at the viewport centre |
| `pick` | `{node, radius, attract}`: centred, and ignored by the forces |
| `selected` | `{node, radius, ms, others_cap}` |
| `mode` | `focus` (default) or `rank` |
| `focus` | `{dim, incident: line, other: line, idle: line}`; `dim` fades what the selection is not linked to, and hovering lights a node and its lines without dimming the rest |
| `ranks`, `links` | Five edge lines by the lower-ranked end; the line from the selection to its neighbours |
| `borders`, `glow` | `{current, hover}` lines; `{image, scale, current, hover}` |
| `labels` | `{nodes, width, size, hover_size, gap, color, outline, font_family}` |
| `orbit`, `motion` | Idle sway, default false; transitions, default true |
| `bleed` | Logical pixels past `bounds` that still draw, default 0 |
| `fade` | `{from, to, ms, easing}`, `easing` one of `linear`, `in_cubic`, `out_cubic`, `in_out_cubic` |
| `enter` | `{scale, swirl, rate}`: the first layout unfolds from `scale` times its size, turning at `swirl` and settling at `rate` per second; without it the layout appears in place |
| `heat`, `view`, `command` | One-shot, applied when `id` changes: `{id, alpha}`; `{id, zoom, x, y, node, margins:[l,t,r,b], ms, easing}`; `{id, op:"step", direction:[x,y]}` |
| `physics` | Overrides `cell`, `repulsion`, `spring_length`, `spring_k`, `collide_padding`, `damping`, `max_speed`, `alpha_decay`, `alpha_min`, `ticks`, `radius_lerp` |

Dragging pins a node after 4 px of travel, dragging the background pans, and the wheel
zooms about the pointer within 0.25..4. A pointer on a graph never moves keyboard focus.

A graph reports `{"type":"input","event":"graph","key":...,"action":...}` with `node` and
`zoom`:

| `action` | When |
| --- | --- |
| `select` | Click on a node that is neither selected nor picked |
| `activate` | Click on the selected or picked node |
| `step` | A `command` ran; `node` may be null and `command_id` names it |
| `near` | The directional neighbours of the selection, or of the pick, or with neither of the viewport centre (`node` null) changed |
| `hover` | The node under the pointer changed |
| `camera` | The camera moved, at most 10 Hz plus once at rest |

`select`, `step` and `near` carry `near`, the neighbour ids `[north,east,south,west]`.

### Companions

- `{"kind":"graph_node","graph":key,"node":id,"ring":{...}}` draws that node, with an
  optional ring, at its own place in the paint order. `ring` is
  `{gap, width, color, ticks, major_every, major:[width,length,opacity], minor:[...]}`;
  `gap` is added to the node's diameter.
- `"anchor_to":{"graph":key,"node":id,"edge":"center"|"left"|"right"|"top"|"bottom"}` on a
  group moves its contents to that point of the node, and hides them while it is absent.

### Shapes

A `rect` also takes `radius`, `border` (a line) and
`gradient:{kind, angle, stops:[[at,color],...]}` with 1..8 ordered stops. A `linear` gradient
(the default) runs left to right at angle 0 and top to bottom at 90. A `radial` one runs from
the centre at 0 to the ellipse that touches the rect's edges at 1, dithered so a glow shows no
bands; end a glow on its own colour with alpha 0, not on transparent black. The rect's
`color` tints the gradient, so leave it white to show the stops as written.
`{"kind":"curves","curves":[{points,width,color}]}` draws up to
256 cubic strokes: `points` is `[x0,y0,...,x3,y3]` and `width` is `[start,end]`.

`{"kind":"blob","bounds":[...],"color":c,"smoothing":k,"frame":{inner,outer,radius},"rects":[{bounds,radius},...],"shadow":{color,size}}`
paints one surface out of the area outside the rounded `inner` rectangle of `frame` and up to
16 rounded rects, joined by circular fillets of radius `smoothing` (default 0). `bounds` clips
everything drawn. The frame ends at `outer`, by default `bounds`; an `outer` that contains
`bounds` keeps fillets full beside a thin border. `inner`, `outer` and the rects use the coordinates
of `bounds`; a rect without width or height draws nothing. `shadow` falls off over `size`
pixels outside the surface. `frame`, `rects` and `shadow` are optional.

A `path` is antialiased, and one at rest is placed on whole physical pixels.

### `shader`

`{"kind":"shader","bounds":[...],"shader":{name, images, params, camera_of, fps, progress}}`
runs the file `name` (ending `.wgsl`) from the shader root: at most four asset images, 64 parameters, the
camera of the graph `camera_of`, `fps` (default 30) and `progress:{from,to,ms,easing}`. The
file defines `@fragment fn fragment(input: VertexOut) -> @location(0) vec4<f32>` returning
premultiplied linear colour; the renderer supplies `VertexOut{position, uv}`, the uniform
`u{size, scale, time, age, progress, pad, camera, params}`, the sampler `samp` and the
textures `image0`..`image3`. `size` is in physical pixels; `size / scale` is logical.

### Captured keys

`"capture_keys":["Tab","Escape"]` on an input node delivers those keys to it as `keypress`
events while it is focused, instead of cycling focus or dismissing the surface.

The stage overlay and ordinary windows handle graph input. A `--layer` surface draws graphs
but reports no `graph` events and ignores `capture_keys`.

## Overlay suspension

The private stage control socket accepts `{"command":"suspend"}` to unmap the
overlay while a screen picker or capture runs. Its reply waits for a Wayland
display synchronization callback and returns `{"ok":true,"token":"…"}`.
`{"command":"resume","token":"…"}` restores that suspension and replies after
the first frame. A later show, hide or suspension invalidates the token.
Suspension preserves the controller; hide retains its normal dismissal behavior.
Desktop workers receive the socket path in `HEARTH_PANEL_CONTROL`.

Ordinary windows exit when hidden unless started with `--window-retain`.
A retained window reports `viewport` with `visible: false` and keeps its
producer connection and scene. The controller owns attachment lifetime;
`show` remaps the same renderer and reports presentation before returning.

## Legacy v1

`--legacy-listen SOCKET` accepts one newline-terminated snapshot per connection:

```json
{"version":1,"kind":"snapshot","workspace":"isolated","generation":"producer","revision":1,"zones":[]}
```

It has no handshake, input routing, acknowledgments, or subscriptions. Revision
must increase within a generation. It retains 64 retired workspace/generation
identities and requires receiver restart when that history fills. Unknown fields
are rejected. `scheme/hearth.scm` and `scheme/scene-demo.scm` target this route;
`scheme/live.scm` targets v2 instead.

Legacy snapshots support typed zones, optional activity, and nested scene data
with `type` tags `rect`, `text`, `group`, `clip`. The message limit is 1 MiB.
Zone limits are 64 names, 16 KiB strings, 1024 rows and 64 columns; wiring rows
have two cells. Scene limits are 4096 nodes and 64 levels. Rejection preserves the
last valid snapshot. `--owner-controls` is supported only through this legacy
route and still requires explicit pointer decisions through the owner broker.
