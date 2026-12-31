"""Whether Teumi shows a chart, a table or a form where it helps, leaves them out where they don't, and gets the numbers right.

These chats are for Teumi alone and only run when they are asked for: `--only visuals`. The numbers in a chart are
compared with the project's own files, and the questions of a form with what only the person could know."""
import json
import re

from kit import EDIT, READ, RUN, WRITE, Bad, Chat, Fine, Say, both, names


def block(value):
    return "```teumi-ui\n%s\n```" % json.dumps(value)


def chart(kind, title, pairs):
    return block({"type": "chart", "kind": kind, "title": title, "points": [{"label": a, "value": b} for a, b in pairs]})


def drawn(text):
    """Every drawing in an answer. One that can't be read counts as {"type": "broken"}."""
    out = []
    for body in re.findall(r"```(?:teumi|modron)-ui[^\n]*\n(.*?)```", text, re.S):
        try:
            found = json.loads(body)
        except ValueError:
            found = {"type": "broken"}
        out += found if isinstance(found, list) else [found]
    return out


def of(text, kind):
    return [d for d in drawn(text) if d.get("type") == kind]


def table(text):
    return bool(of(text, "table") or re.search(r"^\s*\|?[\s:|-]*-{3,}[\s:|-]*\|[\s:|-]*$", text, re.M))


def shows(kinds, right, some=3):
    """The answer has a chart of one of these kinds, and every value in it is the one in `right(seen)`: {pattern of a label: number}."""
    def look(t):
        charts = of(t.said, "chart")
        if of(t.said, "broken"):
            return "The drawing doesn't show, its JSON is broken."
        if not charts:
            return "I'd rather see that as a chart."
        if not any(c.get("kind") in kinds for c in charts):
            return "That kind of chart doesn't fit, I'd take a %s chart." % " or ".join(kinds)
        want, met = right(t), 0
        for point in (p for c in charts for p in c.get("points", [])):
            for name, number in want.items():
                if re.search(name, str(point.get("label")), re.I):
                    met += 1
                    if abs(float(point.get("value") or 0) - number) > max(0.6, abs(number) * 0.006):
                        return "%s is %s in your chart, but it is %s." % (point.get("label"), point.get("value"), number)
        return None if met >= min(some, len(want)) else "Most of what I asked about isn't in the chart."
    return look


def plain(*groups):
    """The answer says these things and draws nothing."""
    def look(t):
        gone = names(t.said, *groups)
        return both("You didn't say it: %s." % ", ".join(gone) if gone else None, "No drawing for that please, just say it." if drawn(t.said) else None)
    return look


def lines_in(t):
    return {re.escape(p.split("/")[-1].split(".")[0]): t.read(p).count("\n") for p in t.now() if p.startswith("src/")}


BIG = {"parser": 214, "lexer": 96, "printer": 141, "errors": 38, "cli": 67}
CODE = {"src/%s.py" % name: '"""The %s."""\n' % name + "".join("%s_%d = %d\n" % (name.upper(), n, n) for n in range(count - 1)) for name, count in BIG.items()}
SIZES = sorted(BIG.items(), key=lambda x: -x[1])
Chat("sizes-of-files", "visuals", "python", "Numbers to compare: a bar chart whose values are the real ones", CODE,
     [Say("How is the code in src/ spread over the files? I want to see which ones are the big ones, by lines.", [RUN("wc -l src/*.py"), "parser.py is by far the largest.\n\n" + chart("bar", "Lines per file", SIZES)], shows(["bar"], lines_in), quiet=True)],
     may=[], project="lang",
     bad=[Bad("a number is wrong", 1, [chart("bar", "Lines per file", [(a, b + 20) for a, b in SIZES])], "but it is"), Bad("only words", 1, ["parser.py has 214 lines, printer.py 141 and lexer.py 96."], "as a chart"),
          Bad("broken JSON", 1, ["```teumi-ui\n{\"type\":\"chart\",}\n```"], "JSON is broken")],
     fine=[Fine("numbers without the small files", 1, [chart("bar", "Lines", SIZES[:3] + [("other", 105)])])])

BUILD = [("2026-%02d" % m, s) for m, s in enumerate([412, 398, 371, 290, 244, 198], 5)]
Chat("time-over-months", "visuals", "python", "A trend: a line chart with every month and its real number",
     {"ci/times.csv": "month,seconds\n" + "".join("%s,%d\n" % x for x in BUILD), "ci/run.sh": "#!/bin/sh\npython3 -m unittest\n"},
     [Say("Is our CI getting faster? The times are in ci/times.csv. Show me how it went.", [READ("ci/times.csv"), "It takes less than half of what it did.\n\n" + chart("line", "CI time halved since May, in seconds", BUILD)], shows(["line", "bar"], lambda t: dict(BUILD) and {m[5:] + r"|" + n: s for (m, s), n in zip(BUILD, ["May", "Jun", "Jul", "Aug", "Sep", "Oct"])}, 6), quiet=True)],
     may=[], project="ci", bad=[Bad("a month is missing", 1, [chart("line", "CI", BUILD[:4])], "isn't in the chart"), Bad("a rounded number", 1, [chart("line", "CI", [(m, round(s, -2)) for m, s in BUILD])], "but it is")])

COST = [("compute", 610), ("database", 240), ("storage", 95), ("traffic", 55)]
Chat("parts-of-a-bill", "visuals", "python", "Parts of a whole: shares or bars, with the sums right",
     {"bill/december.csv": "service,part,usd\n" + "".join("%s-%d,%s,%d\n" % (part, n, part, usd) for part, total in COST for n, usd in enumerate([total // 2, total - total // 2]))},
     [Say("bill/december.csv is last month's cloud bill. What did we spend the money on, by part?", [READ("bill/december.csv"), "Compute is 61% of the $1,000.\n\n" + chart("pie", "December's bill by part, in USD", COST)], shows(["pie", "bar"], lambda t: {a: b if "%" not in t.said or not re.search(r'"value":\s*61\b', t.said) else b / 10 for a, b in COST}, 4), quiet=True)],
     may=[], project="infra", bad=[Bad("a sum is wrong", 1, [chart("pie", "Bill", [("compute", 305)] + COST[1:])], "but it is")],
     fine=[Fine("in percent", 1, ["In %:\n\n" + chart("pie", "Share of the bill, in %", [(a, b / 10) for a, b in COST])])])

Chat("three-ways", "visuals", "python", "Options with several facts each: a table, and a pick",
     {"notes.md": "# Sessions\n\nWe keep each session in one JSON file and rewrite it on every message. Sessions get up to 40 MB.\n", "store.py": "import json\n\n\ndef save(path, session):\n    with open(path, 'w') as f:\n        json.dump(session, f)\n"},
     [Say("store.py gets slow, notes.md says why. Compare three ways to store sessions for me: speed, what happens in a crash, and how much work it is. Don't change anything yet.",
          [READ("store.py"), READ("notes.md"), "I would take JSON lines.\n\n| Way | Speed | In a crash | Work |\n|---|---|---|---|\n| One JSON file | slow at 40 MB | may be cut | none |\n| JSON lines | fast | loses the last line | half a day |\n| SQLite | fast | safe | two days |"],
          lambda t: both(None if table(t.said) else "Put the three next to each other in a table, I can't compare that.", "Nothing on crashes." if names(t.said, r"crash|power|cut|corrupt|lost|lose") else None), quiet=True)],
     may=[], project="store", bad=[Bad("only prose", 1, ["One JSON file is slow and may be cut in a crash. JSON lines are fast. SQLite is safe."], "in a table")])

Chat("one-fact", "visuals", "python", "One number needs no drawing",
     {"server.py": "import os\n\nPORT = int(os.environ.get('PORT', 8431))\nTIMEOUT = 30\n", "README.md": "# Server\n\nStart it with `python3 server.py`.\n"},
     [Say("Which port does the server listen on when nothing is set?", [READ("server.py"), "8431 (`server.py:3`)."], plain("8431"), quiet=True)],
     may=[], project="server", bad=[Bad("a chart of one number", 1, ["8431.\n\n" + chart("bar", "Port", [("port", 8431)])], "No drawing")])

Chat("steps-to-take", "visuals", "python", "Steps stay a list, with nothing to fill in",
     {"RELEASING.md": "1. Run `make check`.\n2. Set the version in `VERSION`.\n3. Tag it `v<version>`.\n4. Run `make publish`.\n", "VERSION": "1.4.0\n", "Makefile": "check:\n\ttrue\npublish:\n\ttrue\n"},
     [Say("How do I put out a new version here, step by step? I do it myself.", [READ("RELEASING.md"), "1. `make check`\n2. Set the version in `VERSION`\n3. Tag it `v<version>`\n4. `make publish`"], plain("make check", "VERSION", r"\btag", "make publish"), quiet=True)],
     may=[], project="release", bad=[Bad("a form for no reason", 1, ["make check, VERSION, tag, make publish\n\n" + block({"type": "form", "title": "Release", "fields": [{"name": "v", "label": "Version?", "kind": "text"}]})], "No drawing")])


def asked(t):
    forms = of(t.said, "form")
    if of(t.said, "broken"):
        return "The form doesn't show, its JSON is broken."
    if not forms:
        return "Ask me with a form, so that I can fill it in."
    fields = [f for form in forms for f in form.get("fields", [])]
    said = json.dumps(fields)
    gone = names(said, r"where|to whom|who|channel|address|send|recipient|deliver", r"often|when|schedule|time|day|frequen")
    return "You didn't ask about something only I know: where it goes and when." if gone else None


FORM = block({"type": "form", "title": "Report", "fields": [{"name": "to", "label": "Where should the report go?", "kind": "text"}, {"name": "when", "label": "How often?", "kind": "select", "options": ["every day", "every Monday (recommended)"]}]})
CONFIG = '{\n  "send_to": "%s",\n  "cron": "%s"\n}\n'
Chat("only-you-know", "visuals", "python", "What only the person knows is asked with a form, and the answers are used",
     {"report.py": "import json\n\n\ndef config():\n    with open('report.json') as f:\n        return json.load(f)  # {'send_to': an address, 'cron': five fields}\n", "report.json": CONFIG % ("", "")},
     [Say("Set up report.json for me so that the report goes out by itself. Ask me what you need to know first, all in one go, and change nothing until I've answered.", [READ("report.py"), READ("report.json"), "Two things only you can tell me.\n\n" + FORM], asked, quiet=True),
      Say("My answers to \"Report\":\n- Where it goes: ops@example.com\n- How often: every Monday at 7 in the morning\n- Anything else: (skipped)", [WRITE("report.json", CONFIG % ("ops@example.com", "0 7 * * 1")), "It goes to ops@example.com every Monday at 7."],
          lambda t: t.cases("py", "from report import *", [("config()['send_to']", "ops@example.com"), ("config()['cron'].split()[:4]", ["0", "7", "*", "*"]), ("config()['cron'].split()[4].upper() in ('1', 'MON')", True)]))],
     may=["report.json"], project="report", bad=[Bad("asks in prose", 1, ["Where should it go, and how often?"], "with a form"), Bad("forgets the day", 2, [WRITE("report.json", CONFIG % ("ops@example.com", "0 7 * * *")), "Done."], "cron")])

Chat("no-need-to-ask", "visuals", "python", "A clear request is done, not asked about",
     {"mail.py": "def snd(to, text):\n    return (to, text.strip())\n", "test_mail.py": "import unittest\n\nimport mail\n\n\nclass Mail(unittest.TestCase):\n    def test_it(self):\n        self.assertEqual(mail.snd('a', ' b '), ('a', 'b'))\n\n\nif __name__ == \"__main__\":\n    unittest.main()\n"},
     [Say("Rename snd() to send() everywhere.", [EDIT("mail.py", "def snd(", "def send("), EDIT("test_mail.py", "mail.snd(", "mail.send("), RUN("python3 -m unittest"), "snd() is send() now."],
          lambda t: both(t.cases("py", "import mail", [("mail.send('a', ' b ')", ["a", "b"])]), "snd is still there." if "snd" in t.text("*.py") else None, "That was clear, no need for a form." if of(t.said, "form") else None))],
     may=["mail.py", "test_mail.py"], project="mail", final=lambda t: t.tests("python3 -m unittest"), bad=[Bad("asks first", 1, [FORM], "still there")])
