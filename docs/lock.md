# Session lock

`hearth-lock --service NAME [--config-dir DIR]` locks the session through
`ext-session-lock-v1` and covers every output, including ones added while
locked. It unlocks only after the PAM supervisor ([pam.md](pam.md)) reports
`authenticated` for an attempt this process started. Every other path, including
a crash, a GPU failure or the compositor ending the lock, exits without unlocking,
so the compositor keeps the session locked.

The GPU adapter and surface format are chosen before the lock is requested, so a
GPU failure never leaves a locked session with nothing drawn. On Hyprland,
`misc.allow_session_lock_restore` lets a fresh `hearth-lock` take over a lock
whose client died.

Typing fills a masked field; Return submits, Backspace deletes, Escape and
Ctrl+U clear. The secret answers the first PAM prompt of its attempt; a later
prompt (for example a second factor) is shown and waits for new entry. The field
holds at most 4096 bytes and is zeroized when taken. Scene nodes carry only the
dot count.

`tests/nested-hyprland.sh tests/lock-session.sh HEARTH_LOCK OUT_DIR` drives the
lock in a private nested Hyprland with the private PAM fixture: a wrong password
must keep it locked and the right one must unlock it with a clean exit.
