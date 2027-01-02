//! `/mcp login`, `/mcp logout`, `/browser` and `/computer` in the app, and their `teumi mcp`
//! commands.

use crate::config::{self, McpServerConfig};
use crate::mcp_lineup::{self, McpStart};
use crate::mcp_preset;
use anyhow::{anyhow, bail};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use teumi_core::{McpServerStatus, McpState};
use teumi_mcp::oauth::{App, SignIn, TokenStore};
use teumi_server::{McpAction, McpControl, McpDone, Say};

/// The first Chrome that lets a program join it without a restart.
const CHROME_JOINS: u32 = 144;

const CHROME_SETTING: &str = "chrome://inspect/#remote-debugging";

/// How long the user has for one sign-in of several: the next one waits.
const ONE_OF_SEVERAL: Duration = Duration::from_secs(150);

/// How long a server has to say how it stands.
const CHECK: Duration = Duration::from_secs(45);

const BROWSER_USAGE: &str = "/browser on: your own Chrome, or a separate browser when it cannot \
     join yours; /browser chrome or /browser playwright picks one; /browser off takes it away";

const COMPUTER_USAGE: &str = "/computer on: each run may ask for your screen, mouse and keyboard; \
     /computer off takes that away";

/// Where DeskDive is from, and what it needs on a Mac.
const GET_DESKDIVE: &str = "computer control needs DeskDive, which is not on this machine's PATH. \
     It is a separate open source program: get it from \
     https://github.com/lymvista/DeskDive/releases, check the file against its SHA256SUMS, and run \
     `deskdive doctor`, which names the permissions it still needs. Then /computer on again";

pub fn control(working_dir: PathBuf) -> McpControl {
    McpControl(Arc::new(move |action, name, say| {
        let dir = working_dir.clone();
        Box::pin(async move {
            match action {
                McpAction::Login if name.is_empty() => {
                    let sign_ins = login_all(&dir, say).await?;
                    Ok(McpDone {
                        restart: sign_ins.iter().any(|(_, why)| why.is_none()),
                        sign_ins,
                        ..McpDone::default()
                    })
                }
                McpAction::Login => login(&dir, &name, say).await.map(|(name, text)| McpDone {
                    text,
                    sign_ins: vec![(name, None)],
                    restart: true,
                }),
                McpAction::Logout => logout(&dir, &name).map(|text| McpDone {
                    text,
                    restart: true,
                    ..McpDone::default()
                }),
                McpAction::Browser => {
                    let path = config::config_path()
                        .ok_or_else(|| anyhow!("no home directory: cannot find config.toml"))?;
                    tokio::task::spawn_blocking(move || browser(&path, &name)).await?
                }
                McpAction::Computer => {
                    let path = config::config_path()
                        .ok_or_else(|| anyhow!("no home directory: cannot find config.toml"))?;
                    tokio::task::spawn_blocking(move || computer(&path, &name, || runs("deskdive")))
                        .await?
                }
                McpAction::Reconnect => bail!("nothing to do before the restart"),
            }
        })
    }))
}

/// Whether it has a key of its own, and a sign-in would not count.
pub(crate) fn has_key(server: &McpServerConfig) -> bool {
    let mut headers = server.headers.iter().flatten();
    headers.any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
}

/// An HTTP server the user set up, trusted or brought in.
fn http_server(dir: &Path, name: &str) -> anyhow::Result<McpStart> {
    let lineup = mcp_lineup::of(&config::load(), dir);
    let remote = lineup.start.iter().filter(|s| s.server.url.is_some());
    let remote: Vec<&str> = remote.map(|s| s.name.as_str()).collect();
    let known = match remote.join(", ") {
        names if names.is_empty() => "none is set up".to_string(),
        names => names,
    };
    if name.is_empty() {
        bail!("which server? With a url: {known}");
    }
    let Some(start) = lineup.find(name) else {
        let why = lineup.out.iter().find(|server| server.name == name);
        match why.and_then(teumi_core::other_agents::left_out) {
            Some(why) => bail!("{why}"),
            None => bail!("no MCP server `{name}`. With a url: {known}"),
        }
    };
    if start.server.url.is_none() {
        bail!("`{name}` is a program on this machine: it has no sign-in here");
    }
    if has_key(&start.server) {
        bail!("`{name}` has an Authorization header in its config, which it uses instead");
    }
    Ok(start.clone())
}

/// One sign-in in the browser. `tell` makes the words for its address.
async fn sign_in(
    McpStart { name, server, .. }: &McpStart,
    limit: Option<Duration>,
    tell: impl FnOnce(&str),
) -> anyhow::Result<()> {
    let url = server.url.as_deref().unwrap_or_default();
    let app = App {
        id: server.oauth_client_id.clone(),
        secret: server.oauth_client_secret.clone(),
        redirect: server.oauth_redirect.clone(),
        scope: server.oauth_scope.clone(),
    };
    let sign_in = SignIn::start(name, url, &app).await?;
    let mut address = sign_in.open.clone();
    if let Some(back) = &sign_in.comes_back_to {
        address.push_str(&format!(
            " . If the page there refuses the redirect address, add exactly {back} to your app, or \
             set oauth_redirect to the one it has"
        ));
    }
    tell(&address);
    let store = TokenStore::default_store()?;
    match limit {
        Some(limit) => sign_in.finish_within(&store, true, limit).await,
        None => sign_in.finish(&store, true).await,
    }
}

/// How each of `servers` stands: all are asked at once.
async fn check(servers: Vec<McpStart>) -> Vec<McpServerStatus> {
    let mut asked = tokio::task::JoinSet::new();
    for (at, start) in servers.into_iter().enumerate() {
        asked.spawn(async move {
            let loan = start.loan().await;
            let connect = crate::connect_mcp_server(&start.name, &start.server);
            let connected = tokio::time::timeout(CHECK, connect).await;
            let late = || format!("it did not answer within {} seconds", CHECK.as_secs());
            let connected = connected.unwrap_or_else(|_| Err(anyhow!(late())));
            let mut row = start.row();
            row.state = start.state(connected, 0, &mut Vec::new());
            start.tell_sign_in(&mut row, &loan);
            (at, row)
        });
    }
    let mut rows: Vec<_> = asked.join_all().await;
    rows.sort_by_key(|(at, _)| *at);
    rows.into_iter().map(|(_, row)| row).collect()
}

/// Signs in to every server that waits for it, one after another: one that
/// does not work does not stop the others. Gives each one's name, and the
/// reason for one that did not work.
pub async fn login_all(dir: &Path, say: Say) -> anyhow::Result<Vec<(String, Option<String>)>> {
    say("looking up which servers wait for a sign-in".into());
    let lineup = mcp_lineup::of(&config::load(), dir);
    let remote = |start: &McpStart| start.server.url.is_some() && !has_key(&start.server);
    let mut servers: Vec<McpStart> = lineup.start.into_iter().filter(remote).collect();
    let stand = check(servers.clone()).await;
    let waits = |name: &str| {
        let mut waiting = stand.iter().filter(|row| row.state == McpState::SignIn);
        waiting.any(|row| row.name == name)
    };
    servers.retain(|start| waits(&start.name));
    let mut done = Vec::new();
    for (i, start) in servers.iter().enumerate() {
        let tell = |address: &str| {
            say(format!(
                "{} of {}: sign in to {} in the browser that opens, or say no there to go on. \
                 If none opens: {address}",
                i + 1,
                servers.len(),
                start.name
            ));
        };
        let failed = sign_in(start, Some(ONE_OF_SEVERAL), tell).await.err();
        if failed.is_some() {
            say(format!(
                "{} of {}: no sign-in to {}, the end says why",
                i + 1,
                servers.len(),
                start.name
            ));
        }
        done.push((start.name.clone(), failed.map(|e| format!("{e:#}"))));
    }
    Ok(done)
}

/// `teumi mcp login` with no name: signs in to all, then says how every server
/// stands, a line to each.
pub async fn run_login_all(dir: &Path) -> anyhow::Result<()> {
    let say: Say = Arc::new(|text| println!("{text}"));
    let tried = login_all(dir, say).await?;
    if tried.is_empty() {
        println!("no server waits for a sign-in");
    }
    print_stand(dir, &tried, false).await;
    Ok(())
}

/// How the servers stand, a line to each: with `remote` only those over the
/// network, which starts no program.
pub async fn print_stand(dir: &Path, tried: &[(String, Option<String>)], remote: bool) {
    let mut lineup = mcp_lineup::of(&config::load(), dir);
    lineup
        .start
        .retain(|start| !remote || start.server.url.is_some());
    if lineup.start.is_empty() {
        return;
    }
    println!("\nChecking the MCP servers...");
    let mut rows = check(lineup.start).await;
    let failed = |row: &McpServerStatus| matches!(row.state, McpState::Failed { .. });
    rows.extend(lineup.out.into_iter().filter(failed));
    let width = rows.iter().map(|row| row.name.chars().count()).max();
    let width = width.unwrap_or(0);
    for row in &rows {
        let tried = tried.iter().find(|(name, _)| *name == row.name);
        let note = |open: &str, close: &str| match row.note.is_empty() {
            true => String::new(),
            false => format!("{open}{}{close}", row.note),
        };
        let words = match (&row.state, tried.and_then(|(_, why)| why.as_ref())) {
            (McpState::Ready { tools, .. }, _) => match tools.len() {
                1 => format!("works, 1 tool{}", note(", with ", "")),
                n => format!("works, {n} tools{}", note(", with ", "")),
            },
            (McpState::SignIn, Some(why)) => format!("no sign-in: {why}"),
            (McpState::SignIn, None) => format!("wants a sign-in{}", note(" (", ")")),
            (McpState::Failed { reason }, _) => format!("does not start: {reason}"),
            _ => continue,
        };
        let line = teumi_view::sanitize_display(&format!("{:<width$}  {words}", row.name));
        println!("  {line}");
    }
    let waits = |row: &&McpServerStatus| row.state == McpState::SignIn;
    if tried.is_empty() && rows.iter().any(|row| waits(&row)) {
        println!("\n`teumi mcp login` signs in to every one that wants it, in the browser.");
    }
}

/// Signs in to `name` in the browser, and gives the name it runs under and
/// what to say. `say` tells the address.
pub async fn login(dir: &Path, name: &str, say: Say) -> anyhow::Result<(String, String)> {
    let start = http_server(dir, name)?;
    let name = start.name.clone();
    let tell = |address: &str| {
        say(format!(
            "sign in to {name} in the browser that opens. If none does: {address}"
        ));
    };
    sign_in(&start, None, tell).await?;
    let text = format!("signed in to {name}");
    Ok((name, text))
}

pub fn logout(dir: &Path, name: &str) -> anyhow::Result<String> {
    // One that is no longer set up may still have a sign-in.
    let runs_as = http_server(dir, name).map(|start| start.name);
    let name = match &runs_as {
        Ok(name) => name,
        Err(_) if !name.is_empty() => name,
        Err(error) => bail!("{error}"),
    };
    if TokenStore::default_store()?.remove(name)? {
        // The tokens are gone here; the server's own list of apps is the
        // user's to clean.
        Ok(format!(
            "the sign-in to {name} is forgotten on this machine"
        ))
    } else {
        bail!("there is no sign-in to `{name}`")
    }
}

/// `/browser`: writes or removes the browser's server entry.
fn browser(path: &Path, what: &str) -> anyhow::Result<McpDone> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let has = |name: &str| mcp_preset::has_entry(&text, name);
    let write = |name: &str, about: String| {
        for other in ["chrome", "playwright"] {
            if other != name && has(other) {
                mcp_preset::remove_preset(path, other)?;
            }
        }
        if !has(name) {
            mcp_preset::add_preset(path, name, false)?;
        }
        Ok(McpDone {
            text: about,
            restart: true,
            ..McpDone::default()
        })
    };
    let joins = |version: Option<u32>| version.is_some_and(|v| v >= CHROME_JOINS);
    let own = format!(
        "the agent works in your own Chrome, with the accounts you are signed in to. Once: open \
         {CHROME_SETTING} there and allow remote debugging. Chrome then asks you each time the \
         agent joins"
    );
    let separate = "the agent gets a browser of its own, without your accounts (Playwright)";
    match what.to_ascii_lowercase().as_str() {
        "" => {
            let now = match (has("chrome"), has("playwright")) {
                (true, _) => "the agent uses your own Chrome",
                (_, true) => "the agent has a separate browser (Playwright)",
                _ => "the agent has no browser",
            };
            Ok(McpDone {
                text: format!("{now}. {BROWSER_USAGE}"),
                restart: false,
                ..McpDone::default()
            })
        }
        "off" => {
            let mut gone = false;
            for name in ["chrome", "playwright"] {
                if has(name) {
                    mcp_preset::remove_preset(path, name)?;
                    gone = true;
                }
            }
            Ok(McpDone {
                text: if gone {
                    "the browser is off"
                } else {
                    "the agent has no browser"
                }
                .into(),
                restart: gone,
                ..McpDone::default()
            })
        }
        "on" | "chrome" | "playwright" if !runs("npx") => {
            bail!("the browser needs Node.js (npx), which is not on this machine's PATH")
        }
        "on" => match chrome_version() {
            version if joins(version) => write("chrome", own),
            Some(version) => write(
                "playwright",
                format!(
                    "{separate}: your Chrome is {version}, and joining it needs {CHROME_JOINS} or \
                     newer"
                ),
            ),
            None => write(
                "playwright",
                format!("{separate}: no Chrome was found here"),
            ),
        },
        "chrome" => match chrome_version() {
            Some(version) if !joins(Some(version)) => bail!(
                "your Chrome is {version}, and joining it needs {CHROME_JOINS} or newer. Update \
                 it, or use /browser playwright"
            ),
            _ => write("chrome", own),
        },
        "playwright" => write("playwright", separate.into()),
        _ => bail!("{BROWSER_USAGE}"),
    }
}

/// `/computer`: writes or removes DeskDive's server entry.
fn computer(path: &Path, what: &str, installed: impl FnOnce() -> bool) -> anyhow::Result<McpDone> {
    const NAME: &str = "deskdive";
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let has = mcp_preset::has_entry(&text, NAME);
    let (text, restart) = match (what.to_ascii_lowercase().as_str(), has) {
        ("", true) => (
            format!("a run may ask for your screen. {COMPUTER_USAGE}"),
            false,
        ),
        ("", false) => (format!("no run gets your screen. {COMPUTER_USAGE}"), false),
        ("on", _) => {
            if !installed() {
                bail!("{GET_DESKDIVE}");
            }
            if !has {
                mcp_preset::add_preset(path, NAME, false)?;
            }
            let text = "a run may now ask for your screen: say what you want done there. It asks \
                        you in each run before it looks or clicks, in every mode. Esc stops it. \
                        What it does there is done as you, and rewind does not take it back";
            (text.into(), true)
        }
        ("off", true) => {
            mcp_preset::remove_preset(path, NAME)?;
            ("computer control is off".into(), true)
        }
        ("off", false) => ("no run gets your screen".into(), false),
        _ => bail!("{COMPUTER_USAGE}"),
    };
    Ok(McpDone {
        text,
        restart,
        ..McpDone::default()
    })
}

fn runs(program: &str) -> bool {
    version_of(program).is_some()
}

/// What `program --version` prints.
fn version_of(program: &str) -> Option<String> {
    let output = std::process::Command::new(program)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The major version of the installed (stable) Chrome.
fn chrome_version() -> Option<u32> {
    [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "google-chrome",
        "google-chrome-stable",
    ]
    .iter()
    .find_map(|program| major(&version_of(program)?))
}

/// `Google Chrome 144.0.7500.1` -> 144.
fn major(version: &str) -> Option<u32> {
    version
        .split_whitespace()
        .find_map(|word| word.split_once('.')?.0.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chrome_version_is_read() {
        assert_eq!(major("Google Chrome 144.0.7500.1 beta\n"), Some(144));
        assert_eq!(major("zsh: not found"), None);
    }

    #[test]
    fn the_screen_is_offered_and_taken_away() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let kept = "effort = \"high\"\n";
        std::fs::write(&path, kept).unwrap();
        let act = |what: &str, there: bool| computer(&path, what, || there);
        let now = || act("", true).unwrap().text;
        assert!(now().starts_with("no run gets your screen"));
        let missing = act("on", false).err().unwrap().to_string();
        assert!(missing.contains("needs DeskDive"), "{missing}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), kept);
        assert!(act("please", true).is_err());

        assert!(act("on", true).unwrap().restart);
        let text = std::fs::read_to_string(&path).unwrap();
        let config: config::Config = toml::from_str(&text).unwrap();
        let servers = config.mcp.unwrap().servers;
        assert!(servers["deskdive"].is_screen(), "{text}");
        assert_eq!(servers["deskdive"].screen, Some(true), "{text}");
        assert!(now().starts_with("a run may ask"));
        assert!(act("off", false).unwrap().restart);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), kept);
    }

    #[test]
    fn the_browser_is_switched_and_taken_away() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let kept = "# mine\neffort = \"high\"\n\n[mcp.servers.web]\nurl = \"https://a.test/mcp\"\n";
        std::fs::write(&path, kept).unwrap();
        let act = |what: &str| browser(&path, what);
        assert!(act("")
            .unwrap()
            .text
            .starts_with("the agent has no browser"));
        assert!(act("safari").is_err());
        if !runs("npx") {
            return;
        }
        assert!(act("playwright").unwrap().restart);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(mcp_preset::has_entry(&text, "playwright"), "{text}");
        assert!(act("off").unwrap().restart);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            kept,
            "nothing else changed"
        );
        assert!(!act("off").unwrap().restart);
    }
}
