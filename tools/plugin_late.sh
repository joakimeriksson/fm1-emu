#!/usr/bin/env bash
# The plugin's late audio on macOS with its priority and without it (FM1_NO_PRIORITY), run in
# turns (on, off, on, off, ...: a Mac's drift between runs is as large as the difference). Each run
# is crates/fm1-plugin/examples/late.rs: the machine's thread as the plugin runs it, a host's
# real-time audio thread taking 512-frame blocks, and a window's thread drawing at 60 Hz, with
# BUSY processes beside them that take a core each.
#   tools/plugin_late.sh [seconds=60] [busy=8] [instances=1] [rounds=2] [firmware=felucca]
# Start it on a quiet Mac: the busy processes are the load, and anything else running skews it.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
SECS="${1:-60}"; BUSY="${2:-8}"; N="${3:-1}"; ROUNDS="${4:-2}"; FW="reference/firmwares/${5:-felucca}.fwsc"
[ -f "$FW" ] || { echo "no $FW (tools/fetch_firmwares.mjs)" >&2; exit 1; }
cargo build --release --manifest-path crates/fm1-plugin/Cargo.toml --example late
BIN=crates/fm1-plugin/target/release/examples/late
pids=()
stop_busy() { [ ${#pids[@]} -eq 0 ] || { kill "${pids[@]}" 2>/dev/null; wait "${pids[@]}" 2>/dev/null; } || true; pids=(); }
trap stop_busy EXIT
for r in $(seq "$ROUNDS"); do
  for mode in on off; do
    for _ in $(seq "$BUSY"); do yes >/dev/null & pids+=($!); done
    if [ $mode = on ]; then out="$("$BIN" "$FW" "$SECS" "$N")"; else out="$(FM1_NO_PRIORITY=1 "$BIN" "$FW" "$SECS" "$N")"; fi
    stop_busy
    echo "round $r, priority $mode, $N instance(s), $BUSY busy: $out"
  done
done
