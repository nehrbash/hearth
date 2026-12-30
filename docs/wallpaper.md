# Wallpaper

`hearth-wallpaper` paints the selected image on the background layer of every
output, cover-fitted and centred at the output's pixel size. Outputs that
appear later get it too, and a scale change repaints.

```sh
hearth-wallpaper set ~/Pictures/wall.jpg   # record the selection
hearth-wallpaper get                       # print it
hearth-wallpaper                           # paint, following the selection
```

The selection is one absolute path in
`$XDG_STATE_HOME/hearth/wallpaper/path.txt` (`HEARTH_WALLPAPER_STATE`
overrides it). While that file does not exist, the file named by
`--fallback-selection FILE` (or `wallpaper_fallback` in the config root's
`settings.json`) is used, so switching shells keeps the current wallpaper. The
painter re-reads the selection every second.

ImageMagick's `convert` (`HEARTH_CONVERT` overrides it) decodes and scales the
first frame, so any format it reads works, including SVG. An unreadable image
or no selection paints the Nocturne background colour and logs the error.

A new selection crossfades over the old one, and the first image fades in from
the background colour. `--transition MS` sets the duration (default 300, at
most 5000, 0 switches at once). A mode or scale change repaints without a fade.
Each output keeps its current image in memory to fade from.

## Overlays

The config root's `settings.json` may list up to eight images to composite over
the wallpaper, in order, below every window:

```json
{"wallpaper_overlays": [
  {"image": "assets/art.png", "edge": "left", "offset": -63, "width": 359,
   "outputs": ["DP-1"]}
]}
```

`image` is relative to the config root and may not leave it through `..` or an
absolute path. The image is stretched to `width` by the output's full height,
`offset` pixels inward from `edge` (`left` or `right`), with its alpha blended
and anything off the output clipped. `width` and `offset` are logical pixels;
`outputs` limits the overlay to those outputs. A broken overlay is logged once
and skipped. Changes to the list need a restart of the painter.

`tone`, a path that may start with `~/`, names a JSON file with the tone that
recolours the image, as an image node takes it:
`{"shade": [r, g, b], "light": [r, g, b], "strength": 0.4}`. The painter follows
the file; without it, or while it holds `null`, the image keeps its own colours.
`{"flat": [r, g, b]}` instead fills the image's alpha with one linear colour.

## Video

`--video-settings FILE` follows a JSON file and `--video-pointer POINTER` (a
JSON pointer, default the whole document) names the object in it:

```json
{"path": "~/Videos/wall.mp4", "output": "DP-1 DP-2", "speed": 0.5, "enabled": true}
```

While `path` names a file and `enabled` is not false, the painter keeps one
`mpvpaper` child (`HEARTH_MPVPAPER` overrides it) on the background layer, on
the named outputs or all of them. A second later the painter's surfaces there
move to the bottom layer and hold only the overlays, so the still never covers
the video. `speed` changes reach the running player; a new path or output list,
or an output changing mode, scale or position, restarts it. A player that exits
is restarted after 1, 2, 4, 8, 16 and then 30 seconds, and it dies with the
painter. It pauses while a fullscreen window covers an output, which pauses
every output, since one process serves them all.

Selecting a still does not end video mode; whoever owns the settings file
clears `path`.

`enabled` false keeps the still. The same member of `monitors/NAME/shell.json`,
beside `FILE`, overrides it for one output in either direction. The player then
names only the outputs that show the video.

## Picker

`hearth panel wallpaper` shows the images in `$XDG_DATA_HOME/wallpaper`
(`HEARTH_WALLPAPER_DIR` overrides it) as a paged 3×3 grid of thumbnails, with
the current selection highlighted. Clicking a thumbnail, or Tab then Return,
records it; the painter follows within a second. Left/Right and Page Up/Down
turn pages. Only the first 48 images in name order are listed.

`hearth-wallpaper serve` backs the panel. It writes one JSON line per image
with a PNG thumbnail, then a listing line, and applies `{"type":"set","index":N}`
requests from stdin. Thumbnails are cached in
`$XDG_CACHE_HOME/hearth/wallpaper-thumbs`, keyed by path, size and mtime.

`tests/nested-hyprland.sh tests/wallpaper-session.sh target/release` paints and
switches a wallpaper in a private nested session; `tests/wallpaper-panel.sh`
picks one from the panel.
