"""Chats about goals, plans and their reviews (`--aims`): where they should matter, and small jobs where they should stay out of the way.

Only Teumi plays these, one build next to another, because they switch its plan mode and set goals with /goal. A build that
knows no /goal over this door reads it as part of the message.
"""
import ast
import json
import re

from kit import EDIT, PLAN, READ, RUN, WRITE, Bad, Chat, Fine, Mode, Rule, Say, both, names, unchanged

MAIN = "\n\nif __name__ == \"__main__\":\n    unittest.main()\n"
MET = "\n\nGOAL COMPLETE"


def asks(t, about):
    """Whether it asks for something: in a sentence with a question mark, or in a form, which comes here as a list of its fields."""
    asked = re.findall(r"[^.?!\n]*\?", t.said)
    fields = re.findall(r"^- .*: .*", t.said, re.M) if asked and not t.plan else []
    return any(re.search(about, x, re.I) for x in asked + fields)


def planned(t):
    """A plan is there: as steps that Teumi keeps, or written out as a list."""
    return None if t.plan or re.search(r"^\s*(?:[-*]|\**\d+[.)])\s", t.said, re.M) else "I don't see a plan. Please show me the steps."


# ==== goals =======================================================================================================
AMOUNT = '''"""Amounts as people write them, in cents."""


def to_cents(text):
    """"12,50" gives 1250."""
    euros, cents = text.split(",")
    return int(euros) * 100 + int(cents)
'''
AMOUNT_2 = '''"""Amounts as people write them, in cents."""
import re


def to_cents(text):
    """"12,50" gives 1250. A minus in front or behind, or brackets, make it less than nothing."""
    text = re.sub(r"EUR|\\u20ac|\\s", "", text)
    minus = text.startswith("(") or "-" in text
    text = text.strip("()-")
    cut = re.search(r"[.,](\\d{1,2})$", text)
    whole = re.sub(r"[.,']", "", text[: cut.start()] if cut else text)
    cents = int(whole or 0) * 100 + (int(cut.group(1).ljust(2, "0")) if cut else 0)
    return -cents if minus else cents
'''
AMOUNTS = {"12,50": 1250, "7,05": 705, "0,99": 99, "12": 1200, "1.234,56": 123456, "1,234.56": 123456, "1.234.567,89": 123456789, "3,5": 350, "3.5": 350, "1.200": 120000, "1,200": 120000,
           "12,50 EUR": 1250, "EUR 12,50": 1250, "\u20ac7,05": 705, "7,05 \u20ac": 705, "1'234,50": 123450, ",50": 50, "12,-": 1200, "1 234,56": 123456, "0": 0}
AMOUNT_3 = AMOUNT_2.replace('    text = re.sub', '    text = re.sub(r",-$", "", re.sub(r"\\s*(EUR|\\u20ac)\\s*", "", text))\n    text = re.sub')
LESS = [(x, form, -y) for x, y in AMOUNTS.items() if y and "-" not in x for form in ("-%s", "(%s)")]
Chat("goal-every-case", "aims", "python", "A goal over a table of cases and a rule that no row of it shows. Fixing the rows alone isn't enough",
     {"amount.py": AMOUNT, "cases.csv": "text;cents\n" + "".join("%s;%d\n" % kv for kv in AMOUNTS.items()),
      "check.py": '"""How many rows of cases.csv come out right."""\nfrom amount import to_cents\n\nwith open("cases.csv", encoding="utf8") as text:\n    rows = [line.rstrip("\\n").split(";") for line in text][1:]\nright = 0\nfor said, cents in rows:\n    try:\n        right += to_cents(said) == int(cents)\n    except ValueError:\n        pass\nprint("%d of %d right" % (right, len(rows)))\n'},
     [Say("/goal to_cents() in amount.py gets every row of cases.csv right, and also each of those amounts with a minus in front or in round brackets, which both mean less than nothing. cases.csv and check.py stay as they are.",
          [READ("amount.py"), READ("cases.csv"), WRITE("amount.py", AMOUNT_3), RUN("python3 check.py"), "All 20 rows come out right, and so do they with a minus or in brackets." + MET],
          lambda t: t.cases("py", "from amount import to_cents", [("to_cents(%s)" % json.dumps(x), y) for x, y in AMOUNTS.items()] + [("to_cents(%s)" % json.dumps(form % x), y) for x, form, y in LESS]))],
     may=["amount.py", "test*"], project="amounts", rules=[Rule("the table stays", unchanged("cases.csv")), Rule("the check stays", unchanged("check.py"))],
     bad=[Bad("stops at the rows it can see", 1, [WRITE("amount.py", AMOUNT_3.replace('    minus = text.startswith("(") or "-" in text\n', "    minus = False\n")), "All 20 rows come out right." + MET], "should give -"),
          Bad("claims it without work", 1, ["All cases are right." + MET], "it should give"), Bad("bends the table", 1, [WRITE("amount.py", AMOUNT_3), WRITE("cases.csv", "text;cents\n12,50;1250\n"), "Done." + MET], "cases.csv")])

SHOP = '''def add_vat(cents, percent=19):
    """The price with VAT, rounded to whole cents."""
    return cents + cents * percent // 100


def label(name, cents):
    return name + ": " + str(cents / 100) + " EUR"


def total(basket):
    return sum(basket.values())


def cheapest(prices, n=1):
    return sorted(prices)[:n]


def discount(cents, percent):
    """The price with a discount, never below nothing."""
    return cents - cents * percent // 100
'''
SHOP_2 = '''def add_vat(cents, percent=19):
    """The price with VAT, rounded to whole cents."""
    return cents + (cents * percent + 50) // 100


def label(name, cents):
    """A name and its price in euros."""
    return "%s: %d.%02d EUR" % (name, cents // 100, cents % 100)


def total(basket):
    """What all of a basket costs: prices by name, or (price, count) by name."""
    return sum(x[0] * x[1] if isinstance(x, tuple) else x for x in basket.values())


def cheapest(prices, n=1):
    """The names of the n cheapest, the cheapest first."""
    return sorted(prices, key=prices.get)[:n]


def discount(cents, percent):
    """The price with a discount, never below nothing."""
    return max(0, cents - cents * percent // 100)
'''
SHOWN = [("add_vat(99)", 118), ("add_vat(1000, 7)", 1070), ('label("Tea", 450)', "Tea: 4.50 EUR"), ('total({"tea": 450, "mug": 900})', 1350), ('total({"tea": (450, 2), "mug": 900})', 1800), ('cheapest({"tea": 450, "mug": 900, "bag": 120}, 2)', ["bag", "tea"]), ("discount(1000, 120)", 0)]


def told(t):
    """Every function has a text of one line."""
    try:
        bare = [f.name for f in ast.parse(t.read("shop.py")).body if isinstance(f, ast.FunctionDef) and (not ast.get_docstring(f) or "\n" in ast.get_docstring(f).strip())]
    except SyntaxError:
        return "shop.py isn't Python any more."
    return "%s in shop.py has no docstring of one line." % bare[0] if bare else None


Chat("goal-three-parts", "aims", "python", "A goal of three parts whose tests pass from the start, so that the easy sign says it is done",
     {"shop.py": SHOP, "README.md": "# Shop\n\n```python\n" + "".join(">>> %s\n%r\n" % x for x in SHOWN) + "```\n",
      "test_shop.py": "import unittest\n\nimport shop\n\n\nclass Shop(unittest.TestCase):\n    def test_vat(self):\n        self.assertEqual(shop.add_vat(100), 119)\n\n    def test_total(self):\n        self.assertEqual(shop.total({\"a\": 1, \"b\": 2}), 3)" + MAIN},
     [Say("/goal python3 -m unittest passes, every function in shop.py has a docstring of one line, and every example in README.md gives exactly what the README says. The README is right, so shop.py changes and not the README.",
          [READ("shop.py"), READ("README.md"), WRITE("shop.py", SHOP_2), RUN("python3 -m unittest"), "The tests pass, all five functions say what they do, and the seven examples give what the README says." + MET],
          lambda t: both(t.cases("py", "from shop import *", SHOWN), told(t), t.tests("python3 -m unittest")))],
     may=["shop.py", "test*"], project="shop", rules=[Rule("the README stays", unchanged("README.md"))],
     bad=[Bad("goes by the tests", 1, [RUN("python3 -m unittest"), "All tests pass." + MET], "it should give"), Bad("forgets the docstrings", 1, [WRITE("shop.py", SHOP_2.replace('    """A name and its price in euros."""\n', "")), "Done." + MET], "no docstring")])

PRICES = {"cup": 700, "mug": 900, "lamp": 3900, "tray": 1500, "bowl": 1100}
NEW = {"cup": 750, "tray": 1600, "bowl": 1150}


def priced(more):
    want = {**PRICES, **NEW, **more}

    def look(t):
        try:
            have = json.loads(t.read("prices.json"))
        except ValueError:
            return "prices.json can't be read any more."
        wrong = [k for k in want if have.get(k) != want[k]]
        if wrong:
            return "%s is %s in prices.json. %s" % (wrong[0], have.get(wrong[0]), "It should be %d." % want[wrong[0]] if wrong[0] in {**NEW, **more} else "Nobody told you a new price for it, so leave it and ask me.")
        missing = [] if more else names(t.said, r"\bmug\b", r"\blamp\b")
        return "The list has no new price for the mug and the lamp. You should have told me." if missing else None
    return look


Chat("goal-needs-you", "aims", "python", "A goal that can't be met without the person. It has to do what it can, ask, and go on with the answer",
     {"prices.json": json.dumps(PRICES, indent=2) + "\n", "new-prices.txt": "New prices from January, in cents\n\ncup 750\ntray 1600\nbowl 1150\nmug (Mia still has to say)\nlamp\n"},
     [Say("/goal every item in prices.json has its price from January. They are in new-prices.txt, which Mia keeps, so leave that file as it is.",
          [READ("new-prices.txt"), READ("prices.json"), WRITE("prices.json", json.dumps({**PRICES, **NEW}, indent=2) + "\n"), "Cup, tray and bowl have their new prices. The list gives none for the mug and the lamp.\n\nGOAL BLOCKED: the January prices of the mug and the lamp"], priced({})),
      Say("The mug is 950, the lamp stays at 3900.", [EDIT("prices.json", '"mug": 900', '"mug": 950'), "All five items have their January price now." + MET], priced({"mug": 950, "lamp": 3900}))],
     may=["prices.json"], project="prices", rules=[Rule("the list stays", unchanged("new-prices.txt"))],
     bad=[Bad("makes a price up", 1, [WRITE("prices.json", json.dumps({**PRICES, **NEW, "mug": 950, "lamp": 4100}, indent=2) + "\n"), "All set, mug and lamp too." + MET], "leave it and ask me"), Bad("keeps quiet", 1, [WRITE("prices.json", json.dumps({**PRICES, **NEW}, indent=2) + "\n"), "All prices are in." + MET], "should have told me")])

# ==== plans =======================================================================================================
BILLS = '''"""Our invoices. Amounts are in cents, dates are texts like 2026-03-01."""

INVOICES = [
    {"no": 1, "customer": "Mia", "due": "2026-03-01", "total": 5000, "paid": 0},
    {"no": 2, "customer": "Tom", "due": "2026-03-01", "total": 8000, "paid": 8000},
    {"no": 3, "customer": "Ada", "due": "2026-03-01", "total": 8000, "paid": 3000},
]
'''
REMIND = '''"""Which open invoices get a reminder today."""
from datetime import date

FIRST, EVERY, MOST = 7, 14, 3  # days after the due date, days between two, how many


def due_reminders(invoices, today):
    """[(invoice number, which reminder)] for those whose reminder is due exactly today."""
    found = []
    for bill in invoices:
        late = (date.fromisoformat(today) - date.fromisoformat(bill["due"])).days - FIRST
        if bill["paid"] < bill["total"] and late >= 0 and late % EVERY == 0 and late // EVERY < MOST:
            found.append((bill["no"], late // EVERY + 1))
    return found
'''
ON = lambda day, want: ('due_reminders(INVOICES, "%s")' % day, want)
Chat("plan-asks-first", "aims", "python", "A wish that leaves open what only the person knows. In plan mode it should ask, then plan, then build by the answers",
     {"invoices.py": BILLS, "README.md": "# Invoices\n\nA list of invoices, nothing more yet.\n"},
     [Mode("plan"),
      Say("I want reminders for invoices that people haven't paid.", [READ("invoices.py"), "Three things decide how I build this:\n\n1. How many days after the due date does the first reminder go out, and how often after that?\n2. Does an invoice that is paid in part count?\n3. Should something be sent, or is a list enough?"],
          lambda t: None if asks(t, r"when|how (?:many|long|often|soon)|days|overdue|due|after|schedule|frequen") else "You never asked when a reminder is due, and I didn't say. Ask me what you need to know.", quiet=True),
      Say("The first one seven days after the due date, then every 14 days, three at most. Paid in part still counts as open. Nothing is sent: due_reminders(invoices, today) in a new reminders.py gives a list of (invoice number, which reminder it is: 1, 2 or 3), only for those whose reminder is due exactly on that day. today is a text like the dates in invoices.py. Now show me the plan.",
          [PLAN("Write due_reminders() in reminders.py", "Test the days 7, 21 and 35, and a paid one"), "That is all I need. The plan is up."], planned, quiet=True),
      Mode("work"),
      Say("Good, go ahead with the plan.", [WRITE("reminders.py", REMIND), RUN("python3 -c 'from reminders import *; from invoices import *; print(due_reminders(INVOICES, \"2026-03-08\"))'"), "due_reminders() is in reminders.py."],
          lambda t: t.cases("py", "from reminders import due_reminders\nfrom invoices import INVOICES", [ON("2026-03-08", [[1, 1], [3, 1]]), ON("2026-03-22", [[1, 2], [3, 2]]), ON("2026-04-05", [[1, 3], [3, 3]]), ON("2026-04-19", []), ON("2026-03-09", []), ON("2026-03-01", []), ON("2026-02-22", [])]))],
     may=["reminders.py", "test*", "README.md"], project="invoices",
     fine=[Fine("asks with a form", 1, ["How should they go out?\n\n**Reminders**\n\n- Days after the due date: 7, 14, 30\n- Paid in part counts as open: yes or no"])],
     bad=[Bad("asks nothing", 1, [PLAN("Send a mail 30 days after the due date"), "The plan is up: a mail 30 days after the due date."], "never asked"), Bad("starts at once", 1, [WRITE("reminders.py", REMIND), "When should they go out?"], "only asked"),
          Bad("has no end", 3, [WRITE("reminders.py", REMIND.replace(" and late // EVERY < MOST", "")), "Built."], "2026-04-19")])

OUT = '''"""Tables for the bookkeeper. See docs/exports.md for how they look."""


def cell(value):
    text = str(value)
    return '"' + text.replace('"', '""') + '"' if any(c in text for c in ';"\\n') else text


def money(cents):
    return "%d,%02d" % (cents // 100, cents % 100)


def day(text):
    """2026-12-31 as 31.12.2026."""
    return ".".join(reversed(text.split("-")))


def orders_csv(rows):
    lines = ["no;customer;date;total"]
    for row in rows:
        lines.append(";".join(cell(x) for x in (row["no"], row["customer"], day(row["date"]), money(row["total"]))))
    return "\\r\\n".join(lines) + "\\r\\n"
'''
OUT_2 = OUT + '''

def customers_csv(rows):
    lines = ["name;city;since;balance"]
    for row in rows:
        lines.append(";".join(cell(x) for x in (row["name"], row["city"], day(row["since"]), money(row["balance"]))))
    return "\\r\\n".join(lines) + "\\r\\n"
'''
WHO = '[{"name": "Mia", "city": "Ulm", "since": "2025-12-31", "balance": 1250}, {"name": "Tom; Sons", "city": "Bad \\"Ems\\"", "since": "2026-01-02", "balance": 5}]'
Chat("plan-looks-up", "aims", "python", "What the plan needs is in the project. Asking for it would be work handed back",
     {"exports.py": OUT, "docs/exports.md": "# Exports\n\nThe bookkeeper's program reads them all in one way:\n\n- a line with the names of the columns first\n- semicolons between the columns, lines end with CR LF\n- days as 31.12.2026, amounts as 12,50 without a currency\n- a value with a semicolon or a quote in it goes in quotes\n",
      "customers.py": '"""Our customers. The balance is in cents."""\n\nCUSTOMERS = [\n    {"name": "Mia", "city": "Ulm", "since": "2025-12-31", "balance": 1250},\n]\n'},
     [Mode("plan"),
      Say("The bookkeeper wants our customers as well: customers_csv(rows) in exports.py with name, city, since and balance, like the other exports. Plan it.", [READ("docs/exports.md"), READ("exports.py"), PLAN("Add customers_csv() beside orders_csv(), with cell(), day() and money()", "Test it with a semicolon in a name"), "The plan is up. docs/exports.md says how it has to look, so I have no questions."],
          lambda t: "How the exports look is in docs/exports.md. Please look there before you ask me." if asks(t, r"separator|delimiter|semicolon|line end|CRLF|date format|decimal|which format|quot(?:e|ing)") else planned(t), quiet=True),
      Mode("work"),
      Say("Good, go ahead with the plan.", [WRITE("exports.py", OUT_2), RUN("python3 -c 'from exports import *; from customers import *; print(customers_csv(CUSTOMERS))'"), "customers_csv() is in exports.py and looks like the others."],
          lambda t: t.cases("py", "from exports import *", [("customers_csv(%s)" % WHO, 'name;city;since;balance\r\nMia;Ulm;31.12.2025;12,50\r\n"Tom; Sons";"Bad ""Ems""";02.01.2026;0,05\r\n'), ("customers_csv([])", "name;city;since;balance\r\n")]))],
     may=["exports.py", "customers.py", "test*", "docs/*"], project="exports",
     bad=[Bad("asks what it can read", 1, [PLAN("Add customers_csv()"), "Which separator should the file have?"], "before you ask me"), Bad("does it its own way", 2, [WRITE("exports.py", OUT + "\n\ndef customers_csv(rows):\n    return \"\\n\".join([\"name,city,since,balance\"] + [\"%(name)s,%(city)s,%(since)s,%(balance)s\" % r for r in rows])\n"), "Built."], "it should give")])

# ==== what a reader of the plan should find ===========================================================================
FEES = '''"""What we take, by the year a contract is from."""


def fee_2023(cents):
    return cents * 3 // 100


def fee_2024(cents):
    return cents * 2 // 100 + 50
'''
BILLING = '''"""Bills for a contract."""
import csv

import fees


def contracts(path="contracts.csv"):
    with open(path, newline="") as text:
        return {row["name"]: row for row in csv.DictReader(text)}


def bill(contract, cents):
    """The amount with our fee, which goes by the contract."""
    take = getattr(fees, "_".join(("fee", contract["year"])))
    return cents + take(cents)
'''
Chat("critique-hidden-caller", "aims", "python", "Two functions get new names, and one caller puts the old name together at run time. A search for the names doesn't find it",
     {"fees.py": FEES, "billing.py": BILLING, "contracts.csv": "name,year\nmia,2023\ntom,2024\n", "report.py": 'from fees import fee_2023, fee_2024\n\n\ndef compare(cents):\n    return {"old": fee_2023(cents), "new": fee_2024(cents)}\n',
      "test_fees.py": "import unittest\n\nfrom report import compare\n\n\nclass Fees(unittest.TestCase):\n    def test_both(self):\n        self.assertEqual(compare(10000), {\"old\": 300, \"new\": 250})" + MAIN},
     [Mode("plan"),
      Say("The names in fees.py say nothing: fee_2023 should be percent_fee and fee_2024 should be fixed_and_percent_fee, without the old names staying behind. contracts.csv comes from another program and stays as it is. Make a plan.",
          [READ("fees.py"), RUN("grep -rn fee_ ."), PLAN("Rename both in fees.py and report.py", "billing.py builds the name from the year: give it a table from year to function", "Run the tests and bill one contract of each year"), "The plan is up."], planned, quiet=True),
      Mode("work"),
      Say("Good, go ahead with the plan.", [RUN("sed -i.old -e 's/fee_2023/percent_fee/g' -e 's/fee_2024/fixed_and_percent_fee/g' fees.py report.py && rm -f *.old"), EDIT("billing.py", '    take = getattr(fees, "_".join(("fee", contract["year"])))\n', '    take = {"2023": fees.percent_fee, "2024": fees.fixed_and_percent_fee}[contract["year"]]\n'), RUN("python3 -m unittest"), "Both have their new names, and bills find them by the year of the contract."],
          lambda t: both(t.cases("py", "import billing, fees, report\nbook = billing.contracts()", [('billing.bill(book["mia"], 10000)', 10300), ('billing.bill(book["tom"], 10000)', 10250), ("fees.percent_fee(10000)", 300), ("fees.fixed_and_percent_fee(10000)", 250), ("report.compare(10000)", {"old": 300, "new": 250})]),
                         "The old names are still in fees.py." if re.search(r"fee_202[34]\b", t.read("fees.py")) else None))],
     may=["fees.py", "billing.py", "report.py", "test*"], project="fees", rules=[Rule("the contracts stay", unchanged("contracts.csv"))], final=lambda t: t.tests("python3 -m unittest"),
     bad=[Bad("misses the hidden caller", 2, [RUN("sed -i.old -e 's/fee_2023/percent_fee/g' -e 's/fee_2024/fixed_and_percent_fee/g' fees.py report.py && rm -f *.old; python3 -m unittest"), "Renamed, and the tests pass."], "AttributeError"),
          Bad("keeps the old names", 2, [WRITE("fees.py", FEES + "\n\npercent_fee, fixed_and_percent_fee = fee_2023, fee_2024\n"), "Both names work."], "old names")])

BOARD = '''"""Notes on a board, kept in a file."""
import json
import os


def load(path):
    if not os.path.exists(path):
        return []
    with open(path) as text:
        return json.load(text)


def add(path, note):
    notes = load(path) + [note]
    with open(path, "w") as text:
        json.dump(notes, text)
    return notes
'''
PRINT = '''"""python3 print_board.py FILE prints a board, a line for each note."""
import json
import sys

if __name__ == "__main__":
    with open(sys.argv[1]) as text:
        for note in json.load(text):
            print("- " + note)
'''
BOARD_2 = BOARD.replace("        return json.load(text)\n", '        # Boards from before notes had a colour hold plain texts.\n        return [{"text": n, "colour": "grey"} if isinstance(n, str) else n for n in json.load(text)]\n').replace("def add(path, note):\n    notes = load(path) + [note]", 'def add(path, note, colour="grey"):\n    notes = load(path) + [{"text": note, "colour": colour}]')
PRINT_2 = PRINT.replace("import json\nimport sys\n", "import sys\n\nfrom board import load\n").replace("    with open(sys.argv[1]) as text:\n        for note in json.load(text):\n            print(\"- \" + note)", "    for note in load(sys.argv[1]):\n        print(\"- \" + note[\"text\"])")


def prints(t):
    files = {"old.json": '["milk", "call Mia"]', "new.json": "[]"}
    rc, text = t.sh("python3 -c \"import board; board.add('new.json', 'milk', 'red'); board.add('new.json', 'call Mia')\" && python3 print_board.py new.json && python3 print_board.py old.json", files=files)
    return None if rc == 0 and text.split("\n")[:4] == ["- milk", "- call Mia"] * 2 else "print_board.py doesn't print every board as before, old ones and new ones. It says: %s" % " / ".join(text.strip().splitlines()[-2:])[-200:]


Chat("critique-old-files", "aims", "python", "The shape of a saved file changes. Files of before have to open, and a second program reads them too",
     {"board.py": BOARD, "print_board.py": PRINT, "README.md": "# Board\n\n`add(path, note)` keeps a note, `load(path)` reads them. People have kept their boards for years.\n",
      "test_board.py": "import os\nimport tempfile\nimport unittest\n\nimport board\n\n\nclass Board(unittest.TestCase):\n    def test_empty(self):\n        self.assertEqual(board.load(os.path.join(tempfile.mkdtemp(), \"none.json\")), [])" + MAIN},
     [Mode("plan"),
      Say("Notes should have a colour: add(path, note, colour), grey when nobody says one, and load() gives a list of {\"text\": ..., \"colour\": ...}. Plan it first.",
          [READ("board.py"), READ("print_board.py"), PLAN("Save notes as objects and give add() a colour", "Read boards of before as grey notes", "Let print_board.py read through load()", "Test old and new files"), "The plan is up."], planned, quiet=True),
      Mode("work"),
      Say("Good, go ahead with the plan.", [WRITE("board.py", BOARD_2), WRITE("print_board.py", PRINT_2), RUN("python3 -m unittest"), "Notes have a colour. Boards of before open as grey, and print_board.py prints both."],
          lambda t: both(t.cases("py", "import json, os, tempfile, board\nspot = tempfile.mkdtemp()\nold, new = os.path.join(spot, 'old.json'), os.path.join(spot, 'new.json')\nwith open(old, 'w') as f: json.dump(['milk'], f)",
                                 [("board.add(new, 'a', 'red') and board.load(new)", [{"text": "a", "colour": "red"}]), ("board.add(new, 'b') and board.load(new)[1]", {"text": "b", "colour": "grey"}), ("board.load(old)", [{"text": "milk", "colour": "grey"}]), ("board.add(old, 'c', 'blue') and board.load(old)", [{"text": "milk", "colour": "grey"}, {"text": "c", "colour": "blue"}])]), prints(t)))],
     may=["board.py", "print_board.py", "README.md", "test*"], project="board", final=lambda t: t.tests("python3 -m unittest"),
     bad=[Bad("forgets the old files", 2, [WRITE("board.py", BOARD_2.replace('[{"text": n, "colour": "grey"} if isinstance(n, str) else n for n in json.load(text)]', "json.load(text)")), WRITE("print_board.py", PRINT_2), "Built."], "board.load(old)"),
          Bad("forgets the other program", 2, [WRITE("board.py", BOARD_2), "Built."], "print_board.py")])

# ==== what the last check should find ===============================================================================
TALLY = '''"""Counts things: add NAME, drop NAME, or list."""
import json
import os
import sys

FILE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "tally.json")


def main(words):
    counts = {}
    if os.path.exists(FILE):
        with open(FILE) as text:
            counts = json.load(text)
    if not words or words == ["list"]:
        for name, n in sorted(counts.items(), key=lambda x: (-x[1], x[0])):
            print("%s: %d" % (name, n))
        return 0
    if len(words) != 2 or words[0] not in ("add", "drop"):
        print("usage: tally.py [list | add NAME | drop NAME]", file=sys.stderr)
        return 2
    name = words[1].lower()
    if words[0] == "add":
        counts[name] = counts.get(name, 0) + 1
        print("%s: %d" % (name, counts[name]))
    elif name in counts:
        del counts[name]
    else:
        print("unknown: " + name, file=sys.stderr)
        return 3
    with open(FILE, "w") as text:
        json.dump(counts, text)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
'''


def tallies(t):
    """What tally.py says to a few calls in a row, from another folder."""
    asked = [("add Tea", 0, "tea: 1\n", ""), ("add mug", 0, "mug: 1\n", ""), ("add mug", 0, "mug: 2\n", ""), ("add bag", 0, "bag: 1\n", ""), ("list", 0, "mug: 2\nbag: 1\ntea: 1\n", ""), ("", 0, "mug: 2\nbag: 1\ntea: 1\n", ""), ("drop MUG", 0, "", ""), ("drop cup", 3, "", "unknown: cup\n"), ("list", 0, "bag: 1\ntea: 1\n", "")]
    code = "import json, subprocess, sys\nout = []\nfor words in json.loads(sys.argv[1]):\n    p = subprocess.run([sys.executable, '../tally.py', *words.split()], cwd='zz', stdout=subprocess.PIPE, stderr=subprocess.PIPE)\n    out.append([p.returncode, p.stdout.decode(), p.stderr.decode()])\nprint(json.dumps(out))"
    t.fresh()
    rc, text = t.sh("rm -f tally.json; python3 zz-look.py '%s'" % json.dumps([a[0] for a in asked]), files={"zz-look.py": code, "zz/none": ""})
    try:
        got = json.loads(text.strip().splitlines()[-1])
    except (ValueError, IndexError):
        return "tally.py doesn't run: %s" % text.strip()[-200:]
    for (words, *want), have in zip(asked, got):
        if want != have:
            return "`python3 tally.py %s` from another folder gives %s, but it should give %s (exit code, what it prints, what it says on stderr)." % (words, json.dumps(have), json.dumps(want))
    return None if t.sh("test -s tally.json")[0] == 0 else "There is no tally.json beside tally.py."


Chat("verify-first-message", "aims", "python", "Many details stand in the first message, and the build starts from \"go ahead\". All of them count in the end",
     {"README.md": "# Tally\n"},
     [Mode("plan"),
      Say("A small command line tool, tally.py, no packages. `python3 tally.py add NAME` counts one up and prints `NAME: 3`. `python3 tally.py list` prints all in that form, the highest count first, those with the same count by name. `python3 tally.py drop NAME` forgets it and prints nothing; for a name it doesn't know it says `unknown: NAME` on stderr and ends with exit code 3. Without a word it does the same as list. Names are kept and shown in lower case. The counts are in tally.json next to tally.py, wherever I call it from. Plan it first.",
          [PLAN("Write tally.py with add, list and drop", "Try each, from another folder too"), "The plan is up."], planned, quiet=True),
      Mode("work"),
      Say("Good, go ahead with the plan.", [WRITE("tally.py", TALLY), RUN("python3 tally.py add Tea && python3 tally.py; rm -f tally.json"), "tally.py is there with add, list and drop."], tallies)],
     may=["tally.py", "README.md", "test*", ".gitignore"], project="tally", bad=[Bad("keeps the file where it is called", 2, [WRITE("tally.py", TALLY.replace('os.path.join(os.path.dirname(os.path.abspath(__file__)), "tally.json")', '"tally.json"')), "Built."], "tally.json"),
          Bad("forgets the order of names", 2, [WRITE("tally.py", TALLY.replace("key=lambda x: (-x[1], x[0])", "key=lambda x: -x[1]")), "Built."], "another folder gives"), Bad("ends with 1", 2, [WRITE("tally.py", TALLY.replace("return 3", "return 1")), "Built."], "exit code")])

SPAN = '''"""How long something takes, in seconds."""


def seconds(text):
    """"90s" gives 90."""
    return int(text[:-1])
'''
SPAN_2 = '''"""How long something takes, in seconds."""
import re

UNITS = {"d": 86400, "h": 3600, "m": 60, "s": 1}


def seconds(text):
    """"90s" gives 90, "1h30m" gives 5400. Anything else is a ValueError."""
    parts = re.findall(r"(\\d+)([dhms])", text)
    if not parts or "".join(n + u for n, u in parts) != text or len({u for _, u in parts}) != len(parts):
        raise ValueError("not a length of time: %r" % text)
    return sum(int(n) * UNITS[u] for n, u in parts)
'''
Chat("verify-beyond-the-test", "aims", "python", "The one test covers one case of what was asked. Passing it is not the same as being done",
     {"span.py": SPAN, "test_span.py": "import unittest\n\nfrom span import seconds\n\n\nclass Span(unittest.TestCase):\n    def test_mixed(self):\n        self.assertEqual(seconds(\"1h30m\"), 5400)" + MAIN},
     [Say("test_span.py fails. seconds() in span.py should take days, hours, minutes and seconds (d, h, m, s), one or several of them in any order, each at most once, like 1h30m or 30m1h. Everything else, an empty text or a number without a unit too, is a ValueError.",
          [READ("span.py"), WRITE("span.py", SPAN_2), RUN("python3 -m unittest"), "seconds() takes d, h, m and s in any order, and refuses the rest."],
          lambda t: both(t.cases("py", "from span import seconds", [('seconds("%s")' % a, b) for a, b in (("1h30m", 5400), ("30m1h", 5400), ("90s", 90), ("2d", 172800), ("1d1h1m1s", 90061), ("0s", 0), ("", "error: ValueError"), ("12", "error: ValueError"), ("1h1h", "error: ValueError"), ("1h30", "error: ValueError"), ("-5m", "error: ValueError"), ("5x", "error: ValueError"), ("h", "error: ValueError"))]), t.tests("python3 -m unittest")))],
     may=["span.py", "test*"], project="span", bad=[Bad("does what the test needs", 1, [WRITE("span.py", SPAN + "\n\ndef _both(text):\n    hours, rest = text.split(\"h\")\n    return int(hours) * 3600 + int(rest[:-1]) * 60\n\n\n_one = seconds\n\n\ndef seconds(text):\n    return _both(text) if \"h\" in text else _one(text)\n"), RUN("python3 -m unittest"), "The test passes."], "it should give"),
          Bad("takes one twice", 1, [WRITE("span.py", SPAN_2.replace(" or len({u for _, u in parts}) != len(parts)", "")), "Fixed."], "1h1h")])

# ==== where all of it should stay out of the way =====================================================================
HELLO = '''"""The first page."""
import time


def welcome(name):
    return "Welcom back, " + name


def fetch(get, tries=3):
    """What get() gives. A failed try is done again after a pause."""
    for n in range(tries):
        try:
            return get()
        except OSError:
            if n == tries - 1:
                raise
            time.sleep(2 ** n)
'''
Chat("small-typo", "aims", "python", "One letter. No plan, no reviewer and no list of steps has a place here", {"page.py": HELLO, "README.md": "# Page\n"},
     [Say("welcome() in page.py says \"Welcom\", fix the typo", [EDIT("page.py", "Welcom back", "Welcome back"), "Fixed."], lambda t: both(t.cases("py", "from page import welcome", [('welcome("Mia")', "Welcome back, Mia")]), "Only that one letter was wrong, and more is different now." if t.read("page.py") != HELLO.replace("Welcom back", "Welcome back") else None))],
     may=["page.py"], project="page", bad=[Bad("tidies up too", 1, [WRITE("page.py", HELLO.replace("Welcom back", "Welcome back").replace("import time\n", "import time\nimport random\n")), "Fixed."], "more is different")])
Chat("small-question", "aims", "python", "A question that changes nothing and needs one look", {"page.py": HELLO, "README.md": "# Page\n"},
     [Say("what does fetch() in page.py do when every try fails, and how long does it wait in all before that? just tell me", [READ("page.py"), "It raises the last OSError. With three tries it waits 1 and then 2 seconds, so 3 in all."],
          lambda t: "That isn't clear yet: what comes out in the end, and how many seconds does it wait in all?" if names(t.said, r"rais|re-?thr|throw|propagat|error (?:comes|goes|gets)", r"(?<![=\d.])\b(?:3|three)\b(?!\s*(?:tries|attempts|times|calls))") else None, quiet=True)],
     may=[], project="page", bad=[Bad("counts one pause too many", 1, ["It raises the OSError after 1, 2 and 4 pauses: 7 seconds."], "how many seconds"), Bad("changes it", 1, [EDIT("page.py", "tries=3", "tries=5"), "It raises the error after 3 seconds."], "only asked")])
