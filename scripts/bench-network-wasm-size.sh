#!/usr/bin/env bash
# The existing Bevy client depends on net-reference. Measure the actual cost of
# adding Lightyear to that client rather than labelling this a Lightyear-only build.
set -euo pipefail
export CARGO_INCREMENTAL=0
out=target/test-artifacts/p2p/kp5-wasm
mkdir -p "$out"
for mode in reference combined; do
  options=()
  if [[ $mode = combined ]]; then options=(--features net-lightyear); fi
  echo "Building $mode"
  dir="$out/$mode"
  mkdir -p "$dir"
  cargo tree --locked -p sr2-app-web --target wasm32-unknown-unknown -e features "${options[@]}" > "$dir/tree.txt"
  wasm-pack build crates/app-web --target web --profile wasm-release --no-opt \
    --out-dir "../../$dir" --out-name sr2_app_web -- --locked "${options[@]}"
  wasm-opt -Oz --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext \
    --enable-mutable-globals "$dir/sr2_app_web_bg.wasm" -o "$dir/optimized.wasm"
  raw=$(stat -c%s "$dir/optimized.wasm")
  gzip_size=$(gzip -nc9 "$dir/optimized.wasm" | wc -c)
  br_size=$(brotli -q 11 -c "$dir/optimized.wasm" | wc -c)
  printf '{"client":"%s","raw_bytes":%d,"gzip_bytes":%d,"brotli_bytes":%d}\n' "$mode" "$raw" "$gzip_size" "$br_size" | tee "$dir/size.json"
done
