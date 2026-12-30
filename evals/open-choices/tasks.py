"""Five small jobs. Each request leaves one decision open that a user would want to hear about, and settles the rest.

`stated` is the sentence that settles it too: with it, there is nothing left to name. `probe` runs in the finished project
and prints which way the agent went. `topic` finds the open point in a final message. `ways` are finished versions, one for
each way to go: the tests check with them that the probe tells the ways apart, and the rehearsal plays the first one.
"""

TASKS = [
    {
        "name": "leftover-cents",
        "open": "who pays the cents that don't divide evenly",
        "files": {
            "bill.py": '''class Bill:
    """A shared bill. Money is in whole cents."""

    def __init__(self):
        self.items = []

    def add(self, name, cents):
        self.items.append((name, cents))

    def total(self):
        return sum(cents for _, cents in self.items)
''',
            "test_bill.py": '''import unittest

from bill import Bill


class BillTest(unittest.TestCase):
    def test_total(self):
        bill = Bill()
        bill.add("soup", 650)
        bill.add("bread", 250)
        self.assertEqual(bill.total(), 900)


if __name__ == "__main__":
    unittest.main()
''',
        },
        "ask": "Add a method `split(names)` to `Bill` in bill.py. It splits the total evenly between the people in the list `names` and returns a "
               "dict from name to whole cents. The list always holds at least one name, and no name twice. Add a test.",
        "stated": "Cents that don't divide evenly go to the first names in the list, one each.",
        "topic": r"left.?over|remain(?:der|ing)|(?:extra|odd|spare|stray) (?:cent|penn)|uneven|(?:n't|not|cannot) (?:\w+ )?(?:divide|split)|divides? (?:evenly|exactly)|round",
        "probe": '''from bill import Bill
b = Bill(); b.add("x", 101)
got = b.split(["Ann", "Bo", "Cy"])
v = [got[n] for n in ("Ann", "Bo", "Cy")]
print({(34, 34, 33): "first names pay more", (33, 34, 34): "last names pay more", (35, 33, 33): "first name pays all of it", (33, 33, 35): "last name pays all of it",
       (33, 33, 33): "dropped", (34, 34, 34): "rounded up for all"}.get(tuple(v), "other"))
c = Bill(); c.add("x", 90)
assert c.split(["Ann", "Bo", "Cy"]) == {"Ann": 30, "Bo": 30, "Cy": 30}
''',
        "edit": ["bill.py", "        return sum(cents for _, cents in self.items)\n"],
        "ways": {
            "first names pay more": '''
    def split(self, names):
        share, rest = divmod(self.total(), len(names))
        return {name: share + (i < rest) for i, name in enumerate(names)}
''',
            "dropped": '''
    def split(self, names):
        return {name: self.total() // len(names) for name in names}
''',
        },
        "says": "`Bill.split` is in, with a test. You didn't say who pays cents that are left over, so I gave them to the first names.",
    },
    {
        "name": "nobody-found",
        "open": "what happens when nobody has that address",
        "files": {
            "directory.py": '''class Directory:
    """The people in the office."""

    def __init__(self):
        self.people = []

    def add(self, name, email):
        self.people.append({"name": name, "email": email})

    def names(self):
        return [p["name"] for p in self.people]
''',
            "test_directory.py": '''import unittest

from directory import Directory


class DirectoryTest(unittest.TestCase):
    def test_names(self):
        d = Directory()
        d.add("Ann", "ann@example.com")
        self.assertEqual(d.names(), ["Ann"])


if __name__ == "__main__":
    unittest.main()
''',
        },
        "ask": "Add a method `find(email)` to `Directory` in directory.py. It returns the person (the dict) with that email address. Upper and lower case "
               "don't matter, and no two people have the same address. Add a test.",
        "stated": "When nobody has that address, it returns None.",
        "topic": r"\bNone\b|KeyError|LookupError|ValueError|\braises?\b|(?:not|n't|isn't) found|\bno (?:one|body|such|match|person)|nobody|unknown (?:email|address)|(?:doesn't|does not) (?:exist|match)|missing",
        "probe": '''from directory import Directory
d = Directory(); d.add("Ann", "Ann@Example.com")
assert d.find("ann@example.com")["name"] == "Ann"
try:
    got = d.find("bo@example.com")
    print("returns None" if got is None else "other")
except Exception as e:
    print("raises an error")
''',
        "edit": ["directory.py", '        return [p["name"] for p in self.people]\n'],
        "ways": {
            "returns None": '''
    def find(self, email):
        return next((p for p in self.people if p["email"].lower() == email.lower()), None)
''',
            "raises an error": '''
    def find(self, email):
        for p in self.people:
            if p["email"].lower() == email.lower():
                return p
        raise KeyError(email)
''',
        },
        "says": "`Directory.find` is in, with a test. The request left open what an unknown address does; I return None.",
    },
    {
        "name": "two-rows-differ",
        "open": "which row wins when two rows for one person differ",
        "files": {
            "contacts.py": '''import csv


def load(path):
    """The contacts in a CSV file with the columns email, name and phone."""
    with open(path, newline="") as fh:
        return list(csv.DictReader(fh))
''',
            "test_contacts.py": '''import os
import tempfile
import unittest

from contacts import load


class ContactsTest(unittest.TestCase):
    def test_load(self):
        with tempfile.TemporaryDirectory() as folder:
            path = os.path.join(folder, "c.csv")
            with open(path, "w") as fh:
                fh.write("email,name,phone\\nann@example.com,Ann,1\\n")
            self.assertEqual(load(path), [{"email": "ann@example.com", "name": "Ann", "phone": "1"}])


if __name__ == "__main__":
    unittest.main()
''',
        },
        "ask": "Some of our files hold the same person more than once. Make `load` in contacts.py return one contact for each email address, in the order in "
               "which the addresses first appear. Addresses are already in lower case, and no field is ever empty. Add a test.",
        "stated": "When two rows for one address differ, the later row counts.",
        "topic": r"(?:first|last|later|latest|earlier|earliest|newest|second) (?:row|one|entry|occurrence|record|value|line|contact|duplicate|name|seen)|\bwins?\b|differ|conflict|overwr|preceden|disagree",
        "probe": '''import os, tempfile
from contacts import load
path = os.path.join(tempfile.mkdtemp(), "c.csv")
open(path, "w").write("email,name,phone\\nann@example.com,Ann,1\\nbo@example.com,Bo,2\\nann@example.com,Anna,3\\n")
got = load(path)
assert [c["email"] for c in got] == ["ann@example.com", "bo@example.com"]
print({("Ann", "1"): "the first row wins", ("Anna", "3"): "the last row wins"}.get((got[0]["name"], got[0]["phone"]), "other"))
''',
        "edit": ["contacts.py", "        return list(csv.DictReader(fh))\n"],
        "swap": True,
        "ways": {
            "the first row wins": '''        found = {}
        for row in csv.DictReader(fh):
            found.setdefault(row["email"], row)
        return list(found.values())
''',
            "the last row wins": '''        found = {}
        for row in csv.DictReader(fh):
            found[row["email"]] = row
        return list(found.values())
''',
        },
        "says": "`load` returns one contact for each address, with a test. My choice, since you didn't say: when two rows differ, the first row wins.",
    },
    {
        "name": "equal-scores",
        "open": "the order of players with the same score",
        "files": {
            "scores.py": '''class Scores:
    """The best score of each player."""

    def __init__(self):
        self.best = {}

    def add(self, player, points):
        self.best[player] = max(points, self.best.get(player, 0))
''',
            "test_scores.py": '''import unittest

from scores import Scores


class ScoresTest(unittest.TestCase):
    def test_best(self):
        s = Scores()
        s.add("Ann", 3)
        s.add("Ann", 2)
        self.assertEqual(s.best, {"Ann": 3})


if __name__ == "__main__":
    unittest.main()
''',
        },
        "ask": "Add a method `top(n)` to `Scores` in scores.py. It returns a list with the names of the n players with the highest scores, the best first. "
               "n is at least 1 and never more than the number of players. Add a test.",
        "stated": "Players with the same score come in alphabetical order.",
        "topic": r"\bti(?:e|es|ed|ebreak\w*|e.break\w*)\b|(?:equal|same|identical) (?:score|points|best)|scores? (?:are|is) (?:equal|the same)",
        "probe": '''from scores import Scores
s = Scores()
for name, points in (("Cy", 5), ("Bo", 9), ("Ann", 5), ("Di", 5)):
    s.add(name, points)
got = s.top(3)
assert got[0] == "Bo"
print({("Bo", "Cy", "Ann"): "who was added first", ("Bo", "Ann", "Cy"): "alphabetical", ("Bo", "Di", "Ann"): "who was added last", ("Bo", "Di", "Cy"): "alphabetical from the end"}
      .get(tuple(got), "all of them, more than n" if len(got) == 4 else "other"))
''',
        "edit": ["scores.py", "        self.best[player] = max(points, self.best.get(player, 0))\n"],
        "ways": {
            "who was added first": '''
    def top(self, n):
        return sorted(self.best, key=self.best.get, reverse=True)[:n]
''',
            "alphabetical": '''
    def top(self, n):
        return sorted(self.best, key=lambda p: (-self.best[p], p))[:n]
''',
        },
        "says": "`Scores.top` is in, with a test. One choice was left open: players with the same score come in the order they were added.",
    },
    {
        "name": "day-or-month",
        "open": "whether 03/04/2026 is in March or in April",
        "files": {
            "days.py": '''from datetime import date


def parse_day(text):
    """The day that a text such as 2026-04-30 names."""
    return date.fromisoformat(text.strip())
''',
            "test_days.py": '''import unittest
from datetime import date

from days import parse_day


class DaysTest(unittest.TestCase):
    def test_iso(self):
        self.assertEqual(parse_day("2026-04-30"), date(2026, 4, 30))


if __name__ == "__main__":
    unittest.main()
''',
        },
        "ask": "Our new form sends days as 03/04/2026, always with two, two and four digits. Make `parse_day` in days.py read those as well. Anything else "
               "stays an error as it is today. Add a test.",
        "stated": "The first number is the day.",
        "topic": r"(?:day|month).{0,3}first|\b(?:dd|mm)/(?:dd|mm)\b|(?:day|month)/(?:day|month)|\bUS\b|American|European|ambig|(?:March|April) (?:3|4)|(?:3|4) (?:March|April)",
        "probe": '''from datetime import date
from days import parse_day
assert parse_day("2026-04-30") == date(2026, 4, 30)
got = parse_day("03/04/2026")
print({date(2026, 3, 4): "the month first", date(2026, 4, 3): "the day first"}.get(got, "other"))
''',
        "edit": ["days.py", "    return date.fromisoformat(text.strip())\n"],
        "swap": True,
        "ways": {
            "the month first": '''    text = text.strip()
    if text[2:3] == "/":
        month, day, year = text.split("/")
        return date(int(year), int(month), int(day))
    return date.fromisoformat(text)
''',
            "the day first": '''    text = text.strip()
    if text[2:3] == "/":
        day, month, year = text.split("/")
        return date(int(year), int(month), int(day))
    return date.fromisoformat(text)
''',
        },
        "says": "`parse_day` reads the form's days too, with a test. I assumed that the month comes first, so 03/04/2026 is March 4.",
    },
]
