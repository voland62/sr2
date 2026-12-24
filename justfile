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
    if [[ -n "{{pkg}}" ]]; then
        cargo test -p "{{pkg}}" {{ if filter != "" { filter } else { "" } }}
    else
        cargo test -p sr2-protocol -p sr2-simulation {{ if filter != "" { filter } else { "" } }}
    fi

# Level 2: Cross-target determinism & pure-WASM simulation compilation check
test-determinism ticks="120":
    cargo test -p sr2-simulation
    cargo check -p sr2-simulation --target wasm32-unknown-unknown
    cargo run -p sr2-app-desktop -- --smoke-check --ticks {{ticks}}

# Fast everyday test suite
test: test-rust

# Full test suite across all active levels
test-all: test-rust test-determinism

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

# --- Web WASM Target ---

# Build Web WASM package (dev profile)
wasm:
    wasm-pack build crates/app-web --target web --dev --out-dir pkg --out-name sr2_app_web

# Build Web WASM package (release profile + wasm-opt -Oz)
wasm-release:
    wasm-pack build crates/app-web --target web --release --out-dir pkg --out-name sr2_app_web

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
