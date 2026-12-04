#!/bin/sh
# Run every real-window suite in a private nested Hyprland hidden from the desktop.
set -eu
cd "$(dirname "$0")/.."

cargo build --release --bins
cargo test --release --no-run --test stage_overlay

nested=tests/nested-hyprland.sh
$nested cargo test --release --test stage_overlay
for suite in conversation_host conversation_window_lifecycle; do
  HEARTH_TEST_BINARY=target/release/hearth \
    $nested guile --no-auto-compile -L scheme "tests/$suite.scm"
done
