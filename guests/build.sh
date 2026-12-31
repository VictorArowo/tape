#!/bin/sh
# Builds a sandboxed strategy and prints the path of the module:
#
#   ./guests/build.sh sma-cross
#
# The compiler writes source paths into panic messages. The flags below cut
# them down to `tape/...` and `cargo/...`, so a module doesn't carry your
# home directory around. Checkouts in different places still produce
# different bytes (Cargo names crates after their path), so keep the module
# itself, not just its source, if you want to replay it exactly.
set -eu
name="$1"
root="$(cd "$(dirname "$0")/.." && pwd -P)"
target="$root/target/guests"
CARGO_ENCODED_RUSTFLAGS="$(printf -- '--remap-path-prefix=%s=cargo\037--remap-path-prefix=%s=tape' \
  "${CARGO_HOME:-$HOME/.cargo}" "$root")"
export CARGO_ENCODED_RUSTFLAGS
# From the repository, so rust-toolchain.toml picks the compiler.
cd "$root"
"${CARGO:-cargo}" build --locked --release --quiet \
  --target wasm32-unknown-unknown \
  --manifest-path "guests/$name/Cargo.toml" \
  --target-dir "$target" >&2
crate="$(sed -n 's/^name = "\(.*\)"/\1/p' "guests/$name/Cargo.toml" | head -1 | tr - _)"
echo "$target/wasm32-unknown-unknown/release/$crate.wasm"
