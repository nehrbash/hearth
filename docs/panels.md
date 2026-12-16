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

`tests/nested-hyprland.sh tests/popout-panel.sh target/release` opens the
capture popout in a private nested session and checks it is an overlay layer
that Escape closes.
