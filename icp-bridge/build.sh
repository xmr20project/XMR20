#!/bin/bash
# Builds one of the two programs and prints its SHA-256, to compare with the module hash that ICP shows.
#   ./build.sh bridge     ./build.sh guard
# Needs Rust 1.99.0 with the target wasm32-unknown-unknown. The first build downloads the packages named in Cargo.lock.
set -e
HERE="$(cd "$(dirname "$0")" && pwd -P)"
CARGO="${CARGO_HOME:-$HOME/.cargo}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HERE/target}"
case "$1" in
  bridge) DIR="$HERE/canister"; FILE=xmr20_icp_cosigner.wasm; HOMES=/build ;;
  guard) DIR="$HERE/guard"; FILE=xmr20_icp_guard.wasm; HOMES=/h ;;
  *) echo "which one: bridge or guard"; exit 1 ;;
esac
unset RUSTFLAGS
export CARGO_ENCODED_RUSTFLAGS="$(printf '%s\x1f%s\x1f%s' "--remap-path-prefix=$HOME=$HOMES" "--remap-path-prefix=$CARGO=$HOMES/.cargo" "--remap-path-prefix=$HERE=/src/bridge")"
cd "$DIR"
cargo build --release --locked --target wasm32-unknown-unknown $CARGO_FLAGS
OUT="$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/$FILE"
if command -v sha256sum >/dev/null; then sha256sum "$OUT"; else shasum -a 256 "$OUT"; fi
