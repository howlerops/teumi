#!/bin/sh
# Builds `teumi` and `teumi-app-tui` for Apple silicon on x86_64 Linux, from
# the current checkout, into the usual target folders:
#
#   target/aarch64-apple-darwin/release/teumi
#   app/target/aarch64-apple-darwin/release/teumi-app-tui
#
# Needs rustup's toolchain with the aarch64-apple-darwin target, clang, python3
# with pip. No Apple SDK: stubs/ lists the names of the system functions that
# the Rust crates declare, which is all the linker wants to know.
set -eu

HERE="$(cd "$(dirname "$0")" && pwd)"
cd "$HERE/../.."
TARGET=aarch64-apple-darwin
# Not inside the checkout: zig then names its folders relative to the current
# one, and build scripts that run elsewhere do not find them.
TOOLS="${XDG_CACHE_HOME:-$HOME/.cache}/teumi-mac-on-linux"

python3 -m pip install --quiet --disable-pip-version-check --no-deps --require-hashes \
    --only-binary :all: --upgrade --target "$TOOLS" -r "$HERE/requirements.txt"
printf '#!/bin/sh\nexec "%s/ziglang/zig" "$@"\n' "$TOOLS" > "$TOOLS/zig"
chmod +x "$TOOLS/zig"

export PATH="$TOOLS/bin:$PATH" PYTHONPATH="$TOOLS" CARGO_ZIGBUILD_ZIG_PATH="$TOOLS/zig"
export MACOSX_DEPLOYMENT_TARGET=11.0
unset SDKROOT || true
# Through the environment: the app's library is linked too, and `cargo rustc`
# arguments do not reach it.
export CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS="-C link-arg=-F$HERE/stubs -C link-arg=-L$HERE/stubs/lib"

cargo zigbuild --release --locked --target "$TARGET" -p teumi-cli
cargo zigbuild --release --locked --target "$TARGET" --manifest-path app/Cargo.toml --bin teumi-app-tui

python3 "$HERE/check.py" "target/$TARGET/release/teumi" "app/target/$TARGET/release/teumi-app-tui"
