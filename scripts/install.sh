#!/bin/sh
# Install harness-loop for this user: binary, systemd user timer.
# No root. Prints the undo command at the end.
set -eu
REPO=$(cd "$(dirname "$0")/.." && pwd)
BIN="$HOME/.local/bin/harness-loop"
UNIT="$HOME/.config/systemd/user"
nice -n 15 cargo build --release --offline -j 2 --manifest-path "$REPO/Cargo.toml"
mkdir -p "$HOME/.local/bin" "$UNIT"
if [ -e "$BIN" ]; then cp -p "$BIN" "$BIN.bak"; fi
install -m 755 "$REPO/target/release/harness-loop" "$BIN"
install -m 644 "$REPO/systemd/harness-loop-capture.service" "$UNIT/"
install -m 644 "$REPO/systemd/harness-loop-capture.timer" "$UNIT/"
systemctl --user daemon-reload
systemctl --user enable --now harness-loop-capture.timer
systemctl --user list-timers harness-loop-capture.timer --no-pager
echo "undo: systemctl --user disable --now harness-loop-capture.timer && rm -f $UNIT/harness-loop-capture.service $UNIT/harness-loop-capture.timer && systemctl --user daemon-reload"
