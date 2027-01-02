"""Checks Mach-O programs that were linked and signed without a Mac.

    check.py [--practice | --release] [--apple-log <log>] <programs>

A Mac kills an Apple silicon program whose signature does not match its bytes,
so every page is hashed against the signature. The program must also start on
macOS 11 and link nothing outside the system.

Without a mode the signature is the one that the linker wrote. sign.sh replaces
it: `--practice` and `--release` want the hardened runtime and Teumi's name in
it, and `--release` a certificate of an Apple developer account and a timestamp
too. `--apple-log` is the notary service's log of these programs: it must say
that Apple accepted them and made a ticket for each.
"""

import argparse
import hashlib
import json
import struct
import sys

ARM64 = 0x0100000C
LC_LOAD_DYLIB, LC_CODE_SIGNATURE, LC_BUILD_VERSION = 0xC, 0x1D, 0x32
CODE_DIRECTORY, CMS = 0xFADE0C02, 0xFADE0B01
ADHOC, RUNTIME, LINKER_SIGNED = 0x2, 0x10000, 0x20000
# id-aa-timeStampToken: without one the signature ends with the certificate.
TIMESTAMP = bytes.fromhex("060b2a864886f70d010910020e")


def text(data, at):
    return data[at : data.index(b"\0", at)].decode()


def check(path, mode):
    """Returns the number of signed pages and the code directory's hash."""
    data = open(path, "rb").read()
    magic, cpu = struct.unpack("<II", data[:8])
    if (magic, cpu) != (0xFEEDFACF, ARM64):
        raise ValueError("not a 64-bit Apple silicon program")
    signature = minimum = None
    at = 32
    for _ in range(struct.unpack("<I", data[16:20])[0]):
        command, size = struct.unpack("<II", data[at : at + 8])
        if command == LC_CODE_SIGNATURE:
            signature = struct.unpack("<I", data[at + 8 : at + 12])[0]
        elif command == LC_BUILD_VERSION:
            version = struct.unpack("<I", data[at + 12 : at + 16])[0]
            minimum = (version >> 16, version >> 8 & 0xFF)
        elif command == LC_LOAD_DYLIB:
            library = text(data, at + struct.unpack("<I", data[at + 8 : at + 12])[0])
            if not library.startswith(("/usr/lib/", "/System/Library/")):
                raise ValueError(f"links {library}, which no other Mac has")
        at += size
    if minimum != (11, 0):
        raise ValueError(f"wants macOS {minimum}, not 11.0")
    if signature is None:
        raise ValueError("has no signature")
    directories, certificate = [], b""
    for i in range(struct.unpack(">I", data[signature + 8 : signature + 12])[0]):
        entry = signature + 12 + 8 * i
        blob = signature + struct.unpack(">I", data[entry + 4 : entry + 8])[0]
        magic, length = struct.unpack(">II", data[blob : blob + 8])
        if magic == CODE_DIRECTORY:
            directories.append((blob, length))
        elif magic == CMS:
            certificate = data[blob + 8 : blob + length]
    if len(directories) != 1:
        raise ValueError(f"its signature has {len(directories)} code directories, not one")
    blob, length = directories[0]
    version, flags, hashes, name = struct.unpack(">IIII", data[blob + 8 : blob + 24])
    count, limit = struct.unpack(">II", data[blob + 28 : blob + 36])
    width, _, _, shift = data[blob + 36 : blob + 40]
    if limit != signature:
        raise ValueError("its signature does not cover the whole file")
    if not count:
        raise ValueError("its signature covers nothing")
    for page in range(count):
        start = page << shift
        digest = hashlib.sha256(data[start : min(start + (1 << shift), limit)]).digest()
        slot = blob + hashes + page * width
        if digest[:width] != data[slot : slot + width]:
            raise ValueError(f"page {page} does not match the signature")

    if mode != "release" and not flags & ADHOC:
        raise ValueError("is signed with a certificate, and this is not a release")
    if mode is not None:
        wanted = "dev.teumi.app-tui" if path.endswith("-app-tui") else "dev.teumi.cli"
        if text(data, blob + name) != wanted:
            raise ValueError(f"is signed as {text(data, blob + name)}, not as {wanted}")
        if not flags & RUNTIME or flags & LINKER_SIGNED:
            raise ValueError("is signed without the hardened runtime")
    if mode == "release":
        team = struct.unpack(">I", data[blob + 48 : blob + 52])[0] if version >= 0x20200 else 0
        if flags & ADHOC or not certificate or not team:
            raise ValueError("carries no signature of an Apple developer account")
        if TIMESTAMP not in certificate:
            raise ValueError("its signature has no timestamp")
    return count, hashlib.sha256(data[blob : blob + length]).hexdigest()[:40]


def check_log(log, hashes):
    """Apple's answer: accepted, with a ticket for each of these programs."""
    for issue in log.get("issues") or []:
        print(f"Apple, {issue.get('severity')}: {issue.get('path')}: {issue.get('message')}")
    if log.get("status") != "Accepted":
        raise ValueError(f"Apple says {log.get('status')}: {log.get('statusSummary')}")
    tickets = {ticket.get("cdhash") for ticket in log.get("ticketContents") or []}
    for path, code in hashes.items():
        if code not in tickets:
            raise ValueError(f"Apple made no ticket for {path} ({code})")


parser = argparse.ArgumentParser()
parser.add_argument("--practice", dest="mode", action="store_const", const="practice")
parser.add_argument("--release", dest="mode", action="store_const", const="release")
parser.add_argument("--apple-log")
parser.add_argument("programs", nargs="+")
options = parser.parse_args()
found = {}
for program in options.programs:
    try:
        pages, found[program] = check(program, options.mode)
        print(f"{program}: arm64, macOS 11.0, {pages} signed pages, {found[program]}")
    except ValueError as problem:
        sys.exit(f"{program}: {problem}")
if options.apple_log:
    try:
        check_log(json.load(open(options.apple_log)), found)
        print("accepted by Apple, with a ticket for each")
    except ValueError as problem:
        sys.exit(str(problem))
