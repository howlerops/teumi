#!/bin/sh
# Builds `teumi` and `teumi-app-tui` for x86_64 Linux so that they start on
# systems with glibc 2.28 or newer (Debian 10, RHEL 8, Ubuntu 20.04), from the
# current checkout, into the usual target folders:
#
#   target/x86_64-unknown-linux-gnu/release/teumi
#   app/target/x86_64-unknown-linux-gnu/release/teumi-app-tui
#
# A plain `cargo build` takes the newest version of each function from the
# glibc of the machine it runs on: v0.1.13 was built on glibc 2.43, and three
# maths functions kept its terminal app from starting anywhere older. zig links
# against the version named here instead. Same pinned tools as mac-on-linux/.
set -eu

HERE="$(cd "$(dirname "$0")" && pwd)"
cd "$HERE/.."
TARGET=x86_64-unknown-linux-gnu
GLIBC=2.28
TOOLS="${XDG_CACHE_HOME:-$HOME/.cache}/teumi-linux-build"

python3 -m pip install --quiet --disable-pip-version-check --no-deps --require-hashes \
    --only-binary :all: --upgrade --target "$TOOLS" -r "$HERE/mac-on-linux/requirements.txt"
printf '#!/bin/sh\nexec "%s/ziglang/zig" "$@"\n' "$TOOLS" > "$TOOLS/zig"
chmod +x "$TOOLS/zig"
export PATH="$TOOLS/bin:$PATH" PYTHONPATH="$TOOLS" CARGO_ZIGBUILD_ZIG_PATH="$TOOLS/zig"

cargo zigbuild --release --locked --target "$TARGET.$GLIBC" -p teumi-cli
cargo zigbuild --release --locked --target "$TARGET.$GLIBC" --manifest-path app/Cargo.toml --bin teumi-app-tui

# Nothing newer than GLIBC may be asked for.
for program in "target/$TARGET/release/teumi" "app/target/$TARGET/release/teumi-app-tui"; do
    needs="$(readelf -W --version-info "$program" | grep -oE 'GLIBC_[0-9.]+' | cut -d_ -f2 | sort -Vu | tail -1)"
    [ -n "$needs" ] || { echo "$program: no glibc version found" >&2; exit 1; }
    if [ "$(printf '%s\n%s\n' "$needs" "$GLIBC" | sort -V | tail -1)" != "$GLIBC" ]; then
        echo "$program needs glibc $needs, more than $GLIBC" >&2; exit 1
    fi
    echo "$program: glibc $needs or newer"
done
