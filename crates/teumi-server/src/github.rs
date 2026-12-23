//! What Teumi itself asks GitHub for: its release notes (`/release-notes`)
//! and its issues (`/feedback`). Reading needs no account. Posting an issue
//! or a comment goes through the user's own `gh`; without one the browser
//! opens with everything filled in.

use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use teumi_protocol::{FeedbackMatch, Payload};

const REPO: &str = "howlerops/teumi";
const API: &str = "https://api.github.com";
const WAIT: Duration = Duration::from_secs(15);
/// Issues looked through for one that says the same: the latest to change.
const ISSUES: usize = 100;
/// Matches offered.
const MATCHES: usize = 4;
/// The share of the words that count which an issue must have in common.
const ALIKE: f64 = 0.35;
const TITLE_CHARS: usize = 72;
/// GitHub takes 65,536 characters; a link takes far fewer.
const FEEDBACK_CHARS: usize = 8_000;
const LINK_CHARS: usize = 4_000;

async fn get<T: serde::de::DeserializeOwned>(path: &str) -> Result<T, String> {
    let ask = async {
        reqwest::Client::builder()
            .user_agent("teumi")
            .timeout(WAIT)
            .build()?
            .get(format!("{API}{path}"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    };
    ask.await
        .map_err(|e: reqwest::Error| match e.status().map(|s| s.as_u16()) {
            Some(403 | 429) => "GitHub takes no more questions from here for now".to_string(),
            Some(code) => format!("GitHub answered {code}"),
            None => "GitHub cannot be reached".to_string(),
        })
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    published_at: Option<String>,
    body: Option<String>,
}

/// The latest releases and what each changed.
pub async fn release_notes() -> Result<Payload, String> {
    let releases: Vec<Release> = get(&format!("/repos/{REPO}/releases?per_page=10")).await?;
    Ok(Payload::Page {
        title: "release notes".into(),
        text: notes_text(&releases, env!("CARGO_PKG_VERSION")),
    })
}

fn notes_text(releases: &[Release], current: &str) -> String {
    let mut out = String::new();
    for release in releases {
        out.push_str(&format!("# {}", release.tag_name));
        let day = release.published_at.as_deref().and_then(|at| at.get(..10));
        if let Some(day) = day {
            out.push_str(&format!("  {day}"));
        }
        if release.tag_name.trim_start_matches('v') == current {
            out.push_str("  (this version)");
        }
        out.push('\n');
        let mut seen = HashSet::new();
        for line in release.body.as_deref().unwrap_or_default().lines() {
            let line = note_line(line);
            // GitHub's own frame around its generated notes.
            let frame = line.is_empty()
                || line == "## What's Changed"
                || line.starts_with("**Full Changelog**");
            // Notes generated twice for one tag say everything twice.
            if !frame && seen.insert(line.clone()) {
                out.push_str(&line);
                out.push('\n');
            }
        }
        out.push('\n');
    }
    out
}

/// `* Fix it by @a in https://github.com/o/r/pull/7` as `- Fix it (#7)`.
fn note_line(line: &str) -> String {
    let line = line.trim_end();
    let Some(item) = line.strip_prefix("* ") else {
        return line.to_string();
    };
    let short = item.rsplit_once(" by @").and_then(|(what, rest)| {
        let number = rest.rsplit_once("/pull/")?.1;
        number.parse::<u32>().ok()?;
        Some(format!("- {what} (#{number})"))
    });
    short.unwrap_or_else(|| format!("- {item}"))
}

#[derive(Clone, Deserialize)]
struct Issue {
    number: u32,
    title: String,
    body: Option<String>,
    state: String,
}

/// What `/feedback` would post, and the issues that may say it already.
/// Posts nothing.
pub async fn feedback(text: &str) -> Result<Payload, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("say what is wrong or missing: /feedback <text>".into());
    }
    if text.chars().count() > FEEDBACK_CHARS {
        return Err(format!("feedback is at most {FEEDBACK_CHARS} characters"));
    }
    #[derive(Deserialize)]
    struct Found {
        items: Vec<Issue>,
    }
    let search = format!("/search/issues?q=repo:{REPO}+is:issue&sort=updated&per_page={ISSUES}");
    let found: Result<Found, String> = get(&search).await;
    let (issues, note) = match found {
        Ok(found) => (found.items, None),
        // Better a duplicate than a report lost.
        Err(why) => (
            Vec::new(),
            Some(format!("could not look for issues like it: {why}")),
        ),
    };
    let (title, body) = draft(text);
    Ok(Payload::FeedbackDraft {
        matches: alike(text, &issues),
        title,
        body,
        can_post: signed_in().await,
        note,
    })
}

/// The issue as it would be posted: the first sentence, and all of it with
/// what it takes to place a bug.
fn draft(text: &str) -> (String, String) {
    let first = text.lines().next().unwrap_or_default().trim();
    let sentence = first
        .find(". ")
        .map_or(first, |end| &first[..end])
        .trim_end_matches('.');
    let title = if sentence.chars().count() > TITLE_CHARS {
        let cut: String = sentence.chars().take(TITLE_CHARS).collect();
        let cut = cut
            .rsplit_once(' ')
            .map_or(cut.as_str(), |(words, _)| words);
        format!("{cut}...")
    } else {
        sentence.to_string()
    };
    let body = format!(
        "{text}\n\n---\nSent with /feedback from Teumi {} ({}, {}).",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    (title, body)
}

/// The issues that share enough of the words that matter, best first. A word
/// that many issues use says little, so each weighs by how rare it is.
fn alike(text: &str, issues: &[Issue]) -> Vec<FeedbackMatch> {
    let said = words(text);
    let theirs: Vec<HashSet<String>> = issues
        .iter()
        .map(|issue| {
            let body = issue.body.as_deref().unwrap_or_default();
            words(&format!("{} {body}", issue.title))
        })
        .collect();
    let mut uses: HashMap<&str, usize> = HashMap::new();
    for word in theirs.iter().flatten() {
        *uses.entry(word).or_default() += 1;
    }
    let weight = |word: &String| {
        let uses = uses.get(word.as_str()).copied().unwrap_or(0);
        ((1 + issues.len()) as f64 / (1 + uses) as f64).ln() + 0.2
    };
    let all: f64 = said.iter().map(weight).sum();
    let mut scored: Vec<(f64, &Issue)> = issues
        .iter()
        .zip(&theirs)
        .map(|(issue, theirs)| {
            let title = words(&issue.title);
            let shared: f64 = said.intersection(theirs).map(weight).sum();
            // A short title that is all there counts as much as a long body.
            let named: f64 = title.intersection(&said).map(weight).sum();
            let title_all: f64 = title.iter().map(weight).sum();
            let score = (shared / all.max(f64::MIN_POSITIVE))
                .max(named / title_all.max(f64::MIN_POSITIVE) * 0.8);
            (score, issue)
        })
        .filter(|(score, _)| *score >= ALIKE)
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    scored
        .into_iter()
        .take(MATCHES)
        .map(|(_, issue)| FeedbackMatch {
            number: issue.number,
            title: teumi_view::sanitize_display(&issue.title),
            open: issue.state == "open",
        })
        .collect()
}

/// The words that carry meaning, plurals and endings cut so that `crashes`
/// and `crashed` meet.
fn words(text: &str) -> HashSet<String> {
    const EMPTY: &[&str] = &[
        "the", "and", "for", "that", "this", "with", "from", "when", "not", "but", "are", "was",
        "has", "have", "does", "should", "would", "could", "can", "cannot", "its", "you", "your",
        "teumi", "modron", "sent", "feedback", "please", "there", "then", "than", "into", "just",
        "like", "want", "what", "which", "will", "after", "before",
    ];
    text.split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|word| word.chars().count() > 2 && !EMPTY.contains(&word.as_str()))
        .map(|word| {
            for end in ["ing", "ed", "es", "s"] {
                if let Some(stem) = word.strip_suffix(end) {
                    if stem.chars().count() > 3 {
                        return stem.to_string();
                    }
                }
            }
            word
        })
        .collect()
}

fn gh(args: &[&str]) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("gh");
    command
        .args(args)
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    command
}

async fn signed_in() -> bool {
    let asked = tokio::time::timeout(WAIT, gh(&["auth", "token"]).output()).await;
    matches!(asked, Ok(Ok(out)) if out.status.success())
}

/// Posts what the user picked: a new issue, or a comment on `issue`. Without
/// `gh` the browser opens where they can. A line for the user either way.
pub async fn send_feedback(title: &str, body: &str, issue: Option<u32>) -> Result<Payload, String> {
    let said = |text: String| Ok(Payload::Note { text });
    if !signed_in().await {
        let link = link(title, body, issue);
        return if teumi_core::auth::open_browser(&link) {
            said("the browser has it filled in: post it there".into())
        } else {
            said(format!("post it here: {link}"))
        };
    }
    let path = match issue {
        Some(number) => format!("repos/{REPO}/issues/{number}/comments"),
        None => format!("repos/{REPO}/issues"),
    };
    let (title, body) = (format!("title={title}"), format!("body={body}"));
    let mut args = vec!["api", "-X", "POST", &path, "-f", &body];
    if issue.is_none() {
        args.extend(["-f", &title]);
    }
    let out = tokio::time::timeout(WAIT, gh(&args).output())
        .await
        .map_err(|_| "GitHub did not answer in time; look there before you send it again")?
        .map_err(|e| format!("cannot run gh: {e}"))?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        let why = teumi_view::sanitize_display(why.lines().last().unwrap_or("no reason given"));
        return Err(format!("GitHub did not take it: {why}"));
    }
    let url = serde_json::from_slice::<serde_json::Value>(&out.stdout)
        .ok()
        .and_then(|posted| posted["html_url"].as_str().map(str::to_string))
        .unwrap_or_default();
    said(format!("posted: {url}"))
}

/// Where the user can post it by hand.
fn link(title: &str, body: &str, issue: Option<u32>) -> String {
    let base = format!("https://github.com/{REPO}/issues");
    match issue {
        Some(number) => format!("{base}/{number}"),
        None => {
            let body: String = body.chars().take(LINK_CHARS).collect();
            reqwest::Url::parse_with_params(
                &format!("{base}/new"),
                [("title", title), ("body", &body)],
            )
            .map_or(base, String::from)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_notes_are_short_and_say_which_version_runs() {
        let release = |tag: &str, body: &str| Release {
            tag_name: tag.into(),
            published_at: Some("2026-12-22T18:35:20Z".into()),
            body: Some(body.into()),
        };
        let twice = "## What's Changed\n* Fix it by @a in https://github.com/o/r/pull/7\n\n\
                     **Full Changelog**: https://github.com/o/r/compare/a...b\n\
                     ## What's Changed\n* Fix it by @a in https://github.com/o/r/pull/7";
        let text = notes_text(
            &[
                release("v0.1.9", twice),
                release("v0.1.8", "By hand.\r\n* A thing"),
            ],
            "0.1.8",
        );
        assert_eq!(
            text,
            "# v0.1.9  2026-12-22\n- Fix it (#7)\n\n\
             # v0.1.8  2026-12-22  (this version)\nBy hand.\n- A thing\n\n"
        );
    }

    fn issue(number: u32, title: &str, body: &str) -> Issue {
        Issue {
            number,
            title: title.into(),
            body: Some(body.into()),
            state: if number == 3 { "closed" } else { "open" }.into(),
        }
    }

    #[test]
    fn only_issues_about_the_same_thing_are_offered() {
        let issues = [
            issue(1, "Scrolling jumps to the top while a task runs", ""),
            issue(
                2,
                "Add a light theme for the web app",
                "The web app is dark.",
            ),
            issue(
                3,
                "Clipboard: /copy does nothing over ssh",
                "I run it over ssh.",
            ),
            issue(4, "The app crashes when the window gets small", ""),
        ];
        let numbers = |text: &str| -> Vec<u32> {
            alike(text, &issues)
                .iter()
                .map(|found| found.number)
                .collect()
        };
        assert_eq!(
            numbers("when a task is running the scroll jumps to the top"),
            [1]
        );
        assert_eq!(numbers("copy over ssh does not reach my clipboard"), [3]);
        assert_eq!(numbers("crashed after I made the window small"), [4]);
        assert!(numbers("let me sign in with a passkey").is_empty());
        assert!(!alike("clipboard copy over ssh", &issues)[0].open);
        assert!(alike("anything", &[]).is_empty());
    }

    #[test]
    fn the_draft_has_a_short_title_and_all_of_the_text() {
        let (title, body) = draft("Copy fails over ssh. It says nothing.\nI use tmux.");
        assert_eq!(title, "Copy fails over ssh");
        assert!(body.starts_with("Copy fails over ssh. It says nothing.\nI use tmux.\n\n---\n"));
        assert!(body.contains(env!("CARGO_PKG_VERSION")));
        let (title, _) = draft(&"word ".repeat(40));
        assert!(title.ends_with("word...") && title.chars().count() <= TITLE_CHARS + 3);
        let link = link("a & b", "x\ny", None);
        assert_eq!(
            link,
            "https://github.com/howlerops/teumi/issues/new?title=a+%26+b&body=x%0Ay"
        );
    }
}
