# Session lock

`hearth-lock --service NAME [--config DIR] [--config-dir DIR] [--wallpaper IMAGE]`
locks the session through `ext-session-lock-v1` and covers every output,
including ones added while locked. It unlocks only after a PAM supervisor
([pam.md](pam.md)) reports `authenticated` for an attempt this process started.
Every other path, including a crash, a GPU failure or the compositor ending the
lock, exits without unlocking, so the compositor keeps the session locked. On
Hyprland, `misc.allow_session_lock_restore` lets a fresh `hearth-lock` take over
a lock whose client died.

The GPU adapter is chosen before the lock is requested. The config root's fonts,
widgets and assets load after it, and none of them can end the process: a
rejected widget scene falls back to the clock and password field, and a failed
frame or authentication supervisor is retried.

Typing fills a masked field; Return or the arrow submits, Backspace deletes,
Escape, Ctrl+U and Ctrl+Backspace clear. The secret answers the first PAM prompt
of its attempt; a later prompt is shown and waits for new entry. The field holds
at most 4096 bytes and is zeroized when taken. Each character appears as a shape
that settles into a dot; shapes go by position in an order shuffled per run, so
scene nodes carry only the count and timing. A spinner takes the icon's place
while PAM checks. Caps lock, Num lock, a keyboard layout other than the first
and `pam_faillock` notices show under the field.

Until the compositor confirms the lock only the backdrop is drawn and input is
ignored. After authentication the screen leaves within 600 ms; if drawing stalls,
a watchdog releases the lock after 1.5 seconds. It is armed by authentication only.

The surfaces are opaque while locked. After authentication, where the GPU driver
offers premultiplied alpha, they turn transparent so the backdrop fades over what
the compositor draws beneath: the desktop with Hyprland's
`misc.session_lock_xray`, otherwise its blank. No screenshot is taken. Without
premultiplied alpha the screen fades to the background colour.

A config root's extra PAM services are looked up in `--config-dir`, like
`--service`. There is no face unlock: it would need to start on request (Return
on an empty field, or a resume) rather than retry continuously as the
fingerprint reader does, or the camera would unlock the screen as soon as it
locked.

## lock.json

`<config root>/lock.json` chooses the widgets. A missing or invalid file means
none. Every key is optional.

| Key | Value |
|---|---|
| `palette` | `{file, object, colors}`: a JSON file of colours that follows the desktop's scheme, the object inside it, and which of its names each `tokens.json` colour takes; a file with any bad colour is ignored whole |
| `backdrop` | `{wallpaper, shader, images, params, fps, arrival_ms}`: the blurred wallpaper, and a shader under `shaders/` drawn over it with images under `assets/`; `params` are the shader's own numbers |
| `motion` | `false` turns every animation off |
| `clock` | `{twelve_hour, meridiem, font_family, letter_spacing, color, date_color}` |
| `left`, `right` | widget names, top to bottom: `weather`, `media`, `notifications`, `resources`, `fetch`; hidden on outputs 1100 pixels wide or less |
| `avatar` | `{path, frame, seal, converter}`: the picture, a PNG under `assets/` drawn over it, whether a ring is drawn round it, and the command turning another format into PNG (`{input}`, `{output}`; default `gdk-pixbuf-thumbnailer`) |
| `session` | up to 6 `{label, icon, command, danger}` buttons; `command` is an argv run on click without confirmation |
| `icon_font` | the family icons are drawn in; `session[].icon` stands beside the label |
| `icons` | glyphs by name: `lock`, `previous`, `play`, `pause`, `next` and `weather-*` |
| `media` | `{player, art}`: preferred player identity, and whether to show album art (`file:` or `https:`, the latter fetched with `curl`) |
| `notifications` | `{show, state}`; see below |
| `resources` | `{disk, fahrenheit}` |
| `fetch` | `{title, swatches}`; swatches name `tokens.json` colours |
| `style` | `{panel, border, frame, radius, cards}`; `panel`, `border` and `frame` name `tokens.json` colours, `frame` drawing ornamental edges; `cards` gives one widget its own `{radius, frame}` |
| `fingerprint` | `{service, max_tries, available}`; see below |
| `on_lock`, `on_unlock` | argv run once the lock is up and after it is released |

Weather and media come from `hearth-hub`. Notifications are read from the
`--state` file of `hearth-notifications`, by default
`$XDG_STATE_HOME/hearth/notifications.json`. `notifications.show` is `count`
(default), `apps`, `summaries` or `bodies`; text beyond the chosen level is not
kept in the process.

## Fingerprint

`fingerprint.service` names a second PAM policy, run by its own supervisor
beside the password one:

```
auth    required  pam_fprintd.so max-tries=1
account required  pam_unix.so
```

A success counts only if the module sent a message first, so a policy that
succeeds silently never unlocks, and a policy that asks for input is cancelled;
the typed password is never sent to it. An attempt ends after 25 seconds without
a finger and restarts freely. A rejected finger uses one of `max_tries`
(default 3). Five other failures in a row stop the reader until the machine
resumes from sleep. `available` is a command that must succeed before the reader
is used, for example `["fprintd-list", "{user}"]`.

## Idle and sleep

`hearth-idle [--timeout SECONDS COMMAND [--resume COMMAND]]... [--before-sleep COMMAND]
[--lock COMMAND] [--inhibit-when-audio] [--inhibit-when-charging] [--inhibit-file PATH]`
runs shell commands from `ext-idle-notify-v1` notifications, which honour idle
inhibitors. A stage re-arms after input. A command still running from its last
trigger is not started again, so a locker never stacks.

`--before-sleep` holds a logind (elogind) delay inhibitor. On `PrepareForSleep`
it starts the command and releases the inhibitor two seconds later.
`--lock` runs on `loginctl lock-session`. There is no unlock counterpart: only
authentication releases `hearth-lock`.

The `--inhibit-*` flags hold every stage while an MPRIS player is playing, while
no system battery is discharging, or while PATH exists. A hold runs the resume
command of each idle stage and restarts the countdowns when it ends. It does not
affect `--before-sleep` or `--lock`.

```sh
hearth-idle --inhibit-when-audio --inhibit-file "$XDG_RUNTIME_DIR/hearth/keep-awake" \
  --timeout 300 'hearth-lock --service xlock' \
  --timeout 600 "hyprctl dispatch 'hl.dsp.dpms({ action = \"disable\" })'" \
  --resume "hyprctl dispatch 'hl.dsp.dpms({ action = \"enable\" })'" \
  --before-sleep 'hearth-lock --service xlock' --lock 'hearth-lock --service xlock'
```

## Tests

`tests/nested-hyprland.sh tests/lock-session.sh HEARTH_LOCK OUT_DIR` drives the
lock in a private nested Hyprland with the private PAM fixture: a silent
fingerprint policy and a wrong password must keep it locked, and the right
password must unlock it with a clean exit.
`tests/nested-hyprland.sh tests/idle-session.sh HEARTH_IDLE OUT_DIR` checks that
a stage fires, resumes on input, re-arms and is held by the inhibit file.
