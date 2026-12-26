#!/usr/bin/env bash
# Builds the 3D view's browser module into render/web/pkg/:
#   rove_render.js + rove_render_bg.wasm (+ rove_render.d.ts for the app's TypeScript)
#
# Needs (all free, user space):
#   rustup target add wasm32-unknown-unknown
#   cargo install wasm-bindgen-cli --version <the wasm-bindgen version in render/viewer/Cargo.lock>
#   wasm-opt from binaryen (optional: shrinks the module by about a third)
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
viewer="$here/../viewer"
cd "$viewer"

want="$(grep -A1 '^name = "wasm-bindgen"$' Cargo.lock | sed -n 's/^version = "\(.*\)"$/\1/p')"
have="$(wasm-bindgen --version 2>/dev/null | awk '{print $2}' || true)"
if [ "$want" != "$have" ]; then
    echo "wasm-bindgen-cli ${have:-is missing}; the crate uses $want: cargo install wasm-bindgen-cli --version $want" >&2
    exit 1
fi

cargo build --profile wasm --target wasm32-unknown-unknown --features web --lib --locked
rm -rf "$here/pkg"
wasm-bindgen --target web --out-dir "$here/pkg" target/wasm32-unknown-unknown/wasm/rove_render.wasm

if command -v wasm-opt >/dev/null 2>&1; then
    wasm-opt -Oz \
        --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext \
        --enable-mutable-globals --enable-reference-types --enable-multivalue \
        "$here/pkg/rove_render_bg.wasm" -o "$here/pkg/rove_render_bg.opt.wasm"
    mv "$here/pkg/rove_render_bg.opt.wasm" "$here/pkg/rove_render_bg.wasm"
else
    echo "wasm-opt not found: the module is left unoptimised (binaryen's wasm-opt shrinks it)" >&2
fi

wasm="$here/pkg/rove_render_bg.wasm"
raw=$(stat -c %s "$wasm")
gz=$(gzip -9 -c "$wasm" | wc -c)
if command -v brotli >/dev/null 2>&1; then
    br=$(brotli -q 11 -c "$wasm" | wc -c)
    echo "rove_render_bg.wasm: $raw bytes raw, $gz gzip, $br brotli"
else
    echo "rove_render_bg.wasm: $raw bytes raw, $gz gzip"
fi
