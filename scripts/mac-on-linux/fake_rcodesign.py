#!/usr/bin/env python3
"""Stands in for rcodesign in scripts/test-release.sh: no network, no account.

`build` writes tiny Mach-O files with a linker's signature, `sign` signs them
with everything that check.py looks for, and the notary commands answer from
the folder $APPLE: `sent` holds the uploads, `answer` what Apple says.
"""

import hashlib
import json
import os
import pathlib
import struct
import sys
import zipfile

CODE = 8192
TIMESTAMP = bytes.fromhex("060b2a864886f70d010910020e")


def signed(code, name, flags, team=b"", certificate=b""):
    pages = [hashlib.sha256(code[i : i + 4096]).digest() for i in range(0, CODE, 4096)]
    names = name.encode() + b"\0" + team + b"\0"
    hashes = 96 + len(names)
    directory = struct.pack(
        ">IIIIIIIIIBBBBIIIIQQQQII",
        0xFADE0C02, hashes + 64, 0x20500, flags, hashes, 96, 0, 2, CODE, 32, 2, 0, 12,
        0, 0, 96 + len(name) + 1 if team else 0, 0, 0, 0, 0, 0, 0, 0,
    ) + names + b"".join(pages)  # fmt: skip
    cms = struct.pack(">II", 0xFADE0B01, 8 + len(certificate)) + certificate
    index = struct.pack(">IIII", 0, 28, 0x10000, 28 + len(directory))
    head = struct.pack(">III", 0xFADE0CC0, 28 + len(directory) + len(cms), 2)
    return code + head + index + directory + cms


def code_hash(data):
    at = CODE + struct.unpack(">I", data[CODE + 16 : CODE + 20])[0]
    size = struct.unpack(">I", data[at + 4 : at + 8])[0]
    return hashlib.sha256(data[at : at + size]).hexdigest()[:40]


def build(path):
    commands = struct.pack("<IIIIII", 0x32, 24, 1, 11 << 16, 27 << 16, 0)
    commands += struct.pack("<IIII", 0x1D, 16, CODE, 4096)
    header = struct.pack("<IIIIIIII", 0xFEEDFACF, 0x0100000C, 0, 2, 2, len(commands), 0, 0)
    code = (header + commands + path.encode()).ljust(CODE, b"\1")
    pathlib.Path(path).write_bytes(signed(code, "linker", 0x20002))


command, arguments = sys.argv[1], sys.argv[2:]
apple = pathlib.Path(os.environ["APPLE"])
sent = apple / "sent"
answer = (apple / "answer").read_text().strip() if (apple / "answer").exists() else "Accepted"
if command == "build":
    for path in arguments:
        build(path)
elif command == "sign":
    code = pathlib.Path(arguments[-2]).read_bytes()[:CODE]
    name = arguments[arguments.index("--binary-identifier") + 1]
    if "--for-notarization" in arguments:
        assert "PRIVATE KEY" in pathlib.Path(arguments[arguments.index("--pem-file") + 1]).read_text()
        data = signed(code, name, 0x10000, b"TEAM", b"certificate" + TIMESTAMP)
    else:
        data = signed(code, name, 0x10002)
    pathlib.Path(arguments[-1]).write_bytes(data)
elif command == "encode-app-store-connect-api-key":
    pathlib.Path(arguments[arguments.index("-o") + 1]).write_text("{}")
elif command == "notary-list":
    if answer == "Down":
        sys.exit("Error: 401")
    status = {"In Progress": "in progress", "Invalid": "invalid"}.get(answer, "accepted")
    for number, line in enumerate(sent.read_text().splitlines() if sent.exists() else []):
        print(f"id-{number} 2027-01-02T00:00:00Z {line.split()[0]} submissions {status}")
elif command == "notary-submit":
    lines = sent.read_text().splitlines() if sent.exists() else []
    print(f"created submission ID: id-{len(lines)}", file=sys.stderr)
    if answer == "Upload":
        sys.exit("Error: the line broke")
    with zipfile.ZipFile(arguments[-1]) as archive:
        hashes = [code_hash(archive.read(name)) for name in archive.namelist()]
    sent.write_text("\n".join([*lines, f"{pathlib.Path(arguments[-1]).name} {' '.join(hashes)}"]) + "\n")
elif command == "notary-wait":
    if answer == "In Progress":
        sys.exit("reached wait limit after 0s\nError: notarization took too long")
    if answer == "Lost":
        sys.exit("Error: no route")
elif command == "notary-log":
    hashes = sent.read_text().splitlines()[int(arguments[-1].removeprefix("id-"))].split()[1:]
    log = {"status": "Accepted", "statusSummary": "Ready for distribution", "issues": None}
    log["ticketContents"] = [{"cdhash": code} for code in hashes[: 1 if answer == "Half" else 2]]
    if answer == "Invalid":
        issue = {"severity": "error", "path": "teumi", "message": "The signature is bad"}
        log.update(status="Invalid", statusSummary="errors", issues=[issue], ticketContents=None)
    print(json.dumps(log))
else:
    sys.exit(f"unexpected: {command}")
