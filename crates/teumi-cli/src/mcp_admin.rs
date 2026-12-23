//! `/mcp login`, `/mcp logout` and `/browser` in the app, and their `teumi mcp`
//! commands.

use crate::{config, mcp_lineup, mcp_preset};
use anyhow::{anyhow, bail};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use teumi_mcp::oauth::{SignIn, TokenStore};
use teumi_server::{McpAction, McpControl, McpDone, Say};

/// The first Chrome that lets a program join it without a restart.
const CHROME_JOINS: u32 = 144;

const CHROME_SETTING: &str = "chrome://inspect/#remote-debugging";

const BROWSER_USAGE: &str = "/browser on: your own Chrome, or a separate browser when it cannot \
     join yours; /browser chrome or /browser playwright picks one; /browser off takes it away";

pub fn control(working_dir: PathBuf) -> McpControl {
    McpControl(Arc::new(move |action, name, say| {
        let dir = working_dir.clone();
        Box::pin(async move {
            match action {
                McpAction::Login => login(&dir, &name, say).await.map(|text| McpDone {
                    text,
                    restart: true,
                }),
                McpAction::Logout => logout(&dir, &name).map(|text| McpDone {
                    text,
                    restart: true,
                }),
                McpAction::Browser => {
                    let path = config::config_path()
                        .ok_or_else(|| anyhow!("no home directory: cannot find config.toml"))?;
                    tokio::task::spawn_blocking(move || browser(&path, &name)).await?
                }
                McpAction::Reconnect => bail!("nothing to do before the restart"),
            }
        })
    }))
}

/// An HTTP server the user set up, trusted or brought in: the name it runs
/// under, its url and its client id.
fn http_server(dir: &Path, name: &str) -> anyhow::Result<(String, String, Option<String>)> {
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
    let (name, server) = (&start.name, &start.server);
    let url = server
        .url
        .clone()
        .ok_or_else(|| anyhow!("`{name}` is a program on this machine: it has no sign-in here"))?;
    let has_key = server.headers.as_ref().is_some_and(|headers| {
        headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("authorization"))
    });
    if has_key {
        bail!("`{name}` has an Authorization header in its config, which it uses instead");
    }
    Ok((name.clone(), url, server.oauth_client_id.clone()))
}

/// Signs in to `name` in the browser. `say` tells the address.
pub async fn login(dir: &Path, name: &str, say: Say) -> anyhow::Result<String> {
    let (name, url, client_id) = http_server(dir, name)?;
    let sign_in = SignIn::start(&name, &url, client_id.as_deref()).await?;
    say(format!(
        "sign in to {name} in the browser that opens. If none does: {}",
        sign_in.open
    ));
    sign_in.finish(&TokenStore::default_store()?, true).await?;
    Ok(format!("signed in to {name}"))
}

pub fn logout(dir: &Path, name: &str) -> anyhow::Result<String> {
    // One that is no longer set up may still have a sign-in.
    let runs_as = http_server(dir, name).map(|(name, ..)| name);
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
