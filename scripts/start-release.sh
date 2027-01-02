#!/bin/bash
# Starts the packaged programs of a release or a practice run, on a machine they
# are meant for:
#
#   scripts/start-release.sh <version, e.g. 0.1.14> <folder with the archives>
#
# Works in a temporary folder with an empty home. It installs nothing, needs no
# sign-in or key, and does not touch an installed Teumi or ~/.teumi.
set -euo pipefail

[ $# = 2 ] || { echo "usage: $0 <version> <folder>" >&2; exit 2; }
VERSION=$1 DIR="$(cd "$2" && pwd)"
case "$(uname -sm)" in
    "Darwin arm64") TARGET=aarch64-apple-darwin ;;
    "Linux x86_64") TARGET=x86_64-unknown-linux-gnu ;;
    *) echo "no release is built for $(uname -sm)" >&2; exit 1 ;;
esac
sha() { if command -v sha256sum > /dev/null; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
mkdir "$WORK/home" "$WORK/new" "$WORK/old" "$WORK/project"
clean() { env -i HOME="$WORK/home" TMPDIR="$WORK" PATH="$PATH" LANG=en_US.UTF-8 TERM=xterm-256color "$@"; }
fail() { echo "FAILED: $1" >&2; exit 1; }

echo "== the files"
(cd "$DIR" && sha -c "teumi-$TARGET.tar.gz.sha256" "modron-$TARGET.tar.gz.sha256")
tar -xzf "$DIR/teumi-$TARGET.tar.gz" -C "$WORK/new"
tar -xzf "$DIR/modron-$TARGET.tar.gz" -C "$WORK/old"
TEUMI="$WORK/new/teumi" APP="$WORK/new/teumi-app-tui"
cmp "$TEUMI" "$WORK/old/modron"
cmp "$APP" "$WORK/old/modron-app-tui"
if [ "$TARGET" = aarch64-apple-darwin ]; then
    codesign --verify --strict --verbose=2 "$TEUMI" "$APP"
    SIGNED="$(codesign --display --verbose=2 "$TEUMI" 2>&1)"
    if [[ "$SIGNED" == *"Authority=Developer ID Application"* ]]; then
        # The second asks Apple, so it needs the network.
        codesign --verify --strict -R='anchor apple generic' "$TEUMI" "$APP" || fail "not signed through Apple"
        codesign --verify --check-notarization -R='notarized' "$TEUMI" "$APP" || fail "Apple knows no check of these programs"
        echo "signed with the Apple certificate and checked by Apple"
    else
        echo "note: no Apple signature, as in a practice run that is not on main"
    fi
fi

echo "== the programs"
cd "$WORK/project"
[ "$(clean "$TEUMI" --version)" = "teumi $VERSION" ] || fail "teumi --version does not say $VERSION"
clean "$APP" --help > /dev/null
clean "$TEUMI" --approve-all smoke --provider mock

echo "== HTTPS with the system's certificates"
# Nothing newer is out, so this changes nothing. 403 is GitHub's limit for
# requests without a sign-in: the secure connection worked.
ANSWER="$(clean "$TEUMI" upgrade 2>&1)" || true
echo "$ANSWER"
[[ "$ANSWER" == *"already up to date"* || "$ANSWER" == *"403 Forbidden"* ]] || fail "no secure connection to GitHub"

echo "== the app on a terminal"
cat > "$WORK/open_app.py" <<'PY'
"""Opens a program on a terminal of its own: it must draw and stay open."""
import fcntl, os, pty, select, signal, struct, sys, termios, time

pid, terminal = pty.fork()
if pid == 0:
    os.execv(sys.argv[1], sys.argv[1:])
fcntl.ioctl(terminal, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
drawn, ended, until = 0, None, time.time() + 8
while ended is None and time.time() < until:
    if select.select([terminal], [], [], 0.2)[0]:
        try:
            drawn += len(os.read(terminal, 65536))
        except OSError:
            time.sleep(0.3)
    done, status = os.waitpid(pid, os.WNOHANG)
    if done:
        ended = status
print(f"drew {drawn} bytes,", "stayed open" if ended is None else f"ended with status {ended}", flush=True)
if ended is None:
    os.kill(pid, signal.SIGKILL)
    # macOS lets no program go while its terminal has output that nobody reads.
    os.close(terminal)
    until = time.time() + 10
    while os.waitpid(pid, os.WNOHANG)[0] == 0:
        if time.time() > until:
            print("note: it was told to stop and is not gone after 10 seconds", flush=True)
            break
        time.sleep(0.05)
sys.exit(0 if ended is None and drawn > 500 else 1)
PY
clean python3 "$WORK/open_app.py" "$APP" --demo || fail "the app did not stay open"
echo "STARTED: teumi and teumi-app-tui $VERSION"
