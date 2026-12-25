//! Keys that stand in a command as they are: `curl -H "Authorization: Bearer
//! ..."`, `API_TOKEN=... ./deploy`. Teumi was never told that these are
//! secrets, unlike the ones of `/secret` ([`crate::secrets`]), so they are
//! known by their shape or by the name before them.
//!
//! For text that leaves for another program, which may keep it. What is hidden
//! can never be a piece of shell: only letters, digits and the few marks that
//! keys are made of go, so a command cannot hide what it does behind one.

use regex::{Captures, Regex};
use serde_json::Value;
use std::sync::OnceLock;

/// What stands where a key was.
pub const MARKER: &str = "[hidden key]";

/// The shortest value that is hidden for the name before it.
const MIN_CHARS: usize = 8;

/// Names whose value is a key: `GITHUB_TOKEN`, `api-key`, `clientSecret`.
const NAMES: &str =
    r"[\w-]*(?:api[_-]?key|access[_-]?key|private[_-]?key|secret|token|passw(?:or)?d)";

/// The characters of a value. None of them starts anything in a shell.
const VALUE: &str = r"[\w+/=.~-]+";

struct Rules {
    /// Known by its shape: the whole match is the key.
    shape: Regex,
    /// Known by what is before it: `lead`, then `key`.
    named: Regex,
    /// The body of a private key file: `lead`, then its lines.
    file: Regex,
    name: Regex,
}

fn rules() -> &'static Rules {
    static RULES: OnceLock<Rules> = OnceLock::new();
    RULES.get_or_init(|| {
        let new = |text: &str| Regex::new(text).expect("a fixed pattern");
        Rules {
            shape: new(concat!(
                r"\b(?:sk-(?:ant|proj|svcacct|or)-[\w-]{16,}",
                r"|sk-\w{20,}",
                r"|[rs]k_live_\w{16,}",
                r"|gh[pousr]_[A-Za-z0-9]{20,}",
                r"|github_pat_\w{20,}",
                r"|glpat-[\w-]{20,}",
                r"|xox[abeoprs]-[A-Za-z0-9-]{10,}",
                r"|npm_[A-Za-z0-9]{36}",
                r"|AIza[\w-]{35}",
                r"|(?:AKIA|ASIA)[A-Z0-9]{16}\b)",
            )),
            named: new(&format!(
                r#"(?i)(?P<lead>\b(?:bearer|basic)[ \t]+|://[^/\s:@'"]*:|(?:\s|^)(?:-u|--user)[ \t=]+["']?[^\s:'"]+:|\b{NAMES}["']?(?:=|[ \t]+=[ \t]*|[ \t]*:[ \t]*)["']?|--{NAMES}[ \t]+["']?)(?P<key>{VALUE})(?P<at>@?)"#
            )),
            file: new(
                r"(?P<lead>-----BEGIN [A-Z ]*PRIVATE KEY-----)(?:(?:\s|\\n)*[A-Za-z0-9+/=]{16,})+",
            ),
            name: new(&format!("(?i)^{NAMES}$")),
        }
    })
}

/// Whether `value`, which stands after `lead`, is a key and not a word, a
/// path or a variable.
fn is_key(lead: &str, value: &str, at: bool) -> bool {
    let lead = lead.to_ascii_lowercase();
    if lead.starts_with("://") {
        return at && !value.contains('/');
    }
    if lead.trim_start().starts_with("-u") || lead.trim_start().starts_with("--user") {
        // `docker run -u 1000:1000` names a group.
        return value.contains(|c: char| !c.is_ascii_digit());
    }
    let long = value.chars().count() >= MIN_CHARS;
    let path = value.starts_with(['/', '.', '~']);
    // `token = next_token` is code; a password can be all letters.
    let sure = lead.contains("passw") || value.contains(|c: char| c.is_ascii_digit());
    long && !path && sure
}

/// `text` with every known key replaced by [`MARKER`]; `None` when it holds
/// none.
pub fn hide_in_text(text: &str) -> Option<String> {
    let rules = rules();
    let text1 = rules.file.replace_all(text, format!("${{lead}}{MARKER}"));
    let text2 = rules.shape.replace_all(&text1, MARKER);
    let text3 = rules.named.replace_all(&text2, |found: &Captures<'_>| {
        let (lead, key, at) = (&found["lead"], &found["key"], &found["at"]);
        if is_key(lead, key, !at.is_empty()) {
            format!("{lead}{MARKER}{at}")
        } else {
            found[0].to_string()
        }
    });
    (text3 != text).then(|| text3.into_owned())
}

/// Hide the keys in every string of `value`, and every string under a name
/// that says it is one (`{"api_key": "..."}`); whether one changed.
pub fn hide_in_value(value: &mut Value) -> bool {
    match value {
        Value::String(text) => match hide_in_text(text) {
            Some(clean) => {
                *text = clean;
                true
            }
            None => false,
        },
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |any, item| hide_in_value(item) | any),
        Value::Object(map) => map.iter_mut().fold(false, |any, (name, item)| {
            let hidden = match item {
                Value::String(text) if rules().name.is_match(name) && is_key(name, text, false) => {
                    *text = MARKER.into();
                    true
                }
                item => hide_in_value(item),
            };
            hidden | any
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Made up, and put together here so that no scanner takes them for real.
    fn key(start: &str) -> String {
        format!("{start}{}", "FAKE0fake1".repeat(4))
    }

    #[test]
    fn a_key_in_a_command_is_hidden_and_the_command_stays_readable() {
        let (ant, gh, plain) = (key("sk-ant-"), key("ghp_"), key(""));
        for (command, want) in [
            (
                format!("curl -H 'x-api-key: {ant}' https://api.acme.dev/v1"),
                "curl -H 'x-api-key: [hidden key]' https://api.acme.dev/v1",
            ),
            (format!("echo {ant} | wc"), "echo [hidden key] | wc"),
            (
                format!("git clone https://x:{gh}@git.acme.dev/a.git"),
                "git clone https://x:[hidden key]@git.acme.dev/a.git",
            ),
            (
                "git clone https://me:short@git.acme.dev/a.git".into(),
                "git clone https://me:[hidden key]@git.acme.dev/a.git",
            ),
            (
                format!("curl -H \"Authorization: Bearer {plain}\" acme.dev"),
                "curl -H \"Authorization: Bearer [hidden key]\" acme.dev",
            ),
            (
                format!("DEPLOY_TOKEN={plain} ./deploy --yes"),
                "DEPLOY_TOKEN=[hidden key] ./deploy --yes",
            ),
            (
                "mysql --password correct-horse -e 'drop table a'".into(),
                "mysql --password [hidden key] -e 'drop table a'",
            ),
            (
                "curl -u me:pw acme.dev".into(),
                "curl -u me:[hidden key] acme.dev",
            ),
            (
                format!("export aws_secret_access_key = {plain}"),
                "export aws_secret_access_key = [hidden key]",
            ),
        ] {
            assert_eq!(hide_in_text(&command).as_deref(), Some(want), "{command}");
        }
    }

    #[test]
    fn ordinary_commands_stay_as_they_are() {
        for command in [
            "cargo test --workspace",
            "grep -rn 'token' src | sort -u",
            "let next_token = parse_token(input);",
            "TOKEN=$(cat ~/.token) ./run",
            "KEY_FILE=/etc/keys/a2 API_KEY=/run/keys/a2 ./run",
            "docker run -u 1000:1000 a",
            "git checkout task-force-for-the-bearer authentication",
            "npm run sk-spinner-of-the-loading-page",
            "curl http://localhost:8080/a@2",
            "git show 0123456789abcdef0123456789abcdef01234567",
        ] {
            assert_eq!(hide_in_text(command), None, "{command}");
        }
    }

    #[test]
    fn nothing_that_runs_can_stand_behind_a_marker() {
        for command in [
            "curl -H 'Authorization: Bearer aaaaaaaaaaa1$(rm -rf ~)'",
            "API_KEY=aaaaaaaaaaa1;rm -rf ~",
            "echo '-----BEGIN PRIVATE KEY-----'\nrm -rf ~",
            "PASSWORD=aaaaaaaaaaa1`rm -rf ~`",
            "PASSWORD= wipe-disk-1 -rm -rf ~",
            "echo --token\nwipe-disk-1 -rm -rf ~",
        ] {
            let shown = hide_in_text(command).unwrap_or_else(|| command.into());
            assert!(shown.contains("rm -rf ~"), "{shown}");
            assert_eq!(command.contains("wipe"), shown.contains("wipe"), "{shown}");
        }
    }

    #[test]
    fn a_key_file_goes_and_what_follows_it_stays() {
        let line = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC";
        let text = format!(
            "cat > k <<X\n-----BEGIN RSA PRIVATE KEY-----\n{line}\n{line}\n-----END RSA PRIVATE KEY-----\nX\nls"
        );
        assert_eq!(
            hide_in_text(&text).unwrap(),
            "cat > k <<X\n-----BEGIN RSA PRIVATE KEY-----[hidden key]\n-----END RSA PRIVATE KEY-----\nX\nls"
        );
    }

    #[test]
    fn arguments_are_cleaned_at_any_depth_and_by_their_name() {
        let mut args = json!({
            "command": format!("echo {}", key("ghp_")),
            "headers": [{"X-Api-Key": key("")}],
            "clientSecret": key(""),
            "max_tokens": 4096,
            "path": "src/token.rs",
        });
        assert!(hide_in_value(&mut args));
        assert_eq!(
            args,
            json!({
                "command": "echo [hidden key]",
                "headers": [{"X-Api-Key": MARKER}],
                "clientSecret": MARKER,
                "max_tokens": 4096,
                "path": "src/token.rs",
            })
        );
        assert!(!hide_in_value(&mut args));
    }
}
