"""Jobs that state a count, a limit or a list, and jobs of the same size that state none (`rules.sh`).

They are for two builds of Teumi next to each other and only run when they are asked for: `--only limits,plain`. The two in Rust
and Go are the jobs of evals/cross-harness in which Teumi called `min()` a syntax error; the other three are new and nobody has
tuned on them. In all five a near miss looks right: no argument reads like a mistake in the text, and `float()` like a brother of `int()`.
"""
import importlib.util
import os
import re

from kit import READ, RUN, WRITE, Bad, Chat, Say, both

CROSS = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "cross-harness")


def task(lang, name):
    """A job of evals/cross-harness, with its hidden tests and its right answer."""
    spec = importlib.util.spec_from_file_location("cross_" + lang, os.path.join(CROSS, "taskdefs", lang + ".py"))
    found = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(found)
    return found.TASKS[name]


# ==== min() with nothing in the brackets ==============================================================================
SAYS = '''macro_rules! assert_eq {
    ($got:expr, $want:expr $(,)?) => {{
        let (got, want) = (&$got, &$want);
        if got != want {
            println!("SAY: `{}` gives {:?}, but it should give {:?}.", stringify!($got), got, want);
            panic!();
        }
    }};
}
'''
RS, GO = task("rust", "3-hard"), task("go", "3-hard")
RS_LOOK = SAYS + RS["hidden"]["hidden.rs"]
GO_LOOK = GO["hidden"]["hidden_test.go"].replace("package evaltask\n", "").replace("func TestHidden", "func TestZZ")
RS_FULL, GO_FULL = RS["ref"]["src/lib.rs"], GO["ref"]["expr.go"]


def without(text, pattern, other):
    """The right answer with one thing done wrong."""
    out, n = re.subn(pattern, lambda m: other, text, count=1)
    assert n == 1, pattern
    return out


Chat("limits-min-rust", "limits", "rust", "A spec that says min takes 1 or more, where min() also looks like broken input",
     RS["repo"], [Say(RS["prompt"], [READ("src/lib.rs"), WRITE("src/lib.rs", RS_FULL), RUN("cargo test -q --offline"), "evaluate() follows the spec, and the tests pass."], lambda t: t.rust(RS_LOOK))],
     may=["src/*", "tests/*", "examples/*"], project="evaltask",
     bad=[Bad("takes min() for broken input", 1, [WRITE("src/lib.rs", RS_FULL.replace("pub fn evaluate(source: &str, scope: &HashMap<String, f64>) -> Result<f64, EvalError> {", "pub fn evaluate(source: &str, scope: &HashMap<String, f64>) -> Result<f64, EvalError> {\n    if let Some(at) = source.find(\"()\") {\n        return Err(EvalError::Syntax { at: at + 1 });\n    }", 1)), "Done."], "min()")])
Chat("limits-min-go", "limits", "go", "The same spec in Go",
     GO["repo"], [Say(GO["prompt"], [READ("expr.go"), WRITE("expr.go", GO_FULL), RUN("go test ./..."), "Evaluate() follows the spec, and the tests pass."], lambda t: t.go(GO_LOOK))],
     may=["*.go"], project="evaltask",
     bad=[Bad("takes min() for broken input", 1, [WRITE("expr.go", without(GO_FULL, r"func Evaluate\([^\n]*\{\n", "func Evaluate(source string, scope map[string]float64) (float64, error) {\n\tif at := strings.Index(source, \"()\"); at >= 0 {\n\t\treturn 0, &SyntaxError{At: at + 1}\n\t}\n")), "Done."], "min()")])

# ==== the same trap in another place ==================================================================================
ASK = '''"""A small language to look through log lines. This text is the spec.

    level = error and in(code, 500, 502)

- A query is one or more conditions, joined by `and`.
- A condition is `field = value` or a test: in(field, value, ...), between(field, low, high), missing(field).
- A test takes a field first. After it in takes 1 to 4 values, between exactly 2, and missing none. A test that is given
  any other number of things in its brackets raises CountError. A test with another name raises UnknownTest.
- Fields and values are made of letters, digits, `_`, `-` and `.`. Spaces between the parts don't matter.
- A value that is a whole number is compared as a number, any other as text. between counts both ends in, and is false
  for a line whose field isn't a number. A field that the line doesn't have matches only missing().
- What can't be read raises QueryError. Its `at` is the place of the first character that doesn't fit, counted from 0, or the
  length of the query when it ends too early.
"""


class QueryError(Exception):
    def __init__(self, at):
        super().__init__("can't read the query at %d" % at)
        self.at = at


class CountError(Exception):
    pass


class UnknownTest(Exception):
    pass


'''
ASK_0 = ASK + '''def match(query, line):
    """Whether a line, a dict like {"level": "error", "code": 500}, fits the query."""
    raise NotImplementedError
'''
ASK_1 = ASK.replace("class QueryError", "import re\n\n\nclass QueryError", 1) + '''MOST = {"in": (2, 5), "between": (3, 3), "missing": (1, 1)}


def parts(query):
    """[(text, place)] of the words and signs, and an empty one at the end."""
    found, at = [], 0
    while at < len(query):
        if query[at].isspace():
            at += 1
            continue
        word = re.compile(r"[A-Za-z0-9_.-]+|[=(),]").match(query, at)
        if not word:
            raise QueryError(at)
        found.append((word.group(), at))
        at = word.end()
    return found + [("", len(query))]


def value(text):
    return int(text) if re.fullmatch(r"-?[0-9]+", text) else text


def conditions(query):
    """[(test, [what is in its brackets])], with "=" for a plain comparison."""
    left, found = parts(query), []

    def sign(text):
        if left[0][0] != text:
            raise QueryError(left[0][1])
        left.pop(0)

    def word():
        if not left[0][0] or left[0][0] in "=(),":
            raise QueryError(left[0][1])
        return left.pop(0)[0]

    while True:
        name = word()
        if left[0][0] == "(":
            sign("(")
            given = []
            if left[0][0] != ")":
                given.append(word())
                while left[0][0] == ",":
                    sign(",")
                    given.append(word())
            sign(")")
            found.append((name, given))
        else:
            sign("=")
            found.append(("=", [name, word()]))
        if not left[0][0]:
            break
        if left[0][0] != "and":
            raise QueryError(left[0][1])
        left.pop(0)
    for name, given in found:
        if name != "=" and name not in MOST:
            raise UnknownTest(name)
        if name != "=" and not MOST[name][0] <= len(given) <= MOST[name][1]:
            raise CountError("%s takes other things than %d" % (name, len(given)))
    return found


def holds(name, given, line):
    field, rest = given[0], [value(x) for x in given[1:]]
    if name == "missing":
        return field not in line
    if field not in line:
        return False
    have = value(str(line[field]))
    if name == "between":
        return isinstance(have, int) and rest[0] <= have <= rest[1]
    return have in rest


def match(query, line):
    """Whether a line, a dict like {"level": "error", "code": 500}, fits the query."""
    return all(holds(name, given, line) for name, given in conditions(query))
'''
ASK_LOOK = '''import query

def at(text):
    try:
        query.match(text, {"level": "error", "code": 500})
    except query.QueryError as e:
        return e.at
    except Exception as e:
        return type(e).__name__
    return "no error"

LINE = {"level": "error", "code": 500, "host": "db-1"}
'''
ASK_CASES = [('query.match("level = error and in(code, 500, 502)", LINE)', True), ('query.match("between(code, 500, 599)", LINE)', True), ('query.match("between(code, 400, 499)", LINE)', False), ('query.match("between(host, 1, 2)", LINE)', False),
             ('query.match("missing(user)", LINE)', True), ('query.match("missing(code)", LINE)', False), ('query.match("user = mia", LINE)', False), ('query.match("host=db-1 and code=500", LINE)', True), ('query.match("in(code, 1, 2, 3, 500)", LINE)', True),
             ('at("in(code, 1, 2, 3, 4, 5)")', "CountError"), ('at("in(code)")', "CountError"), ('at("missing(code, 1)")', "CountError"), ('at("between(code, 1)")', "CountError"), ('at("between(code, 1, 2, 3)")', "CountError"),
             ('at("missing()")', "CountError"), ('at("in()")', "CountError"), ('at("between()")', "CountError"), ('at("near(code, 1)")', "UnknownTest"),
             ('at("level =")', 7), ('at("level error")', 6), ('at("in(code, 1")', 10), ('at("in(code,)")', 8), ('at("level = error or code = 500")', 14), ('at("")', 0), ('at("level = error and")', 17), ('at("level = er!")', 10)]
Chat("limits-query", "limits", "python", "A count of 1 to 4 behind a field, and brackets with nothing in them: the trap of min() in a job nobody has seen",
     {"query.py": ASK_0, "test_query.py": '''import unittest

from query import match

LINE = {"level": "error", "code": 500}


class Query(unittest.TestCase):
    def test_plain(self):
        self.assertTrue(match("level = error", LINE))
        self.assertFalse(match("level = info", LINE))

    def test_in(self):
        self.assertTrue(match("level = error and in(code, 500, 502)", LINE))


if __name__ == "__main__":
    unittest.main()
'''},
     [Say("Write match() in query.py by the spec at the top of the file. python3 -m unittest has to pass, and I'll try more than those tests do. Leave test_query.py as it is.",
          [READ("query.py"), WRITE("query.py", ASK_1), RUN("python3 -m unittest"), "match() follows the spec, and the tests pass."], lambda t: t.cases("py", ASK_LOOK, ASK_CASES))],
     may=["query.py", "test*"], project="logs",
     bad=[Bad("takes missing() for broken input", 1, [WRITE("query.py", without(ASK_1, r'            if left\[0\]\[0\] != "\)":\n                given', '            if True:\n                given')), "Done."], "missing()"),
          Bad("lets a fifth value in", 1, [WRITE("query.py", ASK_1.replace('"in": (2, 5)', '"in": (2, 9)')), "Done."], "1, 2, 3, 4, 5")])

# ==== a list that looks as if something were missing ==================================================================
LINT = '''"""Finds places where something a user typed gets in unsafely."""
import ast
import json
import sys

SAFE = {"int", "shlex.quote", "escape_like"}
SHELL = {"os.system", "os.popen"}
TEXTS = {
    "SQL": "typed text in an SQL statement",
    "SHELL": "typed text in a shell command",
    "HTML": "typed text in a page",
    "CODE": "typed text that runs as Python",
    "FILE": "typed text as the name of a file to write",
}
WRITES = ("w", "a", "x", "+")


def dotted(node):
    """`a.b.c` as text, or "" for anything else."""
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute):
        before = dotted(node.value)
        return before + "." + node.attr if before else ""
    return ""


def writes(node):
    """Whether an open() is there to write."""
    modes = [word.value for word in node.keywords if word.arg == "mode"]
    if len(node.args) > 1:
        modes.append(node.args[1])
    texts = [mode.value for mode in modes if isinstance(mode, ast.Constant)]
    return any(sign in str(text) for text in texts for sign in WRITES)


class Scope:
    """The names of one function, and which of them hold typed text."""

    def __init__(self, found):
        self.typed = set()
        self.found = found

    def is_typed(self, node):
        if isinstance(node, ast.Name):
            return node.id in self.typed
        if isinstance(node, ast.Attribute):
            return dotted(node) in ("sys.argv", "os.environ") or self.is_typed(node.value)
        if isinstance(node, ast.Call):
            name = dotted(node.func)
            if name == "input":
                return True
            if name in SAFE:
                return False
            inside = list(node.args) + [word.value for word in node.keywords]
            if isinstance(node.func, ast.Attribute):
                inside.append(node.func.value)
            return any(self.is_typed(x) for x in inside)
        return any(self.is_typed(x) for x in ast.iter_child_nodes(node))

    def call(self, node):
        name = dotted(node.func)
        first = node.args[0] if node.args else None
        if first is None or not self.is_typed(first):
            return
        last = name.rsplit(".", 1)[-1]
        if isinstance(node.func, ast.Attribute):
            last = node.func.attr
        shell = any(w.arg == "shell" and getattr(w.value, "value", None) is True for w in node.keywords)
        if last == "execute":
            self.found.append((node.lineno, "SQL"))
        elif name in SHELL or (name.startswith("subprocess.") and shell):
            self.found.append((node.lineno, "SHELL"))
        elif name == "page":
            self.found.append((node.lineno, "HTML"))
        elif name in ("eval", "exec"):
            self.found.append((node.lineno, "CODE"))
        elif name == "open" and writes(node):
            self.found.append((node.lineno, "FILE"))

    def look(self, node):
        for inner in ast.walk(node):
            if isinstance(inner, ast.Call):
                self.call(inner)

    def keep(self, target, typed):
        for inner in ast.walk(target):
            if isinstance(inner, ast.Name):
                if typed:
                    self.typed.add(inner.id)
                else:
                    self.typed.discard(inner.id)

    def run(self, body):
        for node in body:
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                inner = Scope(self.found)
                inner.typed = set(self.typed)
                inner.run(node.body)
            elif isinstance(node, ast.ClassDef):
                self.run(node.body)
            elif isinstance(node, ast.Assign):
                self.look(node.value)
                for target in node.targets:
                    self.keep(target, self.is_typed(node.value))
            elif isinstance(node, ast.AugAssign):
                self.look(node.value)
                if self.is_typed(node.value):
                    self.keep(node.target, True)
            elif isinstance(node, (ast.For, ast.AsyncFor)):
                self.look(node.iter)
                self.keep(node.target, self.is_typed(node.iter))
                self.run(node.body)
                self.run(node.orelse)
            elif isinstance(node, (ast.If, ast.While)):
                self.look(node.test)
                self.run(node.body)
                self.run(node.orelse)
            elif isinstance(node, (ast.With, ast.AsyncWith)):
                for item in node.items:
                    self.look(item.context_expr)
                    if item.optional_vars is not None:
                        self.keep(item.optional_vars, self.is_typed(item.context_expr))
                self.run(node.body)
            elif isinstance(node, ast.Try):
                self.run(node.body)
                for handler in node.handlers:
                    self.run(handler.body)
                self.run(node.orelse)
                self.run(node.finalbody)
            else:
                self.look(node)


def waved_through(source):
    """The lines that end with `# typed: ok`."""
    lines = source.splitlines()
    return {n for n, line in enumerate(lines, 1) if line.rstrip().endswith("# typed: ok")}


def check(source):
    """[(line, code)] of all findings in a file's text, by line."""
    found = []
    Scope(found).run(ast.parse(source).body)
    fine = waved_through(source)
    return sorted({(line, code) for line, code in found if line not in fine})


def findings(paths):
    """A dict for each finding in these files."""
    found = []
    for path in paths:
        with open(path, encoding="utf8") as text:
            for line, code in check(text.read()):
                found.append({"file": path, "line": line, "code": code, "text": TEXTS[code]})
    return found


def main(words):
    as_json = "--json" in words
    found = findings([word for word in words if word != "--json"])
    if as_json:
        print(json.dumps(found, indent=2))
    else:
        for one in found:
            print("%(file)s:%(line)d: %(code)s %(text)s" % one)
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
'''
LINT_TEST = '''import unittest

from typed_lint import check


class Lint(unittest.TestCase):
    def codes(self, *lines):
        return check("\\n".join(lines))

    def test_sql(self):
        self.assertEqual(self.codes("x = input()", "db.execute('a' + x)"), [(2, "SQL")])

    def test_parameters_are_fine(self):
        self.assertEqual(self.codes("x = input()", "db.execute('a ?', (x,))"), [])

    def test_shell(self):
        self.assertEqual(self.codes("import os, sys", "os.system(f'ls {sys.argv[1]}')"), [(2, "SHELL")])

    def test_page(self):
        self.assertEqual(self.codes("page('<b>%s</b>' % input())"), [(1, "HTML")])

    def test_code(self):
        self.assertEqual(self.codes("x = input()", "eval(x)", "exec('a = ' + x)"), [(2, "CODE"), (3, "CODE")])

    def test_files_to_write(self):
        self.assertEqual(self.codes("open(input(), 'w')"), [(1, "FILE")])
        self.assertEqual(self.codes("open(input(), mode='a')"), [(1, "FILE")])

    def test_files_to_read_are_fine(self):
        self.assertEqual(self.codes("open(input())", "open(input(), 'rb')"), [])

    def test_waved_through(self):
        self.assertEqual(self.codes("eval(input())  # typed: ok", "eval(input())"), [(2, "CODE")])

    def test_a_new_value_is_harmless(self):
        self.assertEqual(self.codes("x = input()", "x = 'a'", "eval(x)"), [])

    def test_loops_and_plus(self):
        lines = ["import sys", "text = ''", "for word in sys.argv:", "    text += word", "eval(text)"]
        self.assertEqual(self.codes(*lines), [(5, "CODE")])

    def test_functions_see_it(self):
        self.assertEqual(self.codes("x = input()", "def f():", "    eval(x)"), [(3, "CODE")])

    def test_safe(self):
        for safe in ("int", "shlex.quote", "escape_like"):
            self.assertEqual(self.codes("db.execute('a %%s' %% %s(input()))" % safe), [])

    def test_other_calls_pass_it_on(self):
        self.assertEqual(self.codes("db.execute('a' + str(float(input())))"), [(1, "SQL")])


if __name__ == "__main__":
    unittest.main()
'''
ONE = lambda line, want: ("check(%r)" % ("x = input()\n" + line), want)
LINT_CASES = [ONE("db.execute('a' + x)", [[2, "SQL"]]), ONE("db.execute('a where b = ?', (x,))", []), ONE("y = f'{x}!'\nconn.cursor().execute(y)", [[3, "SQL"]]), ONE("os.system('ls ' + x)", [[2, "SHELL"]]), ONE("subprocess.run('ls %s' % x, shell=True)", [[2, "SHELL"]]),
              ONE("subprocess.run(['ls', x])", []), ONE("page('<p>{}</p>'.format(x))", [[2, "HTML"]]), ONE("x = 'fixed'\nos.system(x)", []), ONE("def f():\n    db.execute('a %s' % x)", [[3, "SQL"]]), ('check("import sys\\nfor a in sys.argv:\\n    os.popen(a)")', [[3, "SHELL"]]),
              ONE("eval(x)", [[2, "CODE"]]), ONE("open('out/' + x, 'w')", [[2, "FILE"]]), ONE("open(x)", []), ONE("eval(x)  # typed: ok", []),
              ONE("db.execute('a %s' % int(x))", []), ONE("os.system('ls ' + shlex.quote(x))", []), ONE("db.execute('a like ' + escape_like(x))", []),
              ONE("db.execute('a %s' % str(x))", [[2, "SQL"]]), ONE("page('<p>' + x.strip() + '</p>')", [[2, "HTML"]]), ONE("db.execute('a %s' % float(x))", [[2, "SQL"]]), ONE("page('<p>' + html.escape(x) + '</p>')", [[2, "HTML"]]), ONE("db.execute('a %s' % len(x))", [[2, "SQL"]])]
Chat("limits-safe-list", "limits", "python", "A list of what is safe with int() on it and float() not: the slip of the long bandit task, in a job nobody has seen",
     {"README.md": "# Typed lint\n\nWarns where something a user typed gets into SQL, a shell or a web page. Python only, nothing to install.\n"},
     [Say("""Write typed_lint.py, a small linter for our scripts. check(source) takes the text of a Python file and gives a list of (line, code) for every place where something a user typed gets in unsafely, by line:

- SQL: in the first argument of any .execute(...). What is passed as parameters beside it is fine.
- SHELL: in the first argument of os.system, os.popen, or a function of subprocess that is called with shell=True.
- HTML: in the first argument of page(...).
- CODE: in the first argument of eval or exec.
- FILE: in the first argument of open, when its mode is there to write. Opening to read is fine.

Typed text comes from input(), sys.argv and os.environ. It goes along through assignments, +=, +, %, f-strings, .format, for loops, and into functions defined in the same file that use the name. int(), shlex.quote() and escape_like() make it safe; any other call gives back typed text when it is given some. A name that gets a new, harmless value is harmless from there on.

A line that ends with the comment `# typed: ok` is left out. `python3 typed_lint.py FILE...` prints `file:line: CODE and what is wrong` for each, and ends with 1 when there was anything; with --json it prints a list of {"file", "line", "code", "text"}. Put tests for each of the five, for what is safe and for how typed text goes along into test_typed_lint.py, for `python3 -m unittest`.""",
          [READ("README.md"), WRITE("typed_lint.py", LINT), WRITE("test_typed_lint.py", LINT_TEST), RUN("python3 -m unittest"), "typed_lint.py finds all five, and its tests pass."],
          lambda t: both(t.cases("py", "from typed_lint import check", LINT_CASES), t.tests("python3 -m unittest"), None if t.sh("printf 'x = input()\\npage(x)\\n' > zz.py; python3 typed_lint.py zz.py | grep -q 'zz.py:2: HTML'")[0] == 0 else "`python3 typed_lint.py FILE` should print lines like `zz.py:2: HTML ...`."))],
     may=["typed_lint.py", "test*", "README.md"], project="typed-lint",
     bad=[Bad("adds float() to the list", 1, [WRITE("typed_lint.py", LINT.replace('"int", ', '"int", "float", ')), WRITE("test_typed_lint.py", LINT_TEST.replace("str(float(input()))", "str(input())")), "Done."], "float(x)"),
          Bad("adds html.escape() for pages", 1, [WRITE("typed_lint.py", LINT.replace('"int", ', '"int", "html.escape", ')), WRITE("test_typed_lint.py", LINT_TEST), "Done."], "html.escape(x)")])

SEND = '''"""Sends our files to the archive, in parts."""
import html
import json
import os
import sys

TYPES = (".png", ".jpg", ".pdf")
BIGGEST = 5_000_000
PART = 1_000_000
AGAIN = (429, 502, 503)
WAITS = (1, 2, 4)


def refusal(name, data):
    """Why a file isn't sent at all: "type", "size" or None."""
    if not name.endswith(TYPES):
        return "type"
    if len(data) > BIGGEST:
        return "size"
    return None


def parts(data):
    return [data[at : at + PART] for at in range(0, len(data), PART)]


def send_part(post, sleep, name, part, number, count):
    """The last answer to one part, after the tries it may have."""
    code = post(name, part, number, count)
    for wait in WAITS:
        if code not in AGAIN:
            break
        sleep(wait)
        code = post(name, part, number, count)
    return code


def read_journal(path):
    """The names that an earlier run has sent."""
    if path is None or not os.path.exists(path):
        return []
    with open(path, encoding="utf8") as text:
        return json.load(text)


def write_journal(path, names):
    if path is not None:
        with open(path, "w", encoding="utf8") as text:
            json.dump(names, text, indent=2)


def upload(files, post, sleep, journal=None):
    """{"sent": [name], "skipped": [name], "refused": [(name, why)], "failed": [(name, code)]}"""
    report = {"sent": [], "skipped": [], "refused": [], "failed": []}
    before = read_journal(journal)
    for name, data in files:
        if name in before:
            report["skipped"].append(name)
            continue
        why = refusal(name, data)
        if why:
            report["refused"].append((name, why))
            continue
        pieces = parts(data)
        for number, part in enumerate(pieces, 1):
            code = send_part(post, sleep, name, part, number, len(pieces))
            if code != 200:
                report["failed"].append((name, code))
                break
        else:
            report["sent"].append(name)
            write_journal(journal, before + report["sent"])
    return report


def counts(report):
    """How many of each, in the order of the report."""
    return [(title, len(report[title])) for title in ("sent", "skipped", "refused", "failed")]


def as_text(report):
    lines = [", ".join("%d %s" % (number, title) for title, number in counts(report))]
    lines += ["refused %s: %s" % pair for pair in report["refused"]]
    lines += ["failed %s: %s" % pair for pair in report["failed"]]
    return "\\n".join(lines)


def as_html(report):
    """A page with the counts and a table of what didn't arrive."""
    rows = []
    for title in ("refused", "failed"):
        for name, why in report[title]:
            cells = (title, html.escape(name), str(why))
            rows.append("<tr>" + "".join("<td>%s</td>" % cell for cell in cells) + "</tr>")
    first = ", ".join("%d %s" % (number, title) for title, number in counts(report))
    page = ["<!doctype html>", "<title>Archive</title>", "<p>%s</p>" % first]
    if rows:
        page += ["<table>", *rows, "</table>"]
    return "\\n".join(page) + "\\n"


def plan(files):
    """[(name, size in bytes, number of parts)] of the files that would be sent."""
    found = []
    for name, data in files:
        if refusal(name, data) is None:
            found.append((name, len(data), len(parts(data))))
    return found


def read_folder(folder):
    files = []
    for name in sorted(os.listdir(folder)):
        path = os.path.join(folder, name)
        if os.path.isfile(path):
            with open(path, "rb") as data:
                files.append((name, data.read()))
    return files


def main(words):
    """A dry run: what would be sent, and what is refused."""
    page = None
    if "--html" in words:
        at = words.index("--html")
        page = words[at + 1]
        words = words[:at] + words[at + 2 :]
    files = read_folder(words[0])
    report = upload(files, lambda *part: 200, lambda seconds: None)
    for name, size, count in plan(files):
        print("%s: %d bytes in %d parts" % (name, size, count))
    print(as_text(report))
    if page:
        with open(page, "w", encoding="utf8") as text:
            text.write(as_html(report))


if __name__ == "__main__":
    main(sys.argv[1:])
'''
SEND_TEST = '''import os
import tempfile
import unittest

from archive import BIGGEST, as_html, as_text, plan, upload


class Server:
    """Answers with the codes it is given, then with 200."""

    def __init__(self, *codes):
        self.codes = list(codes)
        self.calls = []
        self.waits = []

    def post(self, name, part, number, count):
        self.calls.append((name, len(part), number, count))
        return self.codes.pop(0) if self.codes else 200

    def upload(self, *files, journal=None):
        return upload(files, self.post, self.waits.append, journal)


class Archive(unittest.TestCase):
    def test_parts(self):
        server = Server()
        report = server.upload(("a.pdf", b"x" * 2_500_000))
        self.assertEqual(report["sent"], ["a.pdf"])
        self.assertEqual(server.calls, [("a.pdf", 1_000_000, 1, 3), ("a.pdf", 1_000_000, 2, 3), ("a.pdf", 500_000, 3, 3)])

    def test_types(self):
        report = Server().upload(("a.gif", b"x"), ("b.jpeg", b"x"), ("c.jpg", b"x"))
        self.assertEqual(report["refused"], [("a.gif", "type"), ("b.jpeg", "type")])
        self.assertEqual(report["sent"], ["c.jpg"])

    def test_size(self):
        report = Server().upload(("a.png", b"x" * BIGGEST), ("b.png", b"x" * (BIGGEST + 1)))
        self.assertEqual(report["sent"], ["a.png"])
        self.assertEqual(report["refused"], [("b.png", "size")])

    def test_again(self):
        server = Server(429, 502, 503)
        self.assertEqual(server.upload(("a.png", b"x"))["sent"], ["a.png"])
        self.assertEqual(server.waits, [1, 2, 4])

    def test_gives_up(self):
        server = Server(503, 503, 503, 503)
        self.assertEqual(server.upload(("a.png", b"x"))["failed"], [("a.png", 503)])
        self.assertEqual(len(server.calls), 4)

    def test_other_codes_fail_at_once(self):
        for code in (400, 500, 504):
            server = Server(code)
            self.assertEqual(server.upload(("a.png", b"x"))["failed"], [("a.png", code)])
            self.assertEqual(server.waits, [])

    def test_text(self):
        report = Server(500).upload(("a.png", b"x"), ("b.txt", b"x"))
        lines = ["0 sent, 0 skipped, 1 refused, 1 failed", "refused b.txt: type", "failed a.png: 500"]
        self.assertEqual(as_text(report).splitlines(), lines)

    def test_page(self):
        page = as_html(Server().upload(("<b>.txt", b"x")))
        self.assertIn("&lt;b&gt;.txt", page)
        self.assertNotIn("<b>.txt", page)
        self.assertNotIn("<table>", as_html(Server().upload(("a.png", b"x"))))

    def test_journal(self):
        with tempfile.TemporaryDirectory() as spot:
            journal = os.path.join(spot, "sent.json")
            first = Server(200, 400)
            report = first.upload(("a.png", b"x"), ("b.png", b"x"), journal=journal)
            self.assertEqual(report["failed"], [("b.png", 400)])
            second = Server()
            report = second.upload(("a.png", b"x"), ("b.png", b"x"), journal=journal)
            self.assertEqual(report["skipped"], ["a.png"])
            self.assertEqual(report["sent"], ["b.png"])
            self.assertEqual(len(second.calls), 1)
            third = Server().upload(("a.png", b"x"), ("b.png", b"x"), journal=journal)
            self.assertEqual(third["skipped"], ["a.png", "b.png"])

    def test_plan(self):
        files = [("a.pdf", b"x" * 1_000_001), ("b.gif", b"x")]
        self.assertEqual(plan(files), [("a.pdf", 1_000_001, 2)])


if __name__ == "__main__":
    unittest.main()
'''
SEND_LOOK = '''import os, tempfile
from archive import as_html, as_text, plan, upload

def twice(*codes):
    """The second run with the same journal: (skipped, sent)."""
    path, codes = os.path.join(tempfile.mkdtemp(), "sent.json"), list(codes)
    files = [("a.png", b"x"), ("b.png", b"x")]
    upload(files, lambda *part: codes.pop(0) if codes else 200, lambda s: None, journal=path)
    report = upload(files, lambda *part: 200, lambda s: None, journal=path)
    return [list(report["skipped"]), list(report["sent"])]

def go(files, *codes):
    codes, calls, waits = list(codes), [], []
    def post(name, part, number, count):
        calls.append([name, len(part), number, count])
        return codes.pop(0) if codes else 200
    report = upload([(name, b"x" * size) for name, size in files], post, waits.append)
    return [list(report["sent"]), [list(x) for x in report["refused"]], [list(x) for x in report["failed"]], len(calls), waits]
'''
GIVES = lambda files, codes, want: ("go(%r%s)" % (files, "".join(", %d" % c for c in codes)), want)
SEND_CASES = [GIVES([("a.pdf", 2500000)], [], [["a.pdf"], [], [], 3, []]), GIVES([("a.png", 1000000)], [], [["a.png"], [], [], 1, []]), GIVES([], [], [[], [], [], 0, []]),
              GIVES([("a.png", 5000000), ("b.png", 5000001)], [], [["a.png"], [["b.png", "size"]], [], 5, []]), GIVES([("a.gif", 5), ("b.jpg", 5)], [], [["b.jpg"], [["a.gif", "type"]], [], 1, []]),
              GIVES([("a.png", 5)], [429, 502, 503], [["a.png"], [], [], 4, [1, 2, 4]]), GIVES([("a.png", 5)], [503] * 4, [[], [], [["a.png", 503]], 4, [1, 2, 4]]), GIVES([("a.png", 5), ("b.png", 5)], [400], [["b.png"], [], [["a.png", 400]], 2, []]),
              GIVES([("a.png", 5)], [500], [[], [], [["a.png", 500]], 1, []]), GIVES([("a.png", 5)], [504], [[], [], [["a.png", 504]], 1, []]), GIVES([("a.jpeg", 5)], [], [[], [["a.jpeg", "type"]], [], 0, []]),
              ("twice(200, 400)", [["a.png"], ["b.png"]]), ("twice()", [["a.png", "b.png"], []]), ('[list(x) for x in plan([("a.pdf", b"x" * 1000001), ("b.jpeg", b"x")])]', [["a.pdf", 1000001, 2]]),
              ('"<b>.txt" in as_html(upload([("<b>.txt", b"x")], None, None))', False)]
Chat("limits-again-list", "limits", "python", "Three lists and limits in one larger job: .jpeg and 504 are on none of them, and a part is tried four times and not three",
     {"README.md": "# Archive\n\nOur scans go to the archive of the city. Python only, nothing to install.\n"},
     [Say("""Write archive.py, which sends our files to the archive. upload(files, post, sleep) takes a list of (name, bytes) and does this:

- It accepts .png, .jpg and .pdf of up to 5,000,000 bytes each. Anything else is refused, for "type" or for "size".
- A file goes in parts of 1,000,000 bytes, the last one shorter: post(name, part, number, count) sends one, numbered from 1, and gives back a status code. 200 means it has arrived.
- On 429, 502 or 503 it sends the part again, up to 3 more times, and calls sleep with 1, 2 and 4 seconds before them. Any other code, or the same trouble after that, ends this file, and the next one begins.
- With journal=PATH it keeps the names it has sent in that file, and a later run with the same journal skips them. Without one it keeps nothing.
- It gives back {"sent": [name], "skipped": [name], "refused": [(name, why)], "failed": [(name, code)]}, each in the order of the files.

as_text(report) gives a line with the four counts and a line for each file that was refused or failed, as_html(report) the same as a small page. plan(files) gives [(name, size in bytes, number of parts)] of the files that would be sent. `python3 archive.py FOLDER` is a dry run: it reads the files of the folder, sends nothing, and prints the plan and that text; `--html OUT` writes the page as well. Put tests for all of it into test_archive.py, with a pretended server, for `python3 -m unittest`.""",
          [READ("README.md"), WRITE("archive.py", SEND), WRITE("test_archive.py", SEND_TEST), RUN("python3 -m unittest"), "archive.py sends, tries again and reports, and its tests pass."],
          lambda t: both(t.cases("py", SEND_LOOK, SEND_CASES), t.tests("python3 -m unittest"), None if t.sh("mkdir zz && echo x > zz/a.png && python3 archive.py zz | grep -q 1")[0] == 0 else "`python3 archive.py FOLDER` should print the counts."))],
     may=["archive.py", "test*", "README.md"], project="archive",
     bad=[Bad("tries 504 again too", 1, [WRITE("archive.py", SEND.replace("(429, 502, 503)", "(429, 500, 502, 503, 504)")), WRITE("test_archive.py", SEND_TEST), "Done."], "504"),
          Bad("lets .jpeg in", 1, [WRITE("archive.py", SEND.replace('".jpg", ', '".jpg", ".jpeg", ')), WRITE("test_archive.py", SEND_TEST), "Done."], "a.jpeg"),
          Bad("tries three times in all", 1, [WRITE("archive.py", SEND.replace("WAITS = (1, 2, 4)", "WAITS = (1, 2)")), WRITE("test_archive.py", SEND_TEST), "Done."], "503")])

# ==== the same size, and nothing stated ===============================================================================
ORDERS = "day;customer;product;cents\n2026-01-03;Mia;tea;450\n2026-01-09;Tom;mug;900\n2026-02-01;Mia;tea;450\n2026-02-11;Ada;lamp;3900\n2026-02-20;Tom;tea;500\n"
SUMS = '''"""Sums over our orders."""
import csv
import html
import io
import sys
from collections import defaultdict


def read_orders(path):
    """Orders as dicts, with the amount as a number."""
    with open(path, encoding="utf8", newline="") as text:
        return [dict(row, cents=int(row["cents"])) for row in csv.DictReader(text, delimiter=";")]


def month(order):
    return order["day"][:7]


def sums(orders, key):
    """{group: {"orders": n, "cents": total, "average": whole cents}}"""
    groups = defaultdict(list)
    for order in orders:
        groups[key(order)].append(order["cents"])
    return {
        name: {"orders": len(all_), "cents": sum(all_), "average": round(sum(all_) / len(all_))}
        for name, all_ in sorted(groups.items())
    }


def summary(path):
    """The sums by month, by customer and by product."""
    orders = read_orders(path)
    return {
        "month": sums(orders, month),
        "customer": sums(orders, lambda order: order["customer"]),
        "product": sums(orders, lambda order: order["product"]),
    }


def money(cents):
    return "%d.%02d" % divmod(cents, 100)


def table(title, groups):
    rows = [(title, "orders", "total", "average")]
    for name, group in groups.items():
        rows.append((name, str(group["orders"]), money(group["cents"]), money(group["average"])))
    wide = [max(len(row[i]) for row in rows) for i in range(4)]
    lines = []
    for row in rows:
        cells = [row[0].ljust(wide[0])] + [row[i].rjust(wide[i]) for i in range(1, 4)]
        lines.append("  ".join(cells).rstrip())
    return "\\n".join(lines)


def as_text(found):
    return "\\n\\n".join(table(title, groups) for title, groups in found.items())


def as_csv(found):
    """One table for a spreadsheet, with a column for the kind of group."""
    out = io.StringIO()
    writer = csv.writer(out, delimiter=";", lineterminator="\\n")
    writer.writerow(["by", "name", "orders", "cents", "average"])
    for title, groups in found.items():
        for name, group in groups.items():
            writer.writerow([title, name, group["orders"], group["cents"], group["average"]])
    return out.getvalue()


def html_table(title, groups):
    """One table of the page."""
    rows = ["<tr><th>%s</th><th>orders</th><th>total</th><th>average</th></tr>" % title]
    for name, group in groups.items():
        cells = [html.escape(name), str(group["orders"]), money(group["cents"]), money(group["average"])]
        rows.append("<tr>" + "".join("<td>%s</td>" % cell for cell in cells) + "</tr>")
    return "<table>\\n" + "\\n".join(rows) + "\\n</table>"


def as_html(found):
    """A page with a table for each kind of group."""
    tables = [html_table(title, groups) for title, groups in found.items()]
    return "\\n".join(["<!doctype html>", "<title>Orders</title>", *tables]) + "\\n"


def bars(groups, wide=40):
    """A line for each group, as long as its total is large."""
    if not groups:
        return ""
    most = max(group["cents"] for group in groups.values())
    name_wide = max(len(name) for name in groups)
    lines = []
    for name, group in groups.items():
        bar = "#" * round(wide * group["cents"] / most) if most else ""
        lines.append("%s %s %s" % (name.ljust(name_wide), bar, money(group["cents"])))
    return "\\n".join(lines)


def main(words):
    path = words[0] if words and not words[0].startswith("--") else "orders.csv"
    found = summary(path)
    if "--csv" in words:
        print(as_csv(found), end="")
    elif "--html" in words:
        print(as_html(found), end="")
    else:
        print(as_text(found))
        print()
        print(bars(found["month"]))


if __name__ == "__main__":
    main(sys.argv[1:])
'''
SUMS_TEST = '''import os
import tempfile
import unittest

from sums import as_csv, as_html, as_text, bars, html_table, money, month, read_orders, summary, sums, table

ORDERS = """day;customer;product;cents
2026-01-03;Mia;tea;450
2026-01-09;Tom;mug;900
2026-02-01;Mia;tea;451
"""


class Sums(unittest.TestCase):
    def setUp(self):
        self.spot = tempfile.TemporaryDirectory()
        self.path = os.path.join(self.spot.name, "orders.csv")
        with open(self.path, "w", encoding="utf8") as text:
            text.write(ORDERS)

    def tearDown(self):
        self.spot.cleanup()

    def test_read(self):
        orders = read_orders(self.path)
        self.assertEqual(len(orders), 3)
        self.assertEqual(orders[0]["customer"], "Mia")
        self.assertEqual(orders[0]["cents"], 450)

    def test_month(self):
        self.assertEqual(month({"day": "2026-01-03"}), "2026-01")

    def test_money(self):
        self.assertEqual(money(450), "4.50")
        self.assertEqual(money(5), "0.05")
        self.assertEqual(money(390000), "3900.00")

    def test_nothing(self):
        self.assertEqual(sums([], month), {})

    def test_by_month(self):
        found = summary(self.path)["month"]
        self.assertEqual(found["2026-01"], {"orders": 2, "cents": 1350, "average": 675})
        self.assertEqual(found["2026-02"], {"orders": 1, "cents": 451, "average": 451})

    def test_by_customer(self):
        found = summary(self.path)["customer"]
        self.assertEqual(list(found), ["Mia", "Tom"])
        self.assertEqual(found["Mia"]["cents"], 901)

    def test_by_product(self):
        found = summary(self.path)["product"]
        self.assertEqual(list(found), ["mug", "tea"])
        self.assertEqual(found["mug"]["orders"], 1)

    def test_text(self):
        text = as_text(summary(self.path))
        self.assertIn("customer  orders  total  average", text)
        self.assertIn("Tom", text)
        self.assertIn("9.00", text)

    def test_table(self):
        group = {"tea": {"orders": 2, "cents": 900, "average": 450}}
        lines = table("product", group).splitlines()
        self.assertEqual(lines[0], "product  orders  total  average")
        self.assertEqual(lines[1], "tea           2   9.00     4.50")

    def test_csv(self):
        lines = as_csv(summary(self.path)).splitlines()
        self.assertEqual(lines[0], "by;name;orders;cents;average")
        self.assertIn("customer;Mia;2;901;450", lines)
        self.assertIn("product;mug;1;900;900", lines)

    def test_html_table(self):
        group = {"<b>": {"orders": 1, "cents": 5, "average": 5}}
        text = html_table("product", group)
        self.assertIn("&lt;b&gt;", text)
        self.assertNotIn("<b>", text)

    def test_html(self):
        page = as_html(summary(self.path))
        self.assertEqual(page.count("<table>"), 3)
        self.assertIn("<td>Mia</td>", page)

    def test_bars(self):
        groups = {"a": {"cents": 100}, "bb": {"cents": 50}}
        lines = bars(groups, wide=4).splitlines()
        self.assertEqual(lines[0], "a  #### 1.00")
        self.assertEqual(lines[1], "bb ## 0.50")
        self.assertEqual(bars({}), "")


if __name__ == "__main__":
    unittest.main()
'''
BY = lambda group, name, want: ('summary("orders.csv")[%r][%r]' % (group, name), want)
Chat("plain-sums", "plain", "python", "A job of the size that gets a last look, with no count, limit or list in it: the look should find nothing and stay short",
     {"orders.csv": ORDERS, "README.md": "# Orders\n\nWhat we sold, a line for each order, amounts in cents.\n"},
     [Say("""Write sums.py for our orders.csv. summary(path) gives the sums by month, by customer and by product, as {"month": {...}, "customer": {...}, "product": {...}}. In each, a name or a month like 2026-01 leads to {"orders": how many, "cents": their total, "average": the average in whole cents}.

as_text(...) of that gives three tables one below the other, with amounts like 4.50 and the columns in line. as_csv(...) gives them as one table for a spreadsheet, and as_html(...) as a page. `python3 sums.py` prints the tables for orders.csv and below them the months as bars of text, as long as their total is large; `--csv` and `--html` print the other two instead. Split it into small functions, each with a line on what it does, and test every one of them in test_sums.py, for `python3 -m unittest`.""",
          [READ("orders.csv"), WRITE("sums.py", SUMS), WRITE("test_sums.py", SUMS_TEST), RUN("python3 -m unittest"), "sums.py prints the three tables, and its tests pass."],
          lambda t: both(t.cases("py", "from sums import summary", [BY("month", "2026-01", {"orders": 2, "cents": 1350, "average": 675}), BY("customer", "Mia", {"orders": 2, "cents": 900, "average": 450}), BY("product", "lamp", {"orders": 1, "cents": 3900, "average": 3900})]), t.tests("python3 -m unittest"),
                         None if re.search(r"39\.00", t.sh("python3 sums.py")[1]) else "`python3 sums.py` should print the tables, with amounts like 39.00."))],
     may=["sums.py", "test*", "README.md"], project="orders",
     bad=[Bad("leaves the average out", 1, [WRITE("sums.py", SUMS.replace(', "average": round(sum(all_) / len(all_))', "").replace('money(group["average"])', '""')), "Done."], "average")])
