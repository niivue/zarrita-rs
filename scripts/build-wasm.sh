#!/bin/sh
# Build src/wasm/zarrita.wasm. Path prefixes that name a home directory are
# remapped to fixed ones, so the output does not depend on the machine.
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
# word64.h gives zstd a 64-bit bit buffer, but huf_decompress.c still sizes some
# limits by the 32-bit size_t: its fast and X2 loops would misread or overrun
# the output. The X1 loop is safe, and as fast here.
export CFLAGS_wasm32_unknown_unknown="-I$PWD/crates/zarrita-rs/wasm-shim -include word64.h -DZSTD_LEGACY_SUPPORT=0 -DHUF_DISABLE_FAST_DECODE -DHUF_FORCE_DECOMPRESS_X1 -msimd128 -mbulk-memory -O3 -ffunction-sections -fdata-sections -ffile-prefix-map=$cargo_home=/cargo -ffile-prefix-map=$PWD=/build"
cargo build -p zarrita-rs --target wasm32-unknown-unknown --profile wasm
out=target/wasm32-unknown-unknown/wasm/zarrita_rs.wasm
if command -v wasm-opt >/dev/null 2>&1; then
  # Optimized beside the build, so a failing wasm-opt leaves src/wasm untouched.
  # --remove-exports needs a recent binaryen (120 lacks it; 132 and 134 work).
  wasm-opt "--remove-exports=rust_zstd_wasm_shim_*" -O3 --enable-simd --enable-bulk-memory --dce --remove-unused-module-elements "$out" -o "$out.opt"
  out=$out.opt
else
  echo "build-wasm: wasm-opt not found, src/wasm/zarrita.wasm is not optimized" >&2
fi
cp "$out" src/wasm/zarrita.wasm
node scripts/wasm-fingerprint.mjs --write
