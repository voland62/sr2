#!/usr/bin/env bash
# Delay the real AssetServer reader without adding a test flag to the game.
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p target/test-artifacts
out=$(mktemp -d "$PWD/target/test-artifacts/chassis.XXXXXXXX")
echo "Artifacts $out"
cleanup() {
    for pid in "${game:-}" "${writer:-}" "${xserver:-}"; do
        if [[ -n $pid ]]; then
            kill "$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
        fi
    done
}
trap cleanup EXIT
unset WAYLAND_DISPLAY WAYLAND_SOCKET
export XDG_SESSION_TYPE=x11 LIBGL_ALWAYS_SOFTWARE=1 LP_NUM_THREADS=2
export VK_DRIVER_FILES="${SR2_TEST_VK_ICD:?run in the SR2 dev shell}"
export BEVY_ASSET_ROOT="$out"
clang scripts/close-x11-window.c -lX11 -o "$out/close"
Xvfb -displayfd 3 -screen 0 1366x800x24 -nolisten tcp -noreset 3>"$out/display" >"$out/x.log" 2>&1 &
xserver=$!
timeout 10 bash -c 'until [[ -s $1 ]]; do sleep .1; done' _ "$out/display"
DISPLAY=:$(cat "$out/display")
export DISPLAY

file=assets/models/chassis/lynx_low.glb
mkdir -p "$out/$(dirname "$file")"
mkfifo "$out/$file"
(
    exec 3>"$out/$file"
    touch "$out/reading"
    until [[ -f "$out/send" ]]; do sleep .1; done
    cat "$file" >&3
) &
writer=$!
target/debug/sr2-app-desktop -vk --no-shadows --no-msaa --telemetry-jsonl "$out/events" >"$out/log" 2>&1 &
game=$!
wait_for() {
    for _ in {1..600}; do
        if ! kill -0 "$game" 2>/dev/null; then break; fi
        if "$@"; then return; fi
        sleep .1
    done
    tail -20 "$out/log"
    exit 1
}
updates() { grep -c '"kind":"scene_update"' "$out/events" 2>/dev/null || true; }
frames_after() { [[ $(updates) -ge $1 ]]; }
wait_for test -f "$out/reading"
wait_for frames_after $(( $(updates) + 10 ))
grep '"kind":"scene_update"' "$out/events" | tail -1 >"$out/before"
touch "$out/send"
wait_for grep -q 'Lynx ready:' "$out/log"
wait "$writer"
writer=
wait_for frames_after $(( $(updates) + 5 ))
grep '"kind":"scene_update"' "$out/events" | tail -1 >"$out/after"
"$out/close" "$DISPLAY" "$game"
wait "$game"
game=
node - "$out" <<'JS'
const read = name => JSON.parse(require('fs').readFileSync(process.argv[2] + '/' + name))
const a = read('before'), b = read('after')
const assert = require('node:assert/strict')
assert(a.confirmed > 0 && b.confirmed > a.confirmed)
assert.equal(a.epoch, b.epoch)
assert(a.visual_players.length > 0)
assert.deepEqual(a.visual_players.map(p => p.id), b.visual_players.map(p => p.id))
console.log('PASS, confirmed ticks', a.confirmed, '->', b.confirmed)
JS
