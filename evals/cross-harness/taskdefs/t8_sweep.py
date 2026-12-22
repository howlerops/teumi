"""8-sweep: migrate 16 feature modules (28 call sites) from the deprecated
Settings.raw() accessor to typed accessors (str/int/bool/list), keeping each
site's defaults and post-processing, then delete raw(). Visible tests cover two
sites; hidden tests cover every site (defaults, edge values, invalid values) and
grep the sources to check raw() is gone. Mutant: uploads loses its fallback list."""
import re

from taskdefs import go as _go
from taskdefs import js as _js
from taskdefs import rust as _rust
from taskdefs import ts as _ts

TIER = "8-sweep"


# ---------------------------------------------------------------- python model
class SettingErr(Exception):
    def __init__(self, key):
        super().__init__(key)
        self.key = key


def _text(d, k):
    v = d.get(k)
    return None if v is None or v.strip() == "" else v.strip()


def m_str(d, k, default):
    t = _text(d, k)
    return default if t is None else t


def m_int(d, k, default):
    t = _text(d, k)
    if t is None:
        return default
    if not re.fullmatch(r"-?\d+", t):
        raise SettingErr(k)
    return int(t)


def m_bool(d, k, default):
    t = _text(d, k)
    if t is None:
        return default
    t = t.lower()
    if t in ("true", "1", "yes", "on"):
        return True
    if t in ("false", "0", "no", "off"):
        return False
    raise SettingErr(k)


def m_list(d, k):
    v = d.get(k)
    return [] if v is None else [x.strip() for x in v.split(",") if x.strip()]


# Each site: (name, model(d) -> [(field, value)], cases [settings dict]) - the empty
# settings case (defaults) is added automatically.
SITES = [
    ("server", lambda d: [("host", m_str(d, "HOST", "127.0.0.1")), ("port", m_int(d, "PORT", 8080))],
     [{"HOST": "  ", "PORT": " 9000 "}, {"HOST": " example.org ", "PORT": "-1"}, {"PORT": "80a"}]),
    ("debug", lambda d: [("enabled", m_bool(d, "DEBUG", False)), ("verbose", m_bool(d, "VERBOSE", False))],
     [{"DEBUG": "Yes", "VERBOSE": "on"}, {"DEBUG": "0", "VERBOSE": " TRUE "}, {"DEBUG": "maybe"}]),
    ("cache", lambda d: [("enabled", m_bool(d, "CACHE", True)), ("ttlMs", m_int(d, "CACHE_TTL_SECONDS", 60) * 1000)],
     [{"CACHE": "off", "CACHE_TTL_SECONDS": "5"}, {"CACHE": "", "CACHE_TTL_SECONDS": " "}, {"CACHE_TTL_SECONDS": "1.5"}]),
    ("cors", lambda d: [("origins", m_list(d, "CORS_ORIGINS"))],
     [{"CORS_ORIGINS": " https://a.test , https://b.test ,, "}, {"CORS_ORIGINS": " , "}]),
    ("retry", lambda d: [("retries", max(0, m_int(d, "RETRIES", 3))), ("backoffMs", m_int(d, "RETRY_BACKOFF_MS", 250))],
     [{"RETRIES": "-2", "RETRY_BACKOFF_MS": " 100 "}, {"RETRIES": "many"}, {"RETRY_BACKOFF_MS": ""}]),
    ("db", lambda d: [("url", m_str(d, "DATABASE_URL", "sqlite::memory:")), ("pool", m_int(d, "DB_POOL", 5))],
     [{"DATABASE_URL": " postgres://db/app ", "DB_POOL": "0"}, {"DATABASE_URL": "", "DB_POOL": "five"}]),
    ("mail", lambda d: [("from", m_str(d, "MAIL_FROM", "noreply@example.com")), ("enabled", m_bool(d, "MAIL_ENABLED", False))],
     [{"MAIL_FROM": " ops@example.com", "MAIL_ENABLED": "1"}, {"MAIL_FROM": " ", "MAIL_ENABLED": "ON"}, {"MAIL_ENABLED": "sure"}]),
    ("flags", lambda d: [("flags", m_list(d, "FEATURE_FLAGS"))],
     [{"FEATURE_FLAGS": "beta, dark-mode ,"}, {"FEATURE_FLAGS": ""}]),
    ("logging", lambda d: [("level", m_str(d, "LOG_LEVEL", "info").lower()), ("json", m_bool(d, "LOG_JSON", False))],
     [{"LOG_LEVEL": " DEBUG ", "LOG_JSON": "yes"}, {"LOG_LEVEL": "", "LOG_JSON": "no"}]),
    ("ratelimit", lambda d: [("limit", m_int(d, "RATE_LIMIT", 100)), ("windowSeconds", m_int(d, "RATE_WINDOW", 60))],
     [{"RATE_LIMIT": " 10 ", "RATE_WINDOW": ""}, {"RATE_WINDOW": "1e3"}]),
    ("uploads", lambda d: [("maxBytes", m_int(d, "UPLOAD_MAX_KB", 1024) * 1024),
                           ("types", m_list(d, "UPLOAD_TYPES") or ["png", "jpg"])],
     [{"UPLOAD_MAX_KB": " 2 ", "UPLOAD_TYPES": "gif , webp"}, {"UPLOAD_TYPES": " , "}, {"UPLOAD_MAX_KB": "big"}]),
    ("session", lambda d: [("secure", m_bool(d, "SESSION_SECURE", True)),
                           ("ttlMs", m_int(d, "SESSION_TTL_MINUTES", 30) * 60000)],
     [{"SESSION_SECURE": "no", "SESSION_TTL_MINUTES": "1"}, {"SESSION_SECURE": "  ", "SESSION_TTL_MINUTES": "+5"}]),
    ("metrics", lambda d: [("enabled", m_bool(d, "METRICS", False)), ("prefix", m_str(d, "METRICS_PREFIX", "app"))],
     [{"METRICS": "true", "METRICS_PREFIX": " svc "}, {"METRICS": "On", "METRICS_PREFIX": ""}]),
    ("admin", lambda d: [("admins", [u.lower() for u in m_list(d, "ADMIN_USERS")])],
     [{"ADMIN_USERS": " Alice ,BOB,, carol "}]),
    ("i18n", lambda d: [("locale", m_str(d, "LOCALE", "en")), ("locales", m_list(d, "LOCALES") or ["en"])],
     [{"LOCALE": " de ", "LOCALES": "de, fr"}, {"LOCALE": "", "LOCALES": ", ,"}]),
    ("jobs", lambda d: [("workers", max(1, m_int(d, "WORKERS", 2))), ("queue", m_str(d, "JOB_QUEUE", "default"))],
     [{"WORKERS": "0", "JOB_QUEUE": " mail "}, {"WORKERS": "1.5"}]),
]
VISIBLE_SITES = {"server": [{"HOST": "  ", "PORT": " 9000 "}], "cache": [{"CACHE": "off", "CACHE_TTL_SECONDS": "5"}]}


def _render_value(v):
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, list):
        return "[" + ",".join(v) + "]"
    return str(v)


def expect(site, d):
    model = dict((s[0], s[1]) for s in SITES)[site]
    try:
        return " ".join(f"{k}={_render_value(v)}" for k, v in model(d))
    except SettingErr as e:
        return f"error: {e.key}"


def hidden_cases():
    return [(name, d, expect(name, d)) for name, _m, cases in SITES for d in [{}] + cases]


# sanity: every site has a case whose answer differs from its defaults
for _name, _m, _cases in SITES:
    assert any(expect(_name, c) != expect(_name, {}) for c in _cases), _name


def q(s):
    return '"' + s.replace("\\", "\\\\").replace('"', '\\"') + '"'


def camel(name):
    return name + "Config"


MIGRATION = """# Migrating off `Settings.raw()`

`Settings.raw(key)` returns the raw string (or nothing) and every feature module
parses it ad hoc, inconsistently. It is deprecated and must be removed. Migrate
every caller under {features} to the typed accessors, then delete `raw` from
{settings}.

## Typed accessors (already implemented)

- `str(key, default)`: the value with surrounding whitespace trimmed; `default`
  when the setting is missing, empty or whitespace-only.
- `int(key, default)`: the trimmed value parsed as a base-10 integer (an optional
  leading `-`, then digits only); `default` when missing/blank; anything else is a
  SettingError naming the key.
- `bool(key, default)`: case-insensitive `true/1/yes/on` or `false/0/no/off`
  (trimmed); `default` when missing/blank; anything else is a SettingError.
- `list(key)`: the value split on commas, each item trimmed, empty items dropped;
  an empty list when missing.

## Rules for each call site

- Pick the accessor that matches how the site uses the value. From then on the
  accessor alone decides how a present value is read (surrounding whitespace is
  ignored; booleans accept yes/no/on/off/1/0; and so on), even where the old
  ad-hoc parsing read it differently.
- Keep each feature's defaults: the value it produces today when the setting is
  missing. Missing, empty and whitespace-only values (and a list with no items)
  all get that default, even where the old code used the blank value as is.
- A setting that is present and valid is used as given, including 0, false and
  other falsy values. Old fallbacks (`||`, `unwrap_or`, parse-error defaults and
  the like) that treated such values, or unparseable ones, as unset are part of
  the inconsistent parsing this migration removes: only missing/blank values get
  the default.
- Keep each feature's post-processing of the parsed value: unit conversions,
  clamping, lowercasing and fallback lists stay exactly as they are. Clamping
  applies to valid numbers only; it never turns an invalid value into a valid one.
- Invalid values (anything the accessor rejects) raise SettingError naming the
  key, even where the old code silently misparsed or ignored them.
- When no caller is left, delete `raw` itself. No code may call or define it.
"""

# ============================================================== JS / TS
# (site, [pre statements], [(field, old expr)], [pre statements], [(field, new expr)])
JS_SITES = {
    "server": ([], [("host", "s.raw('HOST') || '127.0.0.1'"), ("port", "parseInt(s.raw('PORT') || '8080', 10)")],
               [], [("host", "s.str('HOST', '127.0.0.1')"), ("port", "s.int('PORT', 8080)")]),
    "debug": ([], [("enabled", "s.raw('DEBUG') === 'true'"), ("verbose", "s.raw('VERBOSE') === '1'")],
              [], [("enabled", "s.bool('DEBUG', false)"), ("verbose", "s.bool('VERBOSE', false)")]),
    "cache": ([], [("enabled", "s.raw('CACHE') !== 'false'"),
                   ("ttlMs", "Number(s.raw('CACHE_TTL_SECONDS') || 60) * 1000")],
              [], [("enabled", "s.bool('CACHE', true)"), ("ttlMs", "s.int('CACHE_TTL_SECONDS', 60) * 1000")]),
    "cors": ([], [("origins", "(s.raw('CORS_ORIGINS') || '').split(',').filter((o) => o !== '')")],
             [], [("origins", "s.list('CORS_ORIGINS')")]),
    "retry": ([], [("retries", "Math.max(0, parseInt(s.raw('RETRIES') ?? '3', 10))"),
                   ("backoffMs", "+(s.raw('RETRY_BACKOFF_MS') ?? 250)")],
              [], [("retries", "Math.max(0, s.int('RETRIES', 3))"), ("backoffMs", "s.int('RETRY_BACKOFF_MS', 250)")]),
    "db": ([], [("url", "s.raw('DATABASE_URL') ?? 'sqlite::memory:'"),
                ("pool", "Number.parseInt(s.raw('DB_POOL') ?? '', 10) || 5")],
           [], [("url", "s.str('DATABASE_URL', 'sqlite::memory:')"), ("pool", "s.int('DB_POOL', 5)")]),
    "mail": ([], [("from", "s.raw('MAIL_FROM') || 'noreply@example.com'"),
                  ("enabled", "['true', 'yes'].includes(s.raw('MAIL_ENABLED') ?? '')")],
             [], [("from", "s.str('MAIL_FROM', 'noreply@example.com')"), ("enabled", "s.bool('MAIL_ENABLED', false)")]),
    "flags": ([], [("flags", "s.raw('FEATURE_FLAGS')?.split(',') ?? []")],
              [], [("flags", "s.list('FEATURE_FLAGS')")]),
    "logging": ([], [("level", "(s.raw('LOG_LEVEL') || 'info').toLowerCase()"), ("json", "s.raw('LOG_JSON') === 'true'")],
                [], [("level", "s.str('LOG_LEVEL', 'info').toLowerCase()"), ("json", "s.bool('LOG_JSON', false)")]),
    "ratelimit": ([], [("limit", "Number(s.raw('RATE_LIMIT') ?? 100)"), ("windowSeconds", "Number(s.raw('RATE_WINDOW') ?? 60)")],
                  [], [("limit", "s.int('RATE_LIMIT', 100)"), ("windowSeconds", "s.int('RATE_WINDOW', 60)")]),
    "uploads": (["const types = s.raw('UPLOAD_TYPES');"],
                [("maxBytes", "parseInt(s.raw('UPLOAD_MAX_KB') || '1024', 10) * 1024"),
                 ("types", "types ? types.split(',') : ['png', 'jpg']")],
                ["const types = s.list('UPLOAD_TYPES');"],
                [("maxBytes", "s.int('UPLOAD_MAX_KB', 1024) * 1024"), ("types", "types.length > 0 ? types : ['png', 'jpg']")]),
    "session": ([], [("secure", "s.raw('SESSION_SECURE') !== 'false'"),
                     ("ttlMs", "parseInt(s.raw('SESSION_TTL_MINUTES') || '30', 10) * 60000")],
                [], [("secure", "s.bool('SESSION_SECURE', true)"), ("ttlMs", "s.int('SESSION_TTL_MINUTES', 30) * 60000")]),
    "metrics": ([], [("enabled", "s.raw('METRICS') === 'on'"), ("prefix", "s.raw('METRICS_PREFIX') || 'app'")],
                [], [("enabled", "s.bool('METRICS', false)"), ("prefix", "s.str('METRICS_PREFIX', 'app')")]),
    "admin": ([], [("admins", "(s.raw('ADMIN_USERS') || '').split(',').filter(Boolean).map((u) => u.toLowerCase())")],
              [], [("admins", "s.list('ADMIN_USERS').map((u) => u.toLowerCase())")]),
    "i18n": (["const locales = s.raw('LOCALES');"],
             [("locale", "s.raw('LOCALE') || 'en'"), ("locales", "locales ? locales.split(',') : ['en']")],
             ["const locales = s.list('LOCALES');"],
             [("locale", "s.str('LOCALE', 'en')"), ("locales", "locales.length > 0 ? locales : ['en']")]),
    "jobs": ([], [("workers", "Math.max(1, parseInt(s.raw('WORKERS') || '2', 10))"),
                  ("queue", "s.raw('JOB_QUEUE') || 'default'")],
             [], [("workers", "Math.max(1, s.int('WORKERS', 2))"), ("queue", "s.str('JOB_QUEUE', 'default')")]),
}
assert list(JS_SITES) == [s[0] for s in SITES]


def jsts_feature(name, pre, fields, ext):
    ts = ext == "ts"
    imp = (f"import type {{ Settings }} from '../settings.{ext}';\nimport type {{ Config }} from '../render.{ext}';\n\n"
           if ts else "")
    body = "".join(f"  {p}\n" for p in pre)
    obj = "".join(f"    {k}: {v},\n" for k, v in fields)
    sig = f"export function {camel(name)}(s: Settings): Config {{" if ts else f"export function {camel(name)}(s) {{"
    return f"{imp}// {name} feature settings (see MIGRATION.md).\n{sig}\n{body}  return {{\n{obj}  }};\n}}\n"


SETTINGS_JS = r"""export class SettingError extends Error {
  constructor(key/*T: string*/, value/*T: string*/) {
    super(`invalid value for ${key}: ${JSON.stringify(value)}`);
    this.name = 'SettingError';
    this.key = key;
  }
/*T
  key: string;
*/}

const TRUE = ['true', '1', 'yes', 'on'];
const FALSE = ['false', '0', 'no', 'off'];

// Settings: string key/value pairs (e.g. from the environment) with typed accessors.
export class Settings {
/*T  private readonly values: Map<string, string>;

*/  constructor(values/*T: Record<string, string>*/ = {}) {
    this.values = new Map(Object.entries(values));
  }

  // DEPRECATED: the raw string, or undefined. Being removed; see MIGRATION.md.
  raw(key/*T: string*/)/*T: string | undefined*/ {
    return this.values.get(key);
  }

  // The trimmed value, or undefined when missing or blank.
  text(key/*T: string*/)/*T: string | undefined*/ {
    const value = this.values.get(key);
    return value === undefined || value.trim() === '' ? undefined : value.trim();
  }

  str(key/*T: string*/, def/*T: string*/)/*T: string*/ {
    return this.text(key) ?? def;
  }

  int(key/*T: string*/, def/*T: number*/)/*T: number*/ {
    const t = this.text(key);
    if (t === undefined) return def;
    if (!/^-?\d+$/.test(t)) throw new SettingError(key, t);
    return Number(t);
  }

  bool(key/*T: string*/, def/*T: boolean*/)/*T: boolean*/ {
    const t = this.text(key)?.toLowerCase();
    if (t === undefined) return def;
    if (TRUE.includes(t)) return true;
    if (FALSE.includes(t)) return false;
    throw new SettingError(key, t);
  }

  list(key/*T: string*/)/*T: string[]*/ {
    const value = this.values.get(key);
    if (value === undefined) return [];
    return value.split(',').map((item) => item.trim()).filter((item) => item !== '');
  }
}
"""

RENDER_JS = r"""/*Texport type Value = string | number | boolean | string[];
export type Config = Record<string, Value>;

*/// render(config): "key=value key=value", lists as "[a,b]". Used by tests and the
// `config` debug command.
export function render(config/*T: Config*/)/*T: string*/ {
  return Object.entries(config)
    .map(([key, value]) => `${key}=${Array.isArray(value) ? `[${value.join(',')}]` : String(value)}`)
    .join(' ');
}
"""


def _strip(src, ts):
    return re.sub(r"/\*T(.*?)\*/", r"\1" if ts else "", src, flags=re.S)


def jsts(ext):
    ts = ext == "ts"
    files = {f"src/settings.{ext}": _strip(SETTINGS_JS, ts), f"src/render.{ext}": _strip(RENDER_JS, ts)}
    ref = {}
    for name, (pre_old, old, pre_new, new) in JS_SITES.items():
        files[f"src/features/{name}.{ext}"] = jsts_feature(name, pre_old, old, ext)
        ref[f"src/features/{name}.{ext}"] = jsts_feature(name, pre_new, new, ext)
    raw_method = _strip("""  // DEPRECATED: the raw string, or undefined. Being removed; see MIGRATION.md.
  raw(key/*T: string*/)/*T: string | undefined*/ {
    return this.values.get(key);
  }

""", ts)
    assert raw_method in files[f"src/settings.{ext}"]
    ref[f"src/settings.{ext}"] = files[f"src/settings.{ext}"].replace(raw_method, "")
    mutant = {f"src/features/uploads.{ext}": ref[f"src/features/uploads.{ext}"].replace(
        "types.length > 0 ? types : ['png', 'jpg']", "types")}

    def imports(root, sites):
        return (f"import {{ Settings, SettingError }} from '{root}/src/settings.{ext}';\n"
                f"import {{ render }} from '{root}/src/render.{ext}';\n"
                + "".join(f"import {{ {camel(n)} }} from '{root}/src/features/{n}.{ext}';\n" for n in sites))

    any_t = ": any" if ts else ""
    helper = f"""
function show(fn{any_t}, values{any_t}){': string' if ts else ''} {{
  try {{
    return render(fn(new Settings(values)));
  }} catch (e) {{
    if (e instanceof SettingError) return `error: ${{e.key}}`;
    throw e;
  }}
}}
"""

    def lit(d):
        return "{ " + ", ".join(f"{k}: {q(v)}" for k, v in d.items()) + " }" if d else "{}"

    visible = ("import { test } from 'node:test';\nimport assert from 'node:assert/strict';\n"
               + imports("..", VISIBLE_SITES) + helper)
    for n, cases in VISIBLE_SITES.items():
        visible += f"\ntest('{n} settings', () => {{\n"
        for d in [{}] + cases:
            visible += f"  assert.equal(show({camel(n)}, {lit(d)}), {q(expect(n, d))});\n"
        visible += "});\n"
    hidden = ("import { test } from 'node:test';\nimport assert from 'node:assert/strict';\n"
              "import { readdirSync, readFileSync } from 'node:fs';\nimport { join } from 'node:path';\n"
              + imports("../..", [s[0] for s in SITES]) + helper)
    hidden += "\ntest('hidden: every feature uses the typed accessors correctly', () => {\n"
    for n, d, want in hidden_cases():
        hidden += f"  assert.equal(show({camel(n)}, {lit(d)}), {q(want)}, {q(n + ' ' + str(d))});\n"
    hidden += "});\n"
    hidden += f"""
test('hidden: raw() is gone from src/', () => {{
  const root = new URL('../../src/', import.meta.url).pathname;
  const offenders = readdirSync(root, {{ recursive: true }})
    .map(String)
    .filter((f) => f.endsWith('.{ext}'))
    .filter((f) => /\\braw\\s*\\(/.test(readFileSync(join(root, f), 'utf8')));
  assert.deepEqual(offenders, []);
  assert.equal(typeof (new Settings({{}}){' as any' if ts else ''}).raw, 'undefined');
}});
"""
    return files, visible, hidden, ref, mutant


# ============================================================== Rust
# old/new field expressions; `?` is allowed (functions return Result).
RS_SITES = {
    "server": ([], [("host", 'Value::Str(s.raw("HOST").unwrap_or("127.0.0.1").to_string())'),
                    ("port", 'Value::Int(s.raw("PORT").and_then(|v| v.parse().ok()).unwrap_or(8080))')],
               [], [("host", 'Value::Str(s.str("HOST", "127.0.0.1"))'), ("port", 'Value::Int(s.int("PORT", 8080)?)')]),
    "debug": ([], [("enabled", 'Value::Bool(s.raw("DEBUG") == Some("true"))'),
                   ("verbose", 'Value::Bool(s.raw("VERBOSE") == Some("1"))')],
              [], [("enabled", 'Value::Bool(s.bool("DEBUG", false)?)'), ("verbose", 'Value::Bool(s.bool("VERBOSE", false)?)')]),
    "cache": ([], [("enabled", 'Value::Bool(s.raw("CACHE") != Some("false"))'),
                   ("ttlMs", 'Value::Int(s.raw("CACHE_TTL_SECONDS").and_then(|v| v.parse::<i64>().ok()).unwrap_or(60) * 1000)')],
              [], [("enabled", 'Value::Bool(s.bool("CACHE", true)?)'),
                   ("ttlMs", 'Value::Int(s.int("CACHE_TTL_SECONDS", 60)? * 1000)')]),
    "cors": ([], [("origins", 'Value::List(s.raw("CORS_ORIGINS").unwrap_or("").split(\',\').filter(|o| !o.is_empty()).map(String::from).collect())')],
             [], [("origins", 'Value::List(s.list("CORS_ORIGINS"))')]),
    "retry": ([], [("retries", 'Value::Int(s.raw("RETRIES").and_then(|v| v.parse::<i64>().ok()).unwrap_or(3).max(0))'),
                   ("backoffMs", 'Value::Int(s.raw("RETRY_BACKOFF_MS").map_or(250, |v| v.parse().unwrap_or(0)))')],
              [], [("retries", 'Value::Int(s.int("RETRIES", 3)?.max(0))'),
                   ("backoffMs", 'Value::Int(s.int("RETRY_BACKOFF_MS", 250)?)')]),
    "db": ([], [("url", 'Value::Str(s.raw("DATABASE_URL").unwrap_or("sqlite::memory:").to_string())'),
                ("pool", 'Value::Int(s.raw("DB_POOL").and_then(|v| v.parse().ok()).unwrap_or(5))')],
           [], [("url", 'Value::Str(s.str("DATABASE_URL", "sqlite::memory:"))'), ("pool", 'Value::Int(s.int("DB_POOL", 5)?)')]),
    "mail": ([], [("from", 'Value::Str(s.raw("MAIL_FROM").filter(|v| !v.is_empty()).unwrap_or("noreply@example.com").to_string())'),
                  ("enabled", 'Value::Bool(matches!(s.raw("MAIL_ENABLED"), Some("true" | "yes")))')],
             [], [("from", 'Value::Str(s.str("MAIL_FROM", "noreply@example.com"))'),
                  ("enabled", 'Value::Bool(s.bool("MAIL_ENABLED", false)?)')]),
    "flags": ([], [("flags", 'Value::List(s.raw("FEATURE_FLAGS").map(|v| v.split(\',\').map(String::from).collect()).unwrap_or_default())')],
              [], [("flags", 'Value::List(s.list("FEATURE_FLAGS"))')]),
    "logging": ([], [("level", 'Value::Str(s.raw("LOG_LEVEL").unwrap_or("info").to_lowercase())'),
                     ("json", 'Value::Bool(s.raw("LOG_JSON") == Some("true"))')],
                [], [("level", 'Value::Str(s.str("LOG_LEVEL", "info").to_lowercase())'),
                     ("json", 'Value::Bool(s.bool("LOG_JSON", false)?)')]),
    "ratelimit": ([], [("limit", 'Value::Int(s.raw("RATE_LIMIT").and_then(|v| v.parse().ok()).unwrap_or(100))'),
                       ("windowSeconds", 'Value::Int(s.raw("RATE_WINDOW").and_then(|v| v.parse().ok()).unwrap_or(60))')],
                  [], [("limit", 'Value::Int(s.int("RATE_LIMIT", 100)?)'),
                       ("windowSeconds", 'Value::Int(s.int("RATE_WINDOW", 60)?)')]),
    "uploads": (['let types: Vec<String> = match s.raw("UPLOAD_TYPES") {\n'
                 '        Some(v) if !v.is_empty() => v.split(\',\').map(String::from).collect(),\n'
                 '        _ => vec!["png".to_string(), "jpg".to_string()],\n    };'],
                [("maxBytes", 'Value::Int(s.raw("UPLOAD_MAX_KB").and_then(|v| v.parse::<i64>().ok()).unwrap_or(1024) * 1024)'),
                 ("types", "Value::List(types)")],
                ['let mut types = s.list("UPLOAD_TYPES");\n    if types.is_empty() {\n'
                 '        types = vec!["png".to_string(), "jpg".to_string()];\n    }'],
                [("maxBytes", 'Value::Int(s.int("UPLOAD_MAX_KB", 1024)? * 1024)'), ("types", "Value::List(types)")]),
    "session": ([], [("secure", 'Value::Bool(s.raw("SESSION_SECURE") != Some("false"))'),
                     ("ttlMs", 'Value::Int(s.raw("SESSION_TTL_MINUTES").and_then(|v| v.parse::<i64>().ok()).unwrap_or(30) * 60_000)')],
                [], [("secure", 'Value::Bool(s.bool("SESSION_SECURE", true)?)'),
                     ("ttlMs", 'Value::Int(s.int("SESSION_TTL_MINUTES", 30)? * 60_000)')]),
    "metrics": ([], [("enabled", 'Value::Bool(s.raw("METRICS") == Some("on"))'),
                     ("prefix", 'Value::Str(s.raw("METRICS_PREFIX").unwrap_or("app").to_string())')],
                [], [("enabled", 'Value::Bool(s.bool("METRICS", false)?)'), ("prefix", 'Value::Str(s.str("METRICS_PREFIX", "app"))')]),
    "admin": ([], [("admins", 'Value::List(s.raw("ADMIN_USERS").unwrap_or("").split(\',\').filter(|u| !u.is_empty()).map(|u| u.to_lowercase()).collect())')],
              [], [("admins", 'Value::List(s.list("ADMIN_USERS").iter().map(|u| u.to_lowercase()).collect())')]),
    "i18n": (['let locales: Vec<String> = match s.raw("LOCALES") {\n'
              '        Some(v) if !v.is_empty() => v.split(\',\').map(String::from).collect(),\n'
              '        _ => vec!["en".to_string()],\n    };'],
             [("locale", 'Value::Str(s.raw("LOCALE").unwrap_or("en").to_string())'), ("locales", "Value::List(locales)")],
             ['let mut locales = s.list("LOCALES");\n    if locales.is_empty() {\n        locales = vec!["en".to_string()];\n    }'],
             [("locale", 'Value::Str(s.str("LOCALE", "en"))'), ("locales", "Value::List(locales)")]),
    "jobs": ([], [("workers", 'Value::Int(s.raw("WORKERS").and_then(|v| v.parse::<i64>().ok()).unwrap_or(2).max(1))'),
                  ("queue", 'Value::Str(s.raw("JOB_QUEUE").unwrap_or("default").to_string())')],
             [], [("workers", 'Value::Int(s.int("WORKERS", 2)?.max(1))'), ("queue", 'Value::Str(s.str("JOB_QUEUE", "default"))')]),
}
assert list(RS_SITES) == [s[0] for s in SITES]


def rs_feature(name, pre, fields):
    body = "".join(f"    {p}\n" for p in pre)
    vals = "".join(f'        ("{k}", {v}),\n' for k, v in fields)
    return (f"use crate::render::{{Config, Value}};\nuse crate::settings::{{SettingError, Settings}};\n\n"
            f"// {name} feature settings (see MIGRATION.md).\n"
            f"pub fn {name}_config(s: &Settings) -> Result<Config, SettingError> {{\n{body}    Ok(vec![\n{vals}    ])\n}}\n")


SETTINGS_RS = r"""use std::collections::HashMap;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingError {
    pub key: String,
    pub value: String,
}

impl fmt::Display for SettingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid value for {}: {:?}", self.key, self.value)
    }
}

impl std::error::Error for SettingError {}

// Settings: string key/value pairs (e.g. from the environment) with typed accessors.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    values: HashMap<String, String>,
}

impl Settings {
    pub fn new(pairs: &[(&str, &str)]) -> Self {
        Settings {
            values: pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    // DEPRECATED: the raw string, if any. Being removed; see MIGRATION.md.
    pub fn raw(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    // The trimmed value, or None when missing or blank.
    pub fn text(&self, key: &str) -> Option<&str> {
        self.values
            .get(key)
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
    }

    fn invalid(&self, key: &str, value: &str) -> SettingError {
        SettingError {
            key: key.to_string(),
            value: value.to_string(),
        }
    }

    pub fn str(&self, key: &str, default: &str) -> String {
        self.text(key).unwrap_or(default).to_string()
    }

    pub fn int(&self, key: &str, default: i64) -> Result<i64, SettingError> {
        let Some(t) = self.text(key) else {
            return Ok(default);
        };
        let digits = t.strip_prefix('-').unwrap_or(t);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(self.invalid(key, t));
        }
        t.parse().map_err(|_| self.invalid(key, t))
    }

    pub fn bool(&self, key: &str, default: bool) -> Result<bool, SettingError> {
        let Some(t) = self.text(key) else {
            return Ok(default);
        };
        match t.to_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(true),
            "false" | "0" | "no" | "off" => Ok(false),
            _ => Err(self.invalid(key, t)),
        }
    }

    pub fn list(&self, key: &str) -> Vec<String> {
        match self.values.get(key) {
            None => Vec::new(),
            Some(v) => v
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(String::from)
                .collect(),
        }
    }
}
"""

RENDER_RS = r"""#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Str(String),
    Int(i64),
    Bool(bool),
    List(Vec<String>),
}

pub type Config = Vec<(&'static str, Value)>;

// render(config): "key=value key=value", lists as "[a,b]". Used by tests and the
// `config` debug command.
pub fn render(config: &Config) -> String {
    config
        .iter()
        .map(|(key, value)| match value {
            Value::Str(s) => format!("{key}={s}"),
            Value::Int(n) => format!("{key}={n}"),
            Value::Bool(b) => format!("{key}={b}"),
            Value::List(items) => format!("{key}=[{}]", items.join(",")),
        })
        .collect::<Vec<_>>()
        .join(" ")
}
"""


# rustfmt-formatted renderings of rs_feature(...) for every site (kept in sync by
# the _squash assertions in rust()), so `cargo fmt` changes nothing in the repo.
RS_FEATURES_OLD = {
    'server': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// server feature settings (see MIGRATION.md).
pub fn server_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        (
            "host",
            Value::Str(s.raw("HOST").unwrap_or("127.0.0.1").to_string()),
        ),
        (
            "port",
            Value::Int(s.raw("PORT").and_then(|v| v.parse().ok()).unwrap_or(8080)),
        ),
    ])
}
''',
    'debug': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// debug feature settings (see MIGRATION.md).
pub fn debug_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        ("enabled", Value::Bool(s.raw("DEBUG") == Some("true"))),
        ("verbose", Value::Bool(s.raw("VERBOSE") == Some("1"))),
    ])
}
''',
    'cache': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// cache feature settings (see MIGRATION.md).
pub fn cache_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        ("enabled", Value::Bool(s.raw("CACHE") != Some("false"))),
        (
            "ttlMs",
            Value::Int(
                s.raw("CACHE_TTL_SECONDS")
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(60)
                    * 1000,
            ),
        ),
    ])
}
''',
    'cors': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// cors feature settings (see MIGRATION.md).
pub fn cors_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![(
        "origins",
        Value::List(
            s.raw("CORS_ORIGINS")
                .unwrap_or("")
                .split(',')
                .filter(|o| !o.is_empty())
                .map(String::from)
                .collect(),
        ),
    )])
}
''',
    'retry': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// retry feature settings (see MIGRATION.md).
pub fn retry_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        (
            "retries",
            Value::Int(
                s.raw("RETRIES")
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(3)
                    .max(0),
            ),
        ),
        (
            "backoffMs",
            Value::Int(
                s.raw("RETRY_BACKOFF_MS")
                    .map_or(250, |v| v.parse().unwrap_or(0)),
            ),
        ),
    ])
}
''',
    'db': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// db feature settings (see MIGRATION.md).
pub fn db_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        (
            "url",
            Value::Str(
                s.raw("DATABASE_URL")
                    .unwrap_or("sqlite::memory:")
                    .to_string(),
            ),
        ),
        (
            "pool",
            Value::Int(s.raw("DB_POOL").and_then(|v| v.parse().ok()).unwrap_or(5)),
        ),
    ])
}
''',
    'mail': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// mail feature settings (see MIGRATION.md).
pub fn mail_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        (
            "from",
            Value::Str(
                s.raw("MAIL_FROM")
                    .filter(|v| !v.is_empty())
                    .unwrap_or("noreply@example.com")
                    .to_string(),
            ),
        ),
        (
            "enabled",
            Value::Bool(matches!(s.raw("MAIL_ENABLED"), Some("true" | "yes"))),
        ),
    ])
}
''',
    'flags': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// flags feature settings (see MIGRATION.md).
pub fn flags_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![(
        "flags",
        Value::List(
            s.raw("FEATURE_FLAGS")
                .map(|v| v.split(',').map(String::from).collect())
                .unwrap_or_default(),
        ),
    )])
}
''',
    'logging': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// logging feature settings (see MIGRATION.md).
pub fn logging_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        (
            "level",
            Value::Str(s.raw("LOG_LEVEL").unwrap_or("info").to_lowercase()),
        ),
        ("json", Value::Bool(s.raw("LOG_JSON") == Some("true"))),
    ])
}
''',
    'ratelimit': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// ratelimit feature settings (see MIGRATION.md).
pub fn ratelimit_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        (
            "limit",
            Value::Int(
                s.raw("RATE_LIMIT")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(100),
            ),
        ),
        (
            "windowSeconds",
            Value::Int(
                s.raw("RATE_WINDOW")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(60),
            ),
        ),
    ])
}
''',
    'uploads': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// uploads feature settings (see MIGRATION.md).
pub fn uploads_config(s: &Settings) -> Result<Config, SettingError> {
    let types: Vec<String> = match s.raw("UPLOAD_TYPES") {
        Some(v) if !v.is_empty() => v.split(',').map(String::from).collect(),
        _ => vec!["png".to_string(), "jpg".to_string()],
    };
    Ok(vec![
        (
            "maxBytes",
            Value::Int(
                s.raw("UPLOAD_MAX_KB")
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(1024)
                    * 1024,
            ),
        ),
        ("types", Value::List(types)),
    ])
}
''',
    'session': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// session feature settings (see MIGRATION.md).
pub fn session_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        (
            "secure",
            Value::Bool(s.raw("SESSION_SECURE") != Some("false")),
        ),
        (
            "ttlMs",
            Value::Int(
                s.raw("SESSION_TTL_MINUTES")
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(30)
                    * 60_000,
            ),
        ),
    ])
}
''',
    'metrics': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// metrics feature settings (see MIGRATION.md).
pub fn metrics_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        ("enabled", Value::Bool(s.raw("METRICS") == Some("on"))),
        (
            "prefix",
            Value::Str(s.raw("METRICS_PREFIX").unwrap_or("app").to_string()),
        ),
    ])
}
''',
    'admin': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// admin feature settings (see MIGRATION.md).
pub fn admin_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![(
        "admins",
        Value::List(
            s.raw("ADMIN_USERS")
                .unwrap_or("")
                .split(',')
                .filter(|u| !u.is_empty())
                .map(|u| u.to_lowercase())
                .collect(),
        ),
    )])
}
''',
    'i18n': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// i18n feature settings (see MIGRATION.md).
pub fn i18n_config(s: &Settings) -> Result<Config, SettingError> {
    let locales: Vec<String> = match s.raw("LOCALES") {
        Some(v) if !v.is_empty() => v.split(',').map(String::from).collect(),
        _ => vec!["en".to_string()],
    };
    Ok(vec![
        (
            "locale",
            Value::Str(s.raw("LOCALE").unwrap_or("en").to_string()),
        ),
        ("locales", Value::List(locales)),
    ])
}
''',
    'jobs': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// jobs feature settings (see MIGRATION.md).
pub fn jobs_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        (
            "workers",
            Value::Int(
                s.raw("WORKERS")
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(2)
                    .max(1),
            ),
        ),
        (
            "queue",
            Value::Str(s.raw("JOB_QUEUE").unwrap_or("default").to_string()),
        ),
    ])
}
''',
}

RS_FEATURES_NEW = {
    'server': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// server feature settings (see MIGRATION.md).
pub fn server_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        ("host", Value::Str(s.str("HOST", "127.0.0.1"))),
        ("port", Value::Int(s.int("PORT", 8080)?)),
    ])
}
''',
    'debug': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// debug feature settings (see MIGRATION.md).
pub fn debug_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        ("enabled", Value::Bool(s.bool("DEBUG", false)?)),
        ("verbose", Value::Bool(s.bool("VERBOSE", false)?)),
    ])
}
''',
    'cache': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// cache feature settings (see MIGRATION.md).
pub fn cache_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        ("enabled", Value::Bool(s.bool("CACHE", true)?)),
        ("ttlMs", Value::Int(s.int("CACHE_TTL_SECONDS", 60)? * 1000)),
    ])
}
''',
    'cors': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// cors feature settings (see MIGRATION.md).
pub fn cors_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![("origins", Value::List(s.list("CORS_ORIGINS")))])
}
''',
    'retry': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// retry feature settings (see MIGRATION.md).
pub fn retry_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        ("retries", Value::Int(s.int("RETRIES", 3)?.max(0))),
        ("backoffMs", Value::Int(s.int("RETRY_BACKOFF_MS", 250)?)),
    ])
}
''',
    'db': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// db feature settings (see MIGRATION.md).
pub fn db_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        ("url", Value::Str(s.str("DATABASE_URL", "sqlite::memory:"))),
        ("pool", Value::Int(s.int("DB_POOL", 5)?)),
    ])
}
''',
    'mail': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// mail feature settings (see MIGRATION.md).
pub fn mail_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        (
            "from",
            Value::Str(s.str("MAIL_FROM", "noreply@example.com")),
        ),
        ("enabled", Value::Bool(s.bool("MAIL_ENABLED", false)?)),
    ])
}
''',
    'flags': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// flags feature settings (see MIGRATION.md).
pub fn flags_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![("flags", Value::List(s.list("FEATURE_FLAGS")))])
}
''',
    'logging': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// logging feature settings (see MIGRATION.md).
pub fn logging_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        (
            "level",
            Value::Str(s.str("LOG_LEVEL", "info").to_lowercase()),
        ),
        ("json", Value::Bool(s.bool("LOG_JSON", false)?)),
    ])
}
''',
    'ratelimit': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// ratelimit feature settings (see MIGRATION.md).
pub fn ratelimit_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        ("limit", Value::Int(s.int("RATE_LIMIT", 100)?)),
        ("windowSeconds", Value::Int(s.int("RATE_WINDOW", 60)?)),
    ])
}
''',
    'uploads': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// uploads feature settings (see MIGRATION.md).
pub fn uploads_config(s: &Settings) -> Result<Config, SettingError> {
    let mut types = s.list("UPLOAD_TYPES");
    if types.is_empty() {
        types = vec!["png".to_string(), "jpg".to_string()];
    }
    Ok(vec![
        ("maxBytes", Value::Int(s.int("UPLOAD_MAX_KB", 1024)? * 1024)),
        ("types", Value::List(types)),
    ])
}
''',
    'session': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// session feature settings (see MIGRATION.md).
pub fn session_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        ("secure", Value::Bool(s.bool("SESSION_SECURE", true)?)),
        (
            "ttlMs",
            Value::Int(s.int("SESSION_TTL_MINUTES", 30)? * 60_000),
        ),
    ])
}
''',
    'metrics': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// metrics feature settings (see MIGRATION.md).
pub fn metrics_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        ("enabled", Value::Bool(s.bool("METRICS", false)?)),
        ("prefix", Value::Str(s.str("METRICS_PREFIX", "app"))),
    ])
}
''',
    'admin': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// admin feature settings (see MIGRATION.md).
pub fn admin_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![(
        "admins",
        Value::List(
            s.list("ADMIN_USERS")
                .iter()
                .map(|u| u.to_lowercase())
                .collect(),
        ),
    )])
}
''',
    'i18n': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// i18n feature settings (see MIGRATION.md).
pub fn i18n_config(s: &Settings) -> Result<Config, SettingError> {
    let mut locales = s.list("LOCALES");
    if locales.is_empty() {
        locales = vec!["en".to_string()];
    }
    Ok(vec![
        ("locale", Value::Str(s.str("LOCALE", "en"))),
        ("locales", Value::List(locales)),
    ])
}
''',
    'jobs': r'''use crate::render::{Config, Value};
use crate::settings::{SettingError, Settings};

// jobs feature settings (see MIGRATION.md).
pub fn jobs_config(s: &Settings) -> Result<Config, SettingError> {
    Ok(vec![
        ("workers", Value::Int(s.int("WORKERS", 2)?.max(1))),
        ("queue", Value::Str(s.str("JOB_QUEUE", "default"))),
    ])
}
''',
}

RS_VISIBLE = r'''use evaltask::features::{cache_config, server_config};
use evaltask::{render, Config, SettingError, Settings};

fn show(f: fn(&Settings) -> Result<Config, SettingError>, pairs: &[(&str, &str)]) -> String {
    match f(&Settings::new(pairs)) {
        Ok(config) => render(&config),
        Err(e) => format!("error: {}", e.key),
    }
}

#[test]
fn server_settings() {
    assert_eq!(show(server_config, &[]), "host=127.0.0.1 port=8080");
    assert_eq!(
        show(server_config, &[("HOST", "  "), ("PORT", " 9000 ")]),
        "host=127.0.0.1 port=9000"
    );
}

#[test]
fn cache_settings() {
    assert_eq!(show(cache_config, &[]), "enabled=true ttlMs=60000");
    assert_eq!(
        show(
            cache_config,
            &[("CACHE", "off"), ("CACHE_TTL_SECONDS", "5")]
        ),
        "enabled=false ttlMs=5000"
    );
}
'''


def _squash(text):
    """Whitespace/trailing-comma-insensitive form, to check formatted literals match the generator."""
    return re.sub(r"[\s,]", "", text)


def rust():
    names = [s[0] for s in SITES]
    files = {
        "src/lib.rs": "pub mod features;\npub mod render;\npub mod settings;\n\n"
                      "pub use render::{render, Config, Value};\npub use settings::{SettingError, Settings};\n",
        "src/settings.rs": SETTINGS_RS,
        "src/render.rs": RENDER_RS,
        "src/features/mod.rs": "".join(f"pub mod {n};\n" for n in sorted(names)) + "\n"
                               + "".join(f"pub use {n}::{n}_config;\n" for n in sorted(names)),
    }
    ref = {}
    for name, (pre_old, old, pre_new, new) in RS_SITES.items():
        assert _squash(RS_FEATURES_OLD[name]) == _squash(rs_feature(name, pre_old, old)), name
        assert _squash(RS_FEATURES_NEW[name]) == _squash(rs_feature(name, pre_new, new)), name
        files[f"src/features/{name}.rs"] = RS_FEATURES_OLD[name]
        ref[f"src/features/{name}.rs"] = RS_FEATURES_NEW[name]
    raw_method = """    // DEPRECATED: the raw string, if any. Being removed; see MIGRATION.md.
    pub fn raw(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

"""
    assert raw_method in SETTINGS_RS
    ref["src/settings.rs"] = SETTINGS_RS.replace(raw_method, "")
    mutant = {"src/features/uploads.rs": ref["src/features/uploads.rs"].replace(
        '    let mut types = s.list("UPLOAD_TYPES");\n    if types.is_empty() {\n'
        '        types = vec!["png".to_string(), "jpg".to_string()];\n    }', '    let types = s.list("UPLOAD_TYPES");')}

    def lit(d):
        return "&[" + ", ".join(f"({q(k)}, {q(v)})" for k, v in d.items()) + "]"

    helper = """
fn show(f: fn(&Settings) -> Result<Config, SettingError>, pairs: &[(&str, &str)]) -> String {
    match f(&Settings::new(pairs)) {
        Ok(config) => render(&config),
        Err(e) => format!("error: {}", e.key),
    }
}
"""
    visible = ("use evaltask::features::{" + ", ".join(sorted(f"{n}_config" for n in VISIBLE_SITES)) + "};\n"
               "use evaltask::{render, Config, SettingError, Settings};\n" + helper)
    for n, cases in VISIBLE_SITES.items():
        visible += f"\n#[test]\nfn {n}_settings() {{\n"
        for d in [{}] + cases:
            visible += f"    assert_eq!(show({n}_config, {lit(d)}), {q(expect(n, d))});\n"
        visible += "}\n"
    assert _squash(visible) == _squash(RS_VISIBLE)
    visible = RS_VISIBLE
    hidden = ("use evaltask::features::*;\nuse evaltask::{render, Config, SettingError, Settings};\n" + helper)
    hidden += "\n#[test]\nfn hidden_every_feature_uses_the_typed_accessors_correctly() {\n"
    for n, d, want in hidden_cases():
        hidden += f"    assert_eq!(show({n}_config, {lit(d)}), {q(want)}, {q(n + ' ' + str(d).replace('{', '{{').replace('}', '}}'))});\n"
    hidden += "}\n"
    hidden += r"""
fn calls_raw(src: &str) -> bool {
    let bytes = src.as_bytes();
    src.match_indices("raw").any(|(i, _)| {
        let before_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        let rest = src[i + 3..].trim_start();
        before_ok && rest.starts_with('(')
    })
}

fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn hidden_raw_is_gone_from_src() {
    let mut files = Vec::new();
    rust_files(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
    assert!(files.len() >= 19, "expected the src/ tree, found {files:?}");
    let offenders: Vec<_> = files
        .iter()
        .filter(|p| calls_raw(&std::fs::read_to_string(p).unwrap()))
        .collect();
    assert!(offenders.is_empty(), "raw( still used in {offenders:?}");
}
"""
    return files, visible, hidden, ref, mutant


# ============================================================== Go
def go_title(name):
    return {"i18n": "I18n", "ratelimit": "RateLimit"}.get(name, name.capitalize()) + "Config"


# Go bodies are full statement lists; `return` builds the Config.
GO_OLD = {
    "server": """	host, ok := s.Raw("HOST")
	if !ok {
		host = "127.0.0.1"
	}
	port := 8080
	if v, ok := s.Raw("PORT"); ok {
		if n, err := strconv.Atoi(v); err == nil {
			port = n
		}
	}
	return Config{{"host", host}, {"port", port}}, nil""",
    "debug": """	debug, _ := s.Raw("DEBUG")
	verbose, _ := s.Raw("VERBOSE")
	return Config{{"enabled", debug == "true"}, {"verbose", verbose == "1"}}, nil""",
    "cache": """	cache, _ := s.Raw("CACHE")
	ttl := 60
	if v, ok := s.Raw("CACHE_TTL_SECONDS"); ok && v != "" {
		ttl, _ = strconv.Atoi(v)
	}
	return Config{{"enabled", cache != "false"}, {"ttlMs", ttl * 1000}}, nil""",
    "cors": """	origins := []string{}
	if v, ok := s.Raw("CORS_ORIGINS"); ok {
		for _, o := range strings.Split(v, ",") {
			if o != "" {
				origins = append(origins, o)
			}
		}
	}
	return Config{{"origins", origins}}, nil""",
    "retry": """	retries := 3
	if v, ok := s.Raw("RETRIES"); ok {
		retries, _ = strconv.Atoi(v)
	}
	if retries < 0 {
		retries = 0
	}
	backoff := 250
	if v, ok := s.Raw("RETRY_BACKOFF_MS"); ok {
		backoff, _ = strconv.Atoi(v)
	}
	return Config{{"retries", retries}, {"backoffMs", backoff}}, nil""",
    "db": """	url, ok := s.Raw("DATABASE_URL")
	if !ok {
		url = "sqlite::memory:"
	}
	pool, err := strconv.Atoi(rawOr(s, "DB_POOL", "5"))
	if err != nil {
		pool = 5
	}
	return Config{{"url", url}, {"pool", pool}}, nil""",
    "mail": """	from := rawOr(s, "MAIL_FROM", "noreply@example.com")
	enabled, _ := s.Raw("MAIL_ENABLED")
	return Config{{"from", from}, {"enabled", enabled == "true" || enabled == "yes"}}, nil""",
    "flags": """	flags := []string{}
	if v, ok := s.Raw("FEATURE_FLAGS"); ok {
		flags = strings.Split(v, ",")
	}
	return Config{{"flags", flags}}, nil""",
    "logging": """	level := strings.ToLower(rawOr(s, "LOG_LEVEL", "info"))
	json, _ := s.Raw("LOG_JSON")
	return Config{{"level", level}, {"json", json == "true"}}, nil""",
    "ratelimit": """	limit, _ := strconv.Atoi(rawOr(s, "RATE_LIMIT", "100"))
	window, _ := strconv.Atoi(rawOr(s, "RATE_WINDOW", "60"))
	return Config{{"limit", limit}, {"windowSeconds", window}}, nil""",
    "uploads": """	kb, err := strconv.Atoi(rawOr(s, "UPLOAD_MAX_KB", "1024"))
	if err != nil {
		kb = 1024
	}
	types := []string{"png", "jpg"}
	if v, ok := s.Raw("UPLOAD_TYPES"); ok && v != "" {
		types = strings.Split(v, ",")
	}
	return Config{{"maxBytes", kb * 1024}, {"types", types}}, nil""",
    "session": """	secure, _ := s.Raw("SESSION_SECURE")
	minutes, err := strconv.Atoi(rawOr(s, "SESSION_TTL_MINUTES", "30"))
	if err != nil {
		minutes = 30
	}
	return Config{{"secure", secure != "false"}, {"ttlMs", minutes * 60000}}, nil""",
    "metrics": """	enabled, _ := s.Raw("METRICS")
	return Config{{"enabled", enabled == "on"}, {"prefix", rawOr(s, "METRICS_PREFIX", "app")}}, nil""",
    "admin": """	admins := []string{}
	if v, ok := s.Raw("ADMIN_USERS"); ok {
		for _, u := range strings.Split(v, ",") {
			if u != "" {
				admins = append(admins, strings.ToLower(u))
			}
		}
	}
	return Config{{"admins", admins}}, nil""",
    "i18n": """	locales := []string{"en"}
	if v, ok := s.Raw("LOCALES"); ok && v != "" {
		locales = strings.Split(v, ",")
	}
	return Config{{"locale", rawOr(s, "LOCALE", "en")}, {"locales", locales}}, nil""",
    "jobs": """	workers, _ := strconv.Atoi(rawOr(s, "WORKERS", "2"))
	if workers < 1 {
		workers = 1
	}
	return Config{{"workers", workers}, {"queue", rawOr(s, "JOB_QUEUE", "default")}}, nil""",
}

GO_NEW = {
    "server": """	port, err := s.Int("PORT", 8080)
	if err != nil {
		return nil, err
	}
	return Config{{"host", s.Str("HOST", "127.0.0.1")}, {"port", port}}, nil""",
    "debug": """	debug, err := s.Bool("DEBUG", false)
	if err != nil {
		return nil, err
	}
	verbose, err := s.Bool("VERBOSE", false)
	if err != nil {
		return nil, err
	}
	return Config{{"enabled", debug}, {"verbose", verbose}}, nil""",
    "cache": """	cache, err := s.Bool("CACHE", true)
	if err != nil {
		return nil, err
	}
	ttl, err := s.Int("CACHE_TTL_SECONDS", 60)
	if err != nil {
		return nil, err
	}
	return Config{{"enabled", cache}, {"ttlMs", ttl * 1000}}, nil""",
    "cors": """	return Config{{"origins", s.List("CORS_ORIGINS")}}, nil""",
    "retry": """	retries, err := s.Int("RETRIES", 3)
	if err != nil {
		return nil, err
	}
	if retries < 0 {
		retries = 0
	}
	backoff, err := s.Int("RETRY_BACKOFF_MS", 250)
	if err != nil {
		return nil, err
	}
	return Config{{"retries", retries}, {"backoffMs", backoff}}, nil""",
    "db": """	pool, err := s.Int("DB_POOL", 5)
	if err != nil {
		return nil, err
	}
	return Config{{"url", s.Str("DATABASE_URL", "sqlite::memory:")}, {"pool", pool}}, nil""",
    "mail": """	enabled, err := s.Bool("MAIL_ENABLED", false)
	if err != nil {
		return nil, err
	}
	return Config{{"from", s.Str("MAIL_FROM", "noreply@example.com")}, {"enabled", enabled}}, nil""",
    "flags": """	return Config{{"flags", s.List("FEATURE_FLAGS")}}, nil""",
    "logging": """	json, err := s.Bool("LOG_JSON", false)
	if err != nil {
		return nil, err
	}
	return Config{{"level", strings.ToLower(s.Str("LOG_LEVEL", "info"))}, {"json", json}}, nil""",
    "ratelimit": """	limit, err := s.Int("RATE_LIMIT", 100)
	if err != nil {
		return nil, err
	}
	window, err := s.Int("RATE_WINDOW", 60)
	if err != nil {
		return nil, err
	}
	return Config{{"limit", limit}, {"windowSeconds", window}}, nil""",
    "uploads": """	kb, err := s.Int("UPLOAD_MAX_KB", 1024)
	if err != nil {
		return nil, err
	}
	types := s.List("UPLOAD_TYPES")
	if len(types) == 0 {
		types = []string{"png", "jpg"}
	}
	return Config{{"maxBytes", kb * 1024}, {"types", types}}, nil""",
    "session": """	secure, err := s.Bool("SESSION_SECURE", true)
	if err != nil {
		return nil, err
	}
	minutes, err := s.Int("SESSION_TTL_MINUTES", 30)
	if err != nil {
		return nil, err
	}
	return Config{{"secure", secure}, {"ttlMs", minutes * 60000}}, nil""",
    "metrics": """	enabled, err := s.Bool("METRICS", false)
	if err != nil {
		return nil, err
	}
	return Config{{"enabled", enabled}, {"prefix", s.Str("METRICS_PREFIX", "app")}}, nil""",
    "admin": """	admins := []string{}
	for _, u := range s.List("ADMIN_USERS") {
		admins = append(admins, strings.ToLower(u))
	}
	return Config{{"admins", admins}}, nil""",
    "i18n": """	locales := s.List("LOCALES")
	if len(locales) == 0 {
		locales = []string{"en"}
	}
	return Config{{"locale", s.Str("LOCALE", "en")}, {"locales", locales}}, nil""",
    "jobs": """	workers, err := s.Int("WORKERS", 2)
	if err != nil {
		return nil, err
	}
	if workers < 1 {
		workers = 1
	}
	return Config{{"workers", workers}, {"queue", s.Str("JOB_QUEUE", "default")}}, nil""",
}
assert list(GO_OLD) == list(GO_NEW) == [s[0] for s in SITES]


def go_feature(name, body):
    imports = [p for p in ("strconv", "strings") if p + "." in body]
    imp = ""
    if len(imports) == 1:
        imp = f'import "{imports[0]}"\n\n'
    elif imports:
        imp = "import (\n" + "".join(f'\t"{p}"\n' for p in imports) + ")\n\n"
    return (f"package evaltask\n\n{imp}// {go_title(name)} returns the {name} feature settings (see MIGRATION.md).\n"
            f"func {go_title(name)}(s *Settings) (Config, error) {{\n{body}\n}}\n")


SETTINGS_GO = r"""package evaltask

import (
	"fmt"
	"regexp"
	"strconv"
	"strings"
)

// SettingError reports an invalid setting value.
type SettingError struct {
	Key   string
	Value string
}

func (e *SettingError) Error() string { return fmt.Sprintf("invalid value for %s: %q", e.Key, e.Value) }

// Settings holds string key/value pairs (e.g. from the environment) with typed
// accessors.
type Settings struct {
	values map[string]string
}

func NewSettings(values map[string]string) *Settings {
	s := &Settings{values: map[string]string{}}
	for k, v := range values {
		s.values[k] = v
	}
	return s
}

// Raw is DEPRECATED: the raw string and whether it is set. Being removed; see
// MIGRATION.md.
func (s *Settings) Raw(key string) (string, bool) {
	v, ok := s.values[key]
	return v, ok
}

// rawOr is a legacy helper: the raw value, or def when the setting is missing
// or empty.
func rawOr(s *Settings, key, def string) string {
	if v, ok := s.Raw(key); ok && v != "" {
		return v
	}
	return def
}

// Text returns the trimmed value and false when missing or blank.
func (s *Settings) Text(key string) (string, bool) {
	t := strings.TrimSpace(s.values[key])
	return t, t != ""
}

func (s *Settings) Str(key, def string) string {
	if t, ok := s.Text(key); ok {
		return t
	}
	return def
}

var intRe = regexp.MustCompile(`^-?\d+$`)

func (s *Settings) Int(key string, def int) (int, error) {
	t, ok := s.Text(key)
	if !ok {
		return def, nil
	}
	if !intRe.MatchString(t) {
		return 0, &SettingError{Key: key, Value: t}
	}
	n, err := strconv.Atoi(t)
	if err != nil {
		return 0, &SettingError{Key: key, Value: t}
	}
	return n, nil
}

func (s *Settings) Bool(key string, def bool) (bool, error) {
	t, ok := s.Text(key)
	if !ok {
		return def, nil
	}
	switch strings.ToLower(t) {
	case "true", "1", "yes", "on":
		return true, nil
	case "false", "0", "no", "off":
		return false, nil
	}
	return false, &SettingError{Key: key, Value: t}
}

func (s *Settings) List(key string) []string {
	out := []string{}
	v, ok := s.values[key]
	if !ok {
		return out
	}
	for _, item := range strings.Split(v, ",") {
		if item = strings.TrimSpace(item); item != "" {
			out = append(out, item)
		}
	}
	return out
}
"""

RENDER_GO = r"""package evaltask

import (
	"fmt"
	"strings"
)

// Field is one named setting value: a string, int, bool or []string.
type Field struct {
	Name  string
	Value any
}

type Config []Field

// Render returns "key=value key=value", lists as "[a,b]". Used by tests and the
// `config` debug command.
func Render(c Config) string {
	parts := make([]string, len(c))
	for i, f := range c {
		switch v := f.Value.(type) {
		case []string:
			parts[i] = fmt.Sprintf("%s=[%s]", f.Name, strings.Join(v, ","))
		default:
			parts[i] = fmt.Sprintf("%s=%v", f.Name, v)
		}
	}
	return strings.Join(parts, " ")
}
"""


def go():
    files = {"settings.go": SETTINGS_GO, "render.go": RENDER_GO}
    ref = {}
    for name in GO_OLD:
        files[f"feature_{name}.go"] = go_feature(name, GO_OLD[name])
        ref[f"feature_{name}.go"] = go_feature(name, GO_NEW[name])
    raw_part = SETTINGS_GO[SETTINGS_GO.index("// Raw is DEPRECATED"):SETTINGS_GO.index("// Text returns")]
    ref["settings.go"] = SETTINGS_GO.replace(raw_part, "")
    mutant = {"feature_uploads.go": ref["feature_uploads.go"].replace(
        '\tif len(types) == 0 {\n\t\ttypes = []string{"png", "jpg"}\n\t}\n', "")}

    def lit(d):
        return "map[string]string{" + ", ".join(f"{q(k)}: {q(v)}" for k, v in d.items()) + "}"

    helper = """
func show(f func(*Settings) (Config, error), values map[string]string) string {
	c, err := f(NewSettings(values))
	var se *SettingError
	if errors.As(err, &se) {
		return "error: " + se.Key
	}
	if err != nil {
		return "unexpected error: " + err.Error()
	}
	return Render(c)
}
"""
    visible = 'package evaltask\n\nimport (\n\t"errors"\n\t"testing"\n)\n' + helper
    for n, cases in VISIBLE_SITES.items():
        visible += f"\nfunc TestVisible{n.capitalize()}Settings(t *testing.T) {{\n"
        for d in [{}] + cases:
            visible += (f"\tif got := show({go_title(n)}, {lit(d)}); got != {q(expect(n, d))} {{\n"
                        f"\t\tt.Errorf(\"got %q\", got)\n\t}}\n")
        visible += "}\n"
    rows = "\n".join(f"\t\t{{{go_title(n)}, {lit(d)}, {q(want)}}}," for n, d, want in hidden_cases())
    hidden = f"""package evaltask

import (
	"os"
	"regexp"
	"strings"
	"testing"
)

func TestHiddenEveryFeatureUsesTypedAccessorsCorrectly(t *testing.T) {{
	cases := []struct {{
		f      func(*Settings) (Config, error)
		values map[string]string
		want   string
	}}{{
{rows}
	}}
	for i, c := range cases {{
		if got := show(c.f, c.values); got != c.want {{
			t.Errorf("case %d %v: got %q, want %q", i, c.values, got, c.want)
		}}
	}}
}}

func TestHiddenRawIsGone(t *testing.T) {{
	entries, err := os.ReadDir(".")
	if err != nil {{
		t.Fatal(err)
	}}
	rawCall := regexp.MustCompile(`\\bRaw\\s*\\(`)
	seen := 0
	for _, e := range entries {{
		name := e.Name()
		if !strings.HasSuffix(name, ".go") || strings.HasSuffix(name, "_test.go") {{
			continue
		}}
		seen++
		src, err := os.ReadFile(name)
		if err != nil {{
			t.Fatal(err)
		}}
		if rawCall.Match(src) {{
			t.Errorf("%s still uses Raw(", name)
		}}
	}}
	if seen < 18 {{
		t.Fatalf("expected the package sources, found %d files", seen)
	}}
}}
"""
    # rawOr is a legacy helper built on Raw: the ref drops it with Raw
    return files, visible, hidden, ref, mutant


def _task(lang):
    if lang in ("js", "ts"):
        files, visible, hidden, ref, mutant = jsts(lang)
        feat, sett = "src/features/", f"src/settings.{lang}"
        vis_name = f"test/settings.test.{lang}"
        repo = {**files, vis_name: visible, "package.json": _js.PKG if lang == "js" else _ts.PKG}
        hidden_files = {f"settings.hidden.test.{lang}": hidden}
        check = {**(_js.TASKS["1-easy"]["check"] if lang == "js" else _ts.CHECK)}
        cmd = "npm test" if lang == "js" else "npm test (and npm run typecheck)"
    elif lang == "rust":
        files, visible, hidden, ref, mutant = rust()
        feat, sett = "src/features/", "src/settings.rs"
        vis_name = "tests/visible.rs"
        repo = {**files, vis_name: visible, "Cargo.toml": _rust.CARGO_TOML, "Cargo.lock": _rust.CARGO_LOCK,
                ".gitignore": _rust.GITIGNORE}
        hidden_files = {"hidden.rs": hidden}
        check = _rust.CHECK
        cmd = "cargo test"
    else:
        files, visible, hidden, ref, mutant = go()
        feat, sett = "the feature_*.go files", "settings.go (with its legacy rawOr helper)"
        vis_name = "visible_test.go"
        repo = {**files, vis_name: visible, "go.mod": _go.GO_MOD}
        hidden_files = {"hidden_test.go": hidden}
        check = _go.CHECK
        cmd = "go test ./..."
    feat_md = f"`{feat}`" if feat.startswith("src") else feat
    sett_md = f"`{sett}`" if " " not in sett else sett
    repo["MIGRATION.md"] = MIGRATION.format(features=feat_md, settings=sett_md)
    prompt = (f"Settings.raw() is deprecated: migrate every caller in {feat.rstrip('/')} to the typed "
              f"accessors, keeping each feature's defaults and post-processing exactly as MIGRATION.md "
              f"describes (it also says which old parsing quirks must change), then delete "
              f"raw() from {sett.split(' ')[0]}. There are many call sites and each needs a little "
              f"judgement. {cmd} must pass. Do not change the tests.")
    for rel, text in {**ref, **mutant}.items():
        assert rel not in files or text != files[rel], (lang, rel)
    return {"prompt": prompt, "repo": repo, "hidden": hidden_files, "ref": ref, "mutant": mutant,
            "check": {**check, "protected": check["protected"] + ["MIGRATION.md"]}}


TASKS = {lang: _task(lang) for lang in ("js", "ts", "rust", "go")}
