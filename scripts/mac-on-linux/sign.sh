#!/bin/sh
# Signs the two macOS programs of a release, in place, on x86_64 Linux:
#
#   scripts/mac-on-linux/sign.sh <release|practice> <version> <folder with teumi and teumi-app-tui>
#
# release:  with the Developer ID of the Apple developer account, and then has
#           Apple check them (notarization). Needs MAC_CERTIFICATE (base64 of
#           the .p12), MAC_CERTIFICATE_PASSWORD, APPLE_API_KEY (the text of the
#           .p8), APPLE_API_KEY_ID and APPLE_API_ISSUER. It fails when one is
#           missing or Apple says anything but yes, and never falls back to
#           what `practice` does.
# practice: the same signature but for the certificate. Needs no secret and
#           asks nobody.
#
# Nothing can be attached to a bare program, so Apple's answer (the ticket)
# stays with Apple, where a Mac looks it up. docs/RELEASING.md has the rest.
set -eu
umask 077

[ $# = 3 ] || { echo "usage: $0 <release|practice> <version> <folder>" >&2; exit 2; }
MODE=$1 VERSION=$2 DIR=$3
HERE="$(cd "$(dirname "$0")" && pwd)"
TEUMI="$DIR/teumi" APP="$DIR/teumi-app-tui"
# How long to wait for Apple: minutes as a rule, hours when it takes a closer look.
WAIT_SECONDS="${WAIT_SECONDS:-3000}"

fail() { echo "::error::$1" >&2; exit 1; }
case "$MODE" in release | practice) ;; *) fail "release or practice, not $MODE" ;; esac
[ -f "$TEUMI" ] && [ -f "$APP" ] || fail "no teumi and teumi-app-tui in $DIR"
if [ "$MODE" = release ]; then
    for name in MAC_CERTIFICATE MAC_CERTIFICATE_PASSWORD APPLE_API_KEY APPLE_API_KEY_ID APPLE_API_ISSUER; do
        eval "value=\${$name:-}"
        [ -n "$value" ] || fail "no $name: the environment mac-release has it, and only on main (docs/RELEASING.md)"
    done
fi
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# rcodesign does what Apple's codesign and notarytool do. Its own release,
# pinned; RCODESIGN names another one (scripts/test-release.sh).
if [ -z "${RCODESIGN:-}" ]; then
    NAME=apple-codesign-0.29.0-x86_64-unknown-linux-musl
    curl -fsSL --retry 3 --proto '=https' --proto-redir '=https' -o "$WORK/rcodesign.tar.gz" \
        "https://github.com/indygreg/apple-platform-rs/releases/download/apple-codesign%2F0.29.0/$NAME.tar.gz"
    echo "dbe85cedd8ee4217b64e9a0e4c2aef92ab8bcaaa41f20bde99781ff02e600002  $WORK/rcodesign.tar.gz" | sha256sum -c --quiet
    tar -xzf "$WORK/rcodesign.tar.gz" -C "$WORK" "$NAME/rcodesign"
    RCODESIGN="$WORK/$NAME/rcodesign"
fi

# sign <program> <name in the signature> <options...>
# The names stay as they are for good: what somebody allows on a Mac (the
# keychain, the firewall) is kept under name and account, across updates.
sign() {
    program=$1 name=$2
    shift 2
    "$RCODESIGN" sign -C /dev/null --binary-identifier "$name" "$@" "$program" "$WORK/signed" ||
        fail "could not sign $program. When it was Apple's timestamp server, run the failed jobs again"
    chmod 755 "$WORK/signed"
    mv "$WORK/signed" "$program"
}

if [ "$MODE" = practice ]; then
    sign "$TEUMI" dev.teumi.cli --code-signature-flags runtime
    sign "$APP" dev.teumi.app-tui --code-signature-flags runtime
    python3 "$HERE/check.py" --practice "$TEUMI" "$APP"
    exit 0
fi

printf '%s' "$MAC_CERTIFICATE" | base64 -d > "$WORK/certificate.p12" 2> /dev/null ||
    fail "MAC_CERTIFICATE is not base64"
# -legacy: Keychain Access writes its .p12 files with old ciphers.
openssl pkcs12 -legacy -in "$WORK/certificate.p12" -passin env:MAC_CERTIFICATE_PASSWORD \
    -clcerts -nodes -out "$WORK/certificate.pem" 2> /dev/null ||
    fail "MAC_CERTIFICATE_PASSWORD does not open MAC_CERTIFICATE, or that is no .p12 file"
openssl x509 -in "$WORK/certificate.pem" -noout -subject 2> /dev/null | grep -q "Developer ID Application" ||
    fail "MAC_CERTIFICATE holds no Developer ID Application certificate"
openssl x509 -in "$WORK/certificate.pem" -noout -checkend 0 > /dev/null ||
    fail "the certificate in MAC_CERTIFICATE has expired: make a new one (docs/RELEASING.md)"
openssl x509 -in "$WORK/certificate.pem" -noout -checkend $((45 * 86400)) > /dev/null ||
    echo "::warning::the certificate in MAC_CERTIFICATE ends soon ($(openssl x509 -in "$WORK/certificate.pem" -noout -enddate | cut -d= -f2)): make a new one (docs/RELEASING.md)"
printf '%s\n' "$APPLE_API_KEY" > "$WORK/key.p8"
"$RCODESIGN" encode-app-store-connect-api-key -C /dev/null -o "$WORK/key.json" \
    "$APPLE_API_ISSUER" "$APPLE_API_KEY_ID" "$WORK/key.p8" > /dev/null ||
    fail "APPLE_API_KEY is not the text of a .p8 key"

# --for-notarization: the hardened runtime, Apple's timestamp, and only a
# certificate that Apple issued. Teumi needs no exception from the runtime.
sign "$TEUMI" dev.teumi.cli --for-notarization --pem-file "$WORK/certificate.pem"
sign "$APP" dev.teumi.app-tui --for-notarization --pem-file "$WORK/certificate.pem"
rm "$WORK/certificate.p12" "$WORK/certificate.pem"
python3 "$HERE/check.py" --release "$TEUMI" "$APP" > "$WORK/checked" || fail "the programs were not signed as they should be"
cat "$WORK/checked"

# Signed again, a program keeps the hash that Apple's ticket is for. So when
# this job runs again it goes on with what it sent before: Apple answers in
# order, and one more upload would only wait behind the first.
SENT="teumi-$VERSION-${GITHUB_RUN_ID:-local}-$(sha256sum < "$WORK/checked" | cut -c1-12).zip"
notary() { step=$1; shift; "$RCODESIGN" "notary-$step" -C /dev/null --api-key-file "$WORK/key.json" "$@"; }
notary list > "$WORK/list" ||
    fail "Apple's notary service does not take the key (APPLE_API_KEY, APPLE_API_KEY_ID, APPLE_API_ISSUER), or is down"
ID="$(awk -v name="$SENT" '$3 == name && /(accepted|in progress)$/ { print $1; exit }' "$WORK/list")"
if [ -n "$ID" ]; then
    echo "sent to Apple before: $ID"
else
    python3 - "$WORK/$SENT" "$TEUMI" "$APP" <<'PY'
import os, sys, zipfile
with zipfile.ZipFile(sys.argv[1], "w", zipfile.ZIP_DEFLATED) as archive:
    for program in sys.argv[2:]:
        archive.write(program, os.path.basename(program))
PY
    notary submit "$WORK/$SENT" > "$WORK/sent" 2>&1 || {
        cat "$WORK/sent" >&2
        fail "the upload to Apple failed. Start a new run: this one would wait for a file that Apple never got"
    }
    ID="$(sed -n 's/.*created submission ID: *//p' "$WORK/sent")"
    [ -n "$ID" ] || { cat "$WORK/sent" >&2; fail "Apple gave the upload no number"; }
    echo "sent to Apple: $ID"
fi

END=$(($(date +%s) + WAIT_SECONDS))
# One look at a time. It fails while Apple is at work, and when the line does.
until notary wait --max-wait-seconds 0 "$ID" > "$WORK/look" 2>&1; do
    [ "$(date +%s)" -lt "$END" ] || {
        tail -n 5 "$WORK/look" >&2
        fail "Apple has not answered yet ($ID). Run the failed jobs of this run again later: it goes on waiting for the same answer. Was the run stopped during the upload, start a new one"
    }
    if grep -q "reached wait limit" "$WORK/look"; then echo "Apple is at work"; else tail -n 1 "$WORK/look"; fi
    sleep "${POLL_SECONDS:-30}"
done
notary log "$ID" > "$WORK/log.json" || fail "Apple's answer ($ID) could not be read. Run the failed jobs again"
python3 "$HERE/check.py" --release --apple-log "$WORK/log.json" "$TEUMI" "$APP" ||
    fail "Apple did not accept the programs ($ID)"
