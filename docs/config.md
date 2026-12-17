# Config root

One directory configures a session: `--config DIR`, else
`$XDG_CONFIG_HOME/hearth/active` when that exists. A root that exists but is
broken (dangling link, not a directory, no `config.scm`) is an error, except in
`hearth-lock`, which logs it and uses the default palette. With no root Hearth
runs its built-in desktop panels and default theme.

| Entry | Purpose |
|---|---|
| `config.scm` | Required. Exports `configure!`, which registers panels with `define-panel`. |
| `panels.json` | Panel name to `{surface, max_width, max_height[, min_width, min_height]}`. |
| `tokens.json` | Theme tokens: the core colours, `spacing`, `font_size`. |
| `workers.json` | Extra workers: `{name: {argv, policy}}`. |
| `settings.json` | Paths the generic workers read; below. |
| `assets/`, `shaders/` | Passed to every renderer as `--asset-root` and `--shader-root`. |
| `scheme/`, `ccache/` | The config's own Guile modules, ahead of Hearth's. |

Entry points canonicalize the root once and pass `--config` to every child, so
one process tree never mixes two generations. `hearth check [--config DIR]`
validates the data files and loads `config.scm` to check `panels.json` against
`define-panel`.

## settings.json

Every value is a path: absolute, `~/…`, or relative to the root.

| Key | Worker flag | Default without it |
|---|---|---|
| `keybinds` | `hearth-desktop --keybinds` | `$XDG_STATE_HOME/hearth/keybinds.json` |
| `task_actions` | `hearth-desktop --task-actions` | none; a task action fails |
| `screenshot_cache` | `hearth-capture --cache` | `$XDG_CACHE_HOME/hearth/screenshots` |
| `screenshot_dir` | `hearth-capture --saved` | `$XDG_PICTURES_DIR/Screenshots` |
| `wallpaper_fallback` | `hearth-wallpaper --fallback-selection` | none |
| `guix_defaults` | `hearth-guix --defaults` | none |

A flag beats the setting. Each worker also takes `--config DIR` and otherwise
resolves the default root itself. Only a session with no root at all falls back
to the paths of the desktop that predates config roots (`src/legacy.rs`).

`task_actions` names a JSON object from action name to the Emacs expression the
action runs; the panel only names an action and never sends Lisp.
