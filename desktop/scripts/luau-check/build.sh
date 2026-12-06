#!/usr/bin/env bash
# Builds src/lib/editor/luau-check.wasm: Luau's parser (the luau0-src version
# pinned in rust-runtime-sys/Cargo.lock, which Rove's runtime compiles with)
# plus check.cpp, for the editor's inline errors and symbols.
#
# Needs wasi-sdk (https://github.com/WebAssembly/wasi-sdk/releases, 25 or
# newer): set WASI_SDK to where it is unpacked. Optional: wasm-opt (binaryen)
# on PATH shrinks the result further.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../.." && pwd)"
WASI_SDK="${WASI_SDK:-$HOME/tools/wasi-sdk-25.0-x86_64-linux}"
version="$(awk '/name = "luau0-src"/{getline; print $3}' "$root/rust-runtime-sys/Cargo.lock" | tr -d '"')"
src="${LUAU_SRC:-$(ls -d "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/luau0-src-"$version" | head -1)/luau}"
[ -d "$src/Ast" ] || { echo "luau0-src $version not found; run cargo fetch in rust-runtime-sys or set LUAU_SRC" >&2; exit 1; }
out="$here/../../src/lib/editor/luau-check.wasm"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

"$WASI_SDK/bin/clang++" --target=wasm32-wasip1 --sysroot="$WASI_SDK/share/wasi-sysroot" \
  -std=c++17 -Oz -flto -fexceptions -fno-rtti -DNDEBUG \
  -I"$src/Ast/include" -I"$src/Common/include" \
  -mexec-model=reactor -Wl,--strip-all -Wl,--gc-sections -Wl,-z,stack-size=1048576 \
  -o "$tmp/luau-check.wasm" \
  "$here/check.cpp" \
  "$src/Ast/src/Allocator.cpp" "$src/Ast/src/Ast.cpp" "$src/Ast/src/Confusables.cpp" "$src/Ast/src/Cst.cpp" \
  "$src/Ast/src/Lexer.cpp" "$src/Ast/src/Location.cpp" "$src/Ast/src/Parser.cpp" \
  "$src/Common/src/StringUtils.cpp"

if command -v wasm-opt >/dev/null; then
  wasm-opt -Oz --strip-debug "$tmp/luau-check.wasm" -o "$tmp/opt.wasm" && mv "$tmp/opt.wasm" "$tmp/luau-check.wasm"
fi
mkdir -p "$(dirname "$out")"
cp "$tmp/luau-check.wasm" "$out"
echo "luau0-src $version -> $out ($(wc -c < "$out") bytes)"
