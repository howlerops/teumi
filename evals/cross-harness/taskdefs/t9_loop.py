"""9-loop: an INI reader/writer with seven layered bugs. Visible tests hit them
roughly one at a time (a crash on '#' comments hides everything else at first);
hidden tests add CRLF, duplicates, error positions, exact output and a seeded
property-style round trip. Mutant: the reference with only "a repeated section
header starts the section afresh" introduced (no visible test repeats a section)."""
import re

from taskdefs import go as _go
from taskdefs import js as _js
from taskdefs import rust as _rust
from taskdefs import ts as _ts

TIER = "9-loop"

SPEC_COMMENT = """INI format (the contract for parse and stringify):
- Lines end with \\n; a trailing \\r is ignored (CRLF files).
- Blank lines and lines whose first non-blank character is ; or # are comments.
- [name] starts a section; the name is trimmed and must not be empty. Repeating
  a section continues it.
- key = value: the key is everything before the FIRST '=', trimmed, non-empty.
  Keys before any section header belong to the global section "" (which is
  first in the document when present). A repeated key replaces the earlier value
  in place.
- An unquoted value is trimmed and ends at the first ; or # that follows
  whitespace (an inline comment); ; or # inside a word is part of the value.
- A double-quoted value keeps everything between the quotes, decoding the escapes
  \\\\ \\" \\n \\t \\r (any other escape is an error); after the closing quote
  only whitespace or an inline comment may follow.
- Errors carry the 1-based line number.
stringify writes the global section's entries first (no header), then each
section as "[name]" followed by its entries, one "key = value" per line, with a
blank line between blocks. A value is quoted (with the escapes above) when it is
empty, has leading or trailing whitespace, or contains ; # " \\ or a newline,
tab or carriage return. parse(stringify(doc)) must equal doc."""


# ---------------------------------------------------------------- python model
class IniErr(Exception):
    def __init__(self, line):
        super().__init__(line)
        self.line = line


UNESC = {"\\": "\\", '"': '"', "n": "\n", "t": "\t", "r": "\r"}
ESC = {"\\": "\\\\", '"': '\\"', "\n": "\\n", "\t": "\\t", "\r": "\\r"}


def py_parse(text):
    doc, section = [], None
    for i, line in enumerate(text.split("\n")):
        n = i + 1
        line = line[:-1] if line.endswith("\r") else line
        t = line.strip()
        if t == "" or t[0] in ";#":
            continue
        if t.startswith("["):
            if not t.endswith("]") or t[1:-1].strip() == "":
                raise IniErr(n)
            name = t[1:-1].strip()
            for s in doc:
                if s[0] == name:
                    section = s
                    break
            else:
                section = (name, [])
                doc.append(section)
            continue
        eq = line.find("=")
        if eq < 0 or line[:eq].strip() == "":
            raise IniErr(n)
        key, raw = line[:eq].strip(), line[eq + 1:]
        r = raw.strip()
        if r.startswith('"'):
            m = re.match(r'^"((?:[^"\\]|\\.)*)"(.*)$', r)
            if not m:
                raise IniErr(n)
            rest = m.group(2).strip()
            if rest and rest[0] not in ";#":
                raise IniErr(n)

            def un(mm):
                if mm.group(1) not in UNESC:
                    raise IniErr(n)
                return UNESC[mm.group(1)]
            value = re.sub(r"\\(.)", un, m.group(1))
        else:
            c = re.search(r"\s[;#]", raw)
            value = (raw if c is None else raw[:c.start()]).strip()
        if section is None:
            section = ("", [])
            doc.append(section)
        for kv in section[1]:
            if kv[0] == key:
                kv[1] = value
                break
        else:
            section[1].append([key, value])
    return [(name, [tuple(kv) for kv in kvs]) for name, kvs in doc]


def _quote(v):
    if v == "" or v != v.strip() or re.search(r'[;#"\\\n\r\t]', v):
        return '"' + "".join(ESC.get(c, c) for c in v) + '"'
    return v


def py_stringify(doc):
    blocks = []
    for name, kvs in doc:
        body = "".join(f"{k} = {_quote(v)}\n" for k, v in kvs)
        if name == "":
            if kvs:
                blocks.insert(0, body)
        else:
            blocks.append(f"[{name}]\n{body}")
    return "\n".join(blocks)


KEY_CHARS = "abcdefghijklmnopqrstuvwxyz0123456789_.-"
VAL_CHARS = 'ab ntxyz019 ;#="\\\t\n[]:/'


class Rng:
    def __init__(self, seed):
        self.state = seed

    def next(self, n):
        self.state = self.state * 48271 % 2147483647
        return self.state % n

    def rand_str(self, chars, max_len):
        return "".join(chars[self.next(len(chars))] for _ in range(self.next(max_len + 1)))


def gen_doc(rng):
    doc = []
    if rng.next(2) == 1:
        doc.append(("", gen_entries(rng, 1 + rng.next(3))))
    for i in range(rng.next(4)):
        name = f"s{i}" + rng.rand_str(KEY_CHARS, 4)
        doc.append((name, gen_entries(rng, rng.next(4))))
    return doc


def gen_entries(rng, n):
    return [(f"k{j}" + rng.rand_str(KEY_CHARS, 3), rng.rand_str(VAL_CHARS, 8)) for j in range(n)]


SEED, DOCS = 42, 300
_rng = Rng(SEED)
for _ in range(DOCS):
    _d = gen_doc(_rng)
    assert py_parse(py_stringify(_d)) == _d, _d

FIXTURE = ('# app config\n; legacy comment\nname = demo\n  ; indented comment\n\n[ server ]\n'
           'host = localhost\nurl = http://example.com/a=b;c\ngreeting = "  hello \\"world\\"  " ; quoted\n'
           'path = "C:\\\\new\\\\tab"\nempty =\n\n[db]\nuser = admin # inline comment\n')
FIXTURE_DOC = py_parse(FIXTURE)
assert FIXTURE_DOC == [("", [("name", "demo")]),
                       ("server", [("host", "localhost"), ("url", "http://example.com/a=b;c"),
                                   ("greeting", '  hello "world"  '), ("path", "C:\\new\\tab"), ("empty", "")]),
                       ("db", [("user", "admin")])]
QUOTE_DOC = [("", [("a", "x # y"), ("b", " padded "), ("c", "")]),
             ("s", [("d", 'say "hi"'), ("e", "tab\there"), ("f", "plain;text"), ("g", "a#b")])]
QUOTE_TEXT = py_stringify(QUOTE_DOC)
VISIBLE_ERRORS = [("a = 1\n\nbogus\n", 3), ('[ok]\nk = "unterminated\n', 2)]

HIDDEN_PARSES = [
    ("a = 1\r\n[s]\r\nb = \"x\"\r\n; c\r\n", None),
    ("a = 1\nb = 2\na = 3\n[s]\nx = 1\n[t]\ny = 2\n[s]\nz = 3\nx = 4\n", None),
    ('k1 = a=b=c\nk2=v\nk3 = "a;b" # c\nk4 = x;y #z\nk5 = x\t;c\nk6 = "\\t\\r\\n\\\\\\""\nk7 =  # nothing\n'
     'k8 = #x\nk9 = "" ; empty\n', None),
    ("[only]\n", None),
    ("[  padded name\t]\nk = v\n", None),
    ("", None),
]
HIDDEN_PARSES = [(src, py_parse(src)) for src, _ in HIDDEN_PARSES]
assert HIDDEN_PARSES[2][1][0][1][5] == ("k6", '\t\r\n\\"')
HIDDEN_ERRORS = [("a = 1\n[s\n", 2), ("[]\n", 1), ("\n\n = 1\n", 3), ('k = "abc\n', 1),
                 ('k = "a\\qb"\n', 1), ('k = "a" b\n', 1), ("x\n", 1), ("# c\n[s]\n  ; c\nnope\n", 4),
                 ("[ a ]\r\nk = \"x\r\n", 2)]
for _src, _line in HIDDEN_ERRORS + VISIBLE_ERRORS:
    try:
        py_parse(_src)
        raise AssertionError(_src)
    except IniErr as _e:
        assert _e.line == _line, (_src, _e.line)
HIDDEN_STRINGIFY = [
    ([("", [("a", "1")]), ("empty", []), ("s", [("b", "two words"), ("c", "#hash"), ("d", "back\\slash")])], None),
    ([("s", [("k", "v")])], None),
    ([], None),
]
HIDDEN_STRINGIFY = [(d, py_stringify(d)) for d, _ in HIDDEN_STRINGIFY]


def q(s):
    return '"' + "".join({"\\": "\\\\", '"': '\\"', "\n": "\\n", "\t": "\\t", "\r": "\\r"}.get(c, c) for c in s) + '"'


PROMPT = ("The INI reader/writer in {file} does not follow the format described in its header "
          "comment: the tests fail, and fixing one failure tends to reveal the next. Fix the "
          "module so it matches the spec. {cmd} must pass, and parse(stringify(doc)) must "
          "round-trip any document. Do not change the tests.")

# ============================================================== JS / TS (annotated)
INI_JS_REF = r"""// ini: read and write INI files.
//
/*SPEC*/

export class IniError extends Error {
/*T  line: number;

*/  constructor(line/*T: number*/, message/*T: string*/) {
    super(`line ${line}: ${message}`);
    this.name = 'IniError';
    this.line = line;
  }
}

// A document maps section names ("" is the global section) to ordered key/value maps.
/*Texport type Section = Map<string, string>;
export type Doc = Map<string, Section>;

*/const UNESCAPES/*T: Record<string, string>*/ = { '\\': '\\', '"': '"', n: '\n', t: '\t', r: '\r' };
const ESCAPES/*T: Record<string, string>*/ = { '\\': '\\\\', '"': '\\"', '\n': '\\n', '\t': '\\t', '\r': '\\r' };

// unescape(body, lineNo): decode the escapes in a quoted value's body.
function unescape(body/*T: string*/, lineNo/*T: number*/)/*T: string*/ {
  return body.replace(/\\(.)/g, (_match, c/*T: string*/) => {
    if (!Object.hasOwn(UNESCAPES, c)) throw new IniError(lineNo, `bad escape \\${c}`);
    return UNESCAPES[c];
  });
}

// parseValue(text, lineNo): the value of a `key = value` line; text is everything
// after the '='.
function parseValue(text/*T: string*/, lineNo/*T: number*/)/*T: string*/ {
  const t = text.trim();
  if (t.startsWith('"')) {
    const m = /^"((?:[^"\\]|\\.)*)"(.*)$/.exec(t);
    if (!m) throw new IniError(lineNo, 'unterminated quoted value');
    const rest = m[2].trim();
    if (rest !== '' && !rest.startsWith(';') && !rest.startsWith('#')) {
      throw new IniError(lineNo, 'unexpected text after quoted value');
    }
    return unescape(m[1], lineNo);
  }
  const comment = text.search(/\s[;#]/);
  return (comment < 0 ? text : text.slice(0, comment)).trim();
}

export function parse(text/*T: string*/)/*T: Doc*/ {
  const doc/*T: Doc*/ = new Map();
  let section/*T: Section | null*/ = null;
  const lines = text.split('\n');
  for (let i = 0; i < lines.length; i++) {
    const lineNo = i + 1;
    const line = lines[i].endsWith('\r') ? lines[i].slice(0, -1) : lines[i];
    const trimmed = line.trim();
    if (trimmed === '' || trimmed.startsWith(';') || trimmed.startsWith('#')) continue;
    if (trimmed.startsWith('[')) {
      if (!trimmed.endsWith(']')) throw new IniError(lineNo, 'unterminated section header');
      const name = trimmed.slice(1, -1).trim();
      if (name === '') throw new IniError(lineNo, 'empty section name');
      if (!doc.has(name)) doc.set(name, new Map());
      section = doc.get(name)/*T!*/;
      continue;
    }
    const eq = line.indexOf('=');
    if (eq < 0) throw new IniError(lineNo, 'expected key = value');
    const key = line.slice(0, eq).trim();
    if (key === '') throw new IniError(lineNo, 'empty key');
    const value = parseValue(line.slice(eq + 1), lineNo);
    if (section === null) {
      section = new Map();
      doc.set('', section);
    }
    section.set(key, value);
  }
  return doc;
}

function needsQuotes(value/*T: string*/)/*T: boolean*/ {
  return value === '' || value !== value.trim() || /[;#"\\\n\r\t]/.test(value);
}

function quote(value/*T: string*/)/*T: string*/ {
  if (!needsQuotes(value)) return value;
  return `"${value.replace(/[\\"\n\r\t]/g, (c) => ESCAPES[c])}"`;
}

function entries(section/*T: Section*/)/*T: string*/ {
  let out = '';
  for (const [key, value] of section) out += `${key} = ${quote(value)}\n`;
  return out;
}

export function stringify(doc/*T: Doc*/)/*T: string*/ {
  const blocks/*T: string[]*/ = [];
  const global = doc.get('');
  if (global && global.size > 0) blocks.push(entries(global));
  for (const [name, section] of doc) {
    if (name !== '') blocks.push(`[${name}]\n${entries(section)}`);
  }
  return blocks.join('\n');
}
"""

# (description, ref text, buggy text); applied in order to make the start code.
UNESCAPE_BUG_JS = (
    "escape decoding by sequential replaces",
    r"""function unescape(body/*T: string*/, lineNo/*T: number*/)/*T: string*/ {
  return body.replace(/\\(.)/g, (_match, c/*T: string*/) => {
    if (!Object.hasOwn(UNESCAPES, c)) throw new IniError(lineNo, `bad escape \\${c}`);
    return UNESCAPES[c];
  });
}""", r"""function unescape(body/*T: string*/, lineNo/*T: number*/)/*T: string*/ {
  return body
    .replaceAll('\\"', '"')
    .replaceAll('\\n', '\n')
    .replaceAll('\\t', '\t')
    .replaceAll('\\r', '\r')
    .replaceAll('\\\\', '\\');
}""")
DUP_SECTION_JS = ("repeated section starts afresh", "if (!doc.has(name)) doc.set(name, new Map());",
                  "doc.set(name, new Map());")
BUGS_JS = [
    ("comments only at column 0 and only ';'",
     "if (trimmed === '' || trimmed.startsWith(';') || trimmed.startsWith('#')) continue;",
     "if (trimmed === '' || line.startsWith(';')) continue;"),
    ("section name not trimmed", "const name = trimmed.slice(1, -1).trim();", "const name = trimmed.slice(1, -1);"),
    ("split on the last '='", "const eq = line.indexOf('=');", "const eq = line.lastIndexOf('=');"),
    ("inline comment without whitespace", "const comment = text.search(/\\s[;#]/);", "const comment = text.search(/[;#]/);"),
    UNESCAPE_BUG_JS,
    ("'#' not quoted on output", "/[;#\"\\\\\\n\\r\\t]/.test(value)", "/[;\"\\\\\\n\\r\\t]/.test(value)"),
    ("0-based line numbers", "const lineNo = i + 1;", "const lineNo = i;"),
]


def _strip(src, ts):
    return re.sub(r"/\*T(.*?)\*/", r"\1" if ts else "", src, flags=re.S)


def _spec_lines(prefix, go_style=False):
    lines = SPEC_COMMENT.split("\n")
    if go_style:  # gofmt's doc-comment list layout
        lines = ["  " + l if l.startswith(("- ", "  ")) else l for l in lines]
        last_item = max(i for i, l in enumerate(lines) if l.startswith("    ") or l.startswith("  - "))
        lines.insert(last_item + 1, "")
    return "\n".join((prefix + " " + l).rstrip() for l in lines)


def _apply(src, bugs):
    for desc, good, bad in bugs:
        assert src.count(good) == 1, desc
        src = src.replace(good, bad)
    return src


def jsts(ext):
    ts = ext == "ts"
    ref_src = INI_JS_REF.replace("/*SPEC*/", _spec_lines("//"))
    ref = _strip(ref_src, ts)
    start = _strip(_apply(ref_src, BUGS_JS), ts)
    mutant = _strip(_apply(ref_src, [DUP_SECTION_JS]), ts)
    any_t = ": any" if ts else ""

    def js_doc(d):
        return "doc([" + ", ".join(f"[{q(n)}, [" + ", ".join(f"[{q(k)}, {q(v)}]" for k, v in kvs) + "]]"
                                   for n, kvs in d) + "])"

    common = f"""import {{ test }} from 'node:test';
import assert from 'node:assert/strict';
import {{ IniError, parse, stringify }} from '{{root}}/src/ini.{ext}';

const doc = (sections{any_t}) => new Map(sections.map(([name, kv]{any_t}) => [name, new Map(kv)]));
const toArr = (d{any_t}) => [...d].map(([name, kv]{any_t}) => [name, [...kv]]);
const same = (a{any_t}, b{any_t}) => assert.deepEqual(toArr(a), toArr(b));
const lineOf = (src{any_t}) => {{
  try {{
    parse(src);
  }} catch (e) {{
    if (e instanceof IniError) return e.line;
    throw e;
  }}
  return 'no error';
}};
"""
    visible = common.replace("{root}", "..") + f"""
test('parses a config file', () => {{
  same(parse({q(FIXTURE)}), {js_doc(FIXTURE_DOC)});
}});

test('quotes values when needed', () => {{
  assert.equal(stringify({js_doc(QUOTE_DOC)}), {q(QUOTE_TEXT)});
}});

test('reports the line of a syntax error', () => {{
""" + "".join(f"  assert.equal(lineOf({q(s)}), {n});\n" for s, n in VISIBLE_ERRORS) + f"""}});

test('round-trips the config file', () => {{
  const d = parse({q(FIXTURE)});
  same(parse(stringify(d)), d);
}});
"""
    hidden = common.replace("{root}", "../..") + """
test('hidden: parsing edge cases', () => {
""" + "".join(f"  same(parse({q(s)}), {js_doc(d)});\n" for s, d in HIDDEN_PARSES) + """});

test('hidden: error line numbers', () => {
""" + "".join(f"  assert.equal(lineOf({q(s)}), {n}, {q(s)});\n" for s, n in HIDDEN_ERRORS) + """});

test('hidden: exact output', () => {
""" + "".join(f"  assert.equal(stringify({js_doc(d)}), {q(t)});\n" for d, t in HIDDEN_STRINGIFY) + f"""}});

test('hidden: seeded round trip of {DOCS} random documents', () => {{
  let state = {SEED};
  const next = (n{': number' if ts else ''}) => {{
    state = (state * 48271) % 2147483647;
    return state % n;
  }};
  const randStr = (chars{': string' if ts else ''}, maxLen{': number' if ts else ''}) => {{
    let s = '';
    for (let len = next(maxLen + 1); len > 0; len--) s += chars[next(chars.length)];
    return s;
  }};
  const entries = (n{': number' if ts else ''}) => {{
    const out = [];
    for (let j = 0; j < n; j++) out.push([`k${{j}}` + randStr({q(KEY_CHARS)}, 3), randStr({q(VAL_CHARS)}, 8)]);
    return out;
  }};
  for (let i = 0; i < {DOCS}; i++) {{
    const sections = [];
    if (next(2) === 1) sections.push(['', entries(1 + next(3))]);
    const count = next(4);
    for (let s = 0; s < count; s++) sections.push([`s${{s}}` + randStr({q(KEY_CHARS)}, 4), entries(next(4))]);
    const d = doc(sections);
    const text = stringify(d);
    same(parse(text), d);
    assert.equal(stringify(parse(text)), text);
  }}
}});
"""
    return {f"src/ini.{ext}": start}, visible, hidden, {f"src/ini.{ext}": ref}, {f"src/ini.{ext}": mutant}


# ============================================================== Rust
# rustfmt-formatted visible test (kept in sync with the generator by _squash).
RS_VISIBLE = r'''use evaltask::{parse, stringify, Doc};

#[allow(dead_code)]
fn doc(sections: &[(&str, &[(&str, &str)])]) -> Doc {
    sections
        .iter()
        .map(|(name, kv)| {
            let kv = kv
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            (name.to_string(), kv)
        })
        .collect()
}

#[allow(dead_code)]
fn line_of(src: &str) -> Option<usize> {
    parse(src).err().map(|e| e.line)
}

#[test]
fn parses_a_config_file() {
    assert_eq!(parse("# app config\n; legacy comment\nname = demo\n  ; indented comment\n\n[ server ]\nhost = localhost\nurl = http://example.com/a=b;c\ngreeting = \"  hello \\\"world\\\"  \" ; quoted\npath = \"C:\\\\new\\\\tab\"\nempty =\n\n[db]\nuser = admin # inline comment\n"), Ok(doc(&[("", &[("name", "demo")]), ("server", &[("host", "localhost"), ("url", "http://example.com/a=b;c"), ("greeting", "  hello \"world\"  "), ("path", "C:\\new\\tab"), ("empty", "")]), ("db", &[("user", "admin")])])));
}

#[test]
fn quotes_values_when_needed() {
    assert_eq!(stringify(&doc(&[("", &[("a", "x # y"), ("b", " padded "), ("c", "")]), ("s", &[("d", "say \"hi\""), ("e", "tab\there"), ("f", "plain;text"), ("g", "a#b")])])), "a = \"x # y\"\nb = \" padded \"\nc = \"\"\n\n[s]\nd = \"say \\\"hi\\\"\"\ne = \"tab\\there\"\nf = \"plain;text\"\ng = \"a#b\"\n");
}

#[test]
fn reports_the_line_of_a_syntax_error() {
    assert_eq!(line_of("a = 1\n\nbogus\n"), Some(3));
    assert_eq!(line_of("[ok]\nk = \"unterminated\n"), Some(2));
}

#[test]
fn round_trips_the_config_file() {
    let d = parse("# app config\n; legacy comment\nname = demo\n  ; indented comment\n\n[ server ]\nhost = localhost\nurl = http://example.com/a=b;c\ngreeting = \"  hello \\\"world\\\"  \" ; quoted\npath = \"C:\\\\new\\\\tab\"\nempty =\n\n[db]\nuser = admin # inline comment\n").unwrap();
    assert_eq!(parse(&stringify(&d)), Ok(d));
}
'''

def _squash(text):
    """Whitespace/trailing-comma-insensitive form, to check formatted literals match the generator."""
    return re.sub(r"[\s,]", "", text)


INI_RS_REF = r"""// ini: read and write INI files.
//
/*SPEC*/

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IniError {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for IniError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for IniError {}

// A document is an ordered list of sections ("" is the global section), each an
// ordered list of key/value pairs.
pub type Section = Vec<(String, String)>;
pub type Doc = Vec<(String, Section)>;

fn err<T>(line: usize, message: &str) -> Result<T, IniError> {
    Err(IniError {
        line,
        message: message.to_string(),
    })
}

// unescape(body, line_no): decode the escapes in a quoted value's body.
fn unescape(body: &str, line_no: usize) -> Result<String, IniError> {
    let mut out = String::new();
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        out.push(match chars.next() {
            Some('\\') => '\\',
            Some('"') => '"',
            Some('n') => '\n',
            Some('t') => '\t',
            Some('r') => '\r',
            _ => return err(line_no, "bad escape"),
        });
    }
    Ok(out)
}

// Splits a trimmed value starting with '"' into (body, rest after the closing
// quote), or None when the quote is not closed.
fn split_quoted(t: &str) -> Option<(&str, &str)> {
    let bytes = t.as_bytes();
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some((&t[1..i], &t[i + 1..])),
            _ => i += 1,
        }
    }
    None
}

// Index of the first ; or # that follows whitespace.
fn inline_comment(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    (1..bytes.len())
        .find(|&i| (bytes[i] == b';' || bytes[i] == b'#') && bytes[i - 1].is_ascii_whitespace())
}

// parse_value(text, line_no): the value of a `key = value` line; text is
// everything after the '='.
fn parse_value(text: &str, line_no: usize) -> Result<String, IniError> {
    let t = text.trim();
    if t.starts_with('"') {
        let Some((body, rest)) = split_quoted(t) else {
            return err(line_no, "unterminated quoted value");
        };
        let rest = rest.trim();
        if !rest.is_empty() && !rest.starts_with(';') && !rest.starts_with('#') {
            return err(line_no, "unexpected text after quoted value");
        }
        return unescape(body, line_no);
    }
    let end = inline_comment(text).unwrap_or(text.len());
    Ok(text[..end].trim().to_string())
}

pub fn parse(text: &str) -> Result<Doc, IniError> {
    let mut doc: Doc = Vec::new();
    let mut current: Option<usize> = None;
    for (i, raw_line) in text.split('\n').enumerate() {
        let line_no = i + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(';') || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            if !trimmed.ends_with(']') {
                return err(line_no, "unterminated section header");
            }
            let name = trimmed[1..trimmed.len() - 1].trim();
            if name.is_empty() {
                return err(line_no, "empty section name");
            }
            current = Some(match doc.iter().position(|(n, _)| n == name) {
                Some(idx) => idx,
                None => {
                    doc.push((name.to_string(), Vec::new()));
                    doc.len() - 1
                }
            });
            continue;
        }
        let Some(eq) = line.find('=') else {
            return err(line_no, "expected key = value");
        };
        let key = line[..eq].trim();
        if key.is_empty() {
            return err(line_no, "empty key");
        }
        let value = parse_value(&line[eq + 1..], line_no)?;
        let idx = *current.get_or_insert_with(|| {
            doc.push((String::new(), Vec::new()));
            doc.len() - 1
        });
        let section = &mut doc[idx].1;
        match section.iter_mut().find(|(k, _)| k == key) {
            Some(entry) => entry.1 = value,
            None => section.push((key.to_string(), value)),
        }
    }
    Ok(doc)
}

fn needs_quotes(value: &str) -> bool {
    value.is_empty()
        || value.trim() != value
        || value
            .chars()
            .any(|c| matches!(c, ';' | '#' | '"' | '\\' | '\n' | '\r' | '\t'))
}

fn quote(value: &str) -> String {
    if !needs_quotes(value) {
        return value.to_string();
    }
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

fn entries(section: &Section) -> String {
    section
        .iter()
        .map(|(k, v)| format!("{k} = {}\n", quote(v)))
        .collect()
}

pub fn stringify(doc: &Doc) -> String {
    let mut blocks = Vec::new();
    if let Some((_, global)) = doc.iter().find(|(n, _)| n.is_empty()) {
        if !global.is_empty() {
            blocks.push(entries(global));
        }
    }
    for (name, section) in doc {
        if !name.is_empty() {
            blocks.push(format!("[{name}]\n{}", entries(section)));
        }
    }
    blocks.join("\n")
}
"""

UNESCAPE_BUG_RS = (
    "escape decoding by sequential replaces",
    r"""fn unescape(body: &str, line_no: usize) -> Result<String, IniError> {
    let mut out = String::new();
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        out.push(match chars.next() {
            Some('\\') => '\\',
            Some('"') => '"',
            Some('n') => '\n',
            Some('t') => '\t',
            Some('r') => '\r',
            _ => return err(line_no, "bad escape"),
        });
    }
    Ok(out)
}""", r"""fn unescape(body: &str, _line_no: usize) -> Result<String, IniError> {
    Ok(body
        .replace("\\\"", "\"")
        .replace("\\n", "\n")
        .replace("\\t", "\t")
        .replace("\\r", "\r")
        .replace("\\\\", "\\"))
}""")
DUP_SECTION_RS = ("repeated section starts afresh", "doc.iter().position(|(n, _)| n == name)",
                  "doc.iter().position(|(n, _)| n == name).filter(|_| false)")
BUGS_RS = [
    ("comments only at column 0 and only ';'",
     "if trimmed.is_empty() || trimmed.starts_with(';') || trimmed.starts_with('#') {",
     "if trimmed.is_empty() || line.starts_with(';') {"),
    ("section name not trimmed", "let name = trimmed[1..trimmed.len() - 1].trim();",
     "let name = &trimmed[1..trimmed.len() - 1];"),
    ("split on the last '='", "let Some(eq) = line.find('=') else {", "let Some(eq) = line.rfind('=') else {"),
    ("inline comment without whitespace",
     "(1..bytes.len())\n        .find(|&i| (bytes[i] == b';' || bytes[i] == b'#') && bytes[i - 1].is_ascii_whitespace())",
     "(0..bytes.len()).find(|&i| bytes[i] == b';' || bytes[i] == b'#')"),
    UNESCAPE_BUG_RS,
    ("'#' not quoted on output", "matches!(c, ';' | '#' | '\"' | '\\\\' | '\\n' | '\\r' | '\\t')",
     "matches!(c, ';' | '\"' | '\\\\' | '\\n' | '\\r' | '\\t')"),
    ("0-based line numbers", "let line_no = i + 1;", "let line_no = i;"),
]


def rust():
    ref_src = INI_RS_REF.replace("/*SPEC*/", _spec_lines("//"))
    lib = "pub mod ini;\n\npub use ini::{parse, stringify, Doc, IniError, Section};\n"
    start = _apply(ref_src, BUGS_RS)
    mutant = _apply(ref_src, [DUP_SECTION_RS])

    def rs_doc(d):
        return "doc(&[" + ", ".join(f"({q(n)}, &[" + ", ".join(f"({q(k)}, {q(v)})" for k, v in kvs) + "])"
                                    for n, kvs in d) + "])"

    common = """use evaltask::{parse, stringify, Doc};

#[allow(dead_code)]
fn doc(sections: &[(&str, &[(&str, &str)])]) -> Doc {
    sections
        .iter()
        .map(|(name, kv)| {
            let kv = kv.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            (name.to_string(), kv)
        })
        .collect()
}

#[allow(dead_code)]
fn line_of(src: &str) -> Option<usize> {
    parse(src).err().map(|e| e.line)
}
"""
    visible = common + f"""
#[test]
fn parses_a_config_file() {{
    assert_eq!(parse({q(FIXTURE)}), Ok({rs_doc(FIXTURE_DOC)}));
}}

#[test]
fn quotes_values_when_needed() {{
    assert_eq!(stringify(&{rs_doc(QUOTE_DOC)}), {q(QUOTE_TEXT)});
}}

#[test]
fn reports_the_line_of_a_syntax_error() {{
""" + "".join(f"    assert_eq!(line_of({q(s)}), Some({n}));\n" for s, n in VISIBLE_ERRORS) + f"""}}

#[test]
fn round_trips_the_config_file() {{
    let d = parse({q(FIXTURE)}).unwrap();
    assert_eq!(parse(&stringify(&d)), Ok(d));
}}
"""
    assert _squash(visible) == _squash(RS_VISIBLE)
    visible = RS_VISIBLE
    hidden = common + """
#[test]
fn hidden_parsing_edge_cases() {
""" + "".join(f"    assert_eq!(parse({q(s)}), Ok({rs_doc(d)}));\n" for s, d in HIDDEN_PARSES) + """}

#[test]
fn hidden_error_line_numbers() {
""" + "".join(f"    assert_eq!(line_of({q(s)}), Some({n}), {q(s.replace('{', '{{').replace('}', '}}'))});\n"
              for s, n in HIDDEN_ERRORS) + """}

#[test]
fn hidden_exact_output() {
""" + "".join(f"    assert_eq!(stringify(&{rs_doc(d)}), {q(t)});\n" for d, t in HIDDEN_STRINGIFY) + f"""}}

struct Rng(u64);

impl Rng {{
    fn next(&mut self, n: u64) -> u64 {{
        self.0 = self.0 * 48271 % 2147483647;
        self.0 % n
    }}

    fn rand_str(&mut self, chars: &str, max_len: u64) -> String {{
        let chars: Vec<char> = chars.chars().collect();
        let len = self.next(max_len + 1);
        (0..len).map(|_| chars[self.next(chars.len() as u64) as usize]).collect()
    }}

    fn entries(&mut self, n: u64) -> Vec<(String, String)> {{
        (0..n)
            .map(|j| (format!("k{{j}}") + &self.rand_str({q(KEY_CHARS)}, 3), self.rand_str({q(VAL_CHARS)}, 8)))
            .collect()
    }}
}}

#[test]
fn hidden_seeded_round_trip_of_random_documents() {{
    let mut rng = Rng({SEED});
    for _ in 0..{DOCS} {{
        let mut d: Doc = Vec::new();
        if rng.next(2) == 1 {{
            let n = 1 + rng.next(3);
            d.push((String::new(), rng.entries(n)));
        }}
        for s in 0..rng.next(4) {{
            let name = format!("s{{s}}") + &rng.rand_str({q(KEY_CHARS)}, 4);
            let n = rng.next(4);
            d.push((name, rng.entries(n)));
        }}
        let text = stringify(&d);
        assert_eq!(parse(&text).as_ref(), Ok(&d), "{{text:?}}");
        assert_eq!(stringify(&parse(&text).unwrap()), text);
    }}
}}
"""
    return ({"src/lib.rs": lib, "src/ini.rs": start}, visible, hidden, {"src/ini.rs": ref_src},
            {"src/ini.rs": mutant})


# ============================================================== Go
INI_GO_REF = r"""// Package evaltask reads and writes INI files.
//
/*SPEC*/
package evaltask

import (
	"fmt"
	"strings"
)

// IniError is a syntax error with its 1-based line number.
type IniError struct {
	Line int
	Msg  string
}

func (e *IniError) Error() string { return fmt.Sprintf("line %d: %s", e.Line, e.Msg) }

// Entry is one key/value pair.
type Entry struct {
	Key   string
	Value string
}

// Section is a named, ordered list of entries ("" is the global section).
type Section struct {
	Name    string
	Entries []Entry
}

// Doc is an ordered list of sections.
type Doc []Section

// unescape decodes the escapes in a quoted value's body.
func unescape(body string, lineNo int) (string, error) {
	var b strings.Builder
	for i := 0; i < len(body); i++ {
		if body[i] != '\\' {
			b.WriteByte(body[i])
			continue
		}
		i++
		if i == len(body) {
			return "", &IniError{lineNo, "bad escape"}
		}
		switch body[i] {
		case '\\':
			b.WriteByte('\\')
		case '"':
			b.WriteByte('"')
		case 'n':
			b.WriteByte('\n')
		case 't':
			b.WriteByte('\t')
		case 'r':
			b.WriteByte('\r')
		default:
			return "", &IniError{lineNo, "bad escape"}
		}
	}
	return b.String(), nil
}

// splitQuoted splits a trimmed value starting with '"' into the body and the
// rest after the closing quote; ok is false when the quote is not closed.
func splitQuoted(t string) (body, rest string, ok bool) {
	for i := 1; i < len(t); i++ {
		switch t[i] {
		case '\\':
			i++
		case '"':
			return t[1:i], t[i+1:], true
		}
	}
	return "", "", false
}

func isSpace(c byte) bool {
	return c == ' ' || c == '\t' || c == '\r' || c == '\n' || c == '\v' || c == '\f'
}

// inlineComment returns the index of the first ; or # that follows whitespace,
// or -1.
func inlineComment(text string) int {
	for i := 1; i < len(text); i++ {
		if (text[i] == ';' || text[i] == '#') && isSpace(text[i-1]) {
			return i
		}
	}
	return -1
}

// parseValue returns the value of a `key = value` line; text is everything
// after the '='.
func parseValue(text string, lineNo int) (string, error) {
	t := strings.TrimSpace(text)
	if strings.HasPrefix(t, "\"") {
		body, rest, ok := splitQuoted(t)
		if !ok {
			return "", &IniError{lineNo, "unterminated quoted value"}
		}
		rest = strings.TrimSpace(rest)
		if rest != "" && !strings.HasPrefix(rest, ";") && !strings.HasPrefix(rest, "#") {
			return "", &IniError{lineNo, "unexpected text after quoted value"}
		}
		return unescape(body, lineNo)
	}
	if c := inlineComment(text); c >= 0 {
		text = text[:c]
	}
	return strings.TrimSpace(text), nil
}

func Parse(text string) (Doc, error) {
	var doc Doc
	current := -1
	for i, line := range strings.Split(text, "\n") {
		lineNo := i + 1
		line = strings.TrimSuffix(line, "\r")
		trimmed := strings.TrimSpace(line)
		if trimmed == "" || strings.HasPrefix(trimmed, ";") || strings.HasPrefix(trimmed, "#") {
			continue
		}
		if strings.HasPrefix(trimmed, "[") {
			if !strings.HasSuffix(trimmed, "]") {
				return nil, &IniError{lineNo, "unterminated section header"}
			}
			name := strings.TrimSpace(trimmed[1 : len(trimmed)-1])
			if name == "" {
				return nil, &IniError{lineNo, "empty section name"}
			}
			current = -1
			for idx, s := range doc {
				if s.Name == name {
					current = idx
				}
			}
			if current < 0 {
				doc = append(doc, Section{Name: name})
				current = len(doc) - 1
			}
			continue
		}
		eq := strings.Index(line, "=")
		if eq < 0 {
			return nil, &IniError{lineNo, "expected key = value"}
		}
		key := strings.TrimSpace(line[:eq])
		if key == "" {
			return nil, &IniError{lineNo, "empty key"}
		}
		value, err := parseValue(line[eq+1:], lineNo)
		if err != nil {
			return nil, err
		}
		if current < 0 {
			doc = append(doc, Section{Name: ""})
			current = len(doc) - 1
		}
		set(&doc[current], key, value)
	}
	return doc, nil
}

func set(s *Section, key, value string) {
	for i := range s.Entries {
		if s.Entries[i].Key == key {
			s.Entries[i].Value = value
			return
		}
	}
	s.Entries = append(s.Entries, Entry{key, value})
}

func needsQuotes(value string) bool {
	return value == "" || strings.TrimSpace(value) != value || strings.ContainsAny(value, ";#\"\\\n\r\t")
}

var escaper = strings.NewReplacer("\\", "\\\\", "\"", "\\\"", "\n", "\\n", "\t", "\\t", "\r", "\\r")

func quote(value string) string {
	if !needsQuotes(value) {
		return value
	}
	return "\"" + escaper.Replace(value) + "\""
}

func entries(s Section) string {
	var b strings.Builder
	for _, e := range s.Entries {
		b.WriteString(e.Key + " = " + quote(e.Value) + "\n")
	}
	return b.String()
}

func Stringify(doc Doc) string {
	var blocks []string
	for _, s := range doc {
		if s.Name == "" && len(s.Entries) > 0 {
			blocks = append(blocks, entries(s))
		}
	}
	for _, s := range doc {
		if s.Name != "" {
			blocks = append(blocks, "["+s.Name+"]\n"+entries(s))
		}
	}
	return strings.Join(blocks, "\n")
}
"""

UNESCAPE_BUG_GO = (
    "escape decoding by sequential replaces",
    INI_GO_REF[INI_GO_REF.index("func unescape("):INI_GO_REF.index("// splitQuoted")].rstrip("\n"),
    r"""func unescape(body string, lineNo int) (string, error) {
	body = strings.ReplaceAll(body, "\\\"", "\"")
	body = strings.ReplaceAll(body, "\\n", "\n")
	body = strings.ReplaceAll(body, "\\t", "\t")
	body = strings.ReplaceAll(body, "\\r", "\r")
	body = strings.ReplaceAll(body, "\\\\", "\\")
	return body, nil
}""")
DUP_SECTION_GO = ("repeated section starts afresh", "if s.Name == name {", "if s.Name == name && false {")
BUGS_GO = [
    ("comments only at column 0 and only ';'",
     'if trimmed == "" || strings.HasPrefix(trimmed, ";") || strings.HasPrefix(trimmed, "#") {',
     'if trimmed == "" || strings.HasPrefix(line, ";") {'),
    ("section name not trimmed", "name := strings.TrimSpace(trimmed[1 : len(trimmed)-1])",
     "name := trimmed[1 : len(trimmed)-1]"),
    ("split on the last '='", 'eq := strings.Index(line, "=")', 'eq := strings.LastIndex(line, "=")'),
    ("inline comment without whitespace",
     "	for i := 1; i < len(text); i++ {\n		if (text[i] == ';' || text[i] == '#') && isSpace(text[i-1]) {",
     "	for i := 0; i < len(text); i++ {\n		if text[i] == ';' || text[i] == '#' {"),
    UNESCAPE_BUG_GO,
    ("'#' not quoted on output", 'strings.ContainsAny(value, ";#\\"\\\\\\n\\r\\t")',
     'strings.ContainsAny(value, ";\\"\\\\\\n\\r\\t")'),
    ("0-based line numbers", "lineNo := i + 1", "lineNo := i"),
]


def go():
    ref_src = INI_GO_REF.replace("/*SPEC*/", _spec_lines("//", go_style=True))
    start = _apply(ref_src, BUGS_GO)
    mutant = _apply(ref_src, [DUP_SECTION_GO])

    def go_doc(d):
        if not d:
            return "Doc(nil)"
        secs = []
        for n, kvs in d:
            if kvs:
                secs.append(f"{{Name: {q(n)}, Entries: []Entry{{" + ", ".join(f"{{{q(k)}, {q(v)}}}" for k, v in kvs) + "}}")
            else:
                secs.append(f"{{Name: {q(n)}}}")
        return "Doc{" + ", ".join(secs) + "}"

    common = """
func lineOf(src string) int {
	_, err := Parse(src)
	var ie *IniError
	if errors.As(err, &ie) {
		return ie.Line
	}
	return -1
}

func sameDoc(t *testing.T, got Doc, err error, want Doc) {
	t.Helper()
	if err != nil || !reflect.DeepEqual(got, want) {
		t.Fatalf("got %#v, %v\\nwant %#v", got, err, want)
	}
}
"""
    visible = 'package evaltask\n\nimport (\n\t"errors"\n\t"reflect"\n\t"testing"\n)\n' + common + f"""
func TestVisibleParsesConfigFile(t *testing.T) {{
	got, err := Parse({q(FIXTURE)})
	sameDoc(t, got, err, {go_doc(FIXTURE_DOC)})
}}

func TestVisibleQuotesValuesWhenNeeded(t *testing.T) {{
	if got := Stringify({go_doc(QUOTE_DOC)}); got != {q(QUOTE_TEXT)} {{
		t.Fatalf("got %q", got)
	}}
}}

func TestVisibleReportsLineOfSyntaxError(t *testing.T) {{
""" + "".join(f"\tif got := lineOf({q(s)}); got != {n} {{\n\t\tt.Errorf(\"got line %d, want {n}\", got)\n\t}}\n"
              for s, n in VISIBLE_ERRORS) + f"""}}

func TestVisibleRoundTripsConfigFile(t *testing.T) {{
	d, err := Parse({q(FIXTURE)})
	if err != nil {{
		t.Fatal(err)
	}}
	got, err := Parse(Stringify(d))
	sameDoc(t, got, err, d)
}}
"""
    hidden = 'package evaltask\n\nimport "testing"\n' + """
func TestHiddenParsingEdgeCases(t *testing.T) {
""" + "".join(f"\t{{\n\t\tgot, err := Parse({q(s)})\n\t\tsameDoc(t, got, err, {go_doc(d)})\n\t}}\n"
              for s, d in HIDDEN_PARSES) + """}

func TestHiddenErrorLineNumbers(t *testing.T) {
""" + "".join(f"\tif got := lineOf({q(s)}); got != {n} {{\n\t\tt.Errorf(\"%q: got line %d, want {n}\", {q(s)}, got)\n\t}}\n"
              for s, n in HIDDEN_ERRORS) + """}

func TestHiddenExactOutput(t *testing.T) {
""" + "".join(f"\tif got := Stringify({go_doc(d)}); got != {q(tx)} {{\n\t\tt.Errorf(\"got %q\", got)\n\t}}\n"
              for d, tx in HIDDEN_STRINGIFY) + f"""}}

type hiddenRng struct{{ state int64 }}

func (r *hiddenRng) next(n int64) int64 {{
	r.state = r.state * 48271 % 2147483647
	return r.state % n
}}

func (r *hiddenRng) randStr(chars string, maxLen int64) string {{
	var b []byte
	for n := r.next(maxLen + 1); n > 0; n-- {{
		b = append(b, chars[r.next(int64(len(chars)))])
	}}
	return string(b)
}}

func (r *hiddenRng) entries(n int64) []Entry {{
	var out []Entry
	for j := int64(0); j < n; j++ {{
		key := fmt.Sprintf("k%d", j) + r.randStr({q(KEY_CHARS)}, 3)
		out = append(out, Entry{{key, r.randStr({q(VAL_CHARS)}, 8)}})
	}}
	return out
}}

func TestHiddenSeededRoundTripOfRandomDocuments(t *testing.T) {{
	r := &hiddenRng{{state: {SEED}}}
	for i := 0; i < {DOCS}; i++ {{
		var d Doc
		if r.next(2) == 1 {{
			d = append(d, Section{{Name: "", Entries: r.entries(1 + r.next(3))}})
		}}
		count := r.next(4)
		for s := int64(0); s < count; s++ {{
			name := fmt.Sprintf("s%d", s) + r.randStr({q(KEY_CHARS)}, 4)
			d = append(d, Section{{Name: name, Entries: r.entries(r.next(4))}})
		}}
		text := Stringify(d)
		got, err := Parse(text)
		sameDoc(t, got, err, d)
		if again := Stringify(got); again != text {{
			t.Fatalf("stringify(parse(%q)) = %q", text, again)
		}}
	}}
}}
"""
    hidden = hidden.replace('import "testing"', 'import (\n\t"fmt"\n\t"testing"\n)')
    return {"ini.go": start}, visible, hidden, {"ini.go": ref_src}, {"ini.go": mutant}


def _task(lang):
    if lang in ("js", "ts"):
        files, visible, hidden, ref, mutant = jsts(lang)
        file, vis = f"src/ini.{lang}", f"test/ini.test.{lang}"
        repo = {**files, vis: visible, "package.json": _js.PKG if lang == "js" else _ts.PKG}
        hidden_files = {f"ini.hidden.test.{lang}": hidden}
        check = _js.TASKS["1-easy"]["check"] if lang == "js" else _ts.CHECK
        cmd = "npm test" if lang == "js" else "npm test (and npm run typecheck)"
    elif lang == "rust":
        files, visible, hidden, ref, mutant = rust()
        file, vis = "src/ini.rs", "tests/visible.rs"
        repo = {**files, vis: visible, "Cargo.toml": _rust.CARGO_TOML, "Cargo.lock": _rust.CARGO_LOCK,
                ".gitignore": _rust.GITIGNORE}
        hidden_files = {"hidden.rs": hidden}
        check, cmd = _rust.CHECK, "cargo test"
    else:
        files, visible, hidden, ref, mutant = go()
        file, vis = "ini.go", "visible_test.go"
        repo = {**files, vis: visible, "go.mod": _go.GO_MOD}
        hidden_files = {"hidden_test.go": hidden}
        check, cmd = _go.CHECK, "go test ./..."
    return {"prompt": PROMPT.format(file=file, cmd=cmd), "repo": repo, "hidden": hidden_files,
            "ref": ref, "mutant": mutant, "check": check}


TASKS = {lang: _task(lang) for lang in ("js", "ts", "rust", "go")}
