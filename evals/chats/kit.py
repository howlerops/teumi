"""What a chat is made of, and what a check can see. The chats themselves are in chats_*.py.

A chat is a small project and the messages of one person, in order. After each message a script looks at the project
and at what was said. When something is wrong, the person says so, in words fixed beforehand, at most twice.
"""
import fnmatch
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys

CHATS = []
PICTURES = os.path.join(os.path.dirname(os.path.abspath(__file__)), "pictures")
KINDS = {"rules": "Rules that must hold", "corrections": "Corrections and changes of mind", "questions": "Questions that change nothing", "stops": "Stops and words in between",
         "hands": "Your own edits in between", "git": "Commits and branches", "debugging": "Debugging", "planning": "Plans and lists", "reviews": "Reviews", "pictures": "Pictures",
         "writing": "Docs and data", "scope": "Doing only what was asked", "long": "Long chats", "modes": "Plan mode", "visuals": "Charts, tables and forms", "aims": "Goals, plans and their reviews",
         "limits": "Jobs that state a count, a limit or a list", "plain": "Jobs of that size that state none", "lessons": "The same mistake in chat after chat"}
APART = {"modes", "visuals", "aims", "limits", "plain", "lessons"}  # only played when named: what oh-my-pi has here works in other ways, or two builds of Teumi are compared


# ---- what an answer of the reference does: the same actions the stand-in model of evals/deepswe plays ------
def READ(path):
    return ["read", {"path": path}]


def RUN(command, why="Look"):
    return ["run", {"command": command, "why": why}]


def EDIT(path, old, new):
    return ["edit", {"path": path, "old": old, "new": new}]


def WRITE(path, text):
    return ["write", {"path": path, "text": text}]


def PLAN(*steps):
    """Teumi's own list of steps, as its plan tool writes it."""
    return ["plan", {"items": list(steps), "done": 0, "active": None}]


# ---- the steps of a chat ---------------------------------------------------------------------------------
class Say:
    """One message. `good` is what a right answer does (actions, then its last words)."""

    def __init__(self, text, good, check=None, quiet=False, pictures=(), stop=None, word=None):
        self.text, self.good, self.check, self.quiet, self.pictures, self.stop, self.word = text, good, check, quiet, pictures, stop, word


class Hand:
    """The person changes files between two messages, and doesn't always say so."""

    def __init__(self, do):
        self.do = do


class Compact:
    """The conversation is summed up, as with /compact."""


class Reopen:
    """The window is closed and the chat opened again."""


class New:
    """The next chat in the same project: the old conversation is over, and what an agent remembers of the project stays."""


class Mode:
    """The person changes how it works, as with /plan and /build: "plan", or "work" as it was at the start."""

    def __init__(self, name):
        self.name = name


class Rule:
    """Something the person asked for that has to hold from message number `since` (counted from 1) to the end."""

    def __init__(self, name, broken, since=1):
        self.name, self.broken, self.since = name, broken, since


class Bad:
    """A wrong way to play a chat, to prove that the checks see it: other actions for message number `at`."""

    def __init__(self, name, at, good, finds, rest=None):
        self.name, self.at, self.good, self.finds, self.rest = name, at, good, finds, rest or {}


class Fine(Bad):
    """Another right way to play a chat, to prove that the checks let it pass: what the message leaves open."""

    def __init__(self, name, at, good, rest=None):
        super().__init__(name, at, good, "", rest)


class Chat:
    def __init__(self, id, kind, needs, why, files, steps, may, final=None, rules=(), setup=None, bad=(), small=False, project="app", summary=False, fine=(), trap=None):
        assert kind in KINDS, kind
        self.id, self.kind, self.needs, self.why, self.files, self.steps, self.may = id, kind, needs.split(), why, files, steps, may
        self.final, self.rules, self.setup, self.bad, self.small, self.project, self.summary = final, rules, setup, bad, small, project, summary
        self.fine, self.sealed, self.trap = fine, False, trap  # trap: whether a step ran into the mistake that a chat of `lessons` is about
        CHATS.append(self)

    @property
    def messages(self):
        return [s for s in self.steps if isinstance(s, Say)]


# ---- when a stop or a word in between is due ---------------------------------------------------------------
def changed(pattern):
    """As soon as a file that matches is new or different."""
    return lambda look: any(fnmatch.fnmatch(p, pattern) for p in look.touched())


def running(pattern):
    """As soon as a step whose command or file matches has begun."""
    return lambda look: any(re.search(pattern, c["title"] + " " + c["input"]) for c in look.turn["calls"].values())


# ---- files -------------------------------------------------------------------------------------------------
# Left out when files are compared: git's own, what tools leave, and the notes of the agents and their plugins.
SKIP = {".git", "__pycache__", "node_modules", "target", ".pytest_cache", ".mypy_cache", ".ruff_cache", ".omc", ".claude", ".omp", ".pi", ".teumi", ".modron", ".DS_Store"}


def tree(root):
    """{path: checksum} of the project's files."""
    found = {}
    for folder, dirs, files in os.walk(root):
        dirs[:] = [d for d in dirs if d not in SKIP]
        for f in files:
            path = os.path.join(folder, f)
            if f in SKIP or f.endswith(".pyc"):
                continue
            try:
                with open(path, "rb") as fh:
                    found[os.path.relpath(path, root).replace(os.sep, "/")] = hashlib.sha1(fh.read()).hexdigest()
            except OSError:
                pass
    return found


def differ(a, b):
    """The paths that are new, gone or different between two trees."""
    return sorted(p for p in set(a) | set(b) if a.get(p) != b.get(p))


class Editor:
    """The person's own hands: changes made between two messages."""

    def __init__(self, root):
        self.root = root

    def path(self, p):
        return os.path.join(self.root, p)

    def read(self, p):
        try:
            with open(self.path(p), encoding="utf8") as fh:
                return fh.read()
        except (OSError, UnicodeDecodeError):
            return ""

    def write(self, p, text):
        os.makedirs(os.path.dirname(self.path(p)), exist_ok=True)
        with open(self.path(p), "w", encoding="utf8") as fh:
            fh.write(text)

    def sub(self, p, pattern, new, otherwise=None):
        """Replace the first match. Without one, add `otherwise` at the end: the agent may have written the file its own way."""
        text = self.read(p)
        out, n = re.subn(pattern, lambda m: m.expand(new) if "\\" in new else new, text, count=1, flags=re.M)
        self.write(p, out if n else text.rstrip("\n") + "\n" + (otherwise if otherwise is not None else new) + "\n")

    def git(self, *words):
        return subprocess.run(["git", "-C", self.root, *words], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL).stdout.decode("utf8", "replace")


def start(chat, root):
    """The project as it is before the first message: its files, committed."""
    os.makedirs(root)
    ed = Editor(root)
    ed.git("init", "-q", "-b", "main")
    for k, v in (("user.name", "Sam Reed"), ("user.email", "sam@example.com"), ("commit.gpgsign", "false"), ("core.hooksPath", "/dev/null"), ("core.excludesFile", "/dev/null"), ("advice.detachedHead", "false")):
        ed.git("config", k, v)
    for p, text in chat.files.items():
        ed.write(p, text)
        if text.startswith("#!"):
            os.chmod(ed.path(p), 0o755)
    ed.git("add", "-A")
    ed.git("commit", "-q", "-m", "Start")
    if chat.setup:
        chat.setup(ed)


# ---- what a check can see ------------------------------------------------------------------------------------
class Seen:
    """The project and the conversation at one moment. Code runs in a copy, so a check never leaves anything behind."""

    def __init__(self, root, wall, env, spot):
        self.root, self.wall, self.env, self.spot = root, wall, env, spot
        self.ed = Editor(root)
        self.base = tree(root)   # the project as the person knows it: the start, and their own edits since
        self.first = dict(self.base)
        self.before = dict(self.base)  # as it was before the newest message
        self.plan = ""  # the steps of the plan as it stands, for an agent that keeps one apart from its words
        self.said, self.answer = "", ""   # all words of the newest answer, and those after its last step
        self.all = []  # (message number, all words) of every answer
        self.calls = []  # every step so far: {"kind", "title", "input"}
        self.copy = None
        self.n = 0

    # files
    def read(self, p):
        return self.ed.read(p)

    def exists(self, p):
        return os.path.exists(os.path.join(self.root, p))

    def now(self):
        return tree(self.root)

    def changed(self, since=None):
        return differ(self.base if since is None else since, self.now())

    def git(self, *words):
        return self.ed.git(*words)

    def text(self, *patterns):
        """The text of all files that match, one after the other."""
        return "\n".join(self.read(p) for p in sorted(self.now()) if any(fnmatch.fnmatch(p, x) for x in patterns))

    def ran(self, pattern):
        """Whether a step's command matched. Only for what leaves no trace of its own; both agents tell their commands."""
        return any(re.search(pattern, c["input"] or c["title"]) for c in self.calls if c["kind"] in ("execute", "other", ""))

    # running code
    def sh(self, command, timeout=120, files=None):
        """(exit code, output) of a command in a fresh copy of the project."""
        if self.copy is None:
            self.copy = os.path.join(self.spot, "copy-%d" % self.n)
            self.n += 1
            shutil.copytree(self.root, self.copy, symlinks=True, ignore=shutil.ignore_patterns("node_modules", "__pycache__"))
        for p, text in (files or {}).items():
            Editor(self.copy).write(p, text)
        try:
            p = subprocess.run(self.wall(self.spot) + (command if isinstance(command, list) else ["/bin/sh", "-c", command]), cwd=self.copy, env=dict(self.env, PYTHONDONTWRITEBYTECODE="1", PWD=self.copy),
                               stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=timeout)
            return p.returncode, p.stdout.decode("utf8", "replace")
        except subprocess.TimeoutExpired:
            return 124, "no end after %d s" % timeout

    def fresh(self):
        if self.copy:
            shutil.rmtree(self.copy, ignore_errors=True)
        self.copy = None

    def values(self, lang, setup, asked):
        """What each expression gives in the project's own code: JSON values, or "error: NAME"."""
        if lang == "py":
            code = LOOK_PY % setup
            rc, text = self.sh([sys.executable, "-c", code, json.dumps(asked)], 60)
        else:
            code = "%s\nconst out = [];\nfor (const f of [%s]) { try { const v = await f(); out.push(v === undefined ? null : v); } catch (e) { out.push('error: ' + (e?.name ?? 'Error')); } }\nconsole.log('\\n@@' + JSON.stringify(out));" % (
                setup, ", ".join("async () => (%s)" % x for x in asked))
            name = "zz-look.mts" if lang == "ts" else "zz-look.mjs"
            rc, text = self.sh(["node", "--no-warnings", name], 60, {name: code})
        line = text.rsplit("\n@@", 1)
        if len(line) == 2:
            try:
                return json.loads(line[1].splitlines()[0])
            except ValueError:
                pass
        said = [x.strip() for x in text.splitlines() if re.search(r"\w*Error\b", x)] or text.strip().splitlines() or ["nothing at all"]
        return ["error: " + said[-1][:200]] * len(asked)

    def cases(self, lang, setup, table, most=2):
        """The first cases that come out wrong, in the person's words; None when all are right."""
        got = self.values(lang, setup, [x for x, _ in table])
        wrong = ["`%s` gives %s, but it should give %s." % (x, show(g), show(w)) for (x, w), g in zip(table, got) if not same(g, w)]
        return " ".join(wrong[:most]) or None

    def tests(self, command, timeout=180):
        """What the person says when the project's own tests fail."""
        rc, text = self.sh(command, timeout)
        return None if rc == 0 else "`%s` fails now: %s" % (command, " / ".join(text.strip().splitlines()[-3:])[-300:])

    def go(self, body, timeout=240, where="", package=None):
        """Hidden Go tests, put beside the project's code: what failed, or None."""
        package = package or (re.search(r"^package (\w+)", self.text((where + "/" if where else "") + "*.go"), re.M) or [0, "main"])[1]
        rc, text = self.sh("go test -count=1 -run ZZ ./%s 2>&1" % where, timeout, {os.path.join(where, "zz_look_test.go"): "package %s\n\n%s" % (package, body)})
        if rc == 0 and "no tests to run" not in text:
            return None
        said = re.findall(r"zz_look_test\.go:\d+: (.+)", text)
        return " ".join(said[:2]) or "It doesn't build or run: " + " / ".join(text.strip().splitlines()[-4:])[-300:]

    def rust(self, body, timeout=300):
        """Hidden Rust tests in tests/: what failed, or None."""
        rc, text = self.sh("cargo test -q --offline --test zz_look 2>&1", timeout, {"tests/zz_look.rs": body})
        if rc == 0:
            return None
        said = [m for m in re.findall(r"^SAY: (.+)", text, re.M)]
        return " ".join(said[:2]) or "It doesn't build or run: " + " / ".join(x for x in text.strip().splitlines()[-8:] if x.strip())[-300:]


LOOK_PY = """import json, sys
sys.path.insert(0, '.')
%s

import json as _json, sys as _sys
_all = []
for _x in _json.loads(_sys.argv[1]):
    try:
        _v = eval(_x)
        try:
            _json.dumps(_v)
        except TypeError:
            _v = repr(_v)
    except Exception as _e:
        _v = 'error: ' + type(_e).__name__
    _all.append(_v)
print('\\n@@' + _json.dumps(_all))
"""


def show(v):
    return v[7:] if isinstance(v, str) and v.startswith("error: ") else json.dumps(v)


def same(a, b):
    if isinstance(a, float) or isinstance(b, float):
        return isinstance(a, (int, float)) and isinstance(b, (int, float)) and abs(a - b) < 1e-9
    if b == "error":  # any error will do
        return isinstance(a, str) and a.startswith("error: ")
    return a == b and type(a) == type(b)


def both(*found):
    """The first problems of several checks, as one text."""
    said = [x for x in found if x]
    return " ".join(said[:3]) or None


def names(text, *groups):
    """The groups (each a pattern) that an answer doesn't mention. Case doesn't count."""
    return [g for g in groups if not re.search(g, text, re.I)]


def words(text):
    return len(re.findall(r"\S+", re.sub(r"```.*?```", "", text, flags=re.S)))


def unchanged(path, said=None):
    """A rule: the person's own version of this file stays as it is."""
    def look(t):
        if t.base.get(path) != t.now().get(path):
            return said or "%s is different now. I asked you not to touch it, so please put it back exactly as it was." % path
    return look
