# Capture workers

Screenshots, frozen frames, previews, recording and the share picker.  The
workers speak JSON lines on stdin and stdout.

## hearth-capture

```
hearth-capture [--once] [--config DIR] [--cache DIR] [--saved DIR]
               [--recordings DIR] [--polish-state FILE] [--app-name NAME]
hearth-capture --previews
```

It emits a `capture` service envelope whose state is `items` (screenshots,
newest first, each with an optional `thumb` asset), `recordings`, `recorder`
(`state`: `idle`, `recording` or `paused`; `elapsed_ms`), `polish`,
`last_color` and `truncated`.  A new envelope is sent only on change;
`elapsed_ms` advancing is not a change.

A request is `{"type":"action","request_id":ID,"action":NAME,...}` and is
answered by `{"type":"result",...}` with status `started`, then the outcome.

| action | extra fields |
|---|---|
| `capture_full`, `capture_region`, `pick_color` | |
| `freeze` | `output`; the result has `frame` (`width`, `height`, `tiles`) |
| `capture_frame` | `region` [x y w h], `logical` [w h], `clipboard_only` |
| `capture_geometry` | `geometry` "X,Y WxH", `clipboard_only` |
| `copy_image`, `save`, `delete`, `edit_image`, `copy_path`, `reveal` | `item_id` |
| `preview` | `item_id`; the result has `view` (`asset`, `width`, `height`) |
| `play_recording`, `delete_recording` | `item_id` |
| `open_recordings`, `toggle_polish` | |
| `record_screen`, `record_screen_sound`, `record_region`, `record_region_sound`, `record_pause`, `record_stop` | |

Frames, thumbnails and views are PNGs in `$XDG_RUNTIME_DIR/hearth-frames`,
named to the renderer as `hearth-frames:FILE`.  The renderer must list that
directory among its asset roots.
A frame is cut into tiles of at most 1920 px a side, and thumbnails and views
are removed with their screenshot.
`save` moves a cached screenshot into the saved directory, under a numbered name
if its own is taken, and reports the outcome with `notify-send`.

With `HEARTH_PANEL_CONTROL` set, the panel is suspended around actions that
would otherwise capture it.

## Previews

`hearth-capture --previews` captures toplevels and outputs with
`ext-image-copy-capture-v1`.  Windows are named by their
`ext-foreign-toplevel-list` identifier, which Hyprland reports as `stableId`.

```
{"type":"capture","request_id":ID,"windows":[...],"outputs":[...],
 "width":W,"height":H,"max_bytes":N}
```

Each target is answered by
`{"type":"preview","request_id","kind":"window"|"output","id","width","height","png"}`
(base64), or the same with `error`, followed by `{"type":"done"}`.  A request
takes at most 32 windows and 16 outputs, sides of 16 to 1024 pixels and 2048 to
90000 bytes per image.

With `"assets":true` a preview carries `asset`, a PNG named
`hearth-frames:FILE`, in place of `png`, or `"unchanged":true` when the image is
as last sent.  `max_bytes` then does not apply.  Each source alternates between
two files, which the worker removes when it ends.  Without a runtime directory
the reply is inline as above.

## hearth-record

```
hearth-record start [--select | --region WxH+X+Y] [--audio]
hearth-record pause | stop | status
```

Recordings go to `HEARTH_RECORD_DIR`, else `$XDG_VIDEOS_DIR/Recordings`.
`pause` toggles.  With `HEARTH_RECORD_NOTIFY` set to an application name it
announces the start and offers to open or delete the saved file.

## hearth-share-picker

The xdg-desktop-portal-hyprland `custom_picker_binary`.  It runs
`hearth panel share` with `XDPH_WINDOW_SHARING_LIST`, `HEARTH_SHARE_SCREENS`,
`HEARTH_SHARE_REPLY` and `HEARTH_SHARE_TOKEN`.  The panel writes the target and,
on a second line, `remember` or `forget` to the reply file; an empty file
cancels.
