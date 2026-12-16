# Session lock

`hearth-lock --service NAME [--config-dir DIR] [--wallpaper PNG]` locks the session through
`ext-session-lock-v1` and covers every output, including ones added while
locked. It unlocks only after the PAM supervisor ([pam.md](pam.md)) reports
`authenticated` for an attempt this process started. Every other path, including
a crash, a GPU failure or the compositor ending the lock, exits without unlocking,
so the compositor keeps the session locked.

The GPU adapter and surface format are chosen before the lock is requested, so a
GPU failure never leaves a locked session with nothing drawn. On Hyprland,
`misc.allow_session_lock_restore` lets a fresh `hearth-lock` take over a lock
whose client died.

With `--wallpaper` the PNG is decoded on a worker thread after the lock is
requested, reduced to 160 pixels wide and box-blurred, then drawn under a dark
scrim; the lock never waits on it. The clock and date are measured with the
renderer's fonts and centred.

Typing fills a masked field; Return submits, Backspace deletes, Escape and
Ctrl+U clear. The secret answers the first PAM prompt of its attempt; a later
prompt (for example a second factor) is shown and waits for new entry. The field
holds at most 4096 bytes and is zeroized when taken. Scene nodes carry only the
dot count.

`tests/nested-hyprland.sh tests/lock-session.sh HEARTH_LOCK OUT_DIR` drives the
lock in a private nested Hyprland with the private PAM fixture: a wrong password
must keep it locked and the right one must unlock it with a clean exit.

## Idle and sleep

`hearth-idle [--timeout SECONDS COMMAND [--resume COMMAND]]... [--before-sleep COMMAND]`
runs shell commands from `ext-idle-notify-v1` notifications, which honour idle
inhibitors such as a playing video. A stage re-arms after input. A command still
running from its last trigger is not started again, so a locker never stacks.

`--before-sleep` holds a logind (elogind) delay inhibitor. On `PrepareForSleep`
it starts the command and releases the inhibitor two seconds later, so a lid
close or `loginctl suspend` locks before the machine sleeps.

```sh
hearth-idle --timeout 300 'hearth-lock --service xlock' \
  --timeout 600 'hyprctl dispatch dpms off' --resume 'hyprctl dispatch dpms on' \
  --before-sleep 'hearth-lock --service xlock'
```

`tests/nested-hyprland.sh tests/idle-session.sh HEARTH_IDLE OUT_DIR` checks that a
stage fires, resumes on input and re-arms.
