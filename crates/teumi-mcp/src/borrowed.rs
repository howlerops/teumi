//! The sign-ins to MCP servers that the user's other coding agents saved, for
//! a user who said that Teumi may use them.
//!
//! They are only read. An access token is used as long as it holds, for the
//! very address it was given for, and is never renewed: a renewal ends the
//! refresh token that the other agent has, and the two would sign each other
//! out. When one has run out, the other agent renews it the next time it runs,
//! or the user signs Teumi in by itself. Nothing of them is written anywhere,
//! logged or shown.
//!
//! One that was made with an app of the other agent's maker stays theirs: a
//! server whose admin let in Claude Code did not let in Teumi.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::oauth;
use teumi_core::auth::discovery::{claude_code_saved, output_within, Kept};

const CLAUDE_CODE: &str = "Claude Code";
const OH_MY_PI: &str = "oh my pi";

/// They are read again for a token that is missing or has run out, but not
/// for every server at once: macOS may ask the user each time.
const READ_AGAIN: Duration = Duration::from_secs(60);
/// After the user, or macOS, said no.
const ASK_AGAIN: Duration = Duration::from_secs(600);
/// A token that ends sooner is not worth a start.
const HOLDS_SECS: u64 = 60;
const DATABASE_WAIT: Duration = Duration::from_secs(5);

/// What the other agents have for one address.
#[derive(Clone, PartialEq)]
pub enum Loan {
    /// A token that holds, and whose it is.
    Token {
        token: String,
        from: &'static str,
    },
    /// There is one, and it cannot be used: whose, and why.
    Not {
        from: &'static str,
        why: &'static str,
    },
    None,
}

/// Never the token.
impl std::fmt::Debug for Loan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Loan({})", self.words())
    }
}

impl Loan {
    /// Whose sign-in it is, or what is wrong with it.
    pub fn words(&self) -> String {
        match self {
            Self::Token { from, .. } => format!("{from}'s sign-in"),
            Self::Not { from, why } => format!("{from}'s sign-in {why}"),
            Self::None => String::new(),
        }
    }
}

const RAN_OUT: &str = "has run out: it comes back once that has renewed it";
const THEIR_APP: &str = "is for that program's own app there, so Teumi leaves it";
const SEALED: &str = "is encrypted, so Teumi cannot read it";
const SHUT: &str = "could not be looked up: macOS did not let Teumi into the Keychain";

/// One saved sign-in.
struct Saved {
    from: &'static str,
    url: String,
    client_id: String,
    token: Option<String>,
    /// Epoch seconds; `None` when nobody said.
    until: Option<u64>,
}

/// Where the other agents keep them.
pub struct Lenders {
    home: PathBuf,
    /// oh my pi's folder, which has its `agent.db`.
    omp: PathBuf,
    read: Mutex<Option<Read>>,
}

struct Read {
    at: Instant,
    saved: Vec<Saved>,
    /// The Keychain did not let Teumi in.
    shut: bool,
}

impl Read {
    fn find(&self, url: &str, refused: Option<&str>) -> Loan {
        let (from, why) = (CLAUDE_CODE, SHUT);
        match best(&self.saved, url, refused) {
            Loan::None if self.shut => Loan::Not { from, why },
            loan => loan,
        }
    }
}

impl std::fmt::Debug for Lenders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Lenders")
    }
}

impl Lenders {
    pub fn new(home: PathBuf, omp: PathBuf) -> Self {
        Self {
            home,
            omp,
            read: Mutex::new(None),
        }
    }

    /// What there is for the server at `url`. `refused` is a token that the
    /// server just turned down. It may start a program and, on a Mac, wait for
    /// the user's word in the Keychain's window.
    pub fn find(&self, url: &str, refused: Option<&str>) -> Loan {
        let mut last = self.read.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(read) = &*last {
            let loan = read.find(url, refused);
            let wait = if read.shut { ASK_AGAIN } else { READ_AGAIN };
            let lent = refused.is_none() && matches!(loan, Loan::Token { .. });
            if lent || read.at.elapsed() < wait {
                return loan;
            }
        }
        let kept = claude_code_saved(&self.home);
        let shut = matches!(kept, Kept::Shut);
        let mut saved = match kept {
            Kept::Text(text) => in_claude_code(&text),
            _ => Vec::new(),
        };
        saved.extend(oh_my_pi(&self.omp));
        let at = Instant::now();
        let read = last.insert(Read { at, saved, shut });
        read.find(url, refused)
    }

    /// Looks again next time, for a user who just said that Teumi may.
    pub fn forget(&self) {
        *self.read.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// The token that holds longest, else the reason of the first.
fn best(saved: &[Saved], url: &str, refused: Option<&str>) -> Loan {
    let same = |saved: &&Saved| saved.url.trim_end_matches('/') == url.trim_end_matches('/');
    let mut good: Option<(u64, Loan)> = None;
    let mut bad = Loan::None;
    for one in saved.iter().filter(same) {
        let from = one.from;
        let holds = one.until.unwrap_or(u64::MAX);
        let why = if is_their_app(one) {
            THEIR_APP
        } else if let Some(token) = &one.token {
            let lives = holds > oauth::now() + HOLDS_SECS && Some(token.as_str()) != refused;
            if lives {
                if good.as_ref().is_none_or(|(until, _)| *until < holds) {
                    let token = token.clone();
                    good = Some((holds, Loan::Token { token, from }));
                }
                continue;
            }
            RAN_OUT
        } else {
            SEALED
        };
        if bad == Loan::None {
            bad = Loan::Not { from, why };
        }
    }
    good.map_or(bad, |(_, loan)| loan)
}

/// Slack lets in apps that an admin approved, by name. So does a server that
/// takes an address for an app's id.
fn is_their_app(saved: &Saved) -> bool {
    let url = reqwest::Url::parse(&saved.url).ok();
    let host = url.as_ref().and_then(|url| url.host_str()).unwrap_or("");
    host == "slack.com"
        || host.ends_with(".slack.com")
        || saved.client_id.starts_with("https://")
        || oauth::is_of_another_tool(&saved.client_id)
}

fn text(value: &Value, key: &str) -> Option<String> {
    let text = value.get(key).and_then(Value::as_str)?;
    (!text.is_empty()).then(|| text.to_string())
}

/// Epoch seconds out of seconds or milliseconds.
fn seconds(value: &Value) -> Option<u64> {
    let at = value
        .as_u64()
        .or_else(|| value.as_f64().map(|n| n as u64))?;
    Some(if at > 100_000_000_000 { at / 1000 } else { at })
}

/// Claude Code has them beside its own sign-in, which is not looked at: in
/// `~/.claude/.credentials.json`, on a Mac in the Keychain.
fn in_claude_code(saved: &str) -> Vec<Saved> {
    let value: Value = serde_json::from_str(saved).unwrap_or_default();
    let all = value.get("mcpOAuth").and_then(Value::as_object);
    let one = |one: &Value| {
        Some(Saved {
            from: CLAUDE_CODE,
            url: text(one, "serverUrl")?,
            client_id: text(one, "clientId").unwrap_or_default(),
            // One that was begun and not finished has none.
            token: Some(text(one, "accessToken")?),
            until: one.get("expiresAt").and_then(seconds).filter(|at| *at > 0),
        })
    };
    let all = all.into_iter().flat_map(|all| all.values());
    all.filter_map(one).collect()
}

/// oh my pi has them in a database, by the server's address.
fn oh_my_pi(dir: &Path) -> Vec<Saved> {
    let file = dir.join("agent.db");
    if !file.is_file() {
        return Vec::new();
    }
    let ask = |file: &std::ffi::OsStr| {
        let mut ask = std::process::Command::new(sqlite());
        ask.args(["-batch", "-init", "/dev/null", "-readonly", "-json"])
            .arg(file)
            .arg(
                "SELECT * FROM auth_credentials WHERE provider LIKE 'mcp\\_oauth%' ESCAPE '\\' \
                 AND credential_type = 'oauth' AND disabled_cause IS NULL ORDER BY id",
            );
        output_within(ask, DATABASE_WAIT)
    };
    // SQLite puts two files of its own beside a database that nobody has
    // open, even to read it, unless it is told that nothing changes there.
    let log = std::fs::metadata(dir.join("agent.db-wal"));
    let at_rest = log.map_or(true, |log| log.len() == 0);
    let as_it_is = at_rest.then(|| unchanging(&file)).flatten();
    let rows = as_it_is.and_then(|address| ask(address.as_ref()));
    let rows = rows.or_else(|| ask(file.as_os_str()));
    let settings = ["mcp.json", ".mcp.json"].iter().filter_map(|name| {
        let text = std::fs::read_to_string(dir.join(name)).ok()?;
        serde_json::from_str(&text).ok()
    });
    let settings: Vec<Value> = settings.collect();
    rows.map_or_else(Vec::new, |rows| in_oh_my_pi(&rows, &settings))
}

/// `file` as an address that has SQLite make no files.
fn unchanging(file: &Path) -> Option<String> {
    let mut address = reqwest::Url::from_file_path(file).ok()?;
    address.set_query(Some("immutable=1"));
    Some(address.to_string())
}

/// The system's own first: a Mac has it.
fn sqlite() -> &'static str {
    static SQLITE: OnceLock<&str> = OnceLock::new();
    SQLITE.get_or_init(|| match Path::new("/usr/bin/sqlite3").is_file() {
        true => "/usr/bin/sqlite3",
        false => "sqlite3",
    })
}

fn in_oh_my_pi(rows: &str, settings: &[Value]) -> Vec<Saved> {
    let rows: Vec<Value> = serde_json::from_str(rows).unwrap_or_default();
    // An id from before they had the address in them stands in the settings.
    let named = |id: &str| {
        let servers = settings
            .iter()
            .filter_map(|file| file["mcpServers"].as_object());
        let mut servers = servers.flat_map(|servers| servers.values());
        let server = servers.find(|server| server["auth"]["credentialId"] == id)?;
        text(server, "url")
    };
    let address = |id: &str| match id.strip_prefix("mcp_oauth:") {
        Some(rest) => match rest.strip_prefix("profile:") {
            Some(rest) => rest.split_once(':').map(|(_, url)| url.to_string()),
            None => Some(rest.to_string()),
        },
        None => named(id),
    };
    let one = |row: &Value| {
        let url = address(row["provider"].as_str()?)?;
        let sealed = text(row, "salt").is_some();
        let data = row["data"].as_str().filter(|_| !sealed).unwrap_or("{}");
        let data: Value = serde_json::from_str(data).ok()?;
        let guessed = data["expiresInferred"] == true;
        let token = text(&data, "access");
        (sealed || token.is_some()).then(|| Saved {
            from: OH_MY_PI,
            url,
            client_id: text(&data, "clientId").unwrap_or_default(),
            token,
            until: seconds(&data["expires"]).filter(|_| !guessed),
        })
    };
    rows.iter().filter_map(one).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LATER: u64 = 4_000_000_000;

    fn claude(entries: Value) -> String {
        json!({
            "claudeAiOauth": {"accessToken": "not-this-one"},
            "mcpOAuth": entries,
        })
        .to_string()
    }

    fn entry(url: &str, token: &str, until: u64) -> Value {
        json!({
            "serverName": "x", "serverUrl": url, "clientId": "dynamic-1",
            "accessToken": token, "refreshToken": "never", "expiresAt": until * 1000,
        })
    }

    fn token(loan: Loan) -> Option<(String, &'static str)> {
        match loan {
            Loan::Token { token, from } => Some((token, from)),
            _ => None,
        }
    }

    #[test]
    fn a_sign_in_is_used_while_it_holds_and_for_its_own_address() {
        let saved = in_claude_code(&claude(json!({
            "wiki|1": entry("https://wiki.test/mcp", "w", LATER),
            "old|2": entry("https://old.test/mcp", "o", 1_000_000_000),
            "begun|3": {"serverUrl": "https://begun.test/mcp", "accessToken": ""},
        })));
        let find = |url: &str| best(&saved, url, None);
        let wiki = Some(("w".to_string(), CLAUDE_CODE));
        assert_eq!(token(find("https://wiki.test/mcp")), wiki);
        assert_eq!(token(find("https://wiki.test/mcp/")), wiki);
        assert_eq!(find("https://wiki.test/other"), Loan::None);
        assert_eq!(find("https://begun.test/mcp"), Loan::None);
        let old = find("https://old.test/mcp");
        assert!(old.words().starts_with("Claude Code's sign-in has run out"));
        // The server turned it down.
        let refused = best(&saved, "https://wiki.test/mcp", Some("w"));
        assert!(matches!(refused, Loan::Not { why: RAN_OUT, .. }));
        assert!(!format!("{:?}", find("https://wiki.test/mcp")).contains("w\""));
        assert!(in_claude_code("not json").is_empty());
    }

    #[test]
    fn a_sign_in_of_the_other_programs_own_app_stays_theirs() {
        let mut fixed = entry("https://docs.test/mcp", "d", LATER);
        fixed["clientId"] = "https://claude.test/client-metadata".into();
        let saved = in_claude_code(&claude(json!({
            "slack|1": entry("https://mcp.slack.com/mcp", "s", LATER),
            "docs|2": fixed,
        })));
        for url in ["https://mcp.slack.com/mcp", "https://docs.test/mcp"] {
            let loan = best(&saved, url, None);
            assert!(matches!(loan, Loan::Not { why: THEIR_APP, .. }), "{loan:?}");
        }
    }

    #[test]
    fn oh_my_pi_has_them_by_address() {
        let data = |access: &str, until: u64| {
            json!({"access": access, "refresh": "never", "expires": until * 1000}).to_string()
        };
        let rows = json!([
            {"provider": "mcp_oauth:profile:default:https://a.test/mcp?x=1", "salt": null,
             "data": data("a", LATER)},
            {"provider": "mcp_oauth:https://b.test/mcp", "data": data("b", LATER)},
            {"provider": "mcp_oauth_12_ab", "data": data("c", LATER)},
            {"provider": "mcp_oauth:https://d.test/mcp", "salt": "zz", "data": "sealed"},
        ])
        .to_string();
        let settings = [json!({"mcpServers": {"c": {
            "url": "https://c.test/mcp", "auth": {"type": "oauth", "credentialId": "mcp_oauth_12_ab"},
        }}})];
        let saved = in_oh_my_pi(&rows, &settings);
        let find = |url: &str| best(&saved, url, None);
        for (url, want) in [
            ("a.test/mcp?x=1", "a"),
            ("b.test/mcp", "b"),
            ("c.test/mcp", "c"),
        ] {
            let found = token(find(&format!("https://{url}")));
            assert_eq!(found, Some((want.to_string(), OH_MY_PI)));
        }
        let sealed = find("https://d.test/mcp");
        assert!(
            matches!(sealed, Loan::Not { why: SEALED, .. }),
            "{sealed:?}"
        );
    }

    #[test]
    fn the_database_is_read_and_stays_as_it_is() {
        let dir = std::env::temp_dir().join(format!("teumi omp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("agent.db");
        let row = json!({"access": "a", "expires": LATER * 1000}).to_string();
        let made = std::process::Command::new(sqlite())
            .arg(&file)
            .arg(format!(
                "PRAGMA journal_mode = WAL; CREATE TABLE auth_credentials (id INTEGER PRIMARY KEY, provider TEXT, \
                 credential_type TEXT, data TEXT, salt TEXT, disabled_cause TEXT); \
                 INSERT INTO auth_credentials VALUES \
                 (1, 'mcp_oauth:https://a.test/mcp', 'oauth', '{row}', NULL, NULL), \
                 (2, 'anthropic', 'oauth', '{{}}', NULL, NULL), \
                 (3, 'mcp_oauth:https://gone.test/mcp', 'oauth', '{row}', NULL, 'gone');"
            ))
            .status();
        if made.is_ok_and(|status| status.success()) {
            let files = || std::fs::read_dir(&dir).unwrap().count();
            let before = (std::fs::read(&file).unwrap(), files());
            let lenders = Lenders::new(dir.join("no-home"), dir.clone());
            let saved = oh_my_pi(&lenders.omp);
            assert_eq!(saved.len(), 1);
            assert_eq!(saved[0].url, "https://a.test/mcp");
            assert_eq!((std::fs::read(&file).unwrap(), files()), before);
        } else {
            eprintln!("skipped: no sqlite3 here");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
