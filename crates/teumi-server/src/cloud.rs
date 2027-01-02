//! `/cloud`: runs in the owner's cloud, through the bridge (`/api/host/runs`
//! and `/api/host/schedules`). A run is `teumi serve` in a container of its
//! own that cloned the repository from GitHub. It starts with a task, or with
//! a session of this computer; what it did comes back as a handoff
//! (docs/HANDOFF.md), which the host does ([`HandoffControl`]).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use jiff::{Timestamp, Zoned};
use serde::Deserialize;
use serde_json::{json, Value};
use teumi_core::SessionId;
use teumi_protocol::Payload;
use teumi_view::{sanitize_display, short};

use crate::dispatch::ServerState;
use crate::mcp::Say;
use crate::rc::{bridge_http_base, check_bridge_transport, HOST_TOKEN_ENV};

/// Time the bridge gets to answer; a stop waits for the run's handoff.
const ANSWER: Duration = Duration::from_secs(30);
const STOP_ANSWER: Duration = Duration::from_secs(75);
/// Time one git command gets.
const GIT_LIMIT: Duration = Duration::from_secs(60);
/// Runs the page lists.
const ROWS: usize = 15;
/// Characters of a task shown.
const TASK_CHARS: usize = 80;
/// Characters of a run's id shown and asked for.
const ID_CHARS: usize = 8;

const PUBLIC: &str = "--public";
const NO_BRIDGE: &str = "no bridge yet: put its address into config.toml (`[cloud]`, `bridge = \
                         \"wss://...\"`) and restart";
const USAGE: &str =
    "/cloud <task> starts it in the cloud, /cloud move sends this session there and \
                     /cloud back brings it home. A task that begins with one of those words: \
                     /cloud task <task>";

/// The parts of a move that are the host's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandoffStep {
    /// Push the session and its folder; the answer is the ref.
    Export,
    /// Fetch them and go on from there; the answer says what changed.
    Import,
    /// The session stays here after all.
    Reclaim,
}

type HandoffFn = dyn Fn(HandoffStep, SessionId, &Path) -> anyhow::Result<String> + Send + Sync;

/// Moves a session between hosts (set by `teumi serve`). It blocks.
#[derive(Clone)]
pub struct HandoffControl(pub Arc<HandoffFn>);

impl std::fmt::Debug for HandoffControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HandoffControl")
    }
}

/// What the user typed after `/cloud`.
#[derive(Debug, PartialEq, Eq)]
enum Ask<'a> {
    Task(&'a str),
    /// Send the session, with a message to go on with.
    Move(&'a str),
    /// Bring a run's session here: the one of this id, or this session.
    Back(&'a str),
    Stop(&'a str),
    Wake(&'a str),
    Schedule(&'a str),
    ScheduleOff(&'a str),
}

/// The request, and whether the user is fine with a public repository.
fn parse(text: &str) -> Result<(Ask<'_>, bool), String> {
    let text = text.trim();
    let (text, public) = match text.strip_prefix(PUBLIC) {
        Some(rest) if rest.is_empty() || rest.starts_with(char::is_whitespace) => {
            (rest.trim_start(), true)
        }
        _ => (text, false),
    };
    let (word, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let rest = rest.trim();
    let one = !rest.contains(char::is_whitespace);
    let ask = match word {
        "move" if rest.is_empty() => Ask::Move(""),
        "move:" => Ask::Move(rest),
        "back" if one => Ask::Back(rest),
        "stop" if one && !rest.is_empty() => Ask::Stop(rest),
        "wake" if one && !rest.is_empty() => Ask::Wake(rest),
        "schedule" => match rest.split_once(char::is_whitespace) {
            Some(("off", id)) if !id.trim().contains(char::is_whitespace) => {
                Ask::ScheduleOff(id.trim())
            }
            _ => Ask::Schedule(rest),
        },
        "task" if !rest.is_empty() => Ask::Task(rest),
        // Never guess between a task and the session itself.
        "" | "move" | "back" | "stop" | "wake" | "task" => return Err(USAGE.into()),
        _ => Ask::Task(text),
    };
    Ok((ask, public))
}

#[derive(Debug, Deserialize)]
struct Run {
    id: String,
    repo: String,
    branch: Option<String>,
    state: String,
    reason: Option<String>,
    created_at: String,
    session_url: Option<String>,
    session_id: Option<SessionId>,
    #[serde(default)]
    title: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Planned {
    id: String,
    repo: String,
    task: String,
    next_at: Option<String>,
    every_minutes: Option<u32>,
    problem: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Listed {
    runs: Vec<Run>,
    #[serde(default)]
    schedules: Vec<Planned>,
}

/// Why the bridge did not do it.
enum Refused {
    /// It said so.
    Said(String),
    /// No answer: it may have done it.
    Silent(String),
}

impl From<Refused> for String {
    fn from(refused: Refused) -> String {
        match refused {
            Refused::Said(text) | Refused::Silent(text) => text,
        }
    }
}

/// The owner's bridge.
struct Bridge {
    base: String,
    token: String,
    client: reqwest::Client,
}

impl Bridge {
    fn of(state: &ServerState) -> Result<Self, String> {
        let base = state.bridge_base.as_deref().ok_or(NO_BRIDGE)?;
        let token = teumi_core::brand::env_var(HOST_TOKEN_ENV)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                format!(
                    "{HOST_TOKEN_ENV} is not set: put the bridge's HOST_TOKEN into ~/.config/teumi/env \
                     and restart"
                )
            })?;
        check_bridge_transport(base).map_err(|e| e.to_string())?;
        Ok(Self {
            base: bridge_http_base(base).map_err(|e| e.to_string())?,
            token,
            client: reqwest::Client::new(),
        })
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        limit: Duration,
    ) -> Result<Value, Refused> {
        let mut request = self
            .client
            .request(method, format!("{}/api/host/{path}", self.base))
            .bearer_auth(&self.token)
            .timeout(limit);
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(body.to_string());
        }
        let silent = |e: reqwest::Error| {
            Refused::Silent(format!("the bridge did not answer: {}", e.without_url()))
        };
        let answer = request.send().await.map_err(silent)?;
        let status = answer.status();
        let text = answer.text().await.map_err(silent)?;
        if status.is_success() {
            return Ok(serde_json::from_str(&text).unwrap_or(Value::Null));
        }
        let said = short(&sanitize_display(text.trim()), 200);
        Err(Refused::Said(match status.as_u16() {
            401 => {
                format!("the bridge refused {HOST_TOKEN_ENV}: it is not the bridge's HOST_TOKEN")
            }
            404 if text.trim() == "not found" => {
                "this bridge is older than Teumi and cannot do that: deploy cloud/bridge again"
                    .into()
            }
            _ => format!("the bridge said: {said}"),
        }))
    }

    async fn list(&self) -> Result<Listed, String> {
        let answer = self
            .call(reqwest::Method::GET, "runs", None, ANSWER)
            .await?;
        serde_json::from_value(answer).map_err(|e| format!("an answer Teumi cannot read: {e}"))
    }

    async fn start(&self, body: Value) -> Result<Run, Refused> {
        let answer = self
            .call(reqwest::Method::POST, "runs", Some(body), ANSWER)
            .await?;
        serde_json::from_value(answer)
            .map_err(|e| Refused::Silent(format!("an answer Teumi cannot read: {e}")))
    }

    async fn act(&self, run: &Run, action: &str) -> Result<Run, String> {
        let path = format!("runs/{}/{action}", run.id);
        let answer = self
            .call(reqwest::Method::POST, &path, None, STOP_ANSWER)
            .await?;
        serde_json::from_value(answer).map_err(|e| format!("an answer Teumi cannot read: {e}"))
    }
}

pub(crate) async fn act(
    state: Arc<ServerState>,
    session: Option<SessionId>,
    text: String,
    say: Say,
) -> Result<Payload, String> {
    let (ask, public) = parse(&text)?;
    let bridge = Bridge::of(&state)?;
    let folder = crate::dispatch::session_dir(&state, session);
    let text = match ask {
        Ask::Task(task) => {
            let from = source(&folder, public).await?;
            let (branch, left) = from.pushed_branch().await?;
            let run = bridge
                .start(json!({ "repo": from.repo, "branch": branch, "task": task }))
                .await?;
            format!("{}{left}", started(&run)?)
        }
        Ask::Move(message) => {
            let session = session.ok_or("no session to move yet")?;
            say(
                "sending this session and its folder to GitHub, then starting the cloud run".into(),
            );
            move_out(&state, &bridge, session, message, public).await?
        }
        Ask::Back(id) => {
            let runs = bridge.list().await?.runs;
            let run = if id.is_empty() {
                let session = session.ok_or(USAGE)?;
                runs.into_iter()
                    .find(|run| run.session_id == Some(session))
                    .ok_or("this session is not in the cloud: /cloud lists the runs")?
            } else {
                pick(runs, id)?
            };
            say("stopping the cloud run and fetching its work (up to a minute)".into());
            bring_back(&state, &bridge, &run, session).await?
        }
        Ask::Stop(id) => {
            let run = bridge
                .act(&pick(bridge.list().await?.runs, id)?, "stop")
                .await?;
            match run.reason {
                Some(reason) => return Err(sanitize_display(&reason)),
                None => format!("stopped; /cloud back {} brings its work here", tag(&run.id)),
            }
        }
        Ask::Wake(id) => {
            let run = pick(bridge.list().await?.runs, id)?;
            started(&bridge.act(&run, "wake").await?)?
        }
        Ask::Schedule(text) => {
            let now = Zoned::now();
            let wire = crate::when::read_schedule(text, &now, None, None)
                .map_err(|e| e.replace("/schedule", "/cloud schedule"))?;
            let from = source(&folder, public).await?;
            let (branch, left) = from.pushed_branch().await?;
            let at = i64::try_from(wire.next_at_unix).unwrap_or(i64::MAX);
            let at = Timestamp::from_second(at).map_err(|e| e.to_string())?;
            let zone = now.time_zone().iana_name().unwrap_or("UTC");
            let body = json!({
                "repo": from.repo, "branch": branch, "task": wire.prompt, "at": at.to_string(),
                "every_minutes": wire.every_minutes, "zone": zone,
            });
            bridge
                .call(reqwest::Method::POST, "schedules", Some(body), ANSWER)
                .await?;
            format!(
                "the cloud starts it {}{}; it needs no computer of yours{left}",
                crate::when::shown(wire.next_at_unix, &now),
                every(wire.every_minutes)
            )
        }
        Ask::ScheduleOff(id) => {
            let all = bridge.list().await?.schedules;
            let mut found = all.iter().filter(|one| one.id.starts_with(id));
            let (Some(one), None) = (found.next(), found.next()) else {
                return Err(format!("no schedule {id}: /cloud lists them"));
            };
            let path = format!("schedules/{}", one.id);
            bridge
                .call(reqwest::Method::DELETE, &path, None, ANSWER)
                .await?;
            format!("off: {}", short(&sanitize_display(&one.task), TASK_CHARS))
        }
    };
    Ok(Payload::Note { text })
}

/// The `/cloud` page: the runs, the schedules and the commands.
pub(crate) async fn page(state: &ServerState) -> Result<String, String> {
    match Bridge::of(state) {
        Ok(bridge) => Ok(page_of(&bridge.list().await?, &Zoned::now())),
        Err(missing) => Ok(format!("# Not set up\n{missing}\n\n{HELP}")),
    }
}

/// The run whose id starts with `id`.
fn pick(runs: Vec<Run>, id: &str) -> Result<Run, String> {
    let mut found = runs.into_iter().filter(|run| run.id.starts_with(id));
    match (found.next(), found.next()) {
        (Some(run), None) => Ok(run),
        (Some(_), Some(_)) => Err(format!("several runs start with {id}: give more of the id")),
        _ => Err(format!("no run {id}: /cloud lists them")),
    }
}

fn tag(id: &str) -> &str {
    id.get(..ID_CHARS).unwrap_or(id)
}

fn started(run: &Run) -> Result<String, String> {
    if run.state == "failed" {
        let reason = run.reason.as_deref().unwrap_or("it did not start");
        return Err(format!(
            "the cloud run failed: {}",
            sanitize_display(reason)
        ));
    }
    Ok(format!(
        "cloud run {} is starting on {}; /cloud shows how it goes",
        tag(&run.id),
        sanitize_display(&run.repo)
    ))
}

async fn move_out(
    state: &Arc<ServerState>,
    bridge: &Bridge,
    session: SessionId,
    message: &str,
    public: bool,
) -> Result<String, String> {
    let handle = crate::side::known(state, session).await?;
    // Nothing may write to the session or its folder until it is away.
    let _fence = handle
        .fence_for_rewind()
        .map_err(|e| e.replace("then rewind", "then move it"))?;
    handle.no_subtasks()?;
    if !teumi_core::jobs::running(session).is_empty() {
        return Err("a background command still runs: wait for it, or stop it in /tasks".into());
    }
    let dir = handle.working_dir();
    let from = source(&dir, public).await?;
    // Asked first, so that a refusal leaves everything as it is.
    bridge.list().await?;
    let sent = handoff(state, HandoffStep::Export, session, &dir).await?;
    let body = json!({
        "repo": from.repo,
        "branch": from.remote_branch().await?.unwrap_or_default(),
        "handoff_ref": sent.trim_start_matches("refs/heads/"),
        "task": message,
    });
    let run = match bridge.start(body).await {
        Ok(run) => run,
        Err(Refused::Silent(why)) => {
            return Err(format!(
                "{why}. The cloud run may have started: see /cloud. /cloud back brings the \
                 session home, `teumi handoff import {session}` does it without the cloud"
            ))
        }
        Err(Refused::Said(why)) => {
            handoff(state, HandoffStep::Reclaim, session, &dir).await?;
            return Err(format!("{why}. The session stays here"));
        }
    };
    if let Err(why) = started(&run) {
        // It may have started after all: end it before going on here.
        let _ = bridge.act(&run, "stop").await;
        handoff(state, HandoffStep::Reclaim, session, &dir).await?;
        return Err(format!("{why}. The session stays here"));
    }
    crate::rewind::show(state, &handle).await?;
    let next = if message.is_empty() {
        "It waits there for your next message, in the portal"
    } else {
        "Follow it in the portal"
    };
    Ok(format!(
        "this session is in the cloud now (run {}). {next}; /cloud back brings it home",
        tag(&run.id)
    ))
}

async fn bring_back(
    state: &Arc<ServerState>,
    bridge: &Bridge,
    run: &Run,
    current: Option<SessionId>,
) -> Result<String, String> {
    let session = run
        .session_id
        .ok_or("that run has no session yet: it is still starting, or it failed to")?;
    let dir = match crate::side::known(state, session).await {
        Ok(handle) => handle.working_dir(),
        Err(_) => state.working_dir.clone(),
    };
    let here = origin(&dir).await?;
    if !here.is_some_and(|here| here.eq_ignore_ascii_case(&run.repo)) {
        let repo = sanitize_display(&run.repo);
        return Err(format!(
            "that run works on {repo}: open Teumi in its folder"
        ));
    }
    // Also when it sleeps: nothing may wake it once its work is here.
    let stopped = bridge.act(run, "stop").await?;
    if let Some(reason) = stopped.reason {
        return Err(sanitize_display(&reason));
    }
    let handle = crate::dispatch::ensure_session_for(state, session);
    let _fence = handle
        .fence_for_rewind()
        .map_err(|e| e.replace("then rewind", "then bring it back"))?;
    let changed = handoff(state, HandoffStep::Import, session, &dir).await?;
    crate::rewind::show(state, &handle).await?;
    handle.refresh_context().await;
    handle.refresh_workspace_detached();
    let open = if current == Some(session) {
        "the session is back"
    } else {
        "its session is here now: /sessions lists it"
    };
    Ok(format!("{open}; {changed}"))
}

async fn handoff(
    state: &Arc<ServerState>,
    step: HandoffStep,
    session: SessionId,
    dir: &Path,
) -> Result<String, String> {
    let control = state
        .hub
        .handoff_control()
        .ok_or("this server cannot move sessions; use `teumi handoff`")?;
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || (control.0)(step, session, &dir))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

/// Where a run gets its code.
struct Source {
    dir: PathBuf,
    /// `owner/name` on GitHub.
    repo: String,
    /// The branch that is checked out, if one is.
    branch: Option<String>,
}

async fn source(dir: &Path, public: bool) -> Result<Source, String> {
    let repo = origin(dir)
        .await?
        .ok_or("a cloud run clones from GitHub, and `origin` is somewhere else")?;
    if !public && is_public(dir, &repo).await {
        return Err(format!(
            "{repo} is public, and a cloud run leaves its conversation and its changes on a \
             branch there for you to bring home, where anyone can read them. If that is fine: \
             /cloud {PUBLIC} ..."
        ));
    }
    let branch = git(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .await
        .ok()
        .filter(|branch| !branch.is_empty());
    Ok(Source {
        dir: dir.to_path_buf(),
        repo,
        branch,
    })
}

/// The GitHub repository behind `origin`, if it is one.
async fn origin(dir: &Path) -> Result<Option<String>, String> {
    let url = git(dir, &["remote", "get-url", "origin"])
        .await
        .map_err(|_| "a cloud run clones from GitHub, and this folder has no remote `origin`")?;
    if let Some(repo) = github_repo(&url) {
        return Ok(Some(repo));
    }
    // git's own settings may lead the address to a mirror.
    let named = git(dir, &["config", "--get", "remote.origin.url"]).await?;
    Ok(github_repo(&named))
}

impl Source {
    /// The branch, when GitHub has it.
    async fn remote_branch(&self) -> Result<Option<String>, String> {
        Ok(self.at_origin().await?.map(|(branch, _)| branch))
    }

    /// The branch and the commit GitHub has for it.
    async fn at_origin(&self) -> Result<Option<(String, String)>, String> {
        let Some(branch) = &self.branch else {
            return Ok(None);
        };
        let name = format!("refs/heads/{branch}");
        let found = git(&self.dir, &["ls-remote", "origin", &name]).await?;
        let commit = found.split_whitespace().next();
        Ok(commit.map(|commit| (branch.clone(), commit.to_string())))
    }

    /// The branch a task starts from (the default one when GitHub does not
    /// have it), and what the run does not see of this folder.
    async fn pushed_branch(&self) -> Result<(String, String), String> {
        let Some((branch, commit)) = self.at_origin().await? else {
            return Ok((
                String::new(),
                ". It works from the default branch: GitHub does not have yours".into(),
            ));
        };
        let same = git(&self.dir, &["rev-parse", "HEAD"]).await? == commit;
        let clean = git(&self.dir, &["status", "--porcelain"]).await?.is_empty();
        let left = match (same, clean) {
            (true, true) => "",
            (false, _) => {
                ". It works from the branch as GitHub has it, which is not what you have here"
            }
            (true, false) => ". It does not see your uncommitted changes",
        };
        Ok((branch, left.into()))
    }
}

/// Whether anyone can read the repository: git gets at it without a sign-in.
async fn is_public(dir: &Path, repo: &str) -> bool {
    let url = format!("https://github.com/{repo}.git");
    let args = [
        "-c",
        "credential.helper=",
        "-c",
        "core.askPass=",
        "ls-remote",
        "--quiet",
        &url,
        "HEAD",
    ];
    git(dir, &args).await.is_ok()
}

/// `owner/name` of a GitHub address.
fn github_repo(origin: &str) -> Option<String> {
    let origin = origin.trim();
    let path = match origin.split_once("://") {
        Some((_, rest)) => {
            let (host, path) = rest.split_once('/')?;
            let host = host.rsplit('@').next()?;
            (host.split(':').next()? == "github.com").then_some(path)?
        }
        None => {
            let (host, path) = origin.split_once(':')?;
            (host.rsplit('@').next()? == "github.com").then_some(path)?
        }
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.split_once('/')?;
    let plain = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    (plain(owner) && plain(name)).then(|| format!("{owner}/{name}"))
}

async fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = tokio::process::Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(GIT_LIMIT, command.output())
        .await
        .map_err(|_| "git took too long".to_string())?
        .map_err(|e| format!("git did not start: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    let why = String::from_utf8_lossy(&out.stderr);
    let why = why.trim().lines().last().unwrap_or("git failed");
    Err(short(&sanitize_display(why), 200))
}

fn every(minutes: Option<u32>) -> String {
    match minutes {
        None => String::new(),
        Some(minutes) if minutes % (24 * 60) == 0 => match minutes / (24 * 60) {
            1 => ", then every day".into(),
            7 => ", then every week".into(),
            days => format!(", then every {days} days"),
        },
        Some(minutes) => format!(", then every {minutes} min"),
    }
}

/// A time of the bridge, in this computer's zone.
fn shown(at: &str, now: &Zoned) -> String {
    let at = at.parse::<Timestamp>().map(|at| at.as_second());
    let at = at.ok().and_then(|at| u64::try_from(at).ok());
    at.map_or_else(String::new, |at| crate::when::shown(at, now))
}

const HELP: &str = "\
# What you can do
/cloud <task>                    work on it in the cloud, on this repository
/cloud move                      send this session there, with your changes
/cloud move: <message>           ... and have it go on with that
/cloud back [run]                bring a session and its changes home
/cloud stop <run>                end a run; its work stays
/cloud wake <run>                go on with a run that sleeps or stopped
/cloud schedule <when> <task>    start one by itself: daily 9:00, mon 8:30, ...
/cloud schedule off <id>         and no more";

fn page_of(listed: &Listed, now: &Zoned) -> String {
    let mut lines = vec!["# Runs".to_string()];
    if listed.runs.is_empty() {
        lines.push("none yet".into());
    }
    for run in listed.runs.iter().take(ROWS) {
        lines.push(format!(
            "{}  {:<8}  {}{}  {}",
            sanitize_display(tag(&run.id)),
            sanitize_display(&run.state),
            sanitize_display(&run.repo),
            match &run.branch {
                Some(branch) => format!(" ({})", sanitize_display(branch)),
                None => String::new(),
            },
            shown(&run.created_at, now),
        ));
        if let Some(title) = &run.title {
            lines.push(format!(
                "          {}",
                short(&sanitize_display(title), TASK_CHARS)
            ));
        }
        if let Some(reason) = &run.reason {
            lines.push(format!("          {}", sanitize_display(reason)));
        }
        if let (Some(url), "starting" | "running") = (&run.session_url, run.state.as_str()) {
            lines.push(format!("          {}", sanitize_display(url)));
        }
    }
    if !listed.schedules.is_empty() {
        lines.extend([String::new(), "# Schedules".into()]);
    }
    for one in &listed.schedules {
        let when = match &one.next_at {
            Some(at) => format!("{}{}", shown(at, now), every(one.every_minutes)),
            None => "not again".into(),
        };
        lines.push(format!(
            "{}  {when}  {}",
            sanitize_display(tag(&one.id)),
            sanitize_display(&one.repo)
        ));
        lines.push(format!(
            "          {}",
            short(&sanitize_display(&one.task), TASK_CHARS)
        ));
        if let Some(problem) = &one.problem {
            lines.push(format!(
                "          did not start last time: {}",
                sanitize_display(problem)
            ));
        }
    }
    lines.extend([String::new(), HELP.into()]);
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_never_mistaken_for_a_task() {
        let ask = |text| parse(text).map(|(ask, _)| ask);
        assert_eq!(ask("fix the login"), Ok(Ask::Task("fix the login")));
        assert_eq!(ask("move"), Ok(Ask::Move("")));
        assert_eq!(ask("move: go on"), Ok(Ask::Move("go on")));
        assert_eq!(ask("back"), Ok(Ask::Back("")));
        assert_eq!(ask("back 1a2b"), Ok(Ask::Back("1a2b")));
        assert_eq!(
            ask("schedule daily 9:00 x"),
            Ok(Ask::Schedule("daily 9:00 x"))
        );
        assert_eq!(ask("schedule off 1a"), Ok(Ask::ScheduleOff("1a")));
        assert_eq!(ask("task move it left"), Ok(Ask::Task("move it left")));
        for unclear in [
            "",
            "move the button",
            "back up the db",
            "stop",
            "stop using x",
            "wake",
        ] {
            assert!(ask(unclear).is_err(), "{unclear}");
        }
        assert_eq!(parse("--public move"), Ok((Ask::Move(""), true)));
        assert_eq!(
            parse("--publicity x"),
            Ok((Ask::Task("--publicity x"), false))
        );
    }

    #[test]
    fn only_github_addresses_name_a_repository() {
        for good in [
            "https://github.com/jo/app.git",
            "https://x@github.com/jo/app/",
            "git@github.com:jo/app.git",
            "ssh://git@github.com:22/jo/app",
        ] {
            assert_eq!(github_repo(good).as_deref(), Some("jo/app"), "{good}");
        }
        for bad in [
            "https://gitlab.com/jo/app",
            "https://github.com.evil.test/jo/app",
            "https://github.com/jo",
            "https://github.com/jo/app/x",
            "/srv/hub.git",
            "git@github.com:jo/a b",
        ] {
            assert_eq!(github_repo(bad), None, "{bad}");
        }
    }
}
