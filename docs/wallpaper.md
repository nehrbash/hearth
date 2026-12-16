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
overrides it). While that file does not exist, Burl's
`$XDG_STATE_HOME/burl/wallpaper/path.txt` is used, so switching shells keeps
the current wallpaper. The painter re-reads the selection every second.

ImageMagick's `convert` (`HEARTH_CONVERT` overrides it) decodes and scales the
first frame, so any format it reads works, including SVG. An unreadable image
or no selection paints the Nocturne background colour and logs the error.

`tests/nested-hyprland.sh tests/wallpaper-session.sh target/release` paints and
switches a wallpaper in a private nested session.
