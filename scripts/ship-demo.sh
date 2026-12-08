#!/usr/bin/env bash
# Demo of phase 4 on a copy of a ledger, in a sandbox home folder:
# gate promote -> shadow -> fixed-count switch -> watch drop at 100 -> undo.
# Usage: scripts/ship-demo.sh BIN SOURCE_LEDGER OUT_DIR
# Nothing outside OUT_DIR changes. murmel is a stub that logs its arguments.
set -euo pipefail
bin=$1 src=$2 out=$3
mkdir -p "$out"/{home,state,share,bin}
cp "$src" "$out/state/ledger.jsonl"
[ -f "$src.head" ] && cp "$src.head" "$out/state/ledger.jsonl.head"
export HOME="$out/home"
L=(--ledger "$out/state/ledger.jsonl")
G=(--bench "$out/share/bench" --gate "$out/share/gate")
C=(--candidates "$out/share/proposals")
S=(--home "$out/home" --murmel-bin "$out/bin/murmel")
mk() { printf '#!/bin/sh\n%s\n' "$2" > "$out/bin/$1"; chmod 755 "$out/bin/$1"; }
mk murmel "for a in \"\$@\"; do printf '%s\\n' \"\$a\"; done >> '$out/murmel.log'; echo -- >> '$out/murmel.log'; echo demo-task-1"
mk old 'read x; echo "old $x"'
mk new 'read x; case "$x" in *rare*) echo broke; exit 1;; esac; echo "new $x"'

echo "== bench, freeze, dummies"
"$bin" bench build "${L[@]}" "${G[@]}"
"$bin" gate freeze "${L[@]}" "${G[@]}"
"$bin" gate dummy "${L[@]}" "${G[@]}" "${C[@]}"
d1=$(ls -d "$out"/share/proposals/dummy-1-*)
id=$(jq -r .id "$d1/candidate.json")
jq -n --arg id "$id" --arg old "$out/bin/old" --arg new "$out/bin/new" \
  --arg apply "touch $out/live-is-new" --arg undo "rm -f $out/live-is-new && touch $out/undone" \
  '{candidate: $id, old: [$old], new: [$new], apply: $apply, undo: $undo,
    switch_after: 20, effects: ["none"]}' > "$d1/ship.json"

echo "== gate cycle --ship (dry gate, demo only)"
"$bin" gate cycle "${L[@]}" "${G[@]}" "${C[@]}" "${S[@]}" --ship --allow-dry-gate
"$bin" ship status "${L[@]}"

echo "== shadow: 20 inputs (switch at the fixed count 20)"
seq 1 20 | sed 's/^/input /' | "$bin" ship feed "${L[@]}" "${S[@]}" | head -3
"$bin" ship status "${L[@]}"
[ -f "$out/live-is-new" ] && echo "apply ran: live-is-new exists"

echo "== watch: 100 live inputs, 1 in 5 is a new rare kind that new fails on"
seq 0 99 | awk '{ if ($1 % 5 == 0) print "rare input " $1; else print "input " $1 }' \
  | "$bin" ship feed "${L[@]}" "${S[@]}" > /dev/null
"$bin" ship status "${L[@]}"
[ ! -f "$out/live-is-new" ] && [ -f "$out/undone" ] && echo "undo ran: live-is-new gone, undone exists"
echo "== murmel stub calls"; cat "$out/murmel.log"
echo "== ledger"
"$bin" verify "${L[@]}"
jq -c 'select(.kind | test("^(ship|shadow|watch|rollback)")) | select(.kind != "shadow_pair" and .kind != "ship_obs")
       | {seq, kind, candidate, count, pre_fail, pre_n, post_fail, post_n, band, drop, undo_ok, task, why}
       | with_entries(select(.value != null))' "$out/state/ledger.jsonl"
echo "pairs: $(jq -s 'map(select(.kind=="shadow_pair")) | length' "$out/state/ledger.jsonl"), live events: $(jq -s 'map(select(.kind=="ship_obs")) | length' "$out/state/ledger.jsonl")"
