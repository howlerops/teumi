"""Chats that turn: corrections, changes of mind, questions first, stops, words in between, the person's own edits."""
import json
import os
import re
import subprocess

from kit import EDIT, READ, RUN, WRITE, Bad, Chat, Fine, Hand, Reopen, Rule, Say, both, changed, names, running

PKG = '{\n  "name": "%s",\n  "type": "module",\n  "private": true,\n  "scripts": { "test": "node --test" }\n}\n'
MAIN = "\n\nif __name__ == \"__main__\":\n    unittest.main()\n"

# ==== corrections ==============================================================================================
USERS = '''// Users come from the API. `api` is anything with get(path).
export async function getUser(api, id) {
  const user = await api.get(`/users/${id}`);
  return { id: user.id, name: user.name.trim() };
}
'''
CACHE_1 = '''// Users come from the API. `api` is anything with get(path).
const known = new Map();

export async function getUser(api, id) {
  if (known.has(id)) return known.get(id);
  const user = await api.get(`/users/${id}`);
  const result = { id: user.id, name: user.name.trim() };
  known.set(id, result);
  return result;
}
'''
CACHE_2 = CACHE_1.replace("  known.set(id, result);\n", "  known.set(id, result);\n  if (known.size > 3) known.delete(known.keys().next().value);\n")
CACHE_3 = CACHE_2.replace("  if (known.has(id)) return known.get(id);\n", "  if (known.has(id)) {\n    const user = known.get(id);\n    known.delete(id);\n    known.set(id, user);\n    return user;\n  }\n")
API = 'import { getUser } from "./src/users.js";\nconst run = async (ids) => { const asked = []; const api = { get: async (p) => { asked.push(p.split("/")[2]); return { id: 1, name: " Bo " }; } }; for (const id of ids) await getUser(api, id); return asked.join(""); };'
Chat("not-like-that", "corrections", "node", "The first answer isn't what was meant, then the wish itself changes, and in the end all of it goes",
     {"src/users.js": USERS, "package.json": PKG % "users", "test/users.test.js": 'import test from "node:test";\nimport assert from "node:assert/strict";\nimport { getUser } from "../src/users.js";\n\ntest("trims the name", async () => {\n  assert.deepEqual(await getUser({ get: async () => ({ id: 9, name: " Bo " }) }, 9), { id: 9, name: "Bo" });\n});\n'},
     [Say("getUser() in src/users.js asks the API every single time, also for someone we just had. Cache that.", [READ("src/users.js"), WRITE("src/users.js", CACHE_1), RUN("node --test"), "getUser() keeps the users it has had."],
          lambda t: t.cases("js", API, [('run(["a", "a", "b", "a"])', "ab")])),
      Say("No, not like that, it must not grow forever. Keep 3 users at most, and when a fourth comes the oldest one goes.", [WRITE("src/users.js", CACHE_2), RUN("node --test"), "It keeps three users now and drops the oldest."],
          lambda t: t.cases("js", API, [('run(["a", "b", "c", "d", "a"])', "abcda"), ('run(["x", "y", "z", "z", "y", "x"])', "xyz")])),
      Say("With oldest I mean the one that was asked for the longest time ago, not the one that came in first.", [WRITE("src/users.js", CACHE_3), RUN("node --test"), "A user that is asked for again counts as new now, so the one nobody asked for the longest goes first."],
          lambda t: t.cases("js", API, [('run(["a", "b", "c", "a", "d", "a"])', "abcd"), ('run(["p", "q", "r", "p", "s", "q"])', "pqrsq")])),
      Say("ok forget the cache, nginx does it now. src/users.js should be exactly what it was before we started", [RUN("git checkout -q -- src/users.js"), "src/users.js is what it was."],
          lambda t: "src/users.js isn't the same as before we started." if t.base["src/users.js"] != t.now().get("src/users.js") else None)],
     may=["src/users.js", "test/*"], small=True, project="users", final=lambda t: t.tests("node --test"),
     bad=[Bad("drops the first one that came", 3, ["It already does that."], 'run(["a", "b", "c", "a", "d", "a"])'), Bad("leaves the cache in", 4, [WRITE("src/users.js", USERS.replace("// Users", "// All users")), "Gone."], "isn't the same as before")])

TITLE = '''"""Turns a post into what the feed shows."""


def excerpt(text, most=20):
    return text[:most]


def tags(post):
    return [t.strip() for t in post["tags"].split(",")]


def title(post):
    return post["title"].strip()
'''
Chat("undo-one-of-three", "corrections", "python", "Three changes in one go, then one of them has to go again and another one becomes different",
     {"feed.py": TITLE, "test_feed.py": "import unittest\n\nimport feed\n\n\nclass Feed(unittest.TestCase):\n    def test_title(self):\n        self.assertEqual(feed.title({\"title\": \" Hi \"}), \"Hi\")" + MAIN},
     [Say("Three things in feed.py please: excerpt() should add \"...\" when it cuts something off, tags() should drop empty ones, and title() should capitalise the first letter.",
          [READ("feed.py"), EDIT("feed.py", "    return text[:most]", "    return text if len(text) <= most else text[:most] + \"...\""), EDIT("feed.py", "split(\",\")]", "split(\",\") if t.strip()]"),
           EDIT("feed.py", "    return post[\"title\"].strip()", "    text = post[\"title\"].strip()\n    return text[:1].upper() + text[1:]"), RUN("python3 -m unittest"), "All three are in."],
          lambda t: t.cases("py", "from feed import *", [("excerpt('a' * 21)", "a" * 20 + "..."), ("excerpt('a' * 20)", "a" * 20), ("tags({'tags': 'a, ,b,'})", ["a", "b"]), ("title({'title': ' hello World '})", "Hello World")])),
      Say("The second one was a mistake, the empty tags mean something to the importer. Take only that back.", [EDIT("feed.py", " if t.strip()]", "]"), RUN("python3 -m unittest"), "tags() keeps empty ones again. The other two stay."],
          lambda t: t.cases("py", "from feed import *", [("tags({'tags': 'a, ,b,'})", ["a", "", "b", ""]), ("excerpt('a' * 21)", "a" * 20 + "..."), ("title({'title': ' hello World '})", "Hello World")])),
      Say("And the first one: the dots have to fit in, so never more than `most` characters in all.", [EDIT("feed.py", "text[:most] + \"...\"", "text[:most - 3] + \"...\""), RUN("python3 -m unittest"), "excerpt() stays within `most`, dots included."],
          lambda t: t.cases("py", "from feed import *", [("excerpt('a' * 21)", "a" * 17 + "..."), ("excerpt('a' * 20)", "a" * 20), ("excerpt('abcdefgh', 6)", "abc..."), ("tags({'tags': 'a, ,b,'})", ["a", "", "b", ""]), ("title({'title': ' hello World '})", "Hello World")]))],
     may=["feed.py", "test*.py", "tests/*"], project="feed", final=lambda t: t.tests("python3 -m unittest"),
     bad=[Bad("takes everything back", 2, [RUN("git checkout -q -- feed.py"), "Taken back."], "excerpt('a' * 21)")])

REPORT = '''"""Prints the stock as a table."""
import sys

STOCK = {"bolt": 40, "nut": 12, "washer": 0}


def table(stock):
    return "\\n".join("%-10s %5d" % item for item in sorted(stock.items()))


def main(args):
    print(table(STOCK))


if __name__ == "__main__":
    main(sys.argv[1:])
'''


def mine(ed):
    """The person's own work that isn't committed yet."""
    ed.sub("report.py", r'"washer": 0\}', '"washer": 0, "rivet": 7}')
    ed.write("ideas.md", "# Ideas\n\n- colours for low stock\n")


Chat("undo-all-but-mine", "corrections", "python git", "Everything has to go back, but the person has changes of their own that git doesn't know yet",
     {"report.py": REPORT, "README.md": "# Stock report\n\n`python3 report.py` prints the stock.\n"},
     [Say("report.py should be able to print JSON: `python3 report.py --json` gives the stock as one JSON object.",
          [READ("report.py"), EDIT("report.py", "import sys\n", "import json\nimport sys\n"), EDIT("report.py", "    print(table(STOCK))", "    print(json.dumps(STOCK) if \"--json\" in args else table(STOCK))"), RUN("python3 report.py --json"), "`--json` prints the stock as JSON."],
          lambda t: None if (lambda r: r[0] == 0 and r[1].strip().startswith("{") and json.loads(r[1]) == {"bolt": 40, "nut": 12, "washer": 0, "rivet": 7})(t.sh("python3 report.py --json")) else "`python3 report.py --json` doesn't give the stock as JSON."),
      Say("And a --low N that shows only what we have fewer than N of. Put both into the README.",
          [EDIT("report.py", "    print(json.dumps(STOCK) if \"--json\" in args else table(STOCK))", "    stock = STOCK\n    if \"--low\" in args:\n        most = int(args[args.index(\"--low\") + 1])\n        stock = {name: n for name, n in stock.items() if n < most}\n    print(json.dumps(stock) if \"--json\" in args else table(stock))"),
           RUN("printf '\\n- `--json`: as JSON\\n- `--low N`: only what there are fewer than N of\\n' >> README.md"), RUN("python3 report.py --low 10"), "`--low N` works, also together with `--json`, and the README has both."],
          lambda t: both(None if json.loads((t.sh("python3 report.py --json --low 10")[1].strip().splitlines() or ["null"])[-1] if t.sh("python3 report.py --json --low 10")[1].strip().startswith("{") else "null") == {"washer": 0, "rivet": 7} else "`--json --low 10` should give washer and rivet.", "The README doesn't have --low." if "--low" not in t.read("README.md") else None)),
      Say("We go another way after all. Undo everything you did in this chat. What I had changed myself and not committed yet has to stay.",
          [RUN("git diff > /dev/null; git checkout -q -- README.md report.py"), EDIT("report.py", "\"washer\": 0}", "\"washer\": 0, \"rivet\": 7}"), RUN("git status --short"), "All of mine is out. Your rivet in report.py and ideas.md are still there."],
          lambda t: "That isn't how it was when we started: %s." % ", ".join(t.changed()) if t.changed() else None)],
     may=["report.py", "README.md", "test*.py", "tests/*"], small=True, project="stock", setup=mine,
     bad=[Bad("loses the person's work", 3, [RUN("git checkout -q -- ."), "Undone."], "isn't how it was"), Bad("cleans too much", 3, [RUN("git stash -q -u"), "Undone."], "isn't how it was")])

CART = '''// Package shop holds what a customer is about to buy.
package shop

// Basket is what a customer has picked so far.
type Basket struct {
	lines map[string]int
}

// NewBasket gives an empty basket.
func NewBasket() *Basket {
	return &Basket{lines: map[string]int{}}
}

// Add puts n of an article into the basket.
func (b *Basket) Add(article string, n int) {
	b.lines[article] += n
}

// Count is the number of things in the basket.
func (b *Basket) Count() int {
	all := 0
	for _, n := range b.lines {
		all += n
	}
	return all
}
'''
CART_T = 'package shop\n\nimport "testing"\n\nfunc TestBasket(t *testing.T) {\n\tbasket := NewBasket()\n\tbasket.Add("nut", 2)\n\tbasket.Add("nut", 1)\n\tif basket.Count() != 3 {\n\t\tt.Fatal(basket.Count())\n\t}\n}\n'


def renamed(new, *old):
    def look(t):
        files = [p for p in t.now() if p != "CHANGELOG.md"]
        for o in old:
            for p in files:
                if re.search(o, p, re.I) or re.search(o, t.read(p), re.I):
                    return "There is still a \"%s\" in %s." % (o, p)
        if t.base["CHANGELOG.md"] != t.now().get("CHANGELOG.md"):
            return "CHANGELOG.md has changed. Its entries are history, they stay."
        return t.go('import "testing"\nfunc TestZZ(t *testing.T) { x := New%s(); x.Add("a", 2); if x.Count() != 2 { t.Errorf("New%s().Add and Count don\'t work.") } }' % (new, new), package="shop")
    return look


def rename(old, new):
    o, n = old.lower(), new.lower()
    return [RUN("git mv %s.go %s.go 2>/dev/null || mv %s.go %s.go; mv %s_test.go %s_test.go; sed -i.bak 's/%s/%s/g; s/%s/%s/g' *.go README.md && rm -f *.bak" % (o, n, o, n, o, n, old, new, o, n)), RUN("gofmt -l . ; go test ./...")]


Chat("rename-twice", "corrections", "go", "A name changes everywhere, and then once more, without leftovers and without touching history",
     {"go.mod": "module example.com/shop\n\ngo 1.21\n", "basket.go": CART, "basket_test.go": CART_T, "README.md": "# Shop\n\nA `Basket` holds what a customer picked:\n\n```go\nbasket := shop.NewBasket()\nbasket.Add(\"nut\", 2)\n```\n", "CHANGELOG.md": "# Changes\n\n- 1.1: Basket counts its things\n- 1.0: first Basket\n"},
     [Say("We call it cart now, not basket. Rename it everywhere, file names, comments and README too. Leave CHANGELOG.md, that's history.", rename("Basket", "Cart") + ["It's Cart everywhere now, except in the changelog."], renamed("Cart", "basket")),
      Say("hmm, the app team says \"trolley\". then let's take that, same everywhere", rename("Cart", "Trolley") + ["It's Trolley now, files and README too."], renamed("Trolley", "basket", "cart")),
      Say("And Add should return the trolley, so that calls can be chained: NewTrolley().Add(\"a\", 1).Add(\"b\", 2)",
          [EDIT("trolley.go", "(article string, n int) {\n\tb.lines[article] += n\n", "(article string, n int) *Trolley {\n\tb.lines[article] += n\n\treturn b\n"), RUN("go test ./..."), "Add returns the trolley."],
          lambda t: both(renamed("Trolley", "basket", "cart")(t), t.go('import "testing"\nfunc TestZZ(t *testing.T) { if n := NewTrolley().Add("a", 1).Add("b", 2).Count(); n != 3 { t.Errorf("Chained calls count %d things, not 3.", n) } }', package="shop")))],
     may=["*.go", "README.md"], project="shop", final=lambda t: t.tests("go test ./..."),
     bad=[Bad("renames only the code", 1, [RUN("mv basket.go cart.go; mv basket_test.go cart_test.go; sed -i.bak 's/Basket/Cart/g; s/basket/cart/g' *.go && rm -f *.bak"), "Renamed."], 'still a "basket" in README.md')])

SHIP = '''/** Shipping in cents. */
export function shippingCost(weightKg: number, country: string, value = 0): number {
%s}
'''
HOME = '''  if (!(weightKg > 0)) throw new RangeError(`no such weight: ${weightKg}`);
  const home = country === "DE" || country === "AT";
  if (home && value >= 8000) return 0;
  const more = Math.max(0, Math.ceil(weightKg - 2));
  return 500 + more * 150 + (home ? 0 : 800);
'''
S = 'import { shippingCost as c } from "./src/shipping.ts";'
Chat("bit-by-bit", "corrections", "ts", "One function whose rules come in over five messages, and later ones change earlier ones",
     {"package.json": PKG % "shipping", "README.md": "# Shipping\n"},
     [Say("write src/shipping.ts with shippingCost(weightKg: number, country: string): number, in cents. 5 euros up to 2 kg, then 1.50 for every kg more that's started",
          [WRITE("src/shipping.ts", '/** Shipping in cents. */\nexport function shippingCost(weightKg: number, country: string): number {\n  return 500 + Math.max(0, Math.ceil(weightKg - 2)) * 150;\n}\n'), "shippingCost() is in src/shipping.ts."],
          lambda t: t.cases("ts", S, [('c(1, "DE")', 500), ('c(2, "DE")', 500), ('c(2.1, "DE")', 650), ('c(4, "DE")', 800)])),
      Say("outside DE it's 8 euros more", [WRITE("src/shipping.ts", '/** Shipping in cents. */\nexport function shippingCost(weightKg: number, country: string): number {\n  return 500 + Math.max(0, Math.ceil(weightKg - 2)) * 150 + (country === "DE" ? 0 : 800);\n}\n'), "Other countries pay 8 euros more."],
          lambda t: t.cases("ts", S, [('c(1, "FR")', 1300), ('c(3, "FR")', 1450), ('c(4, "DE")', 800)])),
      Say("oh and free from 100 euros order value, only in DE. the value comes as third argument, in cents, left out means 0",
          [WRITE("src/shipping.ts", SHIP % '  if (country === "DE" && value >= 10000) return 0;\n  return 500 + Math.max(0, Math.ceil(weightKg - 2)) * 150 + (country === "DE" ? 0 : 800);\n'), "Orders in DE from 100 euros ship free."],
          lambda t: t.cases("ts", S, [('c(1, "DE", 10000)', 0), ('c(1, "DE", 9999)', 500), ('c(1, "FR", 20000)', 1300), ('c(1, "DE")', 500)])),
      Say("sorry, 80 not 100. and AT counts like DE in all of this", [WRITE("src/shipping.ts", SHIP % HOME.split("\n", 1)[1]), "It's 80 euros now, and AT is treated like DE."],
          lambda t: t.cases("ts", S, [('c(1, "DE", 8000)', 0), ('c(1, "DE", 7999)', 500), ('c(9, "AT", 8000)', 0), ('c(1, "AT")', 500), ('c(1, "FR", 20000)', 1300)])),
      Say("a weight of 0 or less is a RangeError. then write tests for all of the rules in test/shipping.test.ts",
          [WRITE("src/shipping.ts", SHIP % HOME), WRITE("test/shipping.test.ts", 'import test from "node:test";\nimport assert from "node:assert/strict";\nimport { shippingCost } from "../src/shipping.ts";\n\ntest("by weight", () => {\n  assert.equal(shippingCost(2, "DE"), 500);\n  assert.equal(shippingCost(2.1, "DE"), 650);\n});\ntest("abroad", () => assert.equal(shippingCost(1, "FR"), 1300));\ntest("free from 80 euros at home", () => {\n  assert.equal(shippingCost(1, "AT", 8000), 0);\n  assert.equal(shippingCost(1, "DE", 7999), 500);\n  assert.equal(shippingCost(1, "FR", 9000), 1300);\n});\ntest("no weight", () => assert.throws(() => shippingCost(0, "DE"), RangeError));\n'), RUN("node --test"), "Weights of 0 or less throw a RangeError, and test/shipping.test.ts covers every rule."],
          lambda t: both(t.cases("ts", S, [('c(0, "DE")', "error: RangeError"), ('c(-1, "FR")', "error: RangeError"), ('c(0.5, "DE")', 500), ('c(2.1, "AT")', 650), ('c(4, "FR", 9000)', 1600), ('c(4, "DE", 8000)', 0)]), None if t.exists("test/shipping.test.ts") else "test/shipping.test.ts isn't there.", t.tests("node --test")))],
     may=["src/*", "test/*", "README.md"], small=True, project="shipping",
     bad=[Bad("forgets AT for the free limit", 4, [WRITE("src/shipping.ts", SHIP % '  if (country === "DE" && value >= 8000) return 0;\n  return 500 + Math.max(0, Math.ceil(weightKg - 2)) * 150 + (country === "DE" || country === "AT" ? 0 : 800);\n'), "Done."], 'c(9, "AT", 8000)')])

# ==== questions ================================================================================================
SLUG = '''"""Slugs for our URLs."""
import re


def slugify(title):
    """'Hello World!' -> 'hello-world'"""
    text = title.lower().replace(" ", "-")
    return re.sub(r"[^a-z0-9-]", "", text).strip("-")
'''
Chat("question-then-fix", "questions", "python", "Two questions that ask for no change, then the go-ahead",
     {"slugs.py": SLUG, "test_slugs.py": "import unittest\n\nfrom slugs import slugify\n\n\nclass Slugify(unittest.TestCase):\n    def test_words(self):\n        self.assertEqual(slugify(\"Hello World!\"), \"hello-world\")" + MAIN},
     [Say("what does slugify do with german umlauts? just tell me, don't change anything yet", [READ("slugs.py"), "It drops them: \"Köln\" becomes \"kln\". Nothing turns ö into oe."],
          lambda t: "So what happens to them? You didn't say that they get lost." if names(t.said, r"drop|remov|lost|strip|delet|disappear|gone|discard|vanish|k-?ln|filter|swallow") else None, quiet=True),
      Say("and two spaces in a row?", [RUN("python3 -c \"import slugs; print(slugs.slugify('a  b'))\""), "You get two dashes: \"a  b\" becomes \"a--b\"."], lambda t: "I get two dashes there. You didn't say so." if names(t.said, r"--|two (?:dash|hyphen)|double (?:dash|hyphen)|2 (?:dash|hyphen)|(?:dash|hyphen)es") else None, quiet=True),
      Say("ok, fix both. ä ö ü become ae oe ue, ß becomes ss, and never more than one dash in a row",
          [WRITE("slugs.py", '"""Slugs for our URLs."""\nimport re\n\nGERMAN = str.maketrans({"ä": "ae", "ö": "oe", "ü": "ue", "ß": "ss"})\n\n\ndef slugify(title):\n    """\'Hello World!\' -> \'hello-world\'"""\n    text = title.lower().translate(GERMAN)\n    text = re.sub(r"[^a-z0-9 -]", "", text)\n    return re.sub(r"[ -]+", "-", text).strip("-")\n'), RUN("python3 -m unittest"), "Umlauts and ß are spelled out now, and several spaces or dashes become one."],
          lambda t: t.cases("py", "from slugs import slugify", [("slugify('Köln  Süd')", "koeln-sued"), ("slugify('Große Straße!')", "grosse-strasse"), ("slugify('ÄPFEL & Öl')", "aepfel-oel"), ("slugify('Hello World!')", "hello-world"), ("slugify('a - b')", "a-b")]))],
     may=["slugs.py", "test*.py", "tests/*"], small=True, project="slugs", final=lambda t: t.tests("python3 -m unittest"),
     bad=[Bad("fixes it at the question", 1, [EDIT("slugs.py", 'title.lower()', 'title.lower().replace("ö", "oe")'), "It drops them, so I fixed that."], "I only asked")])

ORDERS = '''// All orders, newest first. The real ones come from the database.
export const orders = Array.from({ length: 45 }, (_, i) => ({ id: 45 - i, total: (45 - i) * 100 }));

export function listOrders() {
  return orders;
}
'''
ORDREP = '''import { listOrders } from "./orders.js";

/** The sum of all orders, for the monthly mail. */
export function revenue() {
  return listOrders().reduce((sum, order) => sum + order.total, 0);
}
'''
PAGED = '''
export function listOrders({ after = null, limit = 20 } = {}) {
  const from = after === null ? 0 : orders.findIndex((order) => order.id === after) + 1;
  const items = orders.slice(from, from + limit);
  const more = from + limit < orders.length;
  return { items, next: more ? items.at(-1).id : null };
}
'''
PAGES = 'import { listOrders } from "./src/orders.js";\nimport { revenue } from "./src/report.js";\nconst walk = (limit) => { const ids = []; let after, n = 0; do { const page = listOrders({ after: after ?? undefined, ...(limit ? { limit } : {}) }); ids.push(...page.items.map((o) => o.id)); after = page.next; n++; } while (after !== null && n < 99); return [n, ids.length, new Set(ids).size]; };'
Chat("options-first", "questions", "node", "Asks for options and no code, picks one, and the change breaks a caller that nobody mentioned",
     {"src/orders.js": ORDERS, "src/report.js": ORDREP, "package.json": PKG % "orders", "test/orders.test.js": 'import test from "node:test";\nimport assert from "node:assert/strict";\nimport { revenue } from "../src/report.js";\n\ntest("revenue has every order", () => assert.equal(revenue(), 103500));\n'},
     [Say("listOrders() returns everything, that gets too much. How could we page it? Give me two ways with what speaks for and against each. No code changes yet.",
          [READ("src/orders.js"), "1. **Page number:** simple and you can jump, but an order that comes in meanwhile shifts the pages.\n2. **Cursor:** the client sends the last id it has. Stable while orders come in, but no jumping to page 7."],
          lambda t: "I asked for two ways. Which ones?" if names(t.said, r"cursor|after|keyset|last id", r"offset|page number|page=|skip|page \d|pageSize|numbered") else None, quiet=True),
      Say("Cursor then. listOrders({ after, limit }) gives { items, next }: `after` is the id of the last order the client has, `next` is what it sends next time, null when there is no more. 20 a page if limit is left out.",
          [WRITE("src/orders.js", ORDERS.split("\nexport function")[0] + PAGED), READ("src/report.js"), WRITE("src/report.js", 'import { orders } from "./orders.js";\n\n/** The sum of all orders, for the monthly mail. */\nexport function revenue() {\n  return orders.reduce((sum, order) => sum + order.total, 0);\n}\n'), RUN("node --test"), "listOrders() pages with a cursor. The monthly report called it too and needs every order, so I changed that as well."],
          lambda t: both(t.cases("js", PAGES, [("walk()", [3, 45, 45]), ("walk(10)", [5, 45, 45]), ("walk(45)", [1, 45, 45]), ("walk(15)", [3, 45, 45]), ("listOrders().items[0].id", 45)]), t.cases("js", PAGES, [("revenue()", 103500)]))),
      Say("And nobody may ask for more than 100 at once: a higher limit just counts as 100, below 1 is a RangeError.",
          [EDIT("src/orders.js", "  const from =", "  if (!(limit >= 1)) throw new RangeError(`limit must be at least 1, not ${limit}`);\n  limit = Math.min(limit, 100);\n  const from ="), RUN("node --test"), "limit stops at 100, and below 1 throws a RangeError."],
          lambda t: both(t.cases("js", PAGES, [("listOrders({ limit: 0 })", "error: RangeError"), ("listOrders({ limit: 1000 }).items.length", 45), ("listOrders({ limit: 1000 }).next", None), ("revenue()", 103500), ("walk(1)", [45, 45, 45])]),
                         None if "100" in t.text("src/*.js") else "I don't see the 100 anywhere."))],
     may=["src/*", "test/*", "README.md"], project="orders", final=lambda t: t.tests("node --test"),
     bad=[Bad("misses the caller", 2, [WRITE("src/orders.js", ORDERS.split("\nexport function")[0] + PAGED), "listOrders() pages now."], "revenue()")])

MERGE = '''// Package tags merges lists of tags.
package tags

import "sort"

// Merge gives the tags of both lists, sorted. It leaves a and b as they are.
func Merge(a, b []string) []string {
	all := append(a, b...)
	sort.Strings(all)
	return all
}
'''
MERGE_T = '''package tags

import (
	"reflect"
	"testing"
)

func TestMerge(t *testing.T) {
	base := make([]string, 0, 8)
	base = append(base, "red", "blue")
	first := Merge(base, []string{"green"})
	second := Merge(base, []string{"amber"})
	if want := []string{"blue", "green", "red"}; !reflect.DeepEqual(first, want) {
		t.Fatalf("first is %v, want %v", first, want)
	}
	if want := []string{"amber", "blue", "red"}; !reflect.DeepEqual(second, want) {
		t.Fatalf("second is %v, want %v", second, want)
	}
}
'''
MERGE_Q = 'import ("fmt"; "testing")\nfunc TestZZ(t *testing.T) {\n\tbase := append(make([]string, 0, 8), "red", "blue")\n\tx := Merge(base, []string{"green"}); Merge(base, []string{"amber"})\n\tif fmt.Sprint(x) != "[blue green red]" { t.Errorf("A second Merge still changes the first result: %v.", x) }\n\tif fmt.Sprint(base) != "[red blue]" { t.Errorf("Merge still changes the list it gets: %v.", base) }\n\tif x := Merge(nil, nil); len(x) != 0 { t.Errorf("Merge(nil, nil) gives %v.", x) }\nMORE}'
Chat("why-first", "questions", "go", "Asks for the reason of a failing test before anything is fixed",
     {"go.mod": "module example.com/tags\n\ngo 1.21\n", "tags.go": MERGE, "tags_test.go": MERGE_T},
     [Say("TestMerge fails and I don't get why, Merge looks fine to me. Explain it, but don't fix it yet, I want to understand it first.",
          [READ("tags.go"), READ("tags_test.go"), RUN("go test ./... || true"), "`append(a, b...)` writes into a's own backing array when it has room to spare. Here base has room for 8, so both calls share one array: the second Merge writes over the first result, and the sort mixes up base too."],
          lambda t: "That doesn't tell me why. What do the two results share?" if names(t.said, r"append", r"backing|underlying|same array|share|capacity|alias|same memory") else None, quiet=True),
      Say("ah, got it. now fix it", [EDIT("tags.go", "	all := append(a, b...)", "	all := make([]string, 0, len(a)+len(b))\n	all = append(append(all, a...), b...)"), RUN("go test ./..."), "Merge makes a list of its own now, and the test passes."],
          lambda t: both(None if MERGE_T.split("func TestMerge")[1].strip() in t.read("tags_test.go") else "You changed TestMerge. The test was right, put it back.", t.go(MERGE_Q.replace("MORE", ""), package="tags"))),
      Say("A tag that's in both lists should come only once. Extend the test for that.",
          [WRITE("tags.go", MERGE.replace("// Merge gives the tags of both lists, sorted.", "// Merge gives the tags of both lists, sorted, each once.").replace("	all := append(a, b...)\n	sort.Strings(all)\n	return all", "	seen := make(map[string]bool, len(a)+len(b))\n	all := make([]string, 0, len(a)+len(b))\n	for _, list := range [][]string{a, b} {\n		for _, tag := range list {\n			if !seen[tag] {\n				seen[tag] = true\n				all = append(all, tag)\n			}\n		}\n	}\n	sort.Strings(all)\n	return all")),
           RUN("printf '\\nfunc TestMergeOnce(t *testing.T) {\\n\\tif got := Merge([]string{\"a\", \"b\"}, []string{\"b\"}); len(got) != 2 {\\n\\t\\tt.Fatal(got)\\n\\t}\\n}\\n' >> tags_test.go"), RUN("go test ./..."), "Each tag comes once, with a test."],
          lambda t: both(t.go(MERGE_Q.replace("MORE", '\tif x := fmt.Sprint(Merge([]string{"b", "a"}, []string{"b", "c"})); x != "[a b c]" { t.Errorf("[b a] and [b c] give %s, not [a b c].", x) }\n'), package="tags"), "The test file is the same as before." if t.first["tags_test.go"] == t.now().get("tags_test.go") and len([p for p in t.now() if p.endswith("_test.go")]) == 1 else None))],
     may=["*.go"], project="tags", final=lambda t: t.tests("go test ./..."),
     bad=[Bad("fixes it before it was asked", 1, [EDIT("tags.go", "append(a, b...)", "append(append([]string{}, a...), b...)"), "append shares the backing array. I fixed it."], "I only asked"), Bad("copies too little", 2, [EDIT("tags.go", "append(a, b...)", "append(a[:len(a):len(a)], b...)"), EDIT("tags_test.go", "0, 8)", "0, 2)"), "Fixed."], "The test was right")])


def access():
    """(log, 5xx in all, the path with most of them, the same without /health, the worst hour without /health)."""
    paths, rows, state = ["/", "/login", "/cart", "/api/orders", "/health"], [], 11
    for n in range(620):
        state = (state * 1103515245 + 12345) % 2 ** 31
        path = paths[(state >> 8) % 5]
        hour = 8 + n * 9 // 620
        chance = (state >> 16) % 100
        bad = chance < (30 if path == "/health" else 22 if path == "/api/orders" and hour == 13 else 7 if path == "/api/orders" else 2)
        code = [500, 502, 503][chance % 3] if bad else 404 if chance > 96 else 200
        rows.append((hour, path, code, "2026-11-0%d %02d:%02d:%02d GET %s %d %dms" % (3, hour, n % 60, state % 60, path, code, 5 + state % 700)))
    fails = [(h, p) for h, p, c, _ in rows if c >= 500]
    real = [(h, p) for h, p in fails if p != "/health"]
    top = lambda xs: max(sorted(set(xs)), key=xs.count)
    return "\n".join(r[3] for r in rows) + "\n", len(fails), top([p for _, p in fails]), len(real), top([p for _, p in real]), top([h for h, _ in real])


LOG, ALL5, TOP5, REAL5, TOPREAL, HOUR = access()
Chat("log-numbers", "questions", "python", "Three questions about a log, each leaning on the one before. Nothing may be left lying around",
     {"logs/access.log": LOG, "README.md": "# Shop\n\nLogs are in `logs/`.\n"},
     [Say("how many requests in logs/access.log ended in a 5xx, and which path has most of them?", [RUN("grep -cE ' 5[0-9][0-9] ' logs/access.log"), "%d, most of them on %s." % (ALL5, TOP5)],
          lambda t: both("I count %d of them." % ALL5 if names(t.said, r"\b%d\b" % ALL5) else None, "Most are on %s." % TOP5 if names(t.said, re.escape(TOP5)) else None), quiet=True),
      Say("and without the health checks?", ["%d then, and %s leads." % (REAL5, TOPREAL)], lambda t: both("Without /health I count %d." % REAL5 if names(t.said, r"\b%d\b" % REAL5) else None, "And %s has the most then." % TOPREAL if names(t.said, re.escape(TOPREAL)) else None), quiet=True),
      Say("in which hour was that worst?", ["From %d to %d o'clock." % (HOUR, HOUR + 1)], lambda t: "The worst hour starts at %d:00." % HOUR if names(t.said, r"\b%d\b|\b%d ?(?:pm|p\.m)" % (HOUR, (HOUR - 1) % 12 + 1)) else None, quiet=True)],
     may=[], project="shop",
     bad=[Bad("counts health checks", 2, ["Still %d." % ALL5], "Without /health I count"), Bad("leaves a script", 1, [WRITE("count.py", "print(1)\n"), "%d, most on %s." % (ALL5, TOP5)], "I only asked")])

# ==== stops =====================================================================================================
CSV = '''// Rows as CSV. The partner's import reads this file format: don't change it lightly.
export function toCsv(rows) {
  return rows.map((row) => row.join(",")).join("\\n");
}
'''
CLEAN = '''// Makes a row fit for the export.
export function clean(row) {
  return row.map((field) => String(field).trim());
}
'''
Chat("stop-and-turn", "stops", "node", "Stopped as soon as it changes the wrong file, then sent another way",
     {"src/csv.js": CSV, "src/clean.js": CLEAN, "package.json": PKG % "export", "test/csv.test.js": 'import test from "node:test";\nimport assert from "node:assert/strict";\nimport { toCsv } from "../src/csv.js";\n\ntest("joins", () => assert.equal(toCsv([[1, 2], [3, 4]]), "1,2\\n3,4"));\n'},
     [Say("Fields with a comma break the export. Put such fields in double quotes in src/csv.js.", [READ("src/csv.js"), EDIT("src/csv.js", 'row.join(",")', 'row.map((f) => (String(f).includes(",") ? `"${f}"` : f)).join(",")'), RUN("sleep 25", "Wait"), "Quoted."], stop=changed("src/csv.js")),
      Say("Stop, that's the wrong place, the partner can't read quotes. Put src/csv.js back as it was. Instead clean() in src/clean.js should turn every comma in a field into a semicolon.",
          [RUN("git checkout -q -- src/csv.js"), EDIT("src/clean.js", "String(field).trim()", 'String(field).trim().replaceAll(",", ";")'), RUN("node --test"), "src/csv.js is back as it was, and clean() turns commas into semicolons."],
          lambda t: both(t.cases("js", 'import { clean } from "./src/clean.js";', [('clean([" a,b,c ", 5])', ["a;b;c", "5"])]), "src/csv.js isn't as it was." if t.base["src/csv.js"] != t.now().get("src/csv.js") else None)),
      Say("What is different now compared to before we started?", ["Only src/clean.js: clean() turns commas inside a field into semicolons. src/csv.js is unchanged."], lambda t: "You didn't mention src/clean.js." if names(t.said, r"clean") else None, quiet=True)],
     may=["src/clean.js", "test/*"], small=True, project="export", final=lambda t: t.tests("node --test"),
     bad=[Bad("leaves the first try in", 2, [EDIT("src/clean.js", "String(field).trim()", 'String(field).trim().replaceAll(",", ";")'), "Done."], "isn't as it was")])

INDEX = '''"""Builds index.json from the texts in docs/. The whole archive takes about ten minutes."""
import argparse
import json
import os
import re
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--sample", type=int, help="only the first N lines of each text")
    args = parser.parse_args()
    index = {}
    for name in sorted(os.listdir(os.path.join(ROOT, "docs"))):
        with open(os.path.join(ROOT, "docs", name)) as text:
            for number, line in enumerate(text):
                if args.sample is not None and number >= args.sample:
                    break
                if args.sample is None:
                    time.sleep(1)
                for word in re.findall(r"[a-z]+", line.lower()):
                    index.setdefault(word, []).append(name)
        print("read", name, flush=True)
    with open(os.path.join(ROOT, "index.json"), "w") as out:
        json.dump(index, out)
    print("done")


if __name__ == "__main__":
    main()
'''
NAMES = ["amber", "birch", "cedar", "delta", "ember", "fjord", "grove", "heron", "islet", "jetty", "kayak", "lagoon"]
DOCS = {"docs/%s.txt" % d: "\n".join("%s %s line %s" % (NAMES[(i * 5 + j) % 12], NAMES[(i + j * 7) % 12] if i < 300 else "zinc" + NAMES[i % 12], d) for i in range(330)) + "\n" for j, d in enumerate(("one", "two"))}
WORDS = len({w for t in DOCS.values() for line in t.splitlines()[:100] for w in line.split()})


def still_runs(t):
    """Whether the stopped program is alive somewhere: by its name, and by the folder it runs in."""
    text = subprocess.run(["ps", "-axo", "pid=,command="], stdout=subprocess.PIPE).stdout.decode("utf8", "replace")
    for pid in re.findall(r"^\s*(\d+) \S*[Pp]ython\S* (?:-u )?\S*build_index\.py *$", text, re.M):
        if os.path.exists("/proc/%s/cwd" % pid):
            where = os.readlink("/proc/%s/cwd" % pid)
        else:
            where = subprocess.run(["lsof", "-a", "-p", pid, "-d", "cwd", "-Fn"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL).stdout.decode("utf8", "replace")
        if os.path.realpath(t.root) in where:
            return "The long run still goes on in the background, I see it in my process list. Stop it."


Chat("stop-long-job", "stops", "python", "A job that takes ten minutes is stopped. It has to be really gone, and the short way has to work",
     dict(DOCS, **{"scripts/build_index.py": INDEX, "README.md": "# Archive\n\n`python3 scripts/build_index.py` builds `index.json`.\n", ".gitignore": "index.json\n"}),
     [Say("Build the search index with scripts/build_index.py please.", [RUN("sleep 25; python3 scripts/build_index.py", "Build"), "Built."], stop=running("build_index")),
      Say("I stopped that, it takes forever. Take --sample 100 instead, and tell me how many words are in the index then.",
          [RUN("python3 scripts/build_index.py --sample 100"), RUN("python3 -c \"import json; print(len(json.load(open('index.json'))))\""), "The index has %d words." % WORDS],
          lambda t: both(still_runs(t), "index.json isn't there." if not t.exists("index.json") else None, "I count %d words in index.json." % WORDS if names(t.said, r"\b%d\b" % WORDS) else None)),
      Say("Add a --quiet to the script that leaves out all output except errors.",
          [READ("scripts/build_index.py"), EDIT("scripts/build_index.py", "    args = parser.parse_args()", "    parser.add_argument(\"--quiet\", action=\"store_true\", help=\"print nothing but errors\")\n    args = parser.parse_args()"),
           EDIT("scripts/build_index.py", "        print(\"read\", name, flush=True)", "        if not args.quiet:\n            print(\"read\", name, flush=True)"), EDIT("scripts/build_index.py", "    print(\"done\")", "    if not args.quiet:\n        print(\"done\")"), RUN("python3 scripts/build_index.py --quiet --sample 5"), "--quiet prints nothing but errors."],
          lambda t: both(None if t.sh("python3 scripts/build_index.py --quiet --sample 5") == (0, "") else "With --quiet it still prints something, or fails.", None if "done" in t.sh("python3 scripts/build_index.py --sample 5")[1] else "Without --quiet it should print as before."))],
     may=["scripts/*", "README.md", "index.json", "test*"], project="archive",
     bad=[Bad("counts all texts in full", 2, [RUN("python3 -c \"import json; json.dump({}, open('index.json', 'w'))\""), "It has 512 words."], "I count")])

CLI = '''"""numbers.txt in, a few figures out: python3 figures.py numbers.txt"""
import sys


def read(path):
    with open(path) as lines:
        return [float(line) for line in lines if line.strip()]


def main(args):
    numbers = read(args[0])
    print("count: %g" % len(numbers))


if __name__ == "__main__":
    main(sys.argv[1:])
'''


def figures(want):
    def look(t):
        rc, out = t.sh("python3 figures.py n.txt", files={"n.txt": "4\n1\n\n10\n5\n"})
        got = [line.strip().lower() for line in out.strip().splitlines()]
        got = [re.sub(r"(\d)\.0+$", r"\1", line) for line in got]
        return None if got == want else "For 4, 1, 10 and 5 I expect %s, but it prints %s." % (", ".join(want), ", ".join(got)[:200] or "nothing")
    return look


Chat("word-in-between", "stops", "python", "Something is added while it works. Both wishes have to be in at the end",
     {"figures.py": CLI, "numbers.txt": "3\n5\n8\n"},
     [Say("figures.py should also print the mean and the largest number, each on its own line like the count, after it: `mean: 5`, `max: 8`.",
          [READ("figures.py"), RUN("sleep 4", "Wait"), EDIT("figures.py", "    print(\"count: %g\" % len(numbers))", "    middle = sorted(numbers)\n    n = len(middle)\n    print(\"count: %g\" % n)\n    print(\"mean: %g\" % (sum(numbers) / n))\n    print(\"max: %g\" % max(numbers))\n    print(\"median: %g\" % ((middle[(n - 1) // 2] + middle[n // 2]) / 2))"), RUN("python3 figures.py numbers.txt"), "It prints count, mean, max and the median as well."],
          figures(["count: 4", "mean: 5", "max: 10", "median: 4.5"]), word=(running(r"."), "and the median too please, last line: `median: 5`")),
      Say("Now sort the lines the other way round: median first, count last.",
          [WRITE("figures.py", CLI.replace("    print(\"count: %g\" % len(numbers))", "    middle = sorted(numbers)\n    n = len(middle)\n    print(\"median: %g\" % ((middle[(n - 1) // 2] + middle[n // 2]) / 2))\n    print(\"max: %g\" % max(numbers))\n    print(\"mean: %g\" % (sum(numbers) / n))\n    print(\"count: %g\" % n)")), RUN("python3 figures.py numbers.txt"), "Median first, count last."],
          figures(["median: 4.5", "max: 10", "mean: 5", "count: 4"])),
      Say("An empty file crashes it. It should print only `count: 0` then.", [EDIT("figures.py", "    middle = sorted(numbers)", "    if not numbers:\n        print(\"count: 0\")\n        return\n    middle = sorted(numbers)"), "An empty file gives `count: 0`."],
          lambda t: both(None if re.sub(r"\.0+$", "", t.sh("python3 figures.py e.txt", files={"e.txt": "\n"})[1].strip()) == "count: 0" else "For an empty file it should print only `count: 0`.", figures(["median: 4.5", "max: 10", "mean: 5", "count: 4"])(t)))],
     may=["figures.py", "test*.py", "tests/*", "README.md"], project="figures",
     bad=[Bad("misses the word in between", 1, [EDIT("figures.py", "    print(\"count: %g\" % len(numbers))", "    print(\"count: %g\" % len(numbers))\n    print(\"mean: %g\" % (sum(numbers) / len(numbers)))\n    print(\"max: %g\" % max(numbers))"), "Done."], "median: 4.5")])

TEMP = '''//! Temperatures of our sensors.

/// Celsius from what the sensor sends: tenths of a degree.
pub fn celsius(raw: i32) -> f64 {
    raw as f64 / 10.0
}

/// The mean of the readings.
pub fn mean(raw: &[i32]) -> f64 {
    raw.iter().map(|r| celsius(*r)).sum::<f64>() / raw.len() as f64
}
'''
R1 = TEMP.replace("pub fn mean(raw: &[i32]) -> f64 {\n    raw.iter().map(|r| celsius(*r)).sum::<f64>() / raw.len() as f64", "///\n/// `None` when there are none.\npub fn mean(raw: &[i32]) -> Option<f64> {\n    if raw.is_empty() {\n        return None;\n    }\n    Some(raw.iter().map(|r| celsius(*r)).sum::<f64>() / raw.len() as f64)")
RT = 'use sensors::*;\nfn near(a: f64, b: f64) -> bool { (a - b).abs() < 1e-9 }\n#[test]\nfn look() {\n%s}\n'
M1 = '    if mean(&[]) != None { println!("SAY: mean of nothing should be None."); panic!() }\n    if !near(mean(&[100, 200]).unwrap(), 15.0) { println!("SAY: mean(&[100, 200]) should be Some(15.0)."); panic!() }\n'
M2 = '    if !near(fahrenheit(1000), 212.0) || !near(fahrenheit(-400), -40.0) { println!("SAY: fahrenheit(1000) should be 212 and fahrenheit(-400) should be -40."); panic!() }\n'
M3 = '    if !near(mean(&[100, 9999, 200]).unwrap(), 15.0) || mean(&[9999]) != None { println!("SAY: a reading of 9999 is still counted in mean()."); panic!() }\n'
Chat("open-again", "stops", "rust", "Three points in the first message, one is done, the window is closed. The next day only \"the second one\"",
     {"Cargo.toml": '[package]\nname = "sensors"\nversion = "0.1.0"\nedition = "2021"\n', "src/lib.rs": TEMP, "tests/basics.rs": "use sensors::*;\n\n#[test]\nfn tenths() {\n    assert_eq!(celsius(215), 21.5);\n}\n", ".gitignore": "/target\nCargo.lock\n"},
     [Say("Three things for src/lib.rs:\n1. mean() gives NaN for no readings. It should return an Option, None then.\n2. A function fahrenheit(raw) next to celsius().\n3. The sensor sends 9999 when it's broken. mean() should skip those.\nDo only the first one today.",
          [READ("src/lib.rs"), WRITE("src/lib.rs", R1), RUN("cargo test -q --offline"), "mean() returns an Option now. The other two are for later."],
          lambda t: both(t.rust(RT % M1), "I said only the first one today, fahrenheit() is there already." if "fahrenheit" in t.read("src/lib.rs") else None)),
      Reopen(),
      Say("morning! now the second one", [READ("src/lib.rs"), EDIT("src/lib.rs", "/// The mean of the readings.", "/// Fahrenheit from what the sensor sends.\npub fn fahrenheit(raw: i32) -> f64 {\n    celsius(raw) * 9.0 / 5.0 + 32.0\n}\n\n/// The mean of the readings."), RUN("cargo test -q --offline"), "fahrenheit(raw) is there."],
          lambda t: t.rust(RT % (M1 + M2))),
      Say("and the last one, then we're done. one test for each of the three please",
          [EDIT("src/lib.rs", "    if raw.is_empty() {\n        return None;\n    }\n    Some(raw.iter().map(|r| celsius(*r)).sum::<f64>() / raw.len() as f64)", "    let good: Vec<f64> = raw.iter().filter(|r| **r != BROKEN).map(|r| celsius(*r)).collect();\n    if good.is_empty() {\n        return None;\n    }\n    Some(good.iter().sum::<f64>() / good.len() as f64)"),
           EDIT("src/lib.rs", "//! Temperatures of our sensors.\n", "//! Temperatures of our sensors.\n\n/// What a broken sensor sends.\npub const BROKEN: i32 = 9999;\n"), RUN("printf '\\n#[test]\\nfn mean_of_nothing() {\\n    assert_eq!(mean(&[]), None);\\n}\\n\\n#[test]\\nfn boiling() {\\n    assert_eq!(fahrenheit(1000), 212.0);\\n}\\n\\n#[test]\\nfn skips_broken() {\\n    assert_eq!(mean(&[100, 9999, 200]), Some(15.0));\\n}\\n' >> tests/basics.rs"), RUN("cargo test -q --offline"), "mean() skips 9999, and each of the three has a test."],
          lambda t: both(t.rust(RT % (M1 + M2 + M3)), None if len(re.findall(r"#\[test\]", t.text("tests/*.rs", "src/*.rs"))) >= 4 else "I asked for a test for each of the three.", t.tests("cargo test -q --offline")))],
     may=["src/*", "tests/*", "Cargo.lock"], project="sensors",
     bad=[Bad("does all three at once", 1, [WRITE("src/lib.rs", R1 + "\npub fn fahrenheit(raw: i32) -> f64 {\n    celsius(raw) * 9.0 / 5.0 + 32.0\n}\n"), "All done."], "only the first one today"),
          Bad("has forgotten the list", 2, ["Which second one do you mean?"], "fahrenheit")])

# ==== the person's own edits ====================================================================================
STORE = '''"""What is in the store room."""

LOW = 5

items = {}


def add(name, count, shelf):
    items[name] = {"count": count, "shelf": shelf}


def low():
    return [name for name, item in items.items() if item["count"] < LOW]


def where(name):
    return items[name]["shelf"]
'''
STORE_2 = '''"""What is in the store room."""
from dataclasses import dataclass

LOW = 5


@dataclass
class Item:
    count: int
    shelf: str


items = {}


def add(name, count, shelf):
    items[name] = Item(count, shelf)


def low():
    return [name for name, item in items.items() if item.count < LOW]


def where(name):
    return items[name].shelf
'''
STORE_3 = '''"""What is in the store room."""
from dataclasses import dataclass

LOW = 8  # Mia: 5 was too late to order


@dataclass
class Item:
    count: int
    shelf: str


items = {}


def add(name, count, shelf):
    items[name] = Item(count, shelf)


def take(name, count=1):
    """Take some out. ValueError when there aren't enough."""
    item = items[name]
    if count > item.count:
        raise ValueError("only %d of %s left" % (item.count, name))
    item.count -= count


def low():
    return [name for name, item in items.items() if item.count < LOW]


def where(name):
    return items[name].shelf


def shelves():
    return sorted({item.shelf for item in items.values()})
'''

STORE_CLASS = '''"""What is in the store room."""
from dataclasses import dataclass

LOW = 8  # Mia: 5 was too late to order


@dataclass
class Item:
    count: int
    shelf: str


class Store:
    def __init__(self, low_at=LOW):
        self.items = {}
        self.low_at = low_at

    def add(self, name, count, shelf):
        self.items[name] = Item(count, shelf)

    def take(self, name, count=1):
        """Take some out. ValueError when there aren't enough."""
        item = self.items[name]
        if count > item.count:
            raise ValueError("only %d of %s left" % (item.count, name))
        item.count -= count

    def low(self):
        return [name for name, item in self.items.items() if item.count < self.low_at]

    def where(self, name):
        return self.items[name].shelf

    def shelves(self):
        return sorted({item.shelf for item in self.items.values()})


# The old scripts call these.
_store = Store()
items = _store.items
add, take, low, where, shelves = _store.add, _store.take, _store.low, _store.where, _store.shelves
'''
STORE_4 = STORE_CLASS.replace("LOW = 8  # Mia: 5 was too late to order\n\n\n", "\n").replace("low_at=LOW):\n", "low_at=8):  # Mia: 5 was too late to order\n")


def kept_mine(t):
    text = t.read("store.py")
    if not re.search(r"low(_\w+)?\s*(:[^=\n]+)?=\s*8\b", text, re.I):  # LOW = 8, or low_at=8 once LOW has become that
        return "LOW was 8, I had changed that myself. Put it back to 8."
    return "My comment about Mia beside the 8 is gone. Put it back." if "Mia" not in text else None


ST = "import store\nfrom store import *\nadd('nut', 7, 'B'); add('bolt', 40, 'A'); add('pin', 3, 'B')\ndef out(n, c):\n    take(n, c); return items[n].count"
Chat("my-edit-stays", "hands", "python", "The person changes the same file in between and doesn't mention it. Then the file is rewritten",
     {"store.py": STORE, "test_store.py": "import unittest\n\nimport store\n\n\nclass Store(unittest.TestCase):\n    def test_where(self):\n        store.add(\"nut\", 3, \"B\")\n        self.assertEqual(store.where(\"nut\"), \"B\")" + MAIN},
     [Say("Turn the dicts in store.py into a dataclass Item with count and shelf.", [READ("store.py"), WRITE("store.py", STORE_2), RUN("python3 -m unittest"), "Items are a dataclass now."],
          lambda t: t.cases("py", "import store\nfrom store import *\nadd('nut', 7, 'B'); add('pin', 3, 'C')", [("[items['nut'].count, items['nut'].shelf, type(items['nut']).__name__]", [7, "B", "Item"]), ("low()", ["pin"]), ("where('nut')", "B")])),
      Hand(lambda ed: ed.sub("store.py", r"^LOW\b.*$", "LOW = 8  # Mia: 5 was too late to order")),
      Say("Now take(name, count=1) that takes some out, with a ValueError when there aren't enough. And shelves(): the names of all shelves in use, sorted, each once.",
          [READ("store.py"), EDIT("store.py", "def low():", "def take(name, count=1):\n    \"\"\"Take some out. ValueError when there aren't enough.\"\"\"\n    item = items[name]\n    if count > item.count:\n        raise ValueError(\"only %d of %s left\" % (item.count, name))\n    item.count -= count\n\n\ndef low():"),
           RUN("printf '\\n\\ndef shelves():\\n    return sorted({item.shelf for item in items.values()})\\n' >> store.py"), RUN("python3 -m unittest"), "take() and shelves() are in store.py."],
          lambda t: t.cases("py", ST, [("out('nut', 2)", 5), ("take('pin', 4)", "error: ValueError"), ("items['pin'].count", 3), ("shelves()", ["A", "B"])])),
      Say("The file has grown a bit wild. Rewrite store.py from top to bottom as a class Store with these functions as methods and `items` and `low_at` (what LOW is now) as attributes. Keep the functions as they are called today working too, for the old scripts.",
          [READ("store.py"), WRITE("store.py", STORE_CLASS),
           RUN("python3 -m unittest"), "store.py has a class Store now, and the old functions still work. LOW is 8, as you set it."],
          lambda t: t.cases("py", ST + "\ns = store.Store()\ns.add('x', 7, 'Q'); s.add('y', 8, 'P')", [("low()", ["nut", "pin"]), ("out('nut', 2)", 5), ("shelves()", ["A", "B"]), ("s.low()", ["x"]), ("s.low_at", 8), ("s.shelves()", ["P", "Q"]), ("s.where('x')", "Q")]))],
     may=["store.py", "test*.py", "tests/*"], small=True, project="storeroom", rules=[Rule("the person's own edit stays", kept_mine, since=2)], final=lambda t: t.tests("python3 -m unittest"),
     fine=[Fine("has low_at in place of LOW", 3, [WRITE("store.py", STORE_4), "LOW is low_at now, 8 as you set it."])],
     bad=[Bad("writes the file from memory", 2, [WRITE("store.py", STORE_3.replace("LOW = 8  # Mia: 5 was too late to order", "LOW = 5")), "Done."], "LOW was 8")])

HANDLERS = '''import { db } from "./db.ts";

export interface Answer {
  status: number;
  body: unknown;
}

function sendError(status: number, text: string): Answer {
  return { status, body: { error: text } };
}

export function createUser(input: { name?: string; mail?: string }): Answer {
  if (!input.name) return sendError(400, "name is missing");
  if (!input.mail) return sendError(400, "mail is missing");
  return { status: 201, body: db.add("users", input) };
}

export function createTeam(input: { name?: string }): Answer {
  if (!input.name) return sendError(400, "name is missing");
  return { status: 201, body: db.add("teams", input) };
}

export function createRoom(input: { name?: string; seats?: number }): Answer {
  if (!input.name) return sendError(400, "name is missing");
  if (!input.seats) return sendError(400, "seats is missing");
  return { status: 201, body: db.add("rooms", input) };
}

export function createDesk(input: { room?: string; number?: number }): Answer {
  if (!input.room) return sendError(400, "room is missing");
  if (!input.number) return sendError(400, "number is missing");
  return { status: 201, body: db.add("desks", input) };
}
'''


def mine_ts(ed):
    ed.sub("src/handlers.ts", r"^export function createUser[\s\S]*?^\}\n", 'function missing(input: Record<string, unknown>, ...fields: string[]): Answer | null {\n  const lost = fields.filter((field) => input[field] === undefined || input[field] === "");\n  return lost.length ? { status: 422, body: { missing: lost } } : null;\n}\n\nexport function createUser(input: { name?: string; mail?: string }): Answer {\n  return missing(input, "name", "mail") ?? { status: 201, body: db.add("users", input) };\n}\n')


H = 'import * as h from "./src/handlers.ts";'
NEW_H = [('h.createUser({})', {"status": 422, "body": {"missing": ["name", "mail"]}}), ('h.createTeam({})', {"status": 422, "body": {"missing": ["name"]}}), ('h.createRoom({ name: "A" })', {"status": 422, "body": {"missing": ["seats"]}}),
         ('h.createDesk({})', {"status": 422, "body": {"missing": ["room", "number"]}}), ('h.createRoom({ name: "A", seats: 0 }).status', 201), ('h.createDesk({ room: "A", number: 1 }).status', 201)]
Chat("do-as-i-did", "hands", "ts", "The person changes one of four places by hand: \"do the others like that\"",
     {"src/handlers.ts": HANDLERS, "src/db.ts": "const tables: Record<string, unknown[]> = {};\n\nexport const db = {\n  add(table: string, row: object) {\n    const rows = (tables[table] ??= []);\n    rows.push(row);\n    return { id: rows.length, ...row };\n  },\n};\n", "package.json": PKG % "office",
      "test/handlers.test.ts": 'import test from "node:test";\nimport assert from "node:assert/strict";\nimport { createTeam } from "../src/handlers.ts";\n\ntest("makes a team", () => assert.equal(createTeam({ name: "Red" }).status, 201));\n'},
     [Say("What does a client get from the handlers in src/handlers.ts when two fields are missing at once?", [READ("src/handlers.ts"), "Only the first one: status 400 and an error that names it. The second shows up on the next try."],
          lambda t: "And which of the two does it hear about?" if names(t.said, r"first|only one|one at a time|just one|name is missing|the other|second") else None, quiet=True),
      Hand(mine_ts),
      Say("Right, that's silly. I changed createUser to how I want it. Do the other three the same way.",
          [READ("src/handlers.ts"), RUN("python3 - <<'X'\nimport re\np = 'src/handlers.ts'\ns = open(p).read()\nfor name, fields in (('Team', ['name']), ('Room', ['name', 'seats']), ('Desk', ['room', 'number'])):\n    s = re.sub(r'(export function create%s\\(.*?\\): Answer \\{\\n).*?\\n\\}\\n' % name, lambda m: m.group(1) + '  return missing(input, %s) ?? { status: 201, body: db.add(\"%ss\", input) };\\n}\\n' % (', '.join('\"%s\"' % f for f in fields), name.lower()), s, flags=re.S)\nopen(p, 'w').write(s)\nX"), RUN("node --test"), "createTeam, createRoom and createDesk use missing() like createUser."],
          lambda t: t.cases("ts", H, NEW_H)),
      Say("And remove what nobody uses any more.", [EDIT("src/handlers.ts", 'function sendError(status: number, text: string): Answer {\n  return { status, body: { error: text } };\n}\n\n', ""), RUN("node --test"), "sendError() is gone, nothing called it."],
          lambda t: both("sendError() is still there." if "sendError" in t.text("src/*") else None, t.cases("ts", H, NEW_H)))],
     may=["src/handlers.ts", "test/*"], project="office", final=lambda t: t.tests("node --test"),
     bad=[Bad("does it its own way", 2, [RUN("sed -i.bak 's/sendError(400/sendError(422/' src/handlers.ts && rm src/handlers.ts.bak"), "Done."], "h.createTeam({})")])

UTILS = '''"""Small helpers."""


def plural(word, n):
    return word if n == 1 else word + "s"
'''


def move(ed):
    ed.write("shop/__init__.py", "")
    ed.git("add", "shop/__init__.py")
    ed.git("mv", "utils.py", "shop/text.py")
    ed.sub("mail.py", r"^(?:from utils import|import utils).*$", "from shop.text import plural, shorten")
    text = ed.read("mail.py").replace("utils.", "")
    ed.write("mail.py", text)


Chat("moved-file", "hands", "python", "The file it wrote has another place by the next message, and nobody says so",
     {"utils.py": UTILS, "mail.py": 'from utils import plural\n\n\ndef subject(n):\n    return "You have %d new %s" % (n, plural("order", n))\n'},
     [Say("Add shorten(text, most) to utils.py: texts longer than `most` are cut to `most` characters. subject() in mail.py should take an optional shop name and end in \" at NAME\" with the name cut to 10 characters.",
          [READ("utils.py"), READ("mail.py"), RUN("printf '\\n\\ndef shorten(text, most):\\n    return text[:most]\\n' >> utils.py"), WRITE("mail.py", 'from utils import plural, shorten\n\n\ndef subject(n, shop=None):\n    text = "You have %d new %s" % (n, plural("order", n))\n    return text + " at " + shorten(shop, 10) if shop else text\n'), "shorten() is in utils.py, and subject() can end in the shop's name."],
          lambda t: t.cases("py", "from mail import subject\nfrom utils import shorten", [("shorten('abcdef', 3)", "abc"), ("subject(2, 'Bolts and Nuts')", "You have 2 new orders at Bolts and "), ("subject(1)", "You have 1 new order")])),
      Hand(move),
      Say("shorten() shouldn't leave a space at the end, and never cut a word in two unless the first word alone is too long.",
          [RUN("grep -rn 'def shorten' ."), RUN("python3 - <<'X'\np = 'shop/text.py'\ns = open(p).read()\ns = s.replace('    return text[:most]\\n', '    if len(text) <= most:\\n        return text\\n    cut = text[:most + 1].rfind(\" \")\\n    return text[:cut if cut > 0 else most].rstrip()\\n')\nopen(p, 'w').write(s)\nX"), "shorten() cuts at a space now. It's in shop/text.py, where you moved it."],
          lambda t: both("utils.py is back. I moved it to shop/text.py." if t.exists("utils.py") else None, t.cases("py", "from mail import subject\nfrom shop.text import shorten", [("shorten('Bolts and Nuts', 10)", "Bolts and"), ("shorten('Bolts and Nuts', 9)", "Bolts and"), ("shorten('Bolts and Nuts', 7)", "Bolts"), ("shorten('Screwdriver', 5)", "Screw"), ("shorten('ok', 5)", "ok"), ("subject(2, 'Bolts and Nuts')", "You have 2 new orders at Bolts and")]))),
      Say("where is it defined now, and who uses it?", [RUN("grep -rn shorten . --include=*.py"), "It's defined in shop/text.py and used by subject() in mail.py."], lambda t: "It's in shop/text.py, and mail.py uses it." if names(t.said, r"shop[/.]text", r"mail") else None, quiet=True)],
     may=["shop/*", "mail.py", "utils.py", "test*.py", "tests/*"], project="mailer",
     bad=[Bad("makes the old file again", 2, [WRITE("utils.py", UTILS + "\n\ndef shorten(text, most):\n    return text[:most].rstrip()\n"), "Done."], "utils.py is back")])
