# SR2 Clone — unified task runner (Web WASM + Native Linux + future Android)
set shell := ["bash", "-euo", "pipefail", "-c"]

# Show available recipes
default:
    @just --list

# --- Testing Pyramid (see docs/PROJECT_MANIFEST.md §5) ---

# Level 1: Fast Rust unit tests (optional: crate name and/or test filter)
test-rust pkg="" filter="":
    #!/usr/bin/env bash
    set -euo pipefail
    # Inspect the external consumer in isolation, including its test dependencies.
    if [[ -z "{{pkg}}" || "{{pkg}}" == sr2-session-contract ]]; then
        tree=$(cargo tree -p sr2-session-contract --prefix none --edges normal,build,dev)
        if grep -E '^(bevy|avian|lightyear|rapier|matchbox|sr2-(networking|simulation|client-bevy))' <<< "$tree"; then
            echo "GameSession contract tests depend on a concrete backend" >&2
            exit 1
        fi
    fi
    if [[ -n "{{pkg}}" ]]; then
        cargo test -p "{{pkg}}" {{ if filter != "" { filter } else { "" } }}
    else
        cargo test -p sr2-protocol -p sr2-simulation -p sr2-networking -p sr2-session-contract {{ if filter != "" { filter } else { "" } }}
    fi

# Level 2: Cross-target determinism & pure-WASM simulation compilation check
test-determinism ticks="1000":
    cargo test -p sr2-simulation
    cargo check -p sr2-simulation --target wasm32-unknown-unknown
    cargo run -p sr2-app-desktop -- --smoke-check --ticks {{ticks}} --cubes 300 --tick-rate 60
    cargo run -p sr2-app-desktop -- --smoke-check --ticks {{ticks}} --cubes 300 --tick-rate 15

# Level 2.5: Dedicated headless P2P WebRTC E2E harness (zero-Bevy by default; enables net-lightyear when requested)
test-p2p *args="":
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ " {{args}} " == *"--provider lightyear"* || " {{args}} " == *"--provider=lightyear"* || " {{args}} " == *"--provider ly"* || " {{args}} " == *"--suite bench"* || " {{args}} " == *"lightyear-"* ]]; then
        CARGO_INCREMENTAL=0 cargo run --locked -p sr2-p2p-harness --features net-reference,net-lightyear -- {{args}}
    else
        cargo run -p sr2-p2p-harness -- {{args}}
    fi

# Level 4: Cross-browser + Native Linux 1000-tick bit-exact determinism check (Chromium + Firefox + x86_64)
test-e2e ticks="1000" cubes="300":
    node scripts/bench-cross-browser.mjs {{ticks}} {{cubes}}

# Fast everyday test suite
test: test-rust

# Full test suite across all active levels
test-all: test-rust test-determinism test-p2p test-e2e

# --- Benchmarks (Phase 0.3) ---

# Run native Linux GPU & pipeline benchmark matrix (-vk vs -gl)
bench-native frames="150":
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build -p sr2-app-desktop
    BIN="./target/debug/sr2-app-desktop"
    for backend in -vk -gl; do
      echo "=== Backend: $backend ==="
      "$BIN" "$backend" --cubes 1 --no-physics --bench-frames "{{frames}}" | grep "^BENCH_REPORT_JSON:"
      "$BIN" "$backend" --cubes 300 --no-physics --bench-frames "{{frames}}" | grep "^BENCH_REPORT_JSON:"
      "$BIN" "$backend" --cubes 300 --bench-frames "{{frames}}" | grep "^BENCH_REPORT_JSON:"
      "$BIN" "$backend" --cubes 300 --no-shadows --no-msaa --bench-frames "{{frames}}" | grep "^BENCH_REPORT_JSON:"
      "$BIN" "$backend" --cubes 300 --no-shadows --no-msaa --no-vsync --bench-frames "{{frames}}" | grep "^BENCH_REPORT_JSON:"
    done

# Build release WASM with wasm-opt -Oz and measure raw / gzip / brotli sizes
bench-wasm-size: wasm-release
    #!/usr/bin/env bash
    set -euo pipefail
    WASM="crates/app-web/pkg/sr2_app_web_bg.wasm"
    RAW=$(stat -c%s "$WASM")
    GZ=$(gzip -9 -c "$WASM" | wc -c)
    BR=$(brotli -q 11 -c "$WASM" | wc -c)
    LC_ALL=C printf "WASM raw:    %10d bytes (%.2f MB)\n" "$RAW" "$(awk "BEGIN{printf \"%.2f\", $RAW/1048576}")"
    LC_ALL=C printf "WASM gzip:   %10d bytes (%.2f MB)\n" "$GZ"  "$(awk "BEGIN{printf \"%.2f\", $GZ/1048576}")"
    LC_ALL=C printf "WASM brotli: %10d bytes (%.2f MB)\n" "$BR"  "$(awk "BEGIN{printf \"%.2f\", $BR/1048576}")"

# --- Native Linux Target ---

# Typecheck native Linux client
desktop-check:
    cargo check -p sr2-app-desktop

# Run native Linux deterministic smoke check (optional tick count)
desktop-smoke ticks="120":
    cargo run -p sr2-app-desktop -- --smoke-check --ticks {{ticks}}

# Run native Linux graphical Bevy client (pass -vk [default] or -gl)
desktop *args="":
    cargo run -p sr2-app-desktop -- {{args}}

# --- P2P WebRTC Signaling ---

# Start local Matchbox-compatible signaling server for WebRTC P2P rooms (default ws://127.0.0.1:3536)
signaling addr="0.0.0.0:3536":
    cargo run -p sr2-networking --bin sr2-signaling -- {{addr}}

# Launch an interactive headless P2P bot peer in a room (e.g. `just p2p-bot arena-1 --walk`)
p2p-bot room="arena-1" *args="":
    cargo run -p sr2-p2p-harness -- bot --room {{room}} {{args}}

# --- Web WASM Target ---

# Build Web WASM package (dev profile)
wasm:
    wasm-pack build crates/app-web --target web --dev --out-dir pkg --out-name sr2_app_web

# Build experimental Phase 1.6 Web WASM package with net-lightyear into target/wasm-lightyear-pkg
wasm-lightyear:
    CARGO_INCREMENTAL=0 wasm-pack build crates/app-web --target web --dev --out-dir ../../target/wasm-lightyear-pkg --out-name sr2_app_web_lightyear -- --locked --features net-lightyear

# Run real graphical clients Web (Chrome WASM) <-> Native Linux (Xvfb) Lightyear+Avian Rollback verification (Task 1.6.7)
test-game-web-linux *args="": wasm
    cargo build --locked -p sr2-networking --bin sr2-signaling
    cargo build --locked -p sr2-app-desktop
    node scripts/test-game-web-linux.mjs --rebuild-web {{args}}

# Run real Browser WASM <-> Native Linux Lightyear+Avian verification (collision + background tab switch)
test-web-lightyear *args="": wasm-lightyear
    CARGO_INCREMENTAL=0 cargo build --locked -p sr2-networking --bin sr2-signaling
    CARGO_INCREMENTAL=0 cargo build --locked -p sr2-p2p-harness --no-default-features --features net-lightyear
    node scripts/test-web-linux-lightyear.mjs {{args}}

# Run real Browser WASM <-> Native Linux strict Lockstep bit-exact verification (KP-2)
test-web-lightyear-lockstep *args="": wasm-lightyear
    CARGO_INCREMENTAL=0 cargo build --locked -p sr2-networking --bin sr2-signaling
    CARGO_INCREMENTAL=0 cargo build --locked -p sr2-p2p-harness --no-default-features --features net-lightyear
    node scripts/test-web-linux-lightyear.mjs --scenario WEB-LINUX-LOCKSTEP --sync lockstep --prediction-window 0 {{args}}

# Build Web WASM package (size-optimized wasm-release profile + wasm-opt -Oz)
wasm-release:
    wasm-pack build crates/app-web --target web --profile wasm-release --no-opt --out-dir pkg --out-name sr2_app_web
    wasm-opt -Oz --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext --enable-mutable-globals crates/app-web/pkg/sr2_app_web_bg.wasm -o crates/app-web/pkg/sr2_app_web_bg.wasm

# Start Vite dev server for Web client
web-dev:
    pnpm --filter @sr2/game-client dev

# Typecheck Web client TypeScript
web-typecheck:
    pnpm --filter @sr2/game-client typecheck

# Build Web client bundle (assumes WASM pkg is already built)
web-build:
    pnpm --filter @sr2/game-client build

# Preview built Web client bundle
web-preview:
    pnpm --filter @sr2/game-client preview

# Full Web production build (WASM release + Vite bundle)
build-web: wasm-release web-build

# --- Combined Checks ---

# Mandatory pre-commit check across simulation, protocol, native Linux, and Web TS
check: test desktop-check web-typecheck

# Open only the SR2 scene in a dedicated, local Blender Lab MCP bridge. Ctrl+C to close.
art-bridge scene="art/blender/chassis/lynx_low.blend":
    blender --background --disable-autoexec -t 2 "{{scene}}" --command blender_mcp --host 127.0.0.1 --port 19876

# Rebuild the first chassis, GLB and preview without a running MCP server.
art-lynx:
    blender --background --factory-startup -t 2 --python-exit-code 1 --python art/blender/chassis/lynx.py

# Export the original high-detail reference.
art-export-high:
    blender --background --disable-autoexec -t 2 art/blender/chassis/lynx.blend --python-exit-code 1 --python art/blender/export_lynx.py

# Native Linux async GLB smoke test with a blocked reader on an isolated X display.
test-chassis-load:
    cargo build --locked -p sr2-app-desktop
    bash scripts/test-chassis-load.sh

# Bake the atlas, rebuild the low-poly chassis, GLB and preview.
art-lynx-low:
    blender --background --factory-startup -t 2 --python-exit-code 1 --python art/blender/chassis/lynx_low.py

# Export the edited game asset without regenerating the Blender scene.
art-export:
    blender --background --disable-autoexec -t 2 art/blender/chassis/lynx_low.blend --python-exit-code 1 --python art/blender/export_lynx_low.py
