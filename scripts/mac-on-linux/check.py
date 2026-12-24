"""Checks Mach-O programs that were linked without a Mac.

A Mac kills an Apple silicon program whose signature does not match its bytes,
so every page is hashed against the ad-hoc signature that the linker wrote. The
program must also start on macOS 11 and link nothing outside the system.
"""

import hashlib
import struct
import sys

ARM64 = 0x0100000C
LC_LOAD_DYLIB, LC_CODE_SIGNATURE, LC_BUILD_VERSION = 0xC, 0x1D, 0x32
CODE_DIRECTORY, ADHOC = 0xFADE0C02, 0x2


def check(path):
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
            name = at + struct.unpack("<I", data[at + 8 : at + 12])[0]
            library = data[name : data.index(b"\0", name)].decode()
            if not library.startswith(("/usr/lib/", "/System/Library/")):
                raise ValueError(f"links {library}, which no other Mac has")
        at += size
    if minimum != (11, 0):
        raise ValueError(f"wants macOS {minimum}, not 11.0")
    if signature is None:
        raise ValueError("has no signature")
    pages = 0
    for i in range(struct.unpack(">I", data[signature + 8 : signature + 12])[0]):
        entry = signature + 12 + 8 * i
        blob = signature + struct.unpack(">I", data[entry + 4 : entry + 8])[0]
        if struct.unpack(">I", data[blob : blob + 4])[0] != CODE_DIRECTORY:
            continue
        flags, hashes = struct.unpack(">II", data[blob + 12 : blob + 20])
        count, limit = struct.unpack(">II", data[blob + 28 : blob + 36])
        width, _, _, shift = data[blob + 36 : blob + 40]
        if not flags & ADHOC or limit != signature:
            raise ValueError("its signature is not the linker's own, over the whole file")
        for page in range(count):
            start = page << shift
            digest = hashlib.sha256(data[start : min(start + (1 << shift), limit)]).digest()
            slot = blob + hashes + page * width
            if digest[:width] != data[slot : slot + width]:
                raise ValueError(f"page {page} does not match the signature")
        pages += count
    if not pages:
        raise ValueError("its signature covers nothing")
    return pages


for program in sys.argv[1:]:
    try:
        print(f"{program}: arm64, macOS 11.0, {check(program)} signed pages")
    except ValueError as problem:
        sys.exit(f"{program}: {problem}")
