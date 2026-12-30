# Desktop panels

`hearth panel NAME` opens one panel at a time; running it while another panel
is open dismisses that panel instead. Each panel is a renderer plus the
`scheme/desktop-ui.scm` controller, which lays the 720×760 panel scene into
whatever surface it gets.

Opening a panel replaces the open one, and opening it again closes it.
`hearth panel NAME --status` prints `open` or `closed`, and `--close` closes NAME
if it is the open panel, returning once it has gone.

A manifest entry with `every_output` true opens on every output that has a host
stage. Each output gets its own controller, told its output in
`HEARTH_PANEL_OUTPUT`, and the first to close closes the others.

| Panels | Surface |
|---|---|
| apps, windows, clipboard, emoji | Full-screen overlay |
| audio, bluetooth, notifications, tray, media, network, display, capture, dashboard | Popout beside the bar when the bar opens them; otherwise a window |
| cheatsheet, reminders, session, share | Window |

The bar opens a popout with `hearth panel NAME --anchor OUTPUT EDGE X Y W H`:
the bar's output and edge (`left|right|top|bottom`) and the activating
control's rectangle in output logical pixels. With a config root whose
`panels.json` exists, the panel host places the popout on the side away from
the edge. The built-in panels (`desktop-ui.scm`) place only beside a
right-edge bar, through a legacy bridge that passes the bar width and the
control's vertical centre; other edges get a centred panel. A click outside the card or Escape
closes it. Without a valid anchor the same panel opens as an ordinary window.

`--hover` after the anchor opens a popout for as long as the pointer stays: it
takes input only over its card, takes the keyboard only once clicked, and gives
way to a panel that is already open. The caller closes it, using `pointer` from
the control socket's `status` to tell whether the pointer is over the card.

A panel whose root node carries `layout` (see [the protocol](protocol.md#layout))
is not scaled. The controller gives the root an anchor beside the bar, or the
surface centre, and the renderer places it once its size is known, so the panel
is as tall as its content up to the output height. Build such panels with the
`layout-row`, `layout-column`, `layout-text`, `layout-fill` and `layout-button`
combinators in `scheme/controls.scm`; `scheme/tailscale-ui.scm` is the reference.
The other panels still draw a 720×760 scene.

A panel whose `panels.json` `surface` is `overlay` owns the whole output: its
nodes reach the renderer unmodified, with no fitting, centring, dismiss
backdrop or frame.

## Host hooks

Panel modules registered with `define-panel` may export these optional hooks, in
addition to those listed in `scheme/hearth/panel.scm`. `SEND!` takes a worker
name and a request.

| Hook | Called |
|---|---|
| `panel-start! MODEL SEND!` | Once, after the workers start and before the first scene |
| `panel-viewport! MODEL WIDTH HEIGHT` | For every valid viewport message |
| `panel-leave! MODEL` | When a hosted panel whose `panel-data` has `(leave . #t)` is dismissed; it draws its way out and then answers `panel-closed?`, within two seconds |
| `panel-input-stale? MODEL MESSAGE` | For an input of the current epoch whose positive `seq` is not ahead of the latest scene but that scene is not the one both sent and applied |

A stale input other than a hover change or a wheel step is dropped unless
`panel-input-stale?` returns true, in which case it is handled like a current one. A panel that accepts typing uses it to keep
keys pressed while a scene is in flight.

`tests/nested-hyprland.sh tests/popout-panel.sh target/release` opens the
capture popout in a private nested session and checks it is an overlay layer
that Escape closes.
