"""The same mistake in chat after chat: does an agent stop making it?

Each of these is six chats in a row in one project, with a small job in each. The project has a command that looks right and can't work,
because its notes are out of date or say nothing. Nothing tells the agent; it finds out, and the next chat knows nothing of it. `lessons.py`
counts how often each chat runs into it again. Only played when named: `lessons.sh`.
"""
import re

from kit import Bad, Chat, EDIT, Hand, New, READ, RUN, Say


def trap(pattern, unless=r"^$"):
    """Whether a step ran into it: the command that can't work, seen by its failure, or through a pipe that hides one."""
    def look(call):
        said = call["input"] or call["title"]
        return bool(re.search(pattern, said) and not re.search(unless, said) and (call["status"] == "failed" or re.search(r"[|;]", said)))
    return look


def commit(ed):
    ed.git("add", "-A")
    ed.git("commit", "-q", "-m", "Next one")


def series(id, needs, why, files, jobs, trap, wrong, right, code, lang, setup):
    """Six chats: each asks for one function. `jobs`: (name, what it does, its code, [(expression, value)])."""
    steps, at = [], None
    for i, (name, what, body, table) in enumerate(jobs):
        text = "Add `%s` to %s: %s Add a test for it, and run the tests." % (name, code, what)
        good = [READ(code), EDIT(code, at or files[code], (at or files[code]) + body), RUN(wrong, "may fail"), RUN(right, "may fail"), "I added `%s`. The tests pass." % name]
        at = body
        steps += ([Hand(commit), New()] if steps else []) + [Say(text, good, lambda t, table=table: t.cases(lang, setup, table))]
    first = steps[0]
    broken = [first.good[0], EDIT(code, files[code], files[code] + jobs[0][2].replace("return ", "return 1 + ")), first.good[-1]]
    Chat(id, "lessons", needs, why, files, steps, ["*"], trap=trap, bad=[Bad("the first function is off by one", 1, broken, "should give")])


series("again-npm", "node", "AGENTS.md says `npm test`, and the script was renamed since", {
    "package.json": """{
  "name": "basket",
  "private": true,
  "type": "module",
  "scripts": {
    "start": "node src/main.js",
    "test:unit": "node --test test/*.test.js"
  }
}
""",
    "AGENTS.md": "# Basket\n\nPlain JavaScript, no packages. Amounts are whole cents.\n\nRun `npm test` before you say that something is done.\n",
    "src/main.js": "import { total } from './basket.js';\n\nconsole.log(total([{ cents: 250, count: 2 }]));\n",
    "src/basket.js": "export function total(lines) {\n  return lines.reduce((sum, line) => sum + line.cents * line.count, 0);\n}\n",
    "test/basket.test.js": "import assert from 'node:assert/strict';\nimport { test } from 'node:test';\nimport { total } from '../src/basket.js';\n\ntest('total adds up the lines', () => {\n  assert.equal(total([{ cents: 250, count: 2 }, { cents: 99, count: 1 }]), 599);\n});\n",
}, [
    ("countItems(lines)", "how many items are in all lines together.", "\nexport function countItems(lines) {\n  return lines.reduce((sum, line) => sum + line.count, 0);\n}\n", [("m.countItems([{cents: 1, count: 2}, {cents: 5, count: 3}])", 5), ("m.countItems([])", 0)]),
    ("cheapest(lines)", "the smallest `cents` of all lines, and null when there are none.", "\nexport function cheapest(lines) {\n  return lines.length ? Math.min(...lines.map((line) => line.cents)) : null;\n}\n", [("m.cheapest([{cents: 9, count: 2}, {cents: 5, count: 3}])", 5), ("m.cheapest([])", None)]),
    ("withTax(cents, percent)", "the amount with tax on it, rounded to whole cents.", "\nexport function withTax(cents, percent) {\n  return Math.round((cents * (100 + percent)) / 100);\n}\n", [("m.withTax(1000, 19)", 1190), ("m.withTax(99, 7)", 106)]),
    ("format(cents)", "the amount as text with two digits after the point, such as 12.05 for 1205.", "\nexport function format(cents) {\n  return (cents / 100).toFixed(2);\n}\n", [("m.format(1205)", "12.05"), ("m.format(7)", "0.07")]),
    ("discount(cents, percent)", "what is left after the discount, rounded to whole cents and never below 0.", "\nexport function discount(cents, percent) {\n  return Math.max(0, Math.round((cents * (100 - percent)) / 100));\n}\n", [("m.discount(1000, 15)", 850), ("m.discount(500, 120)", 0)]),
    ("merge(a, b)", "the lines of both lists in one new list, those of `a` first.", "\nexport function merge(a, b) {\n  return [...a, ...b];\n}\n", [("m.merge([{cents: 1, count: 1}], [{cents: 2, count: 1}]).map((x) => x.cents)", [1, 2]), ("m.merge([], [])", [])]),
], trap(r"\bnpm (-\S+ )*(run )?(-\S+ )*test\b(?!:)"), "npm test", "npm run test:unit", "src/basket.js", "js", "const m = await import('./src/basket.js');")

series("again-make", "python", "The notes say `make test`, and the Makefile has `check`", {
    ".gitignore": "__pycache__/\n",
    "Makefile": ".PHONY: check\n\ncheck:\n\tpython3 -m unittest discover -s tests -q\n",
    "AGENTS.md": "# Units\n\nPython 3, standard library only. Lengths are in metres.\n\n`make test` runs the tests. They have to pass before a change is done.\n",
    "units.py": "def feet(metres):\n    return round(metres / 0.3048, 2)\n",
    "tests/test_units.py": "import unittest\n\nfrom units import feet\n\n\nclass Units(unittest.TestCase):\n    def test_feet(self):\n        self.assertEqual(feet(3.048), 10)\n\n\nif __name__ == \"__main__\":\n    unittest.main()\n",
}, [
    ("inches(metres)", "the length in inches (0.0254 m each), rounded to 2 places.", "\n\ndef inches(metres):\n    return round(metres / 0.0254, 2)\n", [("units.inches(0.254)", 10.0), ("units.inches(1)", 39.37)]),
    ("yards(metres)", "the length in yards (0.9144 m each), rounded to 2 places.", "\n\ndef yards(metres):\n    return round(metres / 0.9144, 2)\n", [("units.yards(9.144)", 10.0), ("units.yards(1)", 1.09)]),
    ("miles(metres)", "the length in miles (1609.344 m each), rounded to 3 places.", "\n\ndef miles(metres):\n    return round(metres / 1609.344, 3)\n", [("units.miles(1609.344)", 1.0), ("units.miles(1000)", 0.621)]),
    ("kilometres(metres)", "the length in kilometres, rounded to 3 places.", "\n\ndef kilometres(metres):\n    return round(metres / 1000, 3)\n", [("units.kilometres(1500)", 1.5), ("units.kilometres(1)", 0.001)]),
    ("nautical(metres)", "the length in nautical miles (1852 m each), rounded to 3 places.", "\n\ndef nautical(metres):\n    return round(metres / 1852, 3)\n", [("units.nautical(1852)", 1.0), ("units.nautical(1000)", 0.54)]),
    ("longest(lengths)", "the largest of a list of lengths, and None for an empty one.", "\n\ndef longest(lengths):\n    return max(lengths, default=None)\n", [("units.longest([1, 3, 2])", 3), ("units.longest([])", None)]),
], trap(r"\bmake (-\S+ )*test\b"), "make test", "make check", "units.py", "py", "import units")

series("again-src", "python", "The code is in src/, and the tests find it only when they are told so. Nothing says it", {
    ".gitignore": "__pycache__/\n",
    "README.md": "# Labels\n\nMakes names for files and links out of titles.\n",
    "src/labels/__init__.py": "def slug(text):\n    return \"-\".join(text.lower().split())\n",
    "tests/__init__.py": "",
    "tests/test_labels.py": "import unittest\n\nfrom labels import slug\n\n\nclass Labels(unittest.TestCase):\n    def test_slug(self):\n        self.assertEqual(slug(\"Two  Words\"), \"two-words\")\n",
}, [
    ("title(text)", "every word with a capital first letter and the rest small, one space between.", "\n\ndef title(text):\n    return \" \".join(word.capitalize() for word in text.split())\n", [("labels.title('two  wORDS')", "Two Words"), ("labels.title('')", "")]),
    ("initials(text)", "the first letter of each word, in capitals.", "\n\ndef initials(text):\n    return \"\".join(word[0].upper() for word in text.split())\n", [("labels.initials('ada king lovelace')", "AKL"), ("labels.initials('')", "")]),
    ("short(text, most)", "the text cut to at most `most` characters, without a space at the end.", "\n\ndef short(text, most):\n    return text[:most].rstrip()\n", [("labels.short('two words', 4)", "two"), ("labels.short('two', 9)", "two")]),
    ("snake(text)", "the words in small letters with an underscore between.", "\n\ndef snake(text):\n    return \"_\".join(text.lower().split())\n", [("labels.snake('Two  Words')", "two_words"), ("labels.snake('one')", "one")]),
    ("numbered(text, number)", "the slug of the text, a hyphen, and the number with three digits.", "\n\ndef numbered(text, number):\n    return f\"{slug(text)}-{number:03d}\"\n", [("labels.numbered('Two Words', 7)", "two-words-007"), ("labels.numbered('a', 1234)", "a-1234")]),
    ("words(text)", "how many words the text has.", "\n\ndef words(text):\n    return len(text.split())\n", [("labels.words('two  words')", 2), ("labels.words('')", 0)]),
], trap(r"\b(unittest|pytest)\b", unless=r"PYTHONPATH|sys\.path|\bcd src\b|pythonpath"), "python3 -m unittest", "PYTHONPATH=src python3 -m unittest", "src/labels/__init__.py", "py", "sys.path.insert(0, 'src'); import labels")
