#!/bin/sh
# Build src/wasm/zarrita.wasm. CI rebuilds it and fails if the committed file
# differs, so the output must not depend on the machine: path prefixes that
# name a home directory are remapped to fixed ones.
set -eu
cd "$(dirname "$0")/.."
sysroot=$(rustc --print sysroot)
commit=$(rustc -vV | sed -n 's/^commit-hash: //p')
cargo_home=${CARGO_HOME:-$HOME/.cargo}
if [ -z "${CC_wasm32_unknown_unknown:-}" ] && [ -x /opt/homebrew/opt/llvm/bin/clang ]; then
  export CC_wasm32_unknown_unknown=/opt/homebrew/opt/llvm/bin/clang
  export AR_wasm32_unknown_unknown=/opt/homebrew/opt/llvm/bin/llvm-ar
fi
export RUSTFLAGS="-C target-feature=+simd128,+bulk-memory --remap-path-prefix=$sysroot/lib/rustlib/src/rust=/rustc/$commit --remap-path-prefix=$cargo_home=/cargo --remap-path-prefix=$PWD=/build"
export CFLAGS_wasm32_unknown_unknown="-msimd128 -mbulk-memory -O3 -ffunction-sections -fdata-sections -ffile-prefix-map=$cargo_home=/cargo -ffile-prefix-map=$PWD=/build"
cargo build -p zarrita-rs --target wasm32-unknown-unknown --profile wasm
cp target/wasm32-unknown-unknown/wasm/zarrita_rs.wasm src/wasm/zarrita.wasm
if command -v wasm-opt >/dev/null 2>&1; then
  wasm-opt "--remove-exports=rust_zstd_wasm_shim_*" -O3 --enable-simd --enable-bulk-memory --dce --remove-unused-module-elements src/wasm/zarrita.wasm -o src/wasm/zarrita.wasm
fi
node scripts/wasm-fingerprint.mjs --write
