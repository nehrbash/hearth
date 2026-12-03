# Display settings

Hearth edits the literal monitor rules in
`$XDG_CONFIG_HOME/hypr/monitors-generated.lua` (under `~/.config` by default).
The compositor must load this file. Each connected display needs one matching
output selector. Unsupported Lua, duplicate fields or ambiguous selectors make
configuration editing unavailable; observations and brightness remain separate.

Edits preserve rule order, comments, disconnected displays and fields that the
panel does not change. In particular, VRR policy comes from the configuration,
not the compositor's runtime VRR activity flag. The parser accepts literal
strings, numbers and booleans in `hl.monitor` tables; it never executes Lua.

Preview journals the original file, installs the candidate atomically and
reloads the selected compositor. Observable settings must match the request
before Keep is available. Revert and the preview deadline restore the declared
configuration; unmanaged live `eval` changes are outside this ownership model.

The Cellar Home service runs `hearth-display --watch-recovery` throughout the
Hyprland session. It recovers abandoned journals without opening the panel,
including at session startup. A live editor holds a lock; recovery never
competes with it. A stopped or hung editor retaining that lock is outside the
recovery guarantee. Restarting the compositor resolves the instance again.

File fingerprints detect ordinary conflicts with other editors. They are
optimistic checks, not an atomic compare-and-swap with writers such as Burl
that do not share Hearth's lock. A detected external replacement is preserved.

The generated file is the existing source of truth shared with Burl. A second
settings database would require synchronization and could diverge from the
configuration Hyprland actually loads.
