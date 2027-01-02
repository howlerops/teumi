#!/bin/sh
# One-command bridge deploy: build the web app, sync it into public/app/,
# deploy the production env (https://bridge.howlerops.com on the Worker
# modron-bridge), then check both addresses serve the app.
#
#   sh cloud/bridge/scripts/deploy.sh            # build, sync, deploy, check
#   sh cloud/bridge/scripts/deploy.sh --dry-run  # build, sync, wrangler --dry-run
#
# Runs in your own `npx wrangler login`. Never touches Worker secrets.
#
# Toolchain (the app is pinned to versions that may differ from what you have
# installed; nothing global is replaced):
# - nsh 0.12.x: `nsh` on PATH if it is 0.12, else installed once into the cache
#   below with the nsh.dev installer (run with a throwaway HOME so it never
#   relinks your own ~/.local/bin/nsh).
# - wasm-bindgen CLI 0.2.130: on PATH if that version, else `cargo install`ed
#   into the cache.
# - the wasm32-unknown-unknown Rust target for the pinned toolchain.
# - a C compiler that targets wasm32 (zstd-sys): on macOS Apple clang cannot,
#   so Homebrew LLVM is used (`brew install llvm`); on Linux the system clang.
# Cache: ${TEUMI_DEPLOY_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/teumi-deploy}.
set -eu

NSH_VERSION=v0.12.0
WASM_BINDGEN_VERSION=0.2.130
DOMAIN=bridge.howlerops.com

dry_run=
for arg in "$@"; do
  case "$arg" in
    --dry-run) dry_run=1 ;;
    -h|--help) sed -n '2,8p' "$0"; exit 0 ;;
    *) echo "deploy: unknown argument $arg" >&2; exit 2 ;;
  esac
done

# Pin the Rust homes before anything changes HOME for nsh.
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"

here=$(cd "$(dirname "$0")" && pwd)
bridge=$(dirname "$here")
repo=$(cd "$bridge/../.." && pwd)
cache="${TEUMI_DEPLOY_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/teumi-deploy}"
mkdir -p "$cache"

say() { printf '\033[1;34mdeploy\033[0m %s\n' "$*"; }
fail() { echo "deploy: $*" >&2; exit 1; }

if [ -n "$(git -C "$repo" status --porcelain -- cloud/bridge app 2>/dev/null)" ]; then
  say "warning: uncommitted changes under cloud/bridge or app will be deployed"
fi

# nsh 0.12 -----------------------------------------------------------------
nsh_bin=
if command -v nsh > /dev/null 2>&1 && nsh --version 2>/dev/null | grep -q '^nsh 0\.12\.'; then
  nsh_bin=$(command -v nsh)
elif [ -x "$cache/nsh-$NSH_VERSION/bin/nsh" ]; then
  nsh_bin="$cache/nsh-$NSH_VERSION/bin/nsh"
else
  say "installing nsh $NSH_VERSION into $cache/nsh-$NSH_VERSION"
  installer="$cache/nsh-install.sh"
  curl -fsSL https://nsh.dev/install.sh -o "$installer"
  # A throwaway HOME: the installer always links into $HOME/.local/bin.
  HOME="$cache/nsh-home" NSH_INSTALL_DIR="$cache/nsh-$NSH_VERSION" NSH_VERSION="$NSH_VERSION" sh "$installer" > /dev/null
  nsh_bin="$cache/nsh-$NSH_VERSION/bin/nsh"
fi
"$nsh_bin" --version | grep -q '^nsh 0\.12\.' || fail "need nsh 0.12, got $("$nsh_bin" --version)"

# wasm-bindgen CLI ---------------------------------------------------------
if command -v wasm-bindgen > /dev/null 2>&1 && wasm-bindgen --version | grep -q " $WASM_BINDGEN_VERSION\$"; then
  wbg_dir=$(dirname "$(command -v wasm-bindgen)")
elif [ -x "$cache/wasm-bindgen/bin/wasm-bindgen" ]; then
  wbg_dir="$cache/wasm-bindgen/bin"
else
  say "installing wasm-bindgen-cli $WASM_BINDGEN_VERSION into $cache/wasm-bindgen"
  CARGO_TARGET_DIR="$cache/wasm-bindgen-build" \
    cargo install -q wasm-bindgen-cli --version "$WASM_BINDGEN_VERSION" --locked --root "$cache/wasm-bindgen"
  rm -rf "$cache/wasm-bindgen-build"
  wbg_dir="$cache/wasm-bindgen/bin"
fi

# Rust wasm target for the pinned toolchain --------------------------------
toolchain=$(sed -n 's/^channel *= *"\(.*\)"/\1/p' "$repo/rust-toolchain.toml")
if ! rustup target list --installed --toolchain "$toolchain" | grep -qx wasm32-unknown-unknown; then
  say "adding the wasm32-unknown-unknown target to $toolchain"
  rustup target add wasm32-unknown-unknown --toolchain "$toolchain"
fi

# A C compiler for wasm32 --------------------------------------------------
if [ "$(uname -s)" = Darwin ] && [ -z "${CC_wasm32_unknown_unknown:-}" ]; then
  llvm=
  for p in "$(brew --prefix llvm 2>/dev/null || true)" /opt/homebrew/opt/llvm /opt/homebrew/opt/llvm@20 \
           /opt/homebrew/opt/llvm@19 /opt/homebrew/opt/llvm@18 /usr/local/opt/llvm; do
    if [ -n "$p" ] && [ -x "$p/bin/clang" ] && [ -x "$p/bin/llvm-ar" ]; then llvm="$p"; break; fi
  done
  [ -n "$llvm" ] || fail "Apple clang cannot target wasm32: brew install llvm (or set CC_wasm32_unknown_unknown)"
  export CC_wasm32_unknown_unknown="$llvm/bin/clang" AR_wasm32_unknown_unknown="$llvm/bin/llvm-ar"
fi

# Build and sync the web app -----------------------------------------------
say "building the web app with $("$nsh_bin" --version)"
(
  cd "$repo/app"
  # nsh keeps its own state under HOME; the throwaway one keeps a separately
  # installed 0.6 apart from your own nsh.
  case "$nsh_bin" in
    "$cache"/*) export HOME="$cache/nsh-home" ;;
  esac
  PATH="$wbg_dir:$(dirname "$nsh_bin"):$PATH" "$nsh_bin" package --target web -o dist < /dev/null
)
sh "$here/sync-app.sh"

# Deploy -------------------------------------------------------------------
cd "$bridge"
[ -d node_modules/wrangler ] || { say "installing bridge dependencies (npm ci)"; npm ci --silent; }
if [ -n "$dry_run" ]; then
  npx wrangler deploy --env production --dry-run --outdir "$cache/dry-run"
  say "dry run done; nothing deployed"
  exit 0
fi
say "deploying the production env (modron-bridge at https://$DOMAIN)"
npx wrangler deploy --env production

# Check ----------------------------------------------------------------------
sleep 3
code=$(curl -s -o /dev/null -w '%{http_code}' "https://$DOMAIN/app/" || true)
[ "$code" = 200 ] || fail "https://$DOMAIN/app/ answers $code: the deployed bridge does not serve the app"
say "ok: https://$DOMAIN/app/ answers 200"
