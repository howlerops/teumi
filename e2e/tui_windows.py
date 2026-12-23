#!/usr/bin/env python3
"""Open several terminal windows of plain `teumi` at once, for e2e WIN (run by
run.mjs, python3 -I).

Config (JSON file path in argv[1]): teumi (the CLI), app (teumi-app-tui), home
(private HOME), cwds (one folder per window) and out. Every window runs bare
`teumi` with no server named, as a user types it, all started together. Each
gets a task; all must reach their approval prompt while the others wait on
theirs. The first window is then closed, and the others must go on: they deny
their call and still answer. The last one's terminal is then closed under it.
No server may be left. Writes a JSON result to cfg["out"].
"""
import fcntl
import json
import os
import pty
import re
import select
import signal
import struct
import subprocess
import sys
import termios
import time

cfg = json.load(open(sys.argv[1]))
sys.path.insert(0, os.environ.get("E2E_PYTE_DIR") or "/tmp/claude-0/e2e/pyte")
try:
    import pyte
except ImportError:
    sys.exit("tui_windows.py: pyte is not importable (see e2e/README.md)")


# On the first-run page of the AI accounts.
FIRST_RUN = "useanapikey"


class Window:
    def __init__(self, cwd):
        self.cwd, self.exit = cwd, None
        self.screen = pyte.Screen(120, 40)
        self.stream = pyte.ByteStream(self.screen)
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(cwd)
            os.execve(cfg["teumi"], ["teumi"], {
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "HOME": cfg["home"],
                "TERM": "xterm-256color",
                "LANG": "C.UTF-8",
                "TEUMI_APP_BIN": cfg["app"],
                "TEUMI_DEFAULT_PROVIDER": "mock",
            })
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))

    def text(self):
        return "\n".join(self.screen.display)

    def flat(self):
        return re.sub(r"[^a-z0-9]", "", self.text().lower())

    def ready(self):
        """Connected: the top line names the connection only while it is not."""
        flat = self.flat()
        return "connecting" not in flat and (FIRST_RUN in flat or "whatshouldweworkon" in flat)

    def send(self, data):
        os.write(self.fd, data)

    def hang_up(self):
        os.close(self.fd)
        self.exit = "hung up"


windows = [Window(cwd) for cwd in cfg["cwds"]]


def pump(seconds):
    end = time.time() + seconds
    while time.time() < end:
        live = {w.fd: w for w in windows if w.exit is None}
        ready, _, _ = select.select(list(live), [], [], 0.05)
        for fd in ready:
            try:
                data = os.read(fd, 65536)
            except OSError:
                data = b""
            if not data:
                live[fd].exit = os.waitstatus_to_exitcode(os.waitpid(live[fd].pid, 0)[1])
                continue
            # The keyboard query of crossterm (see tui_pty.py).
            if b"\x1b[?u" in data:
                os.write(fd, b"\x1b[?1u")
            if b"\x1b[c" in data:
                os.write(fd, b"\x1b[?62c")
            live[fd].stream.feed(data)


def wait_all(group, pred, timeout):
    end = time.time() + timeout
    while time.time() < end and not all(pred(w) for w in group):
        pump(0.2)
    return [bool(pred(w)) for w in group]


def servers():
    ps = subprocess.run(["ps", "-eo", "pid,args"], capture_output=True, text=True).stdout
    # By this run's binary: other steps' servers are named with --provider.
    return [l.strip() for l in ps.splitlines() if " serve " in l and "--for-app" in l]


before = set(servers())
res = {}
began = time.time()
res["connected"] = wait_all(windows, lambda w: w.ready(), 45)
# Nothing they wait for takes long: an MCP server that does not answer would
# hold a window up for a minute.
res["seconds"] = round(time.time() - began, 1)
# A fresh HOME opens the page of the AI accounts; Esc backs out of it.
for _ in range(5):
    shown = [w for w in windows if FIRST_RUN in w.flat()]
    if not shown and _:
        break
    for w in shown:
        w.send(b"\x1b")
    pump(1.5)
for n, w in enumerate(windows):
    w.send(f"task of window {n}\r".encode())
res["approval"] = wait_all(windows, lambda w: "yesthisonce" in w.flat(), 60)
res["screens"] = [w.text()[-1500:] for w in windows]

# Close the first window (the server on the default address is its own or a
# neighbour's: either way the others keep theirs).
pump(0.5)
windows[0].send(b"\x03")
pump(0.4)
windows[0].send(b"\x03")
wait_all(windows[:1], lambda w: w.exit is not None, 15)
res["first_exit"] = windows[0].exit

rest = windows[1:]
for w in rest:
    w.send(b"\x1b")  # Esc denies; the mock goes on to its next call
# The next prompt (the mock's write) shows that the run went on.
res["others_went_on"] = wait_all(rest, lambda w: "demooutput" in w.flat(), 30)
res["others_connected"] = ["reconnecting" not in w.flat() for w in rest]
# The last window's terminal goes away while its prompt waits (a closed pane):
# nobody quits the app, and its server must still end.
rest[-1].hang_up()
quit_by_key = rest[:-1]
for _ in range(2):
    for w in quit_by_key:
        if w.exit is None:
            w.send(b"\x03")
    pump(0.4)
wait_all(quit_by_key, lambda w: w.exit is not None, 15)
res["exits"] = [w.exit for w in quit_by_key]
pump(5)
res["serve_left"] = [l for l in servers() if l not in before]
for w in windows:
    if w.exit is None:
        os.kill(w.pid, signal.SIGKILL)
for line in res["serve_left"]:
    try:
        os.kill(int(line.split()[0]), signal.SIGKILL)
    except (ValueError, OSError):
        pass
with open(cfg["out"], "w") as f:
    json.dump(res, f, indent=2)
