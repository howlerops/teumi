#!/usr/bin/env python3
"""Drive the terminal app under a pty for e2e T1 (run by run.mjs, python3 -I).

Config (JSON file path in argv[1]): bin, serve_bin, url, home, cwd, out,
mode (t1 default, t2, t3, t4, t4b, t5, t6, t7, t7b, t8) and marks (a directory for progress markers the
Node side waits on in t4).
Starts `teumi-app-tui --provider mock --approval-mode ask` with TEUMI_BIN and TEUMI_URL set and
HOME private, then: waits until it is ready, types a task, waits for the
approval prompt, presses Esc, presses Ctrl+C twice, and records what it saw.
Writes a JSON result to cfg["out"]. Kills anything it left running.
"""
import base64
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
port = cfg["url"].rsplit(":", 1)[1]
# Checks read the RENDERED screen, not the byte stream: ratatui writes only the
# cells that changed, so a word that replaces another never shows up as one
# contiguous string in the raw output (FINDINGS F14). pyte is a pure-Python
# terminal emulator kept outside the repo (see e2e/README.md, Prerequisites).
PYTE_DIR = cfg.get("pyte") or os.environ.get("E2E_PYTE_DIR") or "/tmp/claude-0/e2e/pyte"
sys.path.insert(0, PYTE_DIR)
try:
    import pyte
except ImportError:
    sys.exit("tui_pty.py: pyte is not importable from " + PYTE_DIR + " (see e2e/README.md)")
buf = b""
screen = pyte.Screen(120, 40)
stream = pyte.ByteStream(screen)


def text():
    return "\n".join(screen.display)


def strip(s):
    # CSI and charset escapes; ratatui redraws move the cursor instead of spaces.
    return re.sub(r"\x1b\[[0-9;?]*[A-Za-z]|\x1b[()][A-Za-z0-9]|\x1b[=>78]", "", s)


def squash(s):
    return re.sub(r"[^a-z0-9]", "", strip(s).lower())


def pump(seconds):
    global buf
    end = time.time() + seconds
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.1)
        if r:
            try:
                data = os.read(fd, 65536)
            except OSError:
                return
            if not data:
                return
            buf += data
            # crossterm's supports_keyboard_enhancement() writes CSI ? u and
            # CSI c and waits for an answer. Answer as a kitty-capable terminal
            # would (flags 1 = disambiguate; DA1 ends the wait), so the app
            # enables the kitty keyboard protocol and Shift+Enter is reported.
            if b"\x1b[?u" in data:
                os.write(fd, b"\x1b[?1u")
            if b"\x1b[c" in data:
                os.write(fd, b"\x1b[?62c")
            stream.feed(data)
            # A full repaint asks where the cursor is, and waits for the answer.
            if b"\x1b[6n" in data:
                os.write(fd, b"\x1b[%d;%dR" % (screen.cursor.y + 1, screen.cursor.x + 1))


# The first answer of an approval, the first-run page, and the empty message box.
ASKS = "yesthisonce"
FIRST_RUN = "useanapikey"
EMPTY = (
    "What should we work on?", "Ask for the next change", "Add something while it works",
    "Say what to do instead",  # after a turn you stopped
)


def recent():
    return squash(text())


def ready():
    """Connected: the top line names the connection only while it is not."""
    return "connecting" not in recent() and (FIRST_RUN in recent() or composer() in EMPTY)


def composer_row():
    """The row of the message box, without what the side panel shows beside it."""
    rows = [re.match(r" ?\u2502 \u276f .*?\u2502", r) for r in screen.display]
    rows = [m.group(0) for m in rows if m]
    return rows[-1] if rows else ""


def composer():
    """The text in the message box."""
    return composer_row().strip(" \u2502\u276f") or None


def wait_for(pred, timeout):
    end = time.time() + timeout
    while time.time() < end:
        pump(0.2)
        if pred():
            return True
    return False


def wait_approval(timeout):
    """Polls every 20 ms until the approval prompt shows; returns when it did."""
    end = time.time() + timeout
    while time.time() < end:
        pump(0.02)
        if ASKS in recent():
            return True
    return False


def told(since=0):
    """What the app told the terminal about its work (OSC 7501), in order."""
    return [m.decode() for m in re.findall(rb"\x1b\]7501;([^\x07\x1b]*)\x1b\\", buf[since:])]


def mark(name):
    if cfg.get("marks"):
        open(os.path.join(cfg["marks"], name), "w").close()


def serve_left():
    """The app's server processes that still run."""
    ps = subprocess.run(["ps", "-eo", "pid,args"], capture_output=True, text=True).stdout
    return [line.strip() for line in ps.splitlines() if "serve" in line and f"127.0.0.1:{port}" in line]


def finish():
    """Stops what is left of the server, so the run leaves nothing behind, and writes the result."""
    for line in res["serve_left"]:
        try:
            os.kill(int(line.split()[0]), signal.SIGKILL)
        except (ValueError, OSError):
            pass
    with open(cfg["out"], "w") as f:
        json.dump(res, f, indent=2)


def denied_text():
    return "yousaidno" in recent()


pid, fd = pty.fork()
if pid == 0:
    os.chdir(cfg["cwd"])
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": cfg["home"],
        "TERM": "xterm-256color",
        "LANG": "C.UTF-8",
        "TEUMI_BIN": cfg["serve_bin"],
        "TEUMI_URL": cfg["url"],
        "XDG_STATE_HOME": os.path.join(cfg["home"], "state"),
    }
    os.execve(cfg["bin"], [cfg["bin"], "--provider", "mock", "--approval-mode", "ask"], env)

fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))

res = {
    "mode": cfg.get("mode", "t1"), "connected": False, "approval": False, "sent": [],
    "deny_seen": False, "exit_code": None, "still_running": False, "resume_line": False,
    "serve_left": [], "tail": "",
}

res["connected"] = wait_for(ready, 45)
# A fresh HOME opens the page of the AI accounts (Nav::first_run). Esc backs out one screen; press it until the list is gone, and record whether it went.
res["first_run_screen"] = False
if res["connected"]:
    for _ in range(5):
        if not wait_for(lambda: FIRST_RUN in recent(), 2):
            break
        res["first_run_screen"] = True
        os.write(fd, b"\x1b")
        pump(1.5)
    res["first_run_dismissed"] = res["first_run_screen"] and FIRST_RUN not in recent()

mode = res["mode"]
reaped = None
if res["connected"] and mode in ("t1", "t2", "t3", "t8"):
    os.write(fd, b"e2e tui task\r")
    res["sent"].append("task")
    res["approval"] = wait_approval(60)

if mode == "t1" and res["approval"]:
    # The type-ahead guard ignores a decision key for 300 ms after the prompt
    # first shows, so the user (here: the driver) waits past it before Esc.
    pump(0.5)
    os.write(fd, b"\x1b")  # Esc denies the pending approval
    res["sent"].append("esc")
    pump(3)
    res["deny_seen"] = denied_text()
    res["after_esc_tail"] = text()[-600:]

if mode == "t2" and res["approval"]:
    # Inside the window: Esc is typed before the prompt was read. It is
    # consumed, so the prompt stays up.
    os.write(fd, b"\x1b")
    res["sent"].append("esc-early")
    pump(0.6)
    res["early_ignored"] = ASKS in recent()
    res["early_tail"] = text()[-600:]
    # Past the window, the same key denies, and the screen shows the result.
    os.write(fd, b"\x1b")
    res["sent"].append("esc")
    # The mock's script asks for its next tool at once, so the prompt changes
    # (to "write demo-output.txt") rather than clears: the first call was
    # answered, and the run went on.
    res["prompt_cleared"] = wait_for(lambda: ASKS not in recent() or "demooutput" in recent(), 15)
    pump(1.0)
    res["deny_seen"] = "demooutput" in recent() or ASKS not in recent()
    res["after_esc_tail"] = text()[-600:]

if mode == "t3" and res["approval"]:
    # One Ctrl+C during the running turn (the prompt waits on it) interrupts
    # it; the app stays open. The second press (next) quits.
    os.write(fd, b"\x03")
    res["sent"].append("ctrl-c")
    res["interrupted"] = wait_for(lambda: ASKS not in recent(), 15)
    pump(0.3)
    done, reaped_status = os.waitpid(pid, os.WNOHANG)
    if done:
        reaped = reaped_status  # the app exited on its own: keep its status
    res["alive_after_first"] = done == 0
    res["interrupt_tail"] = text()[-600:]

if mode == "t8" and res["approval"]:
    # Allowed for the rest of the run, the turn runs to its end.
    pump(0.5)
    at = len(buf)
    os.write(fd, b"a")
    res["sent"].append("a")
    res["done"] = wait_for(lambda: "state=done:app=teumi" in told(at), 60)
    pump(0.5)
    res["told_turn"] = told(at)
    at = len(buf)
    os.write(fd, b"x")
    pump(0.5)
    res["told_back"] = told(at)

if mode == "t4" and res["connected"]:
    # Ctrl+J inside a draft adds a line; the draft is submitted as one task.
    os.write(fd, b"line one")
    res["typed1"] = wait_for(lambda: "lineone" in recent(), 10)
    os.write(fd, b"\x0a")  # Ctrl+J
    os.write(fd, b"line two")
    res["typed2"] = wait_for(lambda: "linetwo" in recent(), 10)
    # Shift+Enter in kitty encoding (CSI 13;2u) adds the third line.
    os.write(fd, b"\x1b[13;2u")
    os.write(fd, b"line three")
    res["typed3"] = wait_for(lambda: "linethree" in recent(), 10)
    os.write(fd, b"\r")
    res["sent"].append("task")
    res["approval"] = wait_approval(60)
    if res["approval"]:
        mark("m1")

if mode == "t4b" and res["connected"]:
    # A trailing backslash continues the line; Enter then submits both lines.
    os.write(fd, b"alpha\\")
    res["typed1"] = wait_for(lambda: "alpha" in recent(), 10)
    os.write(fd, b"\r")
    os.write(fd, b"omega")
    res["typed2"] = wait_for(lambda: "omega" in recent(), 10)
    os.write(fd, b"\r")
    res["sent"].append("task")
    res["approval"] = wait_approval(60)
    if res["approval"]:
        mark("m1")

if mode == "t5" and res["connected"]:
    # Text the app did not draw must not stay on its screen. Another process
    # writes to the app's terminal, as the macOS kernel does for a process
    # that waits on a stalled mount: the row the cursor is in shows it.
    def outside():
        # Seen at once or not at all: the app may clean it up right after.
        for _ in range(5):
            tty = os.open(os.ptsname(fd), os.O_WRONLY | os.O_NOCTTY)
            os.write(tty, b"nfs server </Users/me/files/nfs.sock>:/: is alive again\n")
            os.close(tty)
            pump(0.05)
            if "is alive again" in text():
                return True
        return False

    # The app's server has no terminal, so nothing is written for its sake.
    ps = subprocess.run(["ps", "-eo", "pid,sid,args"], capture_output=True, text=True).stdout
    res["serve_sessions"] = [line.split()[:2] for line in ps.splitlines() if "serve" in line and f"127.0.0.1:{port}" in line]
    empty = composer_row()
    # Idle: the next key draws the screen again (the key goes away after).
    res["outside_idle"] = outside()
    pump(1.2)
    os.write(fd, b"x\x7f")
    res["idle_clean"] = wait_for(lambda: composer_row() == empty and "alive" not in text(), 5)
    # A pasted tab: the task's row is drawn without it (tabs move the cursor).
    os.write(fd, b"\x1b[200~e2e\ttab\tcrates/k/src/lib.rs task\x1b[201~")
    pump(0.5)
    os.write(fd, b"\r")
    res["sent"].append("task")
    res["approval"] = wait_approval(60)
    # Without the side panel, which stands right of a rule.
    res["tab_row"] = [r.split("\u2502")[0].rstrip() for r in screen.display if "crates/k" in r]
    # A turn that waits (the prompt is up): clean again with no key at all.
    pump(0.5)
    running = composer_row()
    res["outside_running"] = outside()
    res["running_clean"] = wait_for(lambda: composer_row() == running and "alive" not in text(), 5)
    res["composer"] = [empty, running, composer_row()]

if mode == "t6" and res["connected"]:
    # The terminal closes: the app and the server it started must both go.
    res["serve_before"] = len(serve_left())
    os.close(fd)
    end = time.time() + 10
    while time.time() < end and not res.get("app_gone"):
        time.sleep(0.2)
        res["app_gone"] = os.waitpid(pid, os.WNOHANG)[0] == pid
    if not res["app_gone"]:
        os.kill(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
    res["serve_left"] = serve_left()
    finish()
    sys.exit(0)

MOUSE_ON = (b"\x1b[?1000h", b"\x1b[?1002h", b"\x1b[?1006h")
MOUSE_OFF = (b"\x1b[?1000l", b"\x1b[?1002l", b"\x1b[?1006l")


def stopped():
    """Whether the app's process is stopped (state T)."""
    try:
        return open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()[0] == "T"
    except OSError:
        return False


if mode == "t7" and res["connected"]:
    # The wheel scrolls and never recalls a message; the Up key recalls it.
    # A terminal that has mouse reporting on sends the wheel as SGR 64 and 65.
    res["mouse_on"] = all(m in buf for m in MOUSE_ON)
    os.write(fd, b"wheel task\r")
    res["sent"].append("task")
    res["approval"] = wait_approval(60)
    # The question has the arrow keys while it waits: end the turn first.
    os.write(fd, b"\x03")
    res["idle"] = wait_for(lambda: composer() in EMPTY, 15)
    empty = composer()
    pump(2.2)  # past the time in which a second Ctrl+C quits
    os.write(fd, b"\x1b[<64;20;10M" * 40 + b"\x1b[<65;20;10M" * 40)
    pump(0.6)
    res["after_wheel"] = composer() == empty
    os.write(fd, b"\x1b[A")
    res["recalled"] = wait_for(lambda: composer() == "wheel task", 5)
    # A burst right behind the key moves nothing in the box either.
    os.write(fd, b"\x1b[<64;20;10M" * 40)
    pump(0.6)
    res["after_burst"] = composer()
    os.write(fd, b"\x1b[B")
    res["draft_back"] = wait_for(lambda: composer() == empty, 5)
    # A drag over a word copies it. There is no display here, so the text goes
    # to the terminal (OSC 52).
    row, line = max((i, r) for i, r in enumerate(screen.display) if "wheel task" in r)
    at = line.index("wheel task")
    os.write(fd, b"\x1b[<0;%d;%dM\x1b[<32;%d;%dM\x1b[<0;%d;%dm" % (at + 1, row + 1, at + 10, row + 1, at + 10, row + 1))
    said = base64.b64encode(b"wheel task")
    res["copied"] = wait_for(lambda: b"\x1b]52;c;" + said + b"\x07" in buf, 5)

if mode == "t7b" and res["connected"]:
    # Suspended and ended from outside: each gives the mouse back.
    at = len(buf)
    os.kill(pid, signal.SIGTSTP)
    res["stopped"] = wait_for(stopped, 5)
    res["off_on_stop"] = all(m in buf[at:] for m in MOUSE_OFF)
    res["told_on_stop"] = told(at)
    at = len(buf)
    screen.reset()  # the shell draws over the app's screen meanwhile
    os.kill(pid, signal.SIGCONT)
    res["redrawn"] = wait_for(lambda: ready() and composer() in EMPTY, 10)
    res["on_again"] = all(m in buf[at:] for m in MOUSE_ON)
    res["told_again"] = told(at)
    at = len(buf)
    os.kill(pid, signal.SIGTERM)
    res["off_on_term"] = wait_for(lambda: all(m in buf[at:] for m in MOUSE_OFF), 10)
    done = 0
    end = time.time() + 15
    while not done and time.time() < end:
        pump(0.2)
        done, st = os.waitpid(pid, os.WNOHANG)
    if done:
        reaped = st

# Ctrl+C: interrupts a running turn; a second press within 2 s (or idle) quits.
os.write(fd, b"\x03")
res["sent"].append("ctrl-c")
pump(0.4)
os.write(fd, b"\x03")
res["sent"].append("ctrl-c")

status = reaped
end = time.time() + 15
while status is None and time.time() < end:
    pump(0.2)
    done, st = os.waitpid(pid, os.WNOHANG)
    if done:
        status = st
        break
if status is not None:
    res["exit_code"] = os.waitstatus_to_exitcode(status)
else:
    res["still_running"] = True
    os.kill(pid, signal.SIGKILL)
    os.waitpid(pid, 0)
pump(1.0)

# Every mode the app set on the way in is off again.
res["mouse_left_on"] = [
    m.decode()[1:] for m in MOUSE_ON if buf.rfind(m) > buf.rfind(m[:-1] + b"l")
]
res["told"] = told()
res["resume_line"] = "--session" in text()
res["tail"] = text()[-2500:]

time.sleep(2.5)  # the app stops its own server child on exit (SIGTERM, then SIGKILL after 2 s)
res["serve_left"] = serve_left()
finish()
