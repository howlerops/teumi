#!/usr/bin/env bash
# Teumi installer (Teumi was called Modron until 2026-12). Prefers a GitHub
# release binary for your platform; falls back to building from source when no
# release matches.
#
# Installs `teumi` and `teumi-app-tui`, and a `modron` symlink to `teumi` so
# scripts and muscle memory written for the old name keep working.
#
# Repo: howlerops/teumi, with an automatic fallback to jbeck018/modron, its name
# before the move (GitHub redirects it, so both work). Archive: teumi-<target>.tar.gz, with a fallback to the
# transition-period modron-<target>.tar.gz.
set -euo pipefail

REPO="howlerops/teumi"
FALLBACK_REPO="jbeck018/modron"
# The key releases are signed with: the line of packaging/release-key.pub (a
# test compares the two).
RELEASE_KEY="ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPuviyEyVNCTWoHm5hoCI+cbmcTE0YoED4D8WEQJxi0B teumi-release"
# v0.1.8 is older than the key; this is the digest of its SHA256SUMS.
UNSIGNED_SUMS="4f15bb518c2b64219972ee2e1b49b41efef2adba44d3583fc33d0b0376a45db6"
# TEUMI_* wins; the pre-rename MODRON_* names still work.
INSTALL_DIR="${TEUMI_INSTALL_DIR:-${MODRON_INSTALL_DIR:-$HOME/.local/bin}}"

info() { printf '\033[1;34mteumi\033[0m %s\n' "$1"; }
fail() { printf '\033[1;31merror:\033[0m %s\n' "$1" >&2; exit 1; }

platform() {
  local os arch
  os="$(uname -s)"; arch="$(uname -m)"
  case "$os" in
    Darwin) os="apple-darwin" ;;
    Linux) os="unknown-linux-gnu" ;;
    *) fail "unsupported OS: $os" ;;
  esac
  case "$arch" in
    arm64|aarch64) arch="aarch64" ;;
    x86_64) arch="x86_64" ;;
    *) fail "unsupported architecture: $arch" ;;
  esac
  echo "$arch-$os"
}

TARGET="$(platform)"
VERSION="${TEUMI_VERSION:-${MODRON_VERSION:-latest}}"

# Release download base for a repo.
base_url() {
  if [ "$VERSION" = "latest" ]; then
    echo "https://github.com/$1/releases/latest/download"
  else
    echo "https://github.com/$1/releases/download/$VERSION"
  fi
}

info "installing teumi ($TARGET) into $INSTALL_DIR"
mkdir -p "$INSTALL_DIR"

WORKDIR_DL="$(mktemp -d "${TMPDIR:-/tmp}/teumi-install.XXXXXX")"
trap 'rm -rf "$WORKDIR_DL"' EXIT
# Set by the download loop below.
ARCHIVE=""
TARBALL=""
SUMS_URL=""
SRC_REPO="$REPO"

sha256_tool() {
  # Prints the name of an available SHA-256 tool, or fails.
  if command -v sha256sum >/dev/null 2>&1; then
    echo sha256sum
  elif command -v shasum >/dev/null 2>&1; then
    echo "shasum -a 256"
  else
    fail "neither sha256sum nor shasum found - cannot verify the download"
  fi
}

# Extracts the SHA256SUMS line for $ARCHIVE into $2. Fails unless every
# non-blank line is "<64 lowercase hex>  <name>" or "<64 lowercase hex> *<name>"
# and $ARCHIVE is listed exactly once. Other entries are fine.
pick_sum_line() {
  awk -v f="$ARCHIVE" '
    /^[ \t]*$/ { next }
    {
      h = substr($0, 1, 64); s = substr($0, 65, 2); n = substr($0, 67)
      if (length($0) < 67 || length(h) != 64 || h !~ /^[0-9a-f]+$/ || (s != "  " && s != " *") || n == "" || substr(n, 1, 1) == " ") { bad = 1; exit }
      if (n == f) { hit++; line = $0 }
    }
    END { if (bad || hit != 1) exit 1; print line }
  ' "$1" > "$2"
}

# Fails unless $WORKDIR_DL/SHA256SUMS, from the release at $1, is signed with
# $RELEASE_KEY. Says so where this machine cannot check it.
check_signature() {
  [ -n "$RELEASE_KEY" ] || return 0
  local sums="$WORKDIR_DL/SHA256SUMS" tool
  if ! curl -fsSL --proto '=https' --proto-redir '=https' -o "$sums.sig" "$1/SHA256SUMS.sig" 2>/dev/null; then
    tool="$(sha256_tool)"
    case "$($tool < "$sums")" in "$UNSIGNED_SUMS "*) return 0 ;; esac
    fail "this release is not signed - refusing to install it"
  fi
  if ! command -v ssh-keygen >/dev/null 2>&1; then
    info "note: no ssh-keygen here, so the release's signature was not checked"
    return 0
  fi
  printf 'teumi %s\n' "$RELEASE_KEY" > "$WORKDIR_DL/signers"
  ssh-keygen -Y verify -f "$WORKDIR_DL/signers" -I teumi -n teumi-release -s "$sums.sig" < "$sums" >/dev/null 2>&1 \
    || fail "the release is not signed with Teumi's key - refusing to install it"
}

# Try the release binary. Only "no release for this platform" (HTTP 404)
# or a missing curl falls through to the next candidate and finally to the
# source build; a checksum mismatch or a broken archive is fatal - never
# install an unverified binary and never paper over a tampered one by building
# something else.
#
# Candidates, in order: the new repo's teumi archive, the old repo's teumi
# archive, then each repo's transition-period modron archive.
INSTALLED=0
INSTALLED_AS=""
if command -v curl >/dev/null 2>&1; then
  for candidate in "$REPO teumi" "$FALLBACK_REPO teumi" "$REPO modron" "$FALLBACK_REPO modron"; do
    set -- $candidate
    repo="$1"; name="$2"
    ARCHIVE="$name-$TARGET.tar.gz"
    TARBALL="$WORKDIR_DL/$ARCHIVE"
    BASE="$(base_url "$repo")"
    URL="$BASE/$ARCHIVE"
    SUMS_URL="$BASE/SHA256SUMS"
    HTTP_CODE="$(curl -sSL --proto '=https' --proto-redir '=https' -o "$TARBALL" -w '%{http_code}' "$URL")" || fail "download failed: $URL"
    case "$HTTP_CODE" in
      200)
        SHA_TOOL="$(sha256_tool)"
        curl -fsSL --proto '=https' --proto-redir '=https' -o "$WORKDIR_DL/SHA256SUMS" "$SUMS_URL" \
          || fail "release has no SHA256SUMS ($SUMS_URL) - refusing to install an unverified binary"
        check_signature "$BASE"
        pick_sum_line "$WORKDIR_DL/SHA256SUMS" "$WORKDIR_DL/$ARCHIVE.sha256" \
          || fail "SHA256SUMS is malformed or does not list $ARCHIVE exactly once - refusing to install"
        (cd "$WORKDIR_DL" && $SHA_TOOL -c "$ARCHIVE.sha256" >/dev/null) \
          || fail "checksum mismatch for $ARCHIVE - refusing to install"
        if [ "$name" = "teumi" ]; then
          tar -xzf "$TARBALL" -C "$INSTALL_DIR" teumi \
            || fail "release archive could not be unpacked"
          # The terminal app is in newer archives only; its absence is not an error.
          tar -xzf "$TARBALL" -C "$INSTALL_DIR" teumi-app-tui 2>/dev/null || true
          # Old name -> new binary, so `modron ...` keeps working. A plain
          # file left by an older install is replaced by the link.
          rm -f "$INSTALL_DIR/modron"
          ln -s teumi "$INSTALL_DIR/modron"
          INSTALLED_AS="teumi"
        else
          # A release from before the rename: its binaries keep their names.
          tar -xzf "$TARBALL" -C "$INSTALL_DIR" modron \
            || fail "release archive could not be unpacked"
          tar -xzf "$TARBALL" -C "$INSTALL_DIR" modron-app-tui 2>/dev/null || true
          INSTALLED_AS="modron"
          info "note: this release predates the rename to teumi; installed it as modron"
        fi
        info "installed release binary from $repo (sha256 verified against SHA256SUMS)"
        SRC_REPO="$repo"
        INSTALLED=1
        break
        ;;
      404) info "no $ARCHIVE in $repo ($VERSION)" ;;
      *) fail "unexpected HTTP $HTTP_CODE fetching $URL" ;;
    esac
  done
else
  info "curl not found - cannot fetch a release binary"
fi

if [ "$INSTALLED" -ne 1 ]; then
  info "building from source (requires Rust 1.99+)"
  command -v cargo >/dev/null 2>&1 || fail "cargo not found - install rustup from https://rustup.rs"
  command -v git >/dev/null 2>&1 || fail "git not found - install git to build from source"
  SRC="$WORKDIR_DL/src"
  clone_ok=0
  for repo in "$REPO" "$FALLBACK_REPO"; do
    rm -rf "$SRC"
    if [ "$VERSION" = "latest" ]; then
      git clone --depth 1 "https://github.com/$repo.git" "$SRC" 2>/dev/null && clone_ok=1
    else
      git clone --depth 1 --branch "$VERSION" "https://github.com/$repo.git" "$SRC" 2>/dev/null && clone_ok=1
    fi
    [ "$clone_ok" -eq 1 ] && break
  done
  [ "$clone_ok" -eq 1 ] || fail "could not clone $REPO or $FALLBACK_REPO"
  if [ -d "$SRC/crates/teumi-cli" ]; then
    # -p teumi-cli: the CLI only. The terminal app (`teumi app`) is its own
    # workspace under app/.
    (cd "$SRC" && cargo build --release --locked -p teumi-cli)
    cp "$SRC/target/release/teumi" "$INSTALL_DIR/teumi"
    if [ -f "$SRC/app/Cargo.toml" ]; then
      (cd "$SRC/app" && cargo build --release --locked --bin teumi-app-tui)
      cp "$SRC/app/target/release/teumi-app-tui" "$INSTALL_DIR/teumi-app-tui"
    fi
    rm -f "$INSTALL_DIR/modron"
    ln -s teumi "$INSTALL_DIR/modron"
    INSTALLED_AS="teumi"
  else
    # A tag from before the rename: build and install it under its own names.
    (cd "$SRC" && cargo build --release --locked -p modron-cli)
    cp "$SRC/target/release/modron" "$INSTALL_DIR/modron"
    if [ -f "$SRC/app/Cargo.toml" ]; then
      (cd "$SRC/app" && cargo build --release --locked --bin modron-app-tui)
      cp "$SRC/app/target/release/modron-app-tui" "$INSTALL_DIR/modron-app-tui"
    fi
    INSTALLED_AS="modron"
    info "note: $VERSION predates the rename to teumi; installed it as modron"
  fi
  info "built and installed from source"
fi

case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *) info "note: add $INSTALL_DIR to your PATH (export PATH=\"$INSTALL_DIR:\$PATH\")" ;;
esac
info "done - run: ${INSTALLED_AS:-teumi} --help"
