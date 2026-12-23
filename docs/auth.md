# Password prompts

`hearth-polkit` is the session's polkit authentication agent. `hearth-askpass`
is a `SUDO_ASKPASS` program. Both put a full-output overlay with exclusive
keyboard focus on the focused monitor, one at a time across processes
(`$XDG_RUNTIME_DIR/hearth/auth.lock`).

| Program | Flags |
|---|---|
| `hearth-polkit` | `--config DIR`, `--view FILE`, `--helper FILE`, `--session-id ID`, `--timeout-s 5..600` (default 120) |
| `hearth-askpass PROMPT` | none; default config root, 300 s |

Only one agent may register per session. A second `hearth-askpass` exits 1; a
polkit request waits for an open askpass prompt until its own deadline. Cancel,
Escape, timeout, a closed window and any failure deny. A wrong password is
retried twice.

## View program

The look comes from the config root's `scheme/auth-view.scm` (or `--view`), a
Guile program run for the lifetime of one prompt. It reads one JSON state per
line and answers `{"nodes":[...]}`:

| State | Meaning |
|---|---|
| `width`, `height` | surface size |
| `title`, `body`, `detail` | polkit message, identity and action, or the askpass prompt |
| `prompt`, `echo`, `busy` | what PAM asks for, and whether it is waiting |
| `error`, `error_is_error` | PAM or retry message |
| `filled` | whether anything is typed |

The program replaces the `text` of node `auth-entry` with bullets (or the input
when PAM asks for echo). It reads these keys: `auth-cancel`, `auth-submit`,
`auth-enter`, and it expects an autofocused input node for the keyboard.

## Secrets

- Keystrokes go from the renderer to the agent over a mode-0600 socket in a
  fresh mode-0700 directory. The view program never receives them.
- The password goes to `polkit-agent-helper-1` over a pipe (or its socket), and
  from askpass to sudo over stdout. It is never in argv or the environment. The
  polkit cookie goes over the pipe too.
- The channel is `sensitive`: inspection, subscription and Weft mirroring get
  nothing.
- Core dumps are off for all three processes, and the agent and askpass are not
  dumpable. Their own buffers are zeroized.
- The renderer's input queue, `serde_json` scratch space and the compositor hold
  copies that are not wiped. The renderer and view are dumpable.
- A process of the same user can reach the renderer socket and take the channel
  over with a higher epoch. It could equally draw its own prompt.
- Calls from any bus name but the owner of `org.freedesktop.PolicyKit1` are
  refused.

## Verification

`cargo test --test polkit` uses fake dialogs and helpers and a private
`dbus-daemon`; it authenticates no one. The real helper, a real polkit daemon
and the overlay on a compositor are not exercised by it.
