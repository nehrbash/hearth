# Desktop panels

`hearth panel NAME` opens one panel at a time; running it while another panel
is open dismisses that panel instead. Each panel is a renderer plus the
`scheme/desktop-ui.scm` controller, which lays the 720×760 panel scene into
whatever surface it gets.

| Panels | Surface |
|---|---|
| apps, windows, clipboard, emoji | Full-screen overlay |
| audio, bluetooth, notifications, tray, media, network, display, capture, dashboard | Popout beside the bar when the bar opens them; otherwise a window |
| cheatsheet, reminders, session, share | Window |

The bar opens a popout by setting `HEARTH_PANEL_ANCHOR` to
`OUTPUT BAR_WIDTH Y`: the bar's output, its width, and the vertical centre of
the clicked control. The panel then renders as a transparent overlay on that
output at three-quarter scale, to the left of the right-edge bar and centred
on `Y`, clamped 8 px inside the output. A click outside the card or Escape
closes it. Without a valid anchor the same panel opens as an ordinary window.

A panel whose root node carries `layout` (see [the protocol](protocol.md#layout))
is not scaled. The controller gives the root an anchor beside the bar, or the
surface centre, and the renderer places it once its size is known, so the panel
is as tall as its content up to the output height. Build such panels with the
`layout-row`, `layout-column`, `layout-text`, `layout-fill` and `layout-button`
combinators in `scheme/controls.scm`; `scheme/tailscale-ui.scm` is the reference.
The other panels still draw a 720×760 scene.

`tests/nested-hyprland.sh tests/popout-panel.sh target/release` opens the
capture popout in a private nested session and checks it is an overlay layer
that Escape closes.
