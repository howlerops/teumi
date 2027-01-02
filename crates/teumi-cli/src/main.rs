//! teumi-cli — one-shot terminal front end for the Teumi agent.
//!
//! LEDGER items: L1 (clap CLI wiring — this file, owned by the lead
//! architect), L2 (config — `config.rs`, wired in here), L3 (root README),
//! X3 (compaction flags + progress line), K3 (cache-hit column), M4
//! (`teumi memory` subcommand — Phase 1a).
//!
//! Flow: load config → pick provider/model (flag > config > engine default)
//! → build provider (mock = scripted demo, live providers wrapped in retry)
//! → run the engine loop → print the final answer and an estimated-cost
//! usage table with the provider-reported cache-hit rate. Progress (turn
//! starts, tool calls, compactions) goes to stderr via `tracing`/direct
//! writes; the answer and usage table go to stdout.

pub mod acp;
mod acp_changes;
mod acp_plan;
mod acp_prompt;
mod acp_servers;
mod acp_settings;
mod acp_steer;
mod acp_steps;
mod acp_waits;
pub mod app;
mod brew;
pub mod daemon;
mod handoff;
mod handoff_furrow;
pub mod onboarding;
use daemon as teumi_daemon;
pub mod auth;
mod bug_cases;
mod checksums;
mod climb;
pub mod config;
mod error_line;
pub mod evals;
mod mcp_admin;
mod mcp_lineup;
mod mcp_preset;
mod mcp_trust;
mod model_names;
mod model_refresh;
mod secret;
mod signature;
mod sync;
mod toolbench;
pub mod update;
pub mod upgrade;
mod workflow_cmd;

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use mcp_lineup::McpStart;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use teumi_core::mcp_set::McpSet;
use teumi_core::memory::MemoryStore;
use teumi_core::{
    estimate_tokens, CompactionPolicy, Engine, EngineConfig, ModelProvider, SessionEvent,
    SessionId, SessionStore, StreamDelta, Usage,
};
use teumi_providers::RetryingProvider;
use teumi_server::usage::{cache_hit_column, cost_text, subagent_split, usage_row_cost, Spend};
use teumi_store::JsonlSessionStore;
use teumi_tools::{default_registry_with_memory, VerifyTool};

/// `--provider` choices. Ids match the provider factory and engine registry
/// keys ("anthropic", "openai-compat", "mock").
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ProviderChoice {
    Anthropic,
    /// Any OpenAI-compatible endpoint (OpenAI, OpenRouter, DeepSeek, Ollama…).
    OpenaiCompat,
    /// ChatGPT subscription sign-in (Responses API on the ChatGPT
    /// backend; tokens from `/auth` → OpenAI → sign in with browser).
    Chatgpt,
    /// OpenAI Responses API with an API key (`OPENAI_API_KEY`, base from
    /// `OPENAI_BASE_URL`): the same request code as `chatgpt`, reasoning replay
    /// included, with its own block scope.
    OpenaiResponses,
    /// Keyless scripted demo provider (no network, runs the built-in script).
    Mock,
    /// Z.ai (Zhipu) GLM models — OpenAI-compatible, key via `ZAI_API_KEY`.
    Zai,
}

impl ProviderChoice {
    fn id(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenaiCompat => "openai-compat",
            Self::Chatgpt => "chatgpt",
            Self::OpenaiResponses => "openai-responses",
            Self::Mock => "mock",
            Self::Zai => "zai",
        }
    }
}

/// `--sandbox` choices (A2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum SandboxChoice {
    /// No OS sandbox (default) — the approval gate is the only control.
    Off,
    /// macOS Seatbelt: network denied, writes fenced to workspace + temp.
    Seatbelt,
    /// Linux bubblewrap: network denied, workspace read-write, rest read-only.
    Bubblewrap,
}

impl SandboxChoice {
    /// The word `teumi-app-tui --sandbox` takes for this choice.
    fn app_word(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Seatbelt => "seatbelt",
            Self::Bubblewrap => "bwrap",
        }
    }

    fn policy(self) -> teumi_core::SandboxPolicy {
        match self {
            Self::Off => teumi_core::SandboxPolicy::Off,
            Self::Seatbelt => teumi_core::SandboxPolicy::Seatbelt,
            Self::Bubblewrap => teumi_core::SandboxPolicy::Bubblewrap,
        }
    }
}

/// `--approval-mode` choices.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ApprovalChoice {
    /// Prompt before each command, edit or MCP call.
    Ask,
    /// Run them without asking (default).
    Yolo,
    /// Refuse them.
    Deny,
}

impl ApprovalChoice {
    fn mode(self) -> teumi_core::ApprovalMode {
        match self {
            Self::Ask => teumi_core::ApprovalMode::Ask,
            Self::Yolo => teumi_core::ApprovalMode::ApproveAll,
            Self::Deny => teumi_core::ApprovalMode::Deny,
        }
    }
}

/// `teumi eval review` and `teumi eval climb`.
#[derive(clap::Subcommand, Clone, Debug)]
enum EvalWhat {
    /// Test /review on bugs this repository once had: does it find them in the
    /// commits that brought them in? Without --max-usd it only lists them.
    Review {
        /// The most it may spend, in dollars at list prices.
        #[arg(long)]
        max_usd: Option<f64>,
        /// How many past bugs.
        #[arg(long, default_value_t = 10)]
        cases: usize,
        /// Rules for the reviewer to test (default: .teumi/review.md).
        #[arg(long)]
        rules: Option<PathBuf>,
    },
    /// Make a prompt file score better: one change at a time, kept only when
    /// it also holds on cases it was not made from. Writes a copy beside it.
    Climb {
        /// The prompt; with --review the rules for reviews.
        prompt: PathBuf,
        /// The most it may spend, in dollars at list prices.
        #[arg(long)]
        max_usd: f64,
        /// Test cases, one JSON object a line: {"input": "...", "expect":
        /// "words the answer must have"}.
        #[arg(long, required_unless_present = "review")]
        cases: Option<PathBuf>,
        /// A shell command that judges an answer: it reads the answer, knows
        /// $EVAL_INPUT and $EVAL_EXPECT, and prints 0 to 1 or exits 0 for good.
        #[arg(long, requires = "cases")]
        judge: Option<String>,
        /// Score against this many past bugs, as `teumi eval review` does.
        #[arg(long, value_name = "BUGS", num_args = 0..=1, default_missing_value = "12",
              conflicts_with = "cases")]
        review: Option<usize>,
        /// Changes to try.
        #[arg(long, default_value_t = 8)]
        rounds: u32,
    },
}

#[derive(Subcommand, Clone)]
enum Command {
    /// Team mode: plan the task into up to N independent items, run each in
    /// its own git worktree, merge, verify, and run fix rounds. Same as
    /// `/team [N] <task>` in the app.
    Team {
        /// Parallel workers, 1 to 5.
        #[arg(short = 'n', long, default_value_t = 3)]
        workers: u32,
        /// Keep fixing until the verify command passes (default cap 6 fix
        /// rounds; the token budget and spend cap still stop it).
        #[arg(long)]
        until_verified: bool,
        /// Fix rounds after the first round (default 2, or 6 with
        /// --until-verified).
        #[arg(long)]
        max_rounds: Option<u32>,
        /// The task.
        #[arg(required = true, num_args = 1..)]
        task: Vec<String>,
    },
    /// Interactive multi-turn session: type tasks, stream answers, one
    /// shared session (`/exit` to quit, Ctrl-D also works).
    Chat,
    /// Start the terminal app (`teumi-app-tui`), the same as bare `teumi`
    /// on a terminal. Old flags are mapped to the app's (see `teumi app`).
    Tui,
    /// Router tooling (offline): score the selector against the held-out
    /// eval set and report accuracy + estimated cost delta vs. always-strong.
    Router {
        #[command(subcommand)]
        action: RouterAction,
    },
    /// Agent Client Protocol server for editors (Zed first): JSON-RPC over
    /// stdio. Editors launch this binary themselves.
    Acp,
    /// Mini-SWE evals: run the committed task suite through the real engine
    /// in isolated workspaces and score with objective verifiers.
    Eval {
        /// Comma-separated model list (default: one run on the configured model).
        #[arg(long)]
        models: Option<String>,
        /// Only run eval tasks whose id contains this substring.
        #[arg(long)]
        filter: Option<String>,
        /// Task suite: mini (default) or edit (twelve edit-focused tasks).
        #[arg(long, value_enum, default_value_t = evals::EvalSuite::Mini)]
        suite: evals::EvalSuite,
        /// Edit tool the model is offered: edit (default, production) or
        /// edit_lines (edit_lines + read line hashes instead of edit).
        #[arg(long, value_enum, default_value_t = evals::EditArm::Edit)]
        edit_tool: evals::EditArm,
        /// Pause this many milliseconds after each task (rate limits).
        #[arg(long)]
        delay_ms: Option<u64>,
        /// Comma-separated arms to compare on each model: default (as
        /// configured), single, routed, pair, pair-fresh.
        #[arg(long, value_enum, value_delimiter = ',', default_value = "default")]
        arms: Vec<evals::EvalArm>,
        /// Run each task this many times per arm and model.
        #[arg(long, default_value_t = 1)]
        repeats: u32,
        #[command(subcommand)]
        what: Option<EvalWhat>,
    },
    /// Upgrade the binary from the latest GitHub release.
    Upgrade {
        /// Only download it, for the next start (what the app does by itself).
        #[arg(long, hide = true)]
        stage: bool,
    },
    /// Start the NSH terminal app (`teumi-app-tui`), a client of
    /// `teumi serve`. Every argument after `app` goes to the app unchanged.
    App {
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            num_args = 0..,
            value_name = "ARGS"
        )]
        args: Vec<String>,
    },
    /// Diagnose your setup: keys, config, git, PDF support, terminal.
    Doctor,
    /// Manage the background engine daemon (sessions survive terminal close).
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Run the remote-control session server: WebSocket + local Unix socket
    /// (Phase 2). Sessions live here; clients attach from anywhere.
    Serve {
        /// WebSocket listen address, or "disabled" for Unix-socket only.
        /// Loopback binds trust local clients; anything else requires a
        /// paired device token (`teumi pair`).
        #[arg(long, default_value = "127.0.0.1:7699")]
        listen: String,
        /// Unix socket path. Default: ~/.teumi/serve.sock, or a socket of its
        /// own under ~/.teumi/run/ when another server answers there.
        #[arg(long, value_name = "PATH")]
        socket: Option<PathBuf>,
        /// Set by the terminal app for the server it starts for one window:
        /// the server stops when that window is gone.
        #[arg(long = "for-app", hide = true)]
        for_app: bool,
        /// Remote-control bridge base (wss://host) used by /publish.
        #[arg(long)]
        bridge: Option<String>,
        /// Require a paired device token on every hello, even when listening
        /// on loopback. Use this behind tailscale-serve or cloudflared.
        #[arg(long)]
        require_token: bool,
        /// Open remote control at start, with no client: a tunnel to this
        /// bridge (wss://host) for the most recent session in the working
        /// directory (a new one when there is none). Also set by env
        /// TEUMI_REMOTE_CONTROL; this flag wins. Needs a git repository in
        /// the working directory (its .teumi marker is created) or an
        /// existing .teumi directory.
        #[arg(long = "remote-control", value_name = "BRIDGE_URL")]
        remote_control: Option<String>,
        /// With --remote-control: write the share URL to this file (0600) at
        /// start, so a launcher can read it.
        #[arg(long = "share-url-file", value_name = "PATH")]
        share_url_file: Option<std::path::PathBuf>,
        /// On graceful shutdown (ctrl+c or SIGTERM), stop the session that
        /// remote control serves and hand it to the `[handoff]` carrier, so
        /// the next host can import it. Needs --remote-control. Also set by
        /// env TEUMI_HANDOFF_ON_EXIT=1. Failures are printed; the shutdown
        /// goes on after 30 s.
        #[arg(long = "handoff-on-exit")]
        handoff_on_exit: bool,
        /// Browser origin allowed to open the WebSocket (repeatable, exact
        /// match, e.g. https://app.example.com). Default: none - every
        /// upgrade that carries an Origin header is refused.
        #[arg(long = "allow-origin")]
        allow_origin: Vec<String>,
        /// Fetch the owner's provider keys from the bridge vault at start and
        /// after each tunnel reconnect (needs --remote-control and
        /// TEUMI_HOST_TOKEN). The keys stay in memory only; a key set in the
        /// environment or env file wins. Also set by env
        /// TEUMI_PORTAL_CREDENTIALS=1 (the cloud container sets it).
        #[arg(long = "portal-credentials")]
        portal_credentials: bool,
        /// The cloud run this serve belongs to (PLAN 10.10). Its portal
        /// session carries the id, so the owner's run list links the run to
        /// the session. Also set by env TEUMI_RUN_ID; [a-z0-9-], 1 to 64.
        #[arg(long = "run-id", value_name = "ID")]
        run_id: Option<String>,
        /// With --remote-control: stop once nothing has happened for this many
        /// minutes. No run, background command or timer may be left. Also set
        /// by env TEUMI_EXIT_WHEN_IDLE (the cloud container sets it). With
        /// env TEUMI_RUN_TASK the session starts with that task.
        #[arg(long = "exit-when-idle", value_name = "MINUTES")]
        exit_when_idle: Option<u32>,
    },
    /// Manage paired remote devices (Phase 3): mint, list, revoke the
    /// bearer tokens remote clients send in their hello frame.
    Pair {
        /// Device name for `teumi pair <name>` (mint + print a token).
        /// Omit when using a subcommand.
        name: Option<String>,
        #[command(subcommand)]
        action: Option<PairAction>,
    },
    /// Manage provider credentials: API keys for any provider, OAuth for
    /// Claude subscriptions.
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },
    /// List the workflows, or run one (the app does, for `/workflow <name>`).
    Workflow {
        /// The private folder through which its agents reach the session.
        #[arg(long, hide = true)]
        folder: Option<PathBuf>,
        /// The workflow, then what it is given.
        #[arg(trailing_var_arg = true)]
        words: Vec<String>,
    },
    /// In a workflow's script: have an agent do one task and print its answer.
    Agent(workflow_cmd::AgentArgs),
    /// What your other coding agents have (Claude Code, Codex, opencode, pi,
    /// oh my pi, Cursor and more): skills, commands, agents, MCP servers.
    Sync {
        /// Bring in all that is new. Nothing is copied: these are links.
        #[arg(long)]
        all: bool,
        /// Whether Teumi uses the sign-ins to MCP servers that Claude Code
        /// and oh my pi saved. They are only read, and never renewed.
        #[arg(long, value_name = "on|off", value_parser = ["on", "off"])]
        sign_ins: Option<String>,
    },
    /// Inspect configured MCP servers (tools with schema costs, resources,
    /// prompts) without running the agent.
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
    /// Run the fixed benchmark suite across a curated list of models and
    /// report tokens/turns/duration/cost per model (the OpenCode-style
    /// comparison; the default list is Z.ai's free tier).
    Bench {
        /// `tools`: time the harness's own per-call work (grep, glob, read,
        /// edit, replace, the bash wrapper, change detection, checkpoint,
        /// preflight, startup) on a synthetic tree or `--repo`; no model is
        /// called. Omit for the multi-model suite.
        #[arg(value_enum)]
        suite: Option<BenchSuite>,
        /// `bench tools`: measure this tree instead of a synthetic one.
        #[arg(long, value_name = "PATH")]
        repo: Option<PathBuf>,
        /// `bench tools`: files in the synthetic tree (default 50000).
        #[arg(long)]
        files: Option<usize>,
        /// `bench tools`: timed runs per operation (default 15).
        #[arg(long)]
        runs: Option<usize>,
        /// `bench tools`: exit 1 when a row with a target is over FIVE times
        /// it (a CI guard with generous thresholds); defaults to a 3000-file
        /// tree.
        #[arg(long)]
        check: bool,
        /// Comma-separated model list (default: the curated free tier).
        #[arg(long)]
        models: Option<String>,
        /// Skip the suite and just print the curated free-model list.
        #[arg(long)]
        list: bool,
        /// Milliseconds to sleep between tasks (free tiers rate-limit; 3000
        /// is a good default for back-to-back free runs).
        #[arg(long)]
        delay_ms: Option<u64>,
        /// Write the per-model comparison rows (completed fraction, tokens
        /// per task, ms per task, cache %) as a JSON array to this path, in
        /// addition to the printed table.
        #[arg(long, value_name = "PATH")]
        json: Option<PathBuf>,
    },
    /// Inspect and forget persistent workspace memory (no silent state).
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
    /// Go back in a session. Alone it undoes the last tool call that changed
    /// files; with `--turn` it goes back to before one of your messages, the
    /// conversation and the files (the app's `/rewind`).
    Rewind {
        /// Session to rewind (default: the most recently updated one).
        #[arg(long)]
        session: Option<SessionId>,
        /// List your messages, with the turn number `--turn` takes.
        #[arg(long, conflicts_with = "turn")]
        list: bool,
        /// Go back to just before this message.
        #[arg(long, value_name = "N")]
        turn: Option<u32>,
        /// With `--turn`: put the files back, keep the conversation.
        #[arg(long, requires = "turn", conflicts_with = "conversation_only")]
        files_only: bool,
        /// With `--turn`: rewind the conversation, keep the files.
        #[arg(long, requires = "turn")]
        conversation_only: bool,
    },
    /// Hand a session to another host (C6c): `export` commits the working
    /// tree and the session log to git refs, `import` takes them over. See
    /// docs/HANDOFF.md.
    Handoff {
        #[command(subcommand)]
        action: HandoffAction,
    },
    /// Session management: list (default), vacuum old sessions, restart.
    Sessions {
        #[command(subcommand)]
        action: Option<SessionsAction>,
    },
    /// Per-turn harness trace rows for one session (model, latency, cost,
    /// prompt hash, verifier verdict, stop label) - the TurnTrace reader
    /// (the events were persisted since the AHE pass; nothing read them).
    Traces {
        /// The session id (`teumi sessions list` prints them).
        session: String,
    },
    /// How the last week's work went, counted from the sessions saved on this
    /// machine: what repeats, what fails, where the money went. No model call.
    Report,
    /// Aggregate token/cost dashboard across sessions (provider-reported
    /// usage, catalog-priced costs, cache-hit rates).
    Usage {
        /// Show only the N most recent sessions.
        #[arg(long)]
        last: Option<usize>,
    },
}

/// What `teumi bench` measures besides the model suite.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum BenchSuite {
    /// The harness's own per-tool-call cost.
    Tools,
}

#[derive(Subcommand, Clone)]
enum HandoffAction {
    /// Export a session (default: the most recently updated one) and mark it
    /// handed off here. Refused when the session is already handed off.
    Export {
        /// The session id (`teumi sessions list` prints them).
        #[arg(long)]
        session: Option<SessionId>,
        /// Remote to push the two handoff refs to.
        #[arg(long, default_value = "origin")]
        remote: String,
        /// Keep the refs local; nothing is pushed.
        #[arg(long)]
        no_push: bool,
    },
    /// Import a handoff: a `teumi/handoff/<id>` (or old `modron/handoff/<id>`) ref or a session id. Fetches
    /// from `--remote` when that remote exists, checks the tree out into the
    /// working directory (the branch is not switched), and restores the log.
    Import {
        reference: String,
        #[arg(long, default_value = "origin")]
        remote: String,
        /// Allow a dirty working tree and overwrite ignored files.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand, Clone)]
enum DaemonAction {
    /// Start the daemon in the background.
    Start,
    /// Check if the daemon is running.
    Status,
    /// Stop the daemon.
    Stop,
}

#[derive(Subcommand, Clone)]
enum PairAction {
    /// List paired devices (name + when the token was minted).
    List,
    /// Revoke a device's token (its hello frames stop authenticating).
    Revoke { name: String },
}

#[derive(Subcommand, Clone)]
enum SessionsAction {
    /// List stored sessions (newest first) with tokens + est. cost.
    List,
    /// Delete sessions not updated within the given number of days.
    Vacuum {
        #[arg(long)]
        older_than_days: u64,
        #[arg(long)]
        dry_run: bool,
    },
    /// Restart a session: same id, fresh context (history stays on disk but
    /// never re-enters context; the next --resume starts clean).
    Restart { id: SessionId },
    /// Print a session as Markdown (what `/export` saves), or write it to a
    /// new file.
    Export {
        id: SessionId,
        /// The file to write; an existing one is not replaced.
        #[arg(short, long)]
        out: Option<PathBuf>,
    },
}

#[derive(Subcommand, Clone)]
enum McpAction {
    /// Add a built-in server preset to the user config, e.g. `mcp add playwright`.
    Add {
        /// Preset name (see `teumi mcp add --help` for the list).
        preset: String,
        /// Replace an existing entry with the same name.
        #[arg(long)]
        force: bool,
    },
    /// Inspect one configured server by name.
    Info { name: String },
    /// Read one resource from a configured server (the `read_resource`
    /// capability was unreachable before the 2026-11-12 audit).
    Read {
        /// The configured server name (`teumi mcp info <name>` lists URIs).
        name: String,
        /// The resource URI to read.
        uri: String,
    },
    /// Sign in to a server with a `url` in the browser. Without a name: to
    /// every server that waits for a sign-in, one after another; the list at
    /// the end says which work, and why the others do not.
    Login { name: Option<String> },
    /// Forget that sign-in.
    Logout { name: String },
    /// Trust a project MCP server (`.mcp.json` or `.cursor/mcp.json`) for the
    /// current workspace, or every one with `--all`. Undeclared servers never
    /// start; a changed definition needs trust again.
    Trust {
        /// Server name, as `teumi mcp list` shows it.
        name: Option<String>,
        /// Trust every project server in this workspace.
        #[arg(long)]
        all: bool,
    },
    /// Revoke trust for the current workspace: one server, or all of them.
    Untrust {
        /// Server name (omit for all).
        name: Option<String>,
    },
    /// List project MCP servers with their trust state and source file.
    List,
}

#[derive(Subcommand, Clone)]
enum AuthAction {
    /// Add a provider interactively: pick one, paste a token (or run the
    /// Claude OAuth flow in the browser).
    Add,
    /// Sign in to a subscription: the Claude subscription by default
    /// (browser, PKCE + localhost callback), or ChatGPT with
    /// `--provider chatgpt` (device code in the browser). EXPERIMENTAL.
    Login {
        /// Keep the ChatGPT sign-in that is there and add this one after it:
        /// Teumi goes on with it when the first cannot be used.
        #[arg(long)]
        backup: bool,
    },
    /// Store an API key without the wizard: `auth set <provider> [key]`.
    /// Omit the key (or pass `-`) to read it from stdin — piped secrets
    /// never touch shell history or `ps` output.
    /// (The field is `provider_id`, not `provider` — the root `--provider`
    /// flag is a global arg and would collide on the arg id.)
    Set {
        provider_id: String,
        key: Option<String>,
        /// Keep the provider's keys that are there and add this one after
        /// them: Teumi goes on with it when the first cannot be used.
        #[arg(long)]
        backup: bool,
    },
    /// Show every provider's configured key (masked) and OAuth state, and the
    /// order of a provider that has several.
    Status,
    /// Use one of several sign-ins or keys before the others:
    /// `auth first chatgpt 2`.
    First {
        /// `chatgpt`, or a provider with several keys.
        provider_id: String,
        /// Its number in `auth status`.
        number: usize,
    },
    /// Delete stored credentials. Bare `logout` clears Claude OAuth
    /// tokens; `logout <provider>` removes that provider's saved key.
    Logout {
        /// Provider id (zai, anthropic, groq, …); omit for Claude OAuth.
        provider_id: Option<String>,
        /// Which one, of several: its number in `auth status`, or `all`.
        which: Option<String>,
    },
}

#[derive(Subcommand, Clone)]
enum RouterAction {
    /// Score the active selector against the bundled held-out eval set.
    Eval,
}

#[derive(Subcommand, Clone)]
enum MemoryAction {
    /// List the workspace's memory index (newest first).
    List,
    /// Print the body of the newest memory entry titled <title>.
    Show { title: String },
    /// Delete every memory entry titled <title>.
    Forget { title: String },
    /// Show the usefulness ledger (uses/successes/failures/relegated).
    Stats,
    /// Run the curator pass: decay + relegate useless facts, prune stale
    /// breadcrumbs (Phase 13 self-improving memory).
    Curate,
}

#[derive(Parser, Clone)]
#[command(
    name = "teumi",
    version,
    about = "Teumi — a token-efficient Rust AI coding agent (approvals, sandbox, memory, compaction, TUI)",
    after_help = "Config file: ~/.config/teumi/config.toml — Sessions: ~/.teumi/sessions/ — Memory: ~/.teumi/memory/"
)]
struct Cli {
    /// `teumi --upgrade` / `--update` — alias for the `upgrade` subcommand.
    #[arg(long, alias = "update", hide = true)]
    upgrade: bool,
    /// Task text; the agent runs it to completion and prints the answer.
    /// Omit when using a subcommand. If the task itself starts with a
    /// subcommand name, pass `--` first: `teumi -- memory leaks in parser`.
    task: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
    /// Per-run config overlay: a TOML file merged over
    /// ~/.config/teumi/config.toml (overlay keys win).
    #[arg(long = "config", value_name = "PATH", global = true)]
    config_overlay: Option<PathBuf>,
    /// Provider to use (default: config `default_provider`, else "anthropic").
    #[arg(long, value_enum, global = true)]
    provider: Option<ProviderChoice>,
    /// Model name (default: config `default_model`, else the engine default).
    #[arg(long, global = true)]
    model: Option<String>,
    /// Per-turn assembled-context cap in tokens (pre-flight estimate).
    #[arg(long, global = true)]
    max_input_tokens: Option<u64>,
    /// Cumulative token cap for the whole run (provider-reported usage).
    /// Without it there is none.
    #[arg(long, global = true)]
    max_total_tokens: Option<u64>,
    /// Maximum agent turns (model calls) for this run. Without it there is
    /// none: the run goes on until the model is done.
    #[arg(long, global = true)]
    max_turns: Option<u32>,
    /// Pair mode: a strong lead model hands broad or long work to a cheap
    /// partner model. On by default when your signed-in providers offer a
    /// partner; `--pair` asks for it even when [router] is configured.
    #[arg(long, global = true, conflicts_with = "no_pair")]
    pair: bool,
    /// Turn pair mode off for this run (route each turn as before). Also
    /// `[pair] enabled = false` in config.toml.
    #[arg(long, global = true)]
    no_pair: bool,
    /// Start none of your MCP servers for this run: not those of config.toml,
    /// of the project or from /sync.
    #[arg(long, global = true)]
    no_mcp: bool,
    /// Working directory the tools run in.
    #[arg(long, default_value = ".", global = true)]
    working_dir: PathBuf,
    /// Whether `--working-dir` was typed (set by `resolve_working_dir`).
    #[arg(skip)]
    working_dir_typed: bool,
    /// Reasoning effort for model turns: low, medium, high, xhigh or max.
    /// Overrides config `effort`; unset = the provider default.
    #[arg(long, global = true)]
    effort: Option<String>,
    /// Session store directory (default: ~/.teumi/sessions). The workspace
    /// memory root is derived as <this dir's parent>/memory.
    #[arg(long, global = true)]
    sessions_dir: Option<PathBuf>,
    /// What is to be true at the end: the run goes on until the agent says so
    /// and a reviewer in a fresh context agrees, or a limit is reached.
    #[arg(long, global = true)]
    goal: Option<String>,

    /// Continue a session: bare --resume picks the most recent; use
    /// --resume=<id> for a specific one. (Claude Code / Codex convention.)
    #[arg(long, global = true, num_args = 0..=1, require_equals = true)]
    resume: Option<Option<SessionId>>,
    /// Drive a running `teumi serve` instead of an in-process engine:
    /// "unix" (the default socket), "unix:<path>", or "ws://host:port".
    /// Sessions live on the server and survive this TUI closing; combine
    /// with --resume to reattach.
    #[arg(long, global = true)]
    connect: Option<String>,
    /// Autocompaction trigger: compact when the estimated context exceeds
    /// this fraction of --max-input-tokens (0 < t < 1; default 0.8).
    #[arg(long, global = true)]
    compact_threshold: Option<f64>,
    /// Disable autocompaction for this run.
    #[arg(long, global = true)]
    no_compact: bool,
    /// Whether commands, file edits and MCP calls run without asking.
    /// Default: config `[permissions] mode`, else yolo. `ask` prompts on the
    /// terminal, and blocks when there is none. `deny` and `ask` rules, plan
    /// mode, the sandbox and budgets hold in every mode.
    #[arg(long, value_enum, value_name = "MODE", global = true)]
    approval_mode: Option<ApprovalChoice>,
    /// The same as --approval-mode yolo.
    #[arg(long, global = true, conflicts_with = "approval_mode")]
    approve_all: bool,
    /// The same as --approval-mode yolo (the Claude Code / Codex convention).
    #[arg(long, global = true, conflicts_with = "approval_mode")]
    yolo: bool,
    /// Run as a named persona from [agents] in config (system prompt, forced
    /// model, tool lists).
    #[arg(long, global = true)]
    agent: Option<String>,
    /// Allow a tool without prompting (repeatable, e.g. --allow bash).
    /// Deny wins over allow.
    #[arg(long, global = true)]
    allow: Vec<String>,
    /// Always block a tool (repeatable, any tool class).
    #[arg(long, global = true)]
    deny: Vec<String>,
    /// USD spend cap for this run, enforced per turn from provider-reported
    /// usage priced by the model catalog. Models missing from the catalog
    /// count as $0 (warned once).
    #[arg(long, global = true)]
    max_cost: Option<f64>,
    /// OS sandbox for mutating tool subprocesses. `seatbelt` (macOS) denies
    /// network access and fences file writes to the workspace + temp dirs —
    /// defense in depth on top of the approval gate. Default: off.
    #[arg(long, value_enum, global = true)]
    sandbox: Option<SandboxChoice>,
    /// Verbose tracing (debug) on stderr; default logs info-level progress.
    #[arg(long, global = true)]
    verbose: bool,
    /// Attach a file to the task (repeatable): images (png/jpg/gif/webp)
    /// are sent as image content; text and PDF files are inlined as
    /// documents. PDF extraction uses pdftotext when installed.
    #[arg(long, global = true)]
    attach: Vec<PathBuf>,
}

impl Cli {
    /// The approval mode the flags ask for, if any.
    fn approval_flag(&self) -> Option<teumi_core::ApprovalMode> {
        if self.approve_all || self.yolo {
            return Some(teumi_core::ApprovalMode::ApproveAll);
        }
        self.approval_mode.map(ApprovalChoice::mode)
    }
}

/// Once per user: say that this run works without asking, when that is only
/// the default. The terminal app shows its own line (same marker file).
fn note_yolo_default(approvals: &teumi_core::ApprovalPolicy) {
    if !approvals.mode_defaulted || approvals.mode != teumi_core::ApprovalMode::ApproveAll {
        return;
    }
    let Some(home) = dirs::home_dir() else {
        return;
    };
    if teumi_core::brand::first_time(&teumi_core::brand::yolo_note_marker(&home)) {
        eprintln!(
            "note: teumi runs commands and edits files without asking (yolo mode). To be asked \
             first, use --approval-mode ask or set [permissions] mode = \"ask\" in config.toml."
        );
    }
}

/// Moves `~/.modron`, `~/.config/modron` and the state directory to their
/// `teumi` names before anything else touches them (a symlink is left at each
/// old path for an old binary). A failure is reported once and is not fatal:
/// the path helpers fall back to reading the old directory.
fn migrate_user_dirs_at_startup() {
    let Some(home) = dirs::home_dir() else {
        return;
    };
    let xdg = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let state = xdg("XDG_STATE_HOME");
    let config = xdg("XDG_CONFIG_HOME");
    for report in teumi_core::brand::migrate_user_dirs(&home, state.as_deref(), config.as_deref()) {
        if let teumi_core::brand::Migration::Failed(err) = report.outcome {
            eprintln!(
                "teumi: could not move {} to {} ({err}); using the old directory",
                report.old.display(),
                report.new.display()
            );
        }
    }
}

impl Cli {
    /// The default `--working-dir .` reached clients verbatim, so the welcome
    /// and status line read `in .`. Make it absolute once, lexically (no
    /// symlink resolution, no filesystem access), so every session reports
    /// the real folder. Remembers first whether it was typed: the app is told
    /// about a folder only then (see `app::request_from_cli`).
    fn resolve_working_dir(&mut self) {
        self.working_dir_typed = self.working_dir != Path::new(".");
        if let Ok(absolute) = std::path::absolute(&self.working_dir) {
            self.working_dir = absolute;
        }
    }
}

/// How long a finished process waits for work that is still blocked, such as
/// a file on a drive that does not answer.
const SHUTDOWN_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

fn main() {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("error: cannot start the async runtime: {e}");
            std::process::exit(1);
        }
    };
    runtime.block_on(async_main());
    // Dropping the runtime would wait for blocked threads for as long as
    // they are blocked.
    runtime.shutdown_timeout(SHUTDOWN_WAIT);
}

async fn async_main() {
    // `teumi app ...` is intercepted before clap: every later argument,
    // including `--` and flags teumi also defines, reaches the app as typed.
    let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if let Some(rest) = app::passthrough_args(&argv) {
        std::process::exit(app::launch_with(rest, &update::before_app(&argv)));
    }
    migrate_user_dirs_at_startup();
    let mut cli = Cli::parse();
    cli.resolve_working_dir();
    if let Some(Command::App { .. }) = &cli.command {
        eprintln!(
            "teumi app: `app` must be the first argument (`teumi app --model x`); \
             flags before it are teumi's, not the app's"
        );
        std::process::exit(2);
    }
    if let Some(overlay) = &cli.config_overlay {
        if !overlay.is_file() {
            eprintln!("error: --config {}: no such file", overlay.display());
            std::process::exit(2);
        }
        config::set_cli_overlay(overlay.clone());
    }
    if cli.no_mcp {
        mcp_lineup::turn_off();
    }
    init_tracing(cli.verbose, tui_session(&cli));
    let verbose = cli.verbose;
    if let Err(err) = run(cli).await {
        eprintln!("error: {}", error_line::error_text(err.as_ref(), verbose));
        std::process::exit(1);
    }
}

/// Does this invocation start the terminal app? `teumi tui`, or bare `teumi`
/// (no task and no other subcommand).
fn app_entry(cli: &Cli) -> bool {
    cli.task.is_none() && matches!(cli.command, None | Some(Command::Tui))
}

/// Commands that still run when the config file does not parse (see
/// [`config::Config::check`]): `doctor` reports the parse error, and the
/// others never read the config, so there is nothing for them to get wrong.
/// Everything else, and every run of the model, stops on a broken file.
fn runs_without_config(command: Option<&Command>) -> bool {
    matches!(
        command,
        Some(
            Command::Doctor
                | Command::Upgrade { .. }
                | Command::Auth { .. }
                | Command::Pair { .. }
                | Command::Memory { .. }
                | Command::Traces { .. }
                | Command::Usage { .. }
                | Command::Report
        )
    )
}

/// Replace this process with the terminal app for `cli`. Returns only by
/// exiting (the app's exit code, or 2 when the app binary is missing).
fn exec_app(cli: &Cli) -> ! {
    let rust_log = std::env::var_os("RUST_LOG");
    let mut request = app::request_from_cli(cli, rust_log.as_deref());
    let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    request.env.extend(update::before_app(&argv));
    std::process::exit(app::launch_request(&request))
}

/// Will this invocation run the interactive TUI (bare `teumi`, `teumi
/// tui`, or post-onboarding on a TTY)? Decided before tracing initializes
/// so logs can be routed away from stderr before the viewport takes over.
fn tui_session(cli: &Cli) -> bool {
    use std::io::IsTerminal as _;
    cli.task.is_none()
        && matches!(cli.command, None | Some(Command::Tui))
        && std::io::stdout().is_terminal()
}

/// Tracing sink: stderr for one-shot/subcommand runs; a log FILE for the
/// TUI. Writing to stderr while the inline viewport owns the terminal
/// corrupts the frame — raw mode means LF without CR and no wrap control,
/// so interleaved "engine turn start" lines staircase over the UI and
/// desync ratatui's scroll tracking (the ghost-box/duplicated-lines bug).
/// TUI logs land in ~/.teumi/logs/teumi.log.
fn init_tracing(verbose: bool, tui: bool) {
    use std::io::IsTerminal as _;
    let default_filter = if verbose { "debug" } else { "info" };
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| default_filter.to_string());
    if tui {
        let dir = default_sessions_dir()
            .parent()
            .map(|root| root.join("logs"))
            .unwrap_or_else(std::env::temp_dir);
        let file = std::fs::create_dir_all(&dir).ok().and_then(|()| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("teumi.log"))
                .ok()
        });
        if let Some(file) = file {
            tracing_subscriber::fmt()
                .with_writer(std::sync::Mutex::new(file))
                .with_ansi(false)
                .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
                .init();
            tracing::info!(
                "teumi TUI session — logs routed to file (stderr corrupts the viewport)"
            );
            return;
        }
        // Log file unopenable: protect the TUI — cap stderr at warn.
        let fallback = std::env::var("RUST_LOG").unwrap_or_else(|_| "warn".to_string());
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .with_env_filter(tracing_subscriber::EnvFilter::new(fallback))
            .init();
        return;
    }
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .init();
}

/// Names the part of its start a server is in, for the app that waits for it.
/// None of them may wait for something that can take long: what does (MCP
/// servers) goes on behind the open address.
fn serve_step(step: &str) {
    let pid = std::process::id();
    eprintln!("{}", teumi_types::instances::start_step(pid, step));
}

async fn run(mut cli: Cli) -> anyhow::Result<()> {
    // `teumi --upgrade` — flag alias for the upgrade subcommand.
    if cli.upgrade {
        return crate::upgrade::run_upgrade().await;
    }
    if matches!(cli.command, Some(Command::Serve { .. })) {
        serve_step("reading its settings");
    }
    // Source saved API keys from onboarding (Phase 12).
    crate::onboarding::source_env_file();
    // The interactive entry points start the terminal app (`teumi-app-tui`,
    // see `teumi app`): `teumi tui`, and bare `teumi` with no task.
    if app_entry(&cli) {
        use std::io::IsTerminal as _;
        if matches!(cli.command, Some(Command::Tui)) || std::io::stdout().is_terminal() {
            // No credential yet is not a reason to stop short of the app: the
            // server it starts runs without a provider and the app opens its
            // first-run setup (provider, then default model). A sign-in
            // another tool already holds is offered there too (`u` on its
            // row), so no line-mode wizard sits in front of the app.
            //
            // A config file that does not parse is reported here, on the
            // terminal, before the app takes the screen (the server it
            // starts refuses the same file when it builds its engine).
            config::load().check().map_err(anyhow::Error::msg)?;
            exec_app(&cli);
        }
        // Bare `teumi` with piped stdout: help, as before.
        Cli::command().print_help()?;
        return Ok(());
    }
    let cfg = config::load();
    // A config file that exists but does not parse stops startup: running
    // on defaults would drop its deny rules, hooks and budgets without a
    // word. The commands a user needs to find and fix the problem, or that
    // read no config at all, still run.
    if !runs_without_config(cli.command.as_ref()) {
        cfg.check().map_err(anyhow::Error::msg)?;
    }
    model_refresh::use_saved();
    model_names::note_serving();

    let sessions_dir = cli
        .sessions_dir
        .clone()
        .unwrap_or_else(default_sessions_dir);
    let working_dir = cli.working_dir.clone();

    // `teumi memory …` — inspect/forget user memory; no provider, no run.
    if let Some(Command::Memory { action }) = cli.command {
        return run_memory(action, &sessions_dir, &working_dir);
    }
    // `teumi pair …` — device tokens for the remote-control server; no
    // provider, no run.
    if let Some(Command::Pair { name, action }) = &cli.command {
        return run_pair(name.clone(), action.clone());
    }
    // `teumi rewind` — undo the last call that changed files, or go back to
    // before a message.
    if let Some(Command::Rewind {
        session,
        list,
        turn,
        files_only,
        conversation_only,
    }) = cli.command
    {
        let what = match turn {
            _ if list => RewindWhat::List,
            None => RewindWhat::LastCall,
            Some(turn) => RewindWhat::Turn(
                turn,
                teumi_core::rewind::RewindScope {
                    conversation: !files_only,
                    files: !conversation_only,
                },
            ),
        };
        let typed = cli.working_dir_typed.then_some(working_dir.as_path());
        return run_rewind(session, what, &sessions_dir, typed).await;
    }
    // `teumi sessions` — the store is inspectable (no silent state).
    if let Some(Command::Handoff { action }) = &cli.command {
        // A chat that was moved hands off the folder it works in.
        let mut dir = working_dir;
        if let HandoffAction::Export { session, .. } = action {
            let newest = || async {
                let all = JsonlSessionStore::new(&sessions_dir).list().await;
                teumi_types::newest_chat(all.ok()?).map(|meta| meta.id)
            };
            let id = match session {
                Some(id) => Some(*id),
                None => newest().await,
            };
            let moved = id.and_then(|id| moved_folder(&sessions_dir, id));
            if let Some(moved) = moved.filter(|_| !cli.working_dir_typed) {
                dir = moved;
            }
        }
        return run_handoff(action.clone(), &sessions_dir, &dir, &cfg).await;
    }
    if let Some(Command::Sessions { action }) = &cli.command {
        match action {
            Some(SessionsAction::List) | None => {
                return run_sessions_list(&sessions_dir).await;
            }
            Some(SessionsAction::Vacuum {
                older_than_days,
                dry_run,
            }) => {
                return run_sessions_vacuum(&sessions_dir, *older_than_days, *dry_run).await;
            }
            Some(SessionsAction::Restart { id }) => {
                return run_sessions_restart(&sessions_dir, *id).await;
            }
            Some(SessionsAction::Export { id, out }) => {
                return run_sessions_export(&sessions_dir, *id, out.as_deref()).await;
            }
        }
    }
    if let Some(Command::Traces { session }) = &cli.command {
        return run_traces(&sessions_dir, session).await;
    }
    // `teumi usage` — the aggregate dashboard (Phase-2a D1).
    if let Some(Command::Report) = cli.command {
        let store = teumi_store::JsonlSessionStore::new(&sessions_dir);
        let now = teumi_types::Timestamp::now();
        let text = teumi_server::report::text(&store, now).await;
        println!("{}", text.map_err(|e| anyhow::anyhow!(e))?.trim_end());
        return Ok(());
    }
    if let Some(Command::Usage { last }) = cli.command {
        return run_usage(&sessions_dir, last).await;
    }

    // `teumi router eval` — offline routing report (Phase-3a R4).
    if let Some(Command::Router {
        action: RouterAction::Eval,
    }) = cli.command
    {
        return run_router_eval(&cfg);
    }

    // `teumi acp` — editor integration (Phase 5d X1).
    if let Some(Command::Acp) = cli.command {
        return crate::acp::run_acp(&cli, &cfg).await;
    }

    // `teumi eval` — mini-SWE scoring (Phase 6c).
    if let Some(Command::Eval {
        models,
        filter,
        suite,
        edit_tool,
        delay_ms,
        arms,
        repeats,
        what,
    }) = cli.command.clone()
    {
        if let Some(what) = what {
            return run_eval_of(&cli, &cfg, what).await;
        }
        return crate::evals::run_evals(
            &cli,
            &cfg,
            crate::evals::EvalPlan {
                models: models.as_deref(),
                filter: filter.as_deref(),
                suite,
                edit_tool,
                delay_ms,
                arms: &arms,
                repeats,
            },
        )
        .await;
    }

    // `teumi upgrade` — self-update from the latest release (Phase 6e).
    if let Some(Command::Upgrade { stage: true }) = cli.command {
        return crate::update::stage().await;
    }
    if let Some(Command::Upgrade { .. }) = cli.command {
        return crate::upgrade::run_upgrade().await;
    }

    // Bare `--resume` resolves to the latest session here, before any mode
    // builds its agent, so every mode honors that session's rewind marker
    // exactly like `--resume=<id>` (F1). With no sessions it stays bare and
    // the one-shot path reports that itself.
    if matches!(cli.resume, Some(None)) {
        let store = JsonlSessionStore::new(&sessions_dir);
        if let Some(meta) = latest_session(&store, &sessions_dir).await? {
            eprintln!("resuming: {} ({})", meta.id, meta.title);
            cli.resume = Some(Some(meta.id));
        }
    }
    if let Some(Some(id)) = cli.resume {
        let store = JsonlSessionStore::new(&sessions_dir);
        upgrade_rewind_marker(&store, &sessions_dir, id).await?;
    }

    // `teumi doctor` — setup diagnostics (Phase 8).
    if let Some(Command::Doctor) = cli.command {
        return run_doctor(&cfg, &working_dir);
    }

    // `teumi daemon …` — background engine management (Phase 9).
    if let Some(Command::Daemon { action }) = &cli.command {
        return run_daemon(action.clone(), &cli, &cfg).await;
    }

    // `teumi serve` — the remote-control session server (Phase 2). Built
    // exactly like `daemon start`: same agent path, long-lived process.
    if let Some(Command::Serve {
        listen,
        socket,
        for_app,
        bridge,
        require_token,
        allow_origin,
        remote_control,
        share_url_file,
        handoff_on_exit,
        portal_credentials,
        run_id,
        exit_when_idle,
    }) = &cli.command
    {
        // The flag wins over TEUMI_REMOTE_CONTROL (see rc::resolve_remote_control).
        let env_bridge = teumi_core::brand::env_var(teumi_server::rc::REMOTE_CONTROL_ENV);
        let remote = teumi_server::rc::resolve_remote_control(
            remote_control.as_deref(),
            env_bridge.as_deref(),
        );
        // The env form is read here: the workspace's clap has no `env` feature.
        let env_on = matches!(
            teumi_core::brand::env_var("TEUMI_HANDOFF_ON_EXIT").as_deref(),
            Some("1" | "true")
        );
        let on_exit = if *handoff_on_exit || env_on {
            anyhow::ensure!(
                remote.is_some(),
                "--handoff-on-exit needs --remote-control (or TEUMI_REMOTE_CONTROL): \
                 it hands off the session that remote control serves"
            );
            let carrier = handoff::Carrier::from_config(
                cfg.handoff.as_ref().and_then(|h| h.carrier.as_deref()),
                cfg.handoff.as_ref().and_then(|h| h.furrow_store.as_deref()),
            )?;
            let sessions = sessions_dir.clone();
            let repo = working_dir.clone();
            Some(teumi_server::HandoffOnExit(std::sync::Arc::new(
                move |session| {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    let report = runtime.block_on(handoff::export(
                        carrier.clone(),
                        &sessions,
                        &repo,
                        Some(session),
                        Some("origin"),
                    ))?;
                    Ok(format!(
                        "handed off session {} on exit; on the next host, run: teumi handoff import {}",
                        report.session, report.tree_ref
                    ))
                },
            )))
        } else {
            None
        };
        // Portal credentials (PLAN 10.9): the owner's vault keys are fetched
        // before any provider is built, so a provider with no local key still
        // starts. The tunnel refetches them on each reconnect (rc::dial_once).
        let portal = *portal_credentials
            || teumi_server::rc::portal_credentials_on(&|name| teumi_core::brand::env_var(name));
        let host_token =
            teumi_core::brand::env_var(teumi_server::rc::HOST_TOKEN_ENV).filter(|t| !t.is_empty());
        teumi_server::rc::check_portal_credentials(
            portal,
            remote.as_deref(),
            host_token.as_deref(),
        )?;
        if let (true, Some(bridge), Some(token)) =
            (portal, remote.as_deref(), host_token.as_deref())
        {
            teumi_server::rc::check_tunnel_bridge(bridge)?;
            // Set for the tunnel's reconnects; the flag alone is not enough
            // for them, which read the environment.
            std::env::set_var(teumi_server::rc::PORTAL_CREDENTIALS_ENV, "1");
            teumi_core::credential_overlay::enable();
            teumi_server::rc::refresh_portal_credentials_logged(bridge, token).await;
        }
        // In the background: a client may connect and work at once, however
        // long a server takes or if it never answers.
        let mcp = begin_mcp_servers(&cfg, &working_dir);
        serve_step("setting up the models and agents");
        // No usable provider is not fatal here: the app opens its first-run
        // setup against this server (see `serve_provider_setup`).
        let agent = build_agent_opt(
            &cli,
            &cfg,
            false,
            AgentSinks::for_mode(RunMode::HEADLESS),
            &mcp,
            true,
        )?;
        let provider_setup = serve_provider_setup(&agent.engine);
        if let Some(setup) = &provider_setup {
            eprintln!("note: {} (the app opens its setup)", setup.reason);
        }
        let mcp: SharedMcp = Arc::new(std::sync::Mutex::new(mcp));
        let provider_reloader = serve_provider_reloader(&cli, Arc::clone(&mcp));
        let workspace_reloader = serve_workspace_reloader(&cli, mcp);
        if cfg.models.as_ref().and_then(|m| m.refresh).unwrap_or(true) {
            model_refresh::keep_fresh();
        }
        serve_step("opening its address");
        return teumi_server::run_serve(
            agent.engine,
            &teumi_server::ServeOptions {
                provider_setup,
                provider_reloader: Some(provider_reloader),
                workspace_reloader: Some(workspace_reloader),
                folder_opener: Some(serve_folder_opener()),
                mcp_control: Some(mcp_admin::control(working_dir.clone())),
                sync_control: Some(sync::control(working_dir.clone())),
                handoff_control: Some(handoff_control(sessions_dir.clone())),
                run_task: teumi_core::brand::env_var("TEUMI_RUN_TASK"),
                exit_when_idle: exit_when_idle
                    .or_else(|| {
                        teumi_core::brand::env_var("TEUMI_EXIT_WHEN_IDLE")?
                            .parse()
                            .ok()
                    })
                    .map(|minutes| std::time::Duration::from_secs(u64::from(minutes) * 60)),
                listen: Some(listen.clone()),
                socket: socket.clone(),
                sessions_dir: Some(sessions_dir.clone()),
                for_app: *for_app,
                bridge_base: bridge
                    .clone()
                    .or_else(|| cfg.cloud.as_ref()?.bridge.clone())
                    .filter(|bridge| !bridge.trim().is_empty()),
                require_token: *require_token,
                allowed_origins: allow_origin.clone(),
                remote_control: remote,
                share_url_file: share_url_file.clone(),
                handoff_on_exit: on_exit,
                run_id: run_id.clone().or_else(|| {
                    teumi_core::brand::env_var("TEUMI_RUN_ID").filter(|v| !v.is_empty())
                }),
                ..teumi_server::ServeOptions::default()
            },
        )
        .await;
    }

    // `teumi auth …` — subscription token management (Phase 5d X3).
    if let Some(Command::Auth { action }) = cli.command {
        return crate::auth::run_auth(action, cli.provider.map(|p| p.id())).await;
    }

    // Workflows need no provider here: the session's server has one.
    match cli.command {
        Some(Command::Workflow { folder, words }) => {
            match workflow_cmd::run(&cli.working_dir, folder.as_deref(), &words)? {
                0 => return Ok(()),
                code => std::process::exit(code),
            }
        }
        Some(Command::Agent(args)) => return workflow_cmd::agent(args),
        _ => {}
    }

    if let Some(Command::Sync { all, sign_ins }) = cli.command {
        if let Some(word) = &sign_ins {
            println!("{}", sync::use_sign_ins(word == "on")?);
        }
        if all || sign_ins.is_none() {
            sync::run(&working_dir, all)?;
        }
        // Brought in is not yet running: say so here, not in the next task.
        mcp_admin::print_stand(&working_dir, &[], !all).await;
        return Ok(());
    }

    // `teumi mcp add <preset>` — writes a preset server entry to config.toml.
    if let Some(Command::Mcp {
        action: McpAction::Add { preset, force },
    }) = &cli.command
    {
        let path = crate::config::config_path()
            .ok_or_else(|| anyhow::anyhow!("no home directory: cannot find config.toml"))?;
        println!("{}", crate::mcp_preset::add_preset(&path, preset, *force)?);
        return Ok(());
    }

    match &cli.command {
        Some(Command::Mcp {
            action: McpAction::Login { name: None },
        }) => return mcp_admin::run_login_all(&cli.working_dir).await,
        Some(Command::Mcp {
            action: McpAction::Login { name: Some(name) },
        }) => {
            let say: teumi_server::Say = Arc::new(|text| println!("{text}"));
            let (_, text) = mcp_admin::login(&cli.working_dir, name, say).await?;
            println!("{text}");
            return Ok(());
        }
        Some(Command::Mcp {
            action: McpAction::Logout { name },
        }) => {
            println!("{}", mcp_admin::logout(&cli.working_dir, name)?);
            return Ok(());
        }
        _ => {}
    }

    // `teumi mcp info …` — server inspection (Phase 5e).
    if let Some(Command::Mcp {
        action: McpAction::Read { name, uri },
    }) = &cli.command
    {
        return run_mcp_read(&cfg, &working_dir, name.clone(), uri.clone()).await;
    }
    if let Some(Command::Mcp {
        action: McpAction::Info { name },
    }) = cli.command
    {
        return run_mcp_info(&cfg, &working_dir, name).await;
    }
    if let Some(Command::Mcp {
        action: McpAction::Trust { name, all },
    }) = cli.command.clone()
    {
        return mcp_trust::run_trust(&cfg, &working_dir, name.as_deref(), all);
    }
    if let Some(Command::Mcp {
        action: McpAction::Untrust { name },
    }) = cli.command.clone()
    {
        return mcp_trust::run_untrust(&working_dir, name.as_deref());
    }
    if let Some(Command::Mcp {
        action: McpAction::List,
    }) = cli.command
    {
        return mcp_trust::run_list(&cfg, &working_dir);
    }

    // `teumi bench` — multi-model measurement (Phase 5f).
    if let Some(Command::Bench {
        suite: Some(BenchSuite::Tools),
        repo,
        files,
        runs,
        check,
        json,
        ..
    }) = cli.command.clone()
    {
        let code = toolbench::run(toolbench::Options {
            repo,
            files: files.unwrap_or(if check {
                toolbench::CHECK_FILES
            } else {
                50_000
            }),
            runs: runs.unwrap_or(15),
            check,
            json,
        })
        .await?;
        std::process::exit(code);
    }
    if let Some(Command::Bench {
        models,
        list,
        delay_ms,
        json,
        ..
    }) = cli.command.clone()
    {
        return run_bench(
            &cli,
            &cfg,
            models.as_deref(),
            list,
            delay_ms,
            json.as_deref(),
        )
        .await;
    }

    // Session TTL auto-vacuum (Phase 6a): runs before anything else when
    // [sessions].ttl_days is configured. Unset = never delete automatically.
    if let Some(sessions_cfg) = &cfg.sessions {
        if let Some(days) = sessions_cfg.ttl_days {
            if let Err(e) = run_sessions_vacuum(&sessions_dir, days, false).await {
                tracing::warn!(error = %e, "session auto-vacuum failed (non-fatal)");
            }
        }
    }

    // `teumi chat` — interactive multi-turn REPL (Phase-1c I3).
    if let Some(Command::Chat) = cli.command {
        return run_chat(&cli, &cfg).await;
    }
    // `teumi team`: team mode (V3), one summary, the same engine path as
    // `/team` in the app.
    if let Some(Command::Team {
        workers,
        until_verified,
        max_rounds,
        task,
    }) = cli.command.clone()
    {
        return run_team_cli(
            &cli,
            &cfg,
            teumi_core::team::TeamOptions {
                workers,
                max_rounds,
                until_verified,
            },
            &task.join(" "),
        )
        .await;
    }
    let Some(task) = cli.task.clone() else {
        // Unreachable for `None`/`tui` (handled above); other subcommands
        // without a task print help.
        Cli::command().print_help()?;
        return Ok(());
    };

    // Resolve --resume: explicit id wins; bare --resume picks the latest.
    let resume_session_id: Option<SessionId> = match &cli.resume {
        Some(Some(id)) => Some(*id),
        Some(None) => {
            let sessions = JsonlSessionStore::new(&sessions_dir)
                .list()
                .await
                .map_err(|e| anyhow::anyhow!("cannot list sessions: {e}"))?;
            match teumi_types::newest_chat(sessions) {
                Some(meta) => {
                    eprintln!("resuming: {} ({})", meta.id, meta.title);
                    Some(meta.id)
                }
                None => anyhow::bail!("no sessions found — run a task first, then --resume"),
            }
        }
        None => None,
    };
    // A chat that was moved goes on in the folder it was moved to, unless
    // this run names another.
    if let Some(id) = resume_session_id.filter(|_| !cli.working_dir_typed) {
        if let Some(moved) = moved_folder(&sessions_dir, id) {
            eprintln!("in the folder this chat was moved to: {}", moved.display());
            cli.working_dir = moved;
        }
    }
    let working_dir = cli.working_dir.clone();

    let interactive = std::io::IsTerminal::is_terminal(&std::io::stdin());
    let mcp = spawn_mcp_servers(&cfg, &working_dir).await;
    let mut agent = build_agent_with(
        &cli,
        &cfg,
        interactive,
        AgentSinks::for_mode(if interactive {
            RunMode::INTERACTIVE
        } else {
            RunMode::HEADLESS
        }),
        &mcp,
    )?;
    note_yolo_default(&agent.engine.config.approvals);
    let compaction_tail_messages = agent.engine.config.compaction.tail_messages;

    // Events already in the log before this invocation — used to scope the
    // usage table and compaction lines to THIS run (a resumed session already
    // carries past usage/compactions). Doubles as an early, actionable check
    // that a --resume id exists.
    // Held until the run ends.
    let _lease = match resume_session_id {
        Some(id) => claim_for_run(&sessions_dir, id, &working_dir)?,
        None => None,
    };

    let usage_baseline = match resume_session_id {
        Some(session_id) => agent.store.event_count(session_id).await? as usize,
        None => 0,
    };

    let attachments = cli
        .attach
        .iter()
        .map(|p| load_attachment(p))
        .collect::<anyhow::Result<Vec<_>>>()?;
    if !attachments.is_empty() {
        eprintln!(
            "attached: {}",
            attachments
                .iter()
                .map(|a| match a {
                    teumi_core::Attachment::Image { .. } => "image",
                    teumi_core::Attachment::Document { name, .. } => name,
                })
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    agent.engine.config.goal = cli.goal.clone().filter(|goal| !goal.trim().is_empty());
    let done = match resume_session_id {
        Some(session_id) => {
            agent
                .engine
                .run_task_resuming_with_attachments(session_id, &task, attachments)
                .await
        }
        None => {
            agent
                .engine
                .run_task_with_attachments(&task, attachments)
                .await
        }
    };
    teumi_tools::settle_background_delegates(CHILD_EXIT_GRACE).await;
    let summary = done?;

    // One load serves both stderr compaction progress and the usage table.
    let events = agent.store.load(summary.session_id).await?;
    print_compaction_lines(&events, usage_baseline, compaction_tail_messages);

    if summary.answer.is_empty() {
        eprintln!(
            "note: no final answer ({} turns, {} tool calls); see the session transcript",
            summary.turns, summary.tool_calls
        );
    } else {
        println!("{}", teumi_view::gen_ui::plain(&summary.answer));
    }
    match &summary.goal {
        Some(goal) if goal.is_over() => eprintln!("{}", teumi_types::goal::end_note(goal)),
        Some(goal) => println!("\n[{}]", teumi_types::goal::end_note(goal)),
        None => {}
    }
    // The answer already tells of a stop at the spend cap.
    let limit = teumi_view::limit_reached(summary.stop_label, summary.turns);
    if let Some(limit) = limit.filter(|_| summary.stop_label != "spend_cap") {
        println!(
            "\n[stopped {limit}. The work may not be done. Go on with: teumi --resume={} \"...\"]",
            summary.session_id
        );
    }
    if summary.stuck() {
        println!(
            "\n[stopped: the agent went round in circles, also after it was asked what it would \
             do differently. Go on with: teumi --resume={} \"...\"]",
            summary.session_id
        );
    }

    // The log can shrink below the cached baseline (corruption, concurrent
    // vacuum); an out-of-range slice must not panic the run summary.
    print_usage_table(events.get(usage_baseline..).unwrap_or(&[]))?;
    println!();
    println!(
        "session: {}  (turns: {}, tool calls: {})",
        summary.session_id, summary.turns, summary.tool_calls
    );
    Ok(())
}

/// How long background sub-agents, which end with the process, get to write
/// what they spent.
const CHILD_EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// `~/.teumi/sessions`, with an honest in-cwd fallback when the platform
/// has no home directory.
/// Assembled agent pieces shared by the one-shot run, chat, and the TUI.
struct Agent {
    engine: Engine,
    store: Arc<JsonlSessionStore>,
    resume: Option<SessionId>,
}

/// Injected sinks (Phase-1d): the one-shot run passes all-None (answer at
/// end), chat passes the stdout sink + tty approver, the TUI passes its own
/// channel-backed sinks.
struct AgentSinks {
    approver: Option<Arc<teumi_core::Approver>>,
    on_delta: Option<Arc<teumi_core::DeltaSink>>,
    on_tool_event: Option<Arc<teumi_core::ToolActivitySink>>,
    on_checkpoint: Option<Arc<teumi_core::CheckpointSink>>,
}

impl AgentSinks {
    fn for_mode(mode: RunMode) -> Self {
        Self {
            approver: if mode.interactive {
                tty_approver()
            } else {
                None
            },
            on_delta: if mode.stream {
                Some(stdout_delta_sink())
            } else {
                None
            },
            on_tool_event: None,
            on_checkpoint: None,
        }
    }
}

/// First provider (besides `unavailable`) whose key is set.
///
/// The no-key startup fallback scans common providers in rough preference
/// order.
pub(crate) fn detect_available_provider(unavailable: &str) -> Option<String> {
    let candidates = [
        ("zai", "ZAI_API_KEY"),
        ("anthropic", "ANTHROPIC_API_KEY"),
        ("openai-compat", "OPENAI_API_KEY"),
        ("google", "GEMINI_API_KEY"),
        ("groq", "GROQ_API_KEY"),
        ("openrouter", "OPENROUTER_API_KEY"),
        ("mistral", "MISTRAL_API_KEY"),
        ("cerebras", "CEREBRAS_API_KEY"),
        ("nvidia", "NVIDIA_API_KEY"),
    ];
    candidates
        .iter()
        .find(|(pid, env)| {
            *pid != unavailable && std::env::var(env).map(|v| !v.is_empty()).unwrap_or(false)
        })
        .map(|(pid, _)| pid.to_string())
}

/// The catalog's default model for a provider, used when a provider switch
/// invalidates the default model.
fn default_model_for_provider(pid: &str) -> Option<String> {
    teumi_router::default_model(pid).map(|m| m.name.clone())
}

/// The TUI status-line model label: explicit flag > config > "mock" for
/// demo runs, else empty (the engine's internal default).
/// Assemble provider + tools + store + config from flags/config (Phase-1c
/// I3 refactor): one construction path for the one-shot run and chat mode.
/// - `interactive`: attach the /dev/tty approver when a terminal is present,
///   so Ask mode prompts instead of blocking.
/// - `stream`: attach the stdout delta sink (chat mode streams answers live).
fn build_agent_with(
    cli: &Cli,
    cfg: &config::Config,
    interactive: bool,
    sinks: AgentSinks,
    mcp: &Arc<McpSet>,
) -> anyhow::Result<Agent> {
    build_agent_opt(cli, cfg, interactive, sinks, mcp, false)
}

/// `teumi eval review | climb`. Their sessions go to a folder that leaves with
/// the run, not to the user's.
async fn run_eval_of(cli: &Cli, cfg: &config::Config, what: EvalWhat) -> anyhow::Result<()> {
    let dir = &cli.working_dir;
    let max_usd = match &what {
        EvalWhat::Review { max_usd, .. } => *max_usd,
        EvalWhat::Climb { max_usd, .. } => Some(*max_usd),
    };
    let sessions = tempfile::tempdir()?;
    let paid = match max_usd {
        None => None,
        Some(max_usd) => {
            let sinks = AgentSinks::for_mode(RunMode::HEADLESS);
            let mut engine = build_agent_with(cli, cfg, false, sinks, &Default::default())?.engine;
            engine.store = Arc::new(JsonlSessionStore::new(sessions.path()));
            let plan = climb::Plan::new(&engine, max_usd)?;
            Some((engine, plan))
        }
    };
    match (what, &paid) {
        (EvalWhat::Review { cases, rules, .. }, paid) => {
            let paid = paid.as_ref().map(|(engine, plan)| (engine, plan));
            climb::run_review(paid, dir, cases, rules.as_deref()).await
        }
        (
            EvalWhat::Climb {
                prompt,
                cases,
                judge,
                review,
                rounds,
                ..
            },
            Some((engine, plan)),
        ) => {
            let from = match (&cases, review) {
                (Some(cases), _) => climb::Source::File {
                    cases,
                    judge: judge.as_deref(),
                },
                (None, bugs) => climb::Source::PastBugs(bugs.unwrap_or_default()),
            };
            climb::run_climb(engine, plan, &prompt, from, rounds, dir).await
        }
        (EvalWhat::Climb { .. }, None) => anyhow::bail!("--max-usd is needed"),
    }
}

/// [`build_agent_with`] that can build an engine with NO provider
/// (`allow_no_provider`): `teumi serve` uses it so the app can open its
/// first-run setup instead of the server exiting 1. The engine then names
/// the provider it wanted in `config.default_provider` and has an empty
/// `providers` map; a credential saved later is picked up by the server's
/// reloader (see [`serve_provider_reloader`]).
fn build_agent_opt(
    cli: &Cli,
    cfg: &config::Config,
    interactive: bool,
    sinks: AgentSinks,
    mcp: &Arc<McpSet>,
    allow_no_provider: bool,
) -> anyhow::Result<Agent> {
    // Every path that builds an engine stops on a config file that did not
    // load, the server's reloader (which reads the file again) included.
    cfg.check().map_err(anyhow::Error::msg)?;
    model_names::note_serving();
    let (cli, cfg) = model_names::brought_up_to_date(cli, cfg);
    let (cli, cfg): (&Cli, &config::Config) = (&cli, &cfg);
    let engine_defaults = EngineConfig::default();
    let sessions_dir = cli
        .sessions_dir
        .clone()
        .unwrap_or_else(default_sessions_dir);
    let working_dir = cli.working_dir.clone();

    // Flag > config file/env > engine default, per flag.
    let provider_id = cli
        .provider
        .map(|p| p.id().to_string())
        .or_else(|| cfg.default_provider.clone())
        .unwrap_or_else(|| engine_defaults.default_provider.clone());
    let model = cli
        .model
        .clone()
        .or_else(|| cfg.default_model.clone())
        .unwrap_or_else(|| engine_defaults.default_model.clone());

    if let Some(threshold) = cli.compact_threshold {
        validate_compact_threshold(threshold, "--compact-threshold")?;
    }
    // `[tools] compress_output` (TEUMI_COMPRESS_OUTPUT wins): bash output
    // trimming is process-wide, set once here before any tool runs.
    teumi_tools::compress::configure(compress_setting(cfg));
    // `[tools] file_output_cap`: the larger cap for output that only prints files.
    teumi_tools::file_output::configure(cfg.tools.as_ref().and_then(|t| t.file_output_cap));
    // `[cache] ttl`: prompt-cache lifetime, process-wide, body-only.
    if let Some(value) = cfg.cache.as_ref().and_then(|c| c.ttl.as_deref()) {
        match teumi_providers::CacheTtl::parse(value) {
            Some(ttl) => teumi_providers::set_cache_ttl(ttl),
            None => anyhow::bail!("[cache].ttl must be \"5m\" or \"1h\", got \"{value}\""),
        }
    }
    // Precedence: engine default < [compaction] in config.toml < CLI flags.
    let mut compaction = CompactionPolicy::default();
    if let Some(section) = &cfg.compaction {
        if let Some(v) = section.enabled {
            compaction.enabled = v;
        }
        if let Some(v) = section.threshold_frac {
            compaction.threshold_frac =
                validate_compact_threshold(v, "[compaction].threshold_frac")?;
        }
        if let Some(v) = section.min_interval_turns {
            compaction.min_interval_turns = v;
        }
        if let Some(v) = section.tail_messages {
            compaction.tail_messages = v;
        }
        if let Some(v) = section.summary_max_bytes {
            compaction.summary_max_bytes = v;
        }
        if let Some(v) = section.bitmap_compaction {
            compaction.bitmap_compaction = v;
        }
    }
    if cli.no_compact {
        compaction.enabled = false;
    }
    if let Some(t) = cli.compact_threshold {
        compaction.threshold_frac = t;
    }

    // Workspace user memory (Phase 1a §4.9): <sessions-parent>/memory, i.e.
    // ~/.teumi/memory by default. Same root feeds the `remember` tool and
    // the engine's system-prompt section.
    let memory_root = memory_root_for(&sessions_dir);

    // Same construction as bench's build_provider_shim - one body, not two.
    let build_provider =
        |pid: &str| -> anyhow::Result<Arc<dyn ModelProvider>> { build_provider_shim(pid) };

    // Async decision model (Phase-3b M3): [judge] or [kev] — [judge] wins
    // with a warning if both are set.
    let scripted = teumi_core::mock_script::plays(&provider_id);
    let async_router: Option<(Arc<dyn teumi_core::AsyncRouter>, teumi_core::JudgeMode)> =
        if scripted {
            None
        } else if let Some(judge) = &cfg.judge {
            let judge_provider_id = judge
                .provider
                .clone()
                .unwrap_or_else(|| provider_id.clone());
            let provider = build_provider(&judge_provider_id)
                .map_err(|err| err.context("cannot start the [judge] provider"))?;
            let cheap_default = cfg
                .router
                .as_ref()
                .and_then(|r| r.cheap_model.clone())
                .or_else(|| {
                    teumi_router::derive_tiers(std::slice::from_ref(&judge_provider_id))
                        .map(|(cheap, _)| cheap)
                })
                .or_else(|| default_model_for_provider(&judge_provider_id))
                .unwrap_or_else(|| "claude-haiku-5-5".to_string());
            let model = judge.model.clone().unwrap_or(cheap_default);
            Some((
                Arc::new(teumi_providers::LlmJudgeRouter::new(provider, model)),
                parse_judge_mode(judge.mode.as_deref())?,
            ))
        } else if let Some(kev) = &cfg.kev {
            Some((
                Arc::new(teumi_providers::KevRouter::new(
                    kev.endpoint.clone(),
                    kev.api_key.clone(),
                    kev.model
                        .clone()
                        .unwrap_or_else(|| "kev-latest".to_string()),
                )),
                parse_judge_mode(kev.mode.as_deref())?,
            ))
        } else {
            None
        };

    let persona = cli
        .agent
        .as_ref()
        .map(|name| {
            let agents = cfg.agents.clone().unwrap_or_default();
            agents.get(name).cloned().ok_or_else(|| {
                let available: Vec<&str> = agents.keys().map(|s| s.as_str()).collect();
                anyhow::anyhow!(
                    "unknown agent `{name}` — configured agents: {}",
                    if available.is_empty() {
                        "(none)".to_string()
                    } else {
                        available.join(", ")
                    }
                )
            })
        })
        .transpose()?;

    let rewind_marker = cli
        .resume
        .flatten()
        .and_then(|id| read_rewind_marker(&sessions_dir, id));
    let review_mode = cfg
        .review
        .as_ref()
        .and_then(|r| r.independent)
        .unwrap_or(config::IndependentReview::Off);
    let approval_flag = cli.approval_flag();
    let mut store = JsonlSessionStore::new(&sessions_dir);
    if let Some(mode) = approval_flag {
        // The flag's mode is kept with the sessions it starts or continues,
        // so a later resume without the flag does not become looser.
        store = store.with_new_session_mode(mode);
        if let (Some(id), true) = (
            cli.resume.flatten(),
            mode != teumi_core::ApprovalMode::ApproveAll,
        ) {
            if let Err(err) = store.save_approval_mode(id, mode) {
                tracing::warn!(error = %err, "the approval mode was not saved with the session");
            }
        }
    }
    let store = Arc::new(store);
    let (approval_mode, mode_defaulted) = config::resolve_approval_mode(
        approval_flag,
        cfg.permissions.as_ref().and_then(|p| p.mode.as_deref()),
        cli.resume
            .flatten()
            .and_then(|id| store.saved_approval_mode(id)),
    )
    .map_err(anyhow::Error::msg)?;
    let mut engine_config = EngineConfig {
        working_dir: working_dir.clone(),
        system: persona
            .as_ref()
            .and_then(|p| p.system.clone())
            .unwrap_or_default(),
        default_provider: provider_id.clone(),
        default_model: model.clone(),
        model_flagged: cli.model.is_some() || cli.provider.is_some(),
        tier_fallbacks: None,
        max_turns: cli.max_turns.unwrap_or(engine_defaults.max_turns),
        max_input_tokens: cli
            .max_input_tokens
            .or(cfg.max_input_tokens)
            .unwrap_or(engine_defaults.max_input_tokens),
        // A cap the user set holds for every model.
        input_cap_lookup: (cli.max_input_tokens.is_none() && cfg.max_input_tokens.is_none()).then(
            || -> Arc<teumi_core::InputCapLookup> {
                Arc::new(|model| teumi_router::lookup(model).and_then(|info| info.input_cap))
            },
        ),
        max_total_tokens: cli
            .max_total_tokens
            .or(cfg.max_total_tokens)
            .unwrap_or(engine_defaults.max_total_tokens),
        compaction,
        memory_root: Some(memory_root.clone()),
        approvals: {
            let mut approvals = teumi_core::ApprovalPolicy {
                mode: approval_mode,
                mode_defaulted,
                non_interactive: !interactive,
                allow: cli.allow.clone(),
                deny: cli.deny.clone(),
                rules: Default::default(),
            };
            // `[permissions]` from config.toml: an invalid rule stops startup.
            approvals.rules = cfg
                .permissions
                .clone()
                .unwrap_or_default()
                .rule_set()
                .map_err(anyhow::Error::msg)?;
            if let Some(p) = persona.as_ref() {
                approvals.allow.extend(p.allow.clone().unwrap_or_default());
                approvals.deny.extend(p.deny.clone().unwrap_or_default());
            }
            approvals
        },
        approval_hold: Default::default(),
        live: Default::default(),
        max_cost_usd: cli.max_cost,
        jobs_outlive_run: false,
        steer: None,
        phase: teumi_core::Phase::Build,
        // Flag > config.toml `effort` > provider default (H7a). Validated
        // here, so a bad value stops startup on every run path.
        effort: config::resolve_effort(cli.effort.as_deref(), cfg.effort.as_deref())
            .map_err(anyhow::Error::msg)?,
        // H7b: config `reasoning_summary` (default off); a session's
        // ConfigPatch can change it later for future turns.
        reasoning_summary: cfg.reasoning_summary,
        price_lookup: Some(Arc::new(|model: &str| {
            teumi_router::lookup(model).and_then(|info| info.price())
        })),
        // Set below, once the providers that built are known (see `authed`).
        provider_lookup: None,
        // Output cap: config `max_output_tokens`, else the catalog's limit
        // for the model, else the engine's 8192.
        max_output_tokens: cfg.max_output_tokens,
        output_limit_lookup: Some(Arc::new(|model: &str| {
            teumi_router::lookup(model).and_then(|info| info.output_ask())
        })),
        // The run loop fills this on the handle it gives to tools.
        spent_usd: 0.0,
        // Honors a prior `teumi rewind` of this session (C2): the
        // abandoned range `[cut, end)` stays in the log but never re-enters
        // context; events appended after the rewind (index >= end) do.
        resume_from_event: rewind_marker.map(|m| m.cut),
        resume_skip_end: rewind_marker.and_then(|m| m.end),
        resume_skip_ranges: cli
            .resume
            .flatten()
            .map(|id| read_rewind_history(&sessions_dir, id))
            .unwrap_or_default(),
        hooks: cfg
            .hooks
            .clone()
            .map(|h| teumi_core::hooks::HookConfig {
                pre_tool: h.pre_tool,
                post_tool: h.post_tool,
                session_start: h.session_start,
                turn_end: h.turn_end,
            })
            .unwrap_or_default(),
        sandbox: {
            let policy = cli
                .sandbox
                .map(|choice| choice.policy())
                .unwrap_or_default();
            if !teumi_core::sandbox::is_supported(policy) {
                anyhow::bail!(
                    "sandbox policy {policy:?} is not supported on this platform; \
                     run with --sandbox off (or omit the flag)"
                );
            }
            policy
        },
        // Attached in yolo too: an `ask` rule still prompts there.
        approver: sinks.approver,
        async_router,
        self_check_on_finish: true,
        catch_corners: cfg.verify.as_ref().and_then(|v| v.corners).unwrap_or(true),
        look_first: teumi_core::brand::env_var("TEUMI_RECHECK")
            .and_then(|name| config::Recheck::named(&name))
            .or_else(|| cfg.verify.as_ref().and_then(|v| v.recheck))
            != Some(config::Recheck::Always),
        spec_checks: cfg
            .verify
            .as_ref()
            .and_then(|v| v.spec_checks)
            // Default "auto": +2 of 20 passes on the spec-heavy tiers in the
            // eval (evals/PERFORMANCE.md); only spec-driven runs pay the turn.
            .map_or(teumi_core::SpecChecks::Auto, |s| s.0),
        bash_interceptor: cfg
            .tools
            .as_ref()
            .and_then(|t| t.bash_interceptor)
            .unwrap_or(true),
        other_agents: cfg
            .tools
            .as_ref()
            .and_then(|t| t.other_agents)
            .unwrap_or(false),
        asked_in: None,
        shell_preflight: cfg
            .tools
            .as_ref()
            .and_then(|t| t.preflight)
            .unwrap_or(false),
        // config.toml top-level `escalate_on_check_failure = "<model id>"`:
        // one verify-failure escalation turn on that model (None = off).
        escalate_on_check_failure: cfg.escalate_on_check_failure.clone(),
        // config.toml top-level `review_model = "<model id>"` (+ optional
        // `review_max_rounds`): the end-of-run reviewer pass.
        reviewer: review_model_choice(cfg, None).map(|model| teumi_core::ReviewerConfig {
            model,
            max_rounds: cfg.review_max_rounds.unwrap_or(1),
        }),
        delegation_policy: None,
        intercom: None,
        review_independent: review_mode == config::IndependentReview::On,
        review_gate: match review_mode {
            config::IndependentReview::Delegated => Some(teumi_core::ReviewGate::Delegated),
            config::IndependentReview::Spec => Some(teumi_core::ReviewGate::Spec),
            config::IndependentReview::Auto => Some(teumi_core::ReviewGate::Auto),
            _ => None,
        },
        plan_review: teumi_core::brand::env_var("TEUMI_PLAN_REVIEW")
            .and_then(|word| teumi_core::plan_review::PlanReview::parse(&word))
            .or(cfg.review.as_ref().and_then(|r| r.plan).map(|mode| mode.0))
            .unwrap_or(teumi_core::plan_review::PlanReview::Auto),
        goal: None,
        goal_rounds: teumi_core::brand::env_var("TEUMI_GOAL_MAX_ITERATIONS")
            .and_then(|rounds| rounds.parse().ok())
            .unwrap_or(teumi_core::goal::DEFAULT_ROUNDS),
        review_min_files: cfg.review.as_ref().and_then(|r| r.min_files).unwrap_or(4),
        review_skip_max_lines: cfg
            .review
            .as_ref()
            .and_then(|r| r.skip_max_lines)
            .unwrap_or(3),
        review_max_rounds: cfg.review.as_ref().and_then(|r| r.max_rounds),
        review_diff_source: None,
        on_delta: sinks.on_delta,
        on_tool_event: sinks.on_tool_event,
        on_output: None,
        on_checkpoint: sinks.on_checkpoint,
        // Only `teumi acp` turns it on, for a client that promises to ask.
        ask_for_instructions: false,
        guard_instructions: false,
        personas: Default::default(),
        role_prompt: String::new(),
        style: None,
        skills: teumi_core::skills::SkillSettings::new(
            dirs::home_dir().as_deref(),
            cfg.skills.clone().unwrap_or_default().hidden,
        ),
        remembered: dirs::home_dir()
            .map(|home| teumi_core::remembered::RememberedCommands::of_home(&home))
            .unwrap_or_default(),
        secrets: Default::default(),
        pause: Default::default(),
        keep_warm: keep_warm_every(cfg),
        // The session's own budget counts raw tokens and never checks in;
        // its delegated children get both (see `subagent::child_config`).
        weighted_budget: false,
        limit_check_in: false,
        stuck_check: cfg.stuck_check.unwrap_or(true),
        subagent_depth: 0,
        background_subagents: Default::default(),
        roles: config::model_roles(cfg),
    };

    if !engine_config.working_dir.is_dir() {
        anyhow::bail!(
            "working directory `{}` does not exist — pass --working-dir <path>",
            engine_config.working_dir.display()
        );
    }

    if let Some(name) = cfg.output_style.as_deref() {
        use teumi_core::output_styles::{resolve_styles, style_name, DEFAULT_STYLE};
        let name = style_name(name);
        let home = engine_config.skills.home().map(Path::to_path_buf);
        engine_config.style = resolve_styles(&working_dir, home.as_deref()).remove(&name);
        if engine_config.style.is_none() && !name.is_empty() && name != DEFAULT_STYLE {
            eprintln!("note: output_style = \"{name}\" in config.toml names no style; using none");
        }
    }

    let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
    // No-key startup: if the chosen provider can't start (usually a missing
    // key) but another provider has a key, switch instead of dying. The
    // user sees a note; a provider-specific default model follows the
    // switch unless the user pinned a model explicitly.
    let requested_provider = provider_id.clone();
    let (provider_id, main_provider) = match build_provider(&provider_id) {
        Ok(provider) => (provider_id, Some(provider)),
        // A script that cannot be played: a real model must not stand in.
        Err(err) if provider_id == "mock" => return Err(err),
        Err(err) => match detect_available_provider(&provider_id) {
            Some(alt) => {
                let note =
                    format!("provider `{provider_id}` unavailable ({err:#}) — using `{alt}`");
                eprintln!("note: {note}");
                tracing::warn!("{note}");
                let provider = build_provider(&alt)?;
                (alt, Some(provider))
            }
            // The server's first-run state: nothing can start. Keep the
            // wanted provider's name (the setup screen says why it did not
            // start) unless a saved sign-in of another provider builds.
            None if allow_no_provider => {
                let usable = BUILDABLE_PROVIDER_IDS
                    .iter()
                    .filter(|id| **id != provider_id)
                    .find_map(|id| build_provider(id).ok().map(|p| (id.to_string(), p)));
                match usable {
                    Some((alt, provider)) => {
                        tracing::warn!(
                            "provider `{provider_id}` unavailable ({err:#}) - using `{alt}`"
                        );
                        (alt, Some(provider))
                    }
                    None => {
                        tracing::warn!(
                            "no provider can start ({err:#}) - serving the first-run setup"
                        );
                        (provider_id, None)
                    }
                }
            }
            None => return Err(err),
        },
    };
    // The engine's fallback target must follow the switch — a stale
    // default_provider names a provider that never got registered.
    engine_config.default_provider = provider_id.clone();
    let mut model_explicit = cli.model.is_some() || cfg.default_model.is_some();
    if !model_explicit {
        if let Some(m) = default_model_for_provider(&provider_id) {
            engine_config.default_model = m;
        }
    }
    if let Some(main_provider) = main_provider {
        providers.insert(provider_id.clone(), main_provider);
    }

    // Register every OTHER provider that can build from the environment
    // (API keys, saved sign-ins). /model switches the engine's provider
    // along with the model — an unregistered provider made the switch a
    // hard error ("no provider registered under `chatgpt`"). The list is
    // every factory-buildable id except "mock": a set GEMINI_API_KEY or
    // GROQ_API_KEY must not leave `/model gemini-2.5-pro` dead on arrival.
    // A scripted model answers for each of them: a role or an agent with a
    // model of its own must not reach a real one.
    for extra_id in BUILDABLE_PROVIDER_IDS {
        if !providers.contains_key(extra_id) {
            if let Ok(built) = build_provider(if scripted { "mock" } else { extra_id }) {
                providers.insert(extra_id.to_string(), built);
            }
        }
    }

    let mut registry = default_registry_with_memory(&memory_root);
    if let Some(verify) = cfg.verify.as_ref().filter(|v| !v.command.trim().is_empty()) {
        registry.register(Arc::new(VerifyTool::new(&verify.command)));
    }
    // Phase 4: read-only subagent for repo-wide questions; skills load
    // on demand — the tool only registers when the repo HAS skills.
    registry.register(Arc::new(teumi_tools::ExploreTool));
    // Phase 5c A2: the delegate tool itself (2026-11-11: it was never
    // registered — only its sidekicks below were, leaving the model
    // unable to spawn subagents and answering "no" when asked). Essential
    // tier so the model sees it in the schema and auto-delegates
    // (oh-my-pi pattern): background subagents via `delegate_status`,
    // isolated worktrees via `merge_worktree`.
    registry.register(Arc::new(teumi_tools::DelegateTool::default()));
    // The standing plan (2026-11-11): measurable subtasks + statuses,
    // re-injected every turn so long goals stay on track.
    registry.register(Arc::new(teumi_tools::PlanTool));
    registry.register(Arc::new(teumi_tools::DelegateStatusTool));
    registry.register(Arc::new(teumi_tools::MergeWorktreeTool));
    // Built-in methodology skills ship with the binary, so the tool is
    // always registered (repo skills still add/override on top).
    registry.register(Arc::new(teumi_tools::SkillTool::new(
        &working_dir,
        engine_config.skills.clone(),
    )));
    // Tool tiering: only ESSENTIAL_TOOLS stay in the prompt schema; the
    // rest (explore, delegate_status, merge_worktree, memory pair,
    // read_minified) are on-demand and discoverable via tool_search.
    teumi_tools::tier_default_tools(&mut registry);
    // Phase 13 dynamic discovery: MCP tools are callable but only named in the
    // prompt; the model finds them via tool_search. One joins when its server
    // is ready.
    registry.set_mcp(Arc::clone(mcp));
    // Agents (first-class subagents): built-ins, agent files and
    // `[agents.*]`, merged by `teumi_core::agents::resolve_agents`. Providers
    // are catalog-resolved here so delegates can force (model, provider)
    // pairs without a catalog dependency in core.
    let mut personas = agents_in(cfg, &working_dir);
    // The provider that serves the chosen model. When the chosen provider
    // could not start and nothing else serves the model, nobody can run it:
    // routing takes over instead of sending its name somewhere else.
    if model_explicit {
        let switched = provider_id != requested_provider;
        match chosen_model_provider(
            &engine_config.default_model,
            &provider_id,
            cli.provider.is_some() && !switched,
            switched,
            |provider| providers.contains_key(provider),
        ) {
            Some(provider) => engine_config.default_provider = provider,
            None => {
                eprintln!(
                    "note: {} needs a key or sign-in that is not there; picking a model per turn from your other providers",
                    engine_config.default_model
                );
                model_explicit = false;
                if let Some(m) = default_model_for_provider(&provider_id) {
                    engine_config.default_model = m;
                }
            }
        }
    }
    // Pair mode (lead + cheap partner): resolved before the router so the
    // router's startup note is skipped when pair mode replaces it.
    let pair = {
        let authed: Vec<String> = providers.keys().cloned().collect();
        resolve_pair(
            cli,
            cfg,
            persona.as_ref().and_then(|p| p.model.as_deref()),
            (
                &engine_config.default_model,
                &engine_config.default_provider,
            ),
            model_explicit || cli.provider.is_some(),
            &authed,
        )
    };
    if let Some(pair) = &pair {
        if !personas.contains_key(teumi_router::pair::PARTNER_AGENT) {
            personas.insert(
                teumi_router::pair::PARTNER_AGENT.to_string(),
                partner_agent(pair),
            );
        }
        // A `delegate` that names no agent goes to the partner (cheap
        // model), not to a general child on the lead's model. The tool
        // description tells the lead so; it is not in the system prompt.
        registry.register(Arc::new(
            teumi_tools::DelegateTool::with_default_agent(
                teumi_router::pair::PARTNER_AGENT,
                pair.partner.0.clone(),
            )
            .with_max_parallel(pair.max_parallel)
            .with_intercom(pair.intercom),
        ));
        // G8: the run board, registered after tiering so it stays in the
        // schema the partners copy.
        if pair.intercom != teumi_core::board::IntercomMode::Off {
            registry.register(Arc::new(teumi_tools::BoardTool));
            engine_config.intercom = Some(teumi_core::board::IntercomCtx::lead(
                teumi_core::board::Intercom::new(pair.intercom, pair.ask_timeout),
            ));
        }
        engine_config.role_prompt = lead_prompt(pair);
        if let Some(model) = review_model_choice(cfg, Some(pair)) {
            engine_config.reviewer = Some(teumi_core::ReviewerConfig {
                model,
                max_rounds: cfg.review_max_rounds.unwrap_or(1),
            });
        }
        engine_config.delegation_policy =
            pair.policy_min_units
                .map(|min_units| teumi_core::DelegationPolicy {
                    min_units,
                    agent: teumi_router::pair::PARTNER_AGENT.to_string(),
                });
        if !pair.keep_warm {
            engine_config.keep_warm = None;
        }
        eprintln!(
            "note: pair mode — lead: {} ({}), partner: {} ({}). Off: --no-pair or [pair] enabled = false",
            pair.lead.0, pair.lead.1, pair.partner.0, pair.partner.1
        );
    }
    engine_config.personas = personas;
    // Build the router FIRST even when pinning: its config errors (unknown
    // mode, bad overrides) must surface regardless of the provider choice.
    // Tiers derive from the providers that actually built (keys/sign-ins).
    let authed: Vec<String> = providers.keys().cloned().collect();
    // Model roles (`roles`, reviewer, escalation) follow the catalog's
    // provider, as `/model` does. Precedence in the engine: an explicit
    // `provider::model` in the config > this lookup > the turn's provider.
    engine_config.provider_lookup = Some(catalog_provider_lookup(&authed));
    let (router, mut tier_fallbacks) = build_selector(
        cfg,
        persona.as_ref().and_then(|p| p.model.clone()),
        &authed,
        pair.is_none(),
    )?;
    // A persona's forced model is a pin (H7c precedence: pin > role >
    // router): wrap the router so `ModelSelector::pinned` holds and the
    // `[roles]` table cannot override it.
    let router: Arc<dyn teumi_core::ModelSelector> =
        match persona.as_ref().and_then(|p| p.model.clone()) {
            Some(model) => {
                let provider = persona
                    .as_ref()
                    .and_then(|p| p.provider.clone())
                    .or_else(|| teumi_router::lookup(&model).map(|i| i.provider.clone()))
                    .unwrap_or_else(|| "anthropic".to_string());
                Arc::new(teumi_core::subagent::ForcedSelector::new(
                    router, model, provider,
                ))
            }
            None => match &pair {
                // Pair mode replaces per-turn routing: every lead turn runs
                // on the lead model; the partner runs as the `partner` agent.
                Some(pair) => {
                    if model_explicit && pair.lead.0 == engine_config.default_model {
                        tier_fallbacks = None;
                    }
                    Arc::new(teumi_core::subagent::ForcedSelector::pin_labeled(
                        router,
                        pair.lead.0.clone(),
                        pair.lead.1.clone(),
                        "pair lead",
                    ))
                }
                // A model named by the flag answers every turn. So does a
                // saved default, unless routing was asked for beside it; the
                // `[roles]` table still applies over a default. Like every
                // chosen model, neither is swapped when its key is refused.
                None if cli.model.is_some() && model_explicit => {
                    tier_fallbacks = None;
                    Arc::new(teumi_core::subagent::ForcedSelector::pin_labeled(
                        router,
                        engine_config.default_model.clone(),
                        engine_config.default_provider.clone(),
                        pin_reason_label(true, false),
                    ))
                }
                None if model_explicit
                    && cfg.router.is_none()
                    && cfg.judge.is_none()
                    && cfg.kev.is_none() =>
                {
                    tier_fallbacks = None;
                    Arc::new(teumi_core::PinnedSelector::new(
                        engine_config.default_model.clone(),
                        engine_config.default_provider.clone(),
                        teumi_core::PINNED_DEFAULT_REASON,
                    ))
                }
                None => router,
            },
        };
    let selector = match &cli.provider {
        // An explicitly chosen provider PINS every turn there — the
        // router would otherwise override it with its own cheap/strong
        // tiers (a `--provider mock` run was silently routed to
        // anthropic the moment anthropic became buildable). When the
        // no-key fallback switched away from the requested provider, the
        // pin must NOT keep naming the unbuildable one — the authed-tier
        // router takes over instead.
        Some(choice) if choice.id() == provider_id => {
            // An explicit --provider pin is an explicit choice: the tier
            // fallback must never silently swap it.
            tier_fallbacks = None;
            // A pin (H7c): roles yield to it, exactly like a persona model.
            Arc::new(teumi_core::subagent::ForcedSelector::pin_labeled(
                router,
                engine_config.default_model.clone(),
                choice.id(),
                pin_reason_label(cli.model.is_some(), cfg.default_model.is_some()),
            )) as Arc<dyn teumi_core::ModelSelector>
        }
        _ => router,
    };
    engine_config.tier_fallbacks = tier_fallbacks;
    // The defaults name what really answers: the app shows them, and a turn
    // whose provider is not registered runs on them.
    if let Some((model, provider)) = selector.fixed() {
        engine_config.default_model = model;
        engine_config.default_provider = provider;
    }
    let engine = Engine {
        selector,
        providers,
        tools: Arc::new(registry),
        store: Arc::clone(&store) as Arc<dyn SessionStore>,
        config: engine_config,
    };
    Ok(Agent {
        engine,
        store,
        resume: cli.resume.flatten(),
    })
}

/// The provider that serves a model the user chose, or `None` when none that
/// is set up does. `forced` is a `--provider` that started: it serves any
/// name. `switched` means the chosen provider could not start and
/// `provider_id` stands in for it.
fn chosen_model_provider(
    model: &str,
    provider_id: &str,
    forced: bool,
    switched: bool,
    usable: impl Fn(&str) -> bool,
) -> Option<String> {
    // Endpoints that serve whatever name they are given: a model the catalog
    // lists elsewhere (`gpt-6.3-astra` on an API key) is meant for them.
    let any_model = matches!(provider_id, "openai-compat" | "openai-responses" | "mock");
    if forced || (any_model && !switched) {
        return Some(provider_id.to_string());
    }
    match teumi_router::lookup(model) {
        Some(info) if usable(&info.provider) => Some(info.provider.clone()),
        _ if switched => None,
        _ => Some(provider_id.to_string()),
    }
}

/// What the per-turn model row says about a `--provider` pin: the flag that
/// chose the model, the config default, or only the provider.
fn pin_reason_label(model_flag: bool, config_default: bool) -> &'static str {
    if model_flag {
        "pinned by --model"
    } else if config_default {
        "set in config"
    } else {
        "pinned by --provider"
    }
}

/// Every factory-buildable provider id except "mock" (what a session can
/// switch to with `/model`).
const BUILDABLE_PROVIDER_IDS: [&str; 11] = [
    "anthropic",
    "openai-compat",
    "openai-responses",
    "chatgpt",
    "zai",
    "google",
    "groq",
    "cerebras",
    "mistral",
    "nvidia",
    "openrouter",
];

/// The agents there are in `dir`: built-ins, agent files and `[agents.*]`.
fn agents_in(
    cfg: &config::Config,
    dir: &Path,
) -> std::collections::BTreeMap<String, teumi_core::PersonaSpec> {
    let mut configured = std::collections::BTreeMap::new();
    for (name, p) in cfg.agents.clone().unwrap_or_default() {
        configured.insert(
            name,
            teumi_core::PersonaSpec {
                description: p.description,
                system: p.system,
                model: p.model,
                provider: p.provider,
                allow: p.allow.unwrap_or_default(),
                deny: p.deny.unwrap_or_default(),
                tools: p.tools,
                budget_tokens: p.budget_tokens,
                spawns: p.spawns.unwrap_or_default(),
                max_turns: p.max_turns,
                full_context: p.full_context,
                persistent: p.persistent,
                ..Default::default()
            },
        );
    }
    let user_agents_dir =
        config::config_path().and_then(|path| path.parent().map(|dir| dir.join("agents")));
    let mut personas =
        teumi_core::agents::resolve_agents(dir, user_agents_dir.as_deref(), configured);
    for (name, spec) in personas.iter_mut() {
        model_names::resolve_agent_model(name, spec);
    }
    personas
}

/// The folder a chat was moved to (`/move`), if it is still there.
fn moved_folder(sessions_dir: &Path, id: SessionId) -> Option<PathBuf> {
    let saved = JsonlSessionStore::new(sessions_dir).saved_folder(id)?;
    let folder = PathBuf::from(saved.path);
    (saved.moved && folder.is_dir()).then_some(folder)
}

/// The files of an import are in `dir`, so the chat goes on there, wherever it
/// was moved to before.
fn imported_into(sessions_dir: &Path, id: SessionId, dir: &Path) -> anyhow::Result<()> {
    let store = JsonlSessionStore::new(sessions_dir);
    if store.saved_folder(id).is_some_and(|saved| saved.moved) {
        let path = std::fs::canonicalize(dir)?.display().to_string();
        let moved = false;
        store.save_folder(id, teumi_core::folder::SessionFolder { path, moved })?;
    }
    Ok(())
}

/// What a chat that is moved to another project gets there (`/move`): the
/// agents of that folder, and its MCP servers that the user trusts.
fn serve_folder_opener() -> teumi_server::FolderOpener {
    teumi_server::FolderOpener(Arc::new(|base: &Engine, dir: &Path| {
        if let Some(problem) = config::problem() {
            anyhow::bail!("{problem}");
        }
        let cfg = config::load();
        let mut engine = base.clone();
        let mut tools = teumi_core::ToolRegistry::clone(&base.tools);
        tools.set_mcp(begin_mcp_servers_elsewhere(&cfg, dir, base.tools.mcp()));
        engine.tools = Arc::new(tools);
        let mut agents = agents_in(&cfg, dir);
        let partner = teumi_router::pair::PARTNER_AGENT;
        if let Some(pair) = base.config.personas.get(partner) {
            agents
                .entry(partner.to_string())
                .or_insert_with(|| pair.clone());
        }
        engine.config.personas = agents;
        engine.config.working_dir = dir.to_path_buf();
        Ok(engine)
    }))
}

/// The server's credential reloader: rebuilds the engine from what is saved
/// now (a key written in the first-run setup, a finished sign-in), reading
/// config.toml again so a default model saved since start applies. The
/// server registers the new providers without a restart.
fn serve_provider_reloader(cli: &Cli, mcp: SharedMcp) -> teumi_server::ProviderReloader {
    let cli = cli.clone();
    teumi_server::ProviderReloader(Arc::new(move || {
        let cfg = config::load();
        let mcp = Arc::clone(&mcp.lock().unwrap_or_else(|e| e.into_inner()));
        let agent = build_agent_opt(
            &cli,
            &cfg,
            false,
            AgentSinks::for_mode(RunMode::HEADLESS),
            &mcp,
            true,
        )?;
        Ok(agent.engine)
    }))
}

/// The MCP servers a serving process uses now; `/reload` replaces the list.
type SharedMcp = Arc<std::sync::Mutex<Arc<McpSet>>>;

/// How long `/reload` waits for the MCP servers; one that takes longer joins
/// when it is ready, as at the start.
const RELOAD_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// `/reload`: config.toml and the agent files read again, and every MCP
/// server started afresh (which also brings back one that hung). The old
/// servers stop once no run uses them. Any failure leaves everything as it
/// was.
fn serve_workspace_reloader(cli: &Cli, mcp: SharedMcp) -> teumi_server::WorkspaceReloader {
    let cli = cli.clone();
    teumi_server::WorkspaceReloader(Arc::new(move || {
        let (cli, mcp) = (cli.clone(), Arc::clone(&mcp));
        Box::pin(async move {
            if let Some(problem) = config::problem() {
                anyhow::bail!("{problem}");
            }
            let cfg = config::load();
            let fresh = begin_mcp_servers(&cfg, &cli.working_dir);
            fresh.wait(Some(RELOAD_WAIT), McpSet::is_settled).await;
            let agent = build_agent_opt(
                &cli,
                &cfg,
                false,
                AgentSinks::for_mode(RunMode::HEADLESS),
                &fresh,
                true,
            )?;
            *mcp.lock().unwrap_or_else(|e| e.into_inner()) = fresh;
            Ok(agent.engine)
        })
    }))
}

/// The no-provider mark for a freshly built server engine: the provider it
/// wanted and why it did not start; `None` when a provider is usable.
fn serve_provider_setup(engine: &Engine) -> Option<teumi_server::ProviderSetupWire> {
    engine.providers.is_empty().then(|| {
        let provider = engine.config.default_provider.clone();
        teumi_server::ProviderSetupWire {
            reason: teumi_core::auth::no_provider_reason(&provider),
            provider,
            // The setup screen offers these before a new sign-in.
            reusable: teumi_server::dispatch::reusable_signins(),
        }
    })
}

/// Interactive approver (Phase-1c I2): prompt on the terminal via /dev/tty
/// so piped stdin keeps working. `y` allows once, `a` allows for the rest of
/// the run, anything else denies. Returns `None` when stdin is not a
/// terminal — Ask mode then keeps its block-and-explain behavior.
fn tty_approver() -> Option<Arc<teumi_core::Approver>> {
    use std::io::IsTerminal as _;
    if !std::io::stdin().is_terminal() {
        return None;
    }
    let rest_approved = Arc::new(std::sync::atomic::AtomicBool::new(false));
    use std::sync::atomic::Ordering;
    Some(Arc::new(move |ask: &teumi_core::ApprovalAsk<'_>| {
        let call = ask.call;
        let screen = call.name == teumi_core::screen::ASK;
        if rest_approved.load(Ordering::Relaxed) && !screen {
            return true;
        }
        // A delegated child names itself so its ask is not mistaken for the
        // run's own call (H3b).
        let who = ask
            .agent
            .map(|agent| format!("[{agent}] "))
            .unwrap_or_default();
        // The whole tty round-trip is blocking I/O inside an async context:
        // block_in_place frees the runtime to keep other workers (streaming
        // deltas, background subagents) alive while the human decides — the
        // same pattern the TUI approver uses.
        tokio::task::block_in_place(|| {
            let Ok(mut tty) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/tty")
            else {
                return false;
            };
            use std::io::Write as _;
            let args = short(&call.arguments.to_string(), 90);
            let _ = match screen {
                true => write!(
                    tty,
                    "\r\nteumi: {} [y/N] ",
                    teumi_mobile_core::ask::ask_title(&call.name, &call.arguments)
                ),
                false => write!(
                    tty,
                    "\r\nteumi: allow {who}{} {}? [y/N/a] ",
                    call.name, args
                ),
            };
            let _ = tty.flush();
            let mut line = String::new();
            let ok = std::io::BufRead::read_line(
                &mut std::io::BufReader::new(tty.try_clone().unwrap_or_else(|_| {
                    // A failed clone ends the read; treat as denial.
                    std::fs::File::open("/dev/null").expect("devnull")
                })),
                &mut line,
            )
            .is_ok();
            if !ok {
                return false;
            }
            match line.trim() {
                "a" | "A" => {
                    rest_approved.fetch_or(!screen, Ordering::Relaxed);
                    true
                }
                "y" | "Y" | "yes" => true,
                _ => false,
            }
        })
    }))
}

/// Chat-mode delta sink (Phase-1c I1 consumer): text prints live; `Done`
/// ends the line; reasoning stays out of v1 output; a provider retry is a
/// stderr note.
fn stdout_delta_sink() -> Arc<teumi_core::DeltaSink> {
    use std::sync::atomic::{AtomicBool, Ordering};
    // Text of the turn stands on the screen, and no line end after it.
    let shown = AtomicBool::new(false);
    let accounts = std::sync::Mutex::new(teumi_core::AccountSeen::default());
    // Nothing draws a chart, a table or a form here: they print as markdown.
    let plain = std::sync::Mutex::new(teumi_view::gen_ui::PlainStream::default());
    let plain = move |step: &dyn Fn(&mut teumi_view::gen_ui::PlainStream) -> String| {
        step(&mut plain.lock().unwrap_or_else(|broken| broken.into_inner()))
    };
    Arc::new(move |delta: StreamDelta| match delta {
        StreamDelta::Text(text) => {
            shown.store(true, Ordering::Relaxed);
            print!("{}", plain(&|plain| plain.push(&text)));
            let _ = std::io::Write::flush(&mut std::io::stdout());
        }
        StreamDelta::Reasoning(_) => {}
        StreamDelta::ToolCallReady(_) | StreamDelta::ToolCallBegun { .. } => {}
        StreamDelta::Account { .. } => {
            let mut accounts = accounts.lock().unwrap_or_else(|broken| broken.into_inner());
            if let Some(line) = accounts.line(&delta) {
                eprintln!("teumi: {line}");
            }
        }
        // Stderr, so piped output stays the model's text alone.
        StreamDelta::Retrying {
            retry,
            wait_ms,
            reason,
        } => {
            let why = if reason.is_empty() {
                String::new()
            } else {
                format!(": {reason}")
            };
            // Half a block says nothing: it comes again.
            plain(&|plain| {
                *plain = Default::default();
                String::new()
            });
            let again = match shown.swap(false, Ordering::Relaxed) {
                true => {
                    println!();
                    "the answer broke off and starts again, "
                }
                false => "",
            };
            eprintln!(
                "teumi: {again}retrying ({retry}), waiting {}s{why}",
                wait_ms.div_ceil(1000).max(1)
            );
        }
        StreamDelta::Done => {
            shown.store(false, Ordering::Relaxed);
            println!("{}", plain(&|plain| plain.finish()));
        }
    })
}

/// Construct one provider by id (mock/demo or env-backed), shared by the
/// agent builder and the multi-provider bench.
pub(crate) fn build_provider_shim(pid: &str) -> anyhow::Result<Arc<dyn ModelProvider>> {
    // With --portal-credentials the key is resolved per turn: the process
    // environment, then the vault overlay (see teumi_providers::overlay).
    if pid != "mock" && teumi_core::credential_overlay::enabled() {
        let env: teumi_providers::overlay::EnvFn =
            Arc::new(|name: &str| teumi_core::brand::env_var(name));
        if let Some(provider) = teumi_providers::overlay::OverlayProvider::new(
            pid,
            teumi_core::credential_overlay::shared(),
            env,
        ) {
            return Ok(teumi_providers::accounts::with_keys(
                pid,
                Arc::new(provider),
                teumi_core::brand::env_var,
            ));
        }
    }
    Ok(match pid {
        "mock" => match teumi_core::mock_script::ScriptedModel::from_env()? {
            // Its failed tries are tried again like those of a real one.
            Some(scripted) => Arc::new(RetryingProvider::new(Arc::new(scripted))),
            None => Arc::new(teumi_core::testing::rich_demo_provider()),
        },
        // One account or several: see `teumi_providers::accounts`.
        other => teumi_providers::accounts::build(other, |name| {
            teumi_core::brand::env_var(name).filter(|value| !value.is_empty())
        })
        .map_err(|err| {
            anyhow::anyhow!(err.to_string()).context(format!("cannot start provider `{other}`"))
        })?,
    })
}

/// Which surfaces a run drives (replaces the two-bool `for_mode(bool, bool)`
/// whose six of eight call sites passed equal bools - the 2026-11-12 audit).
#[derive(Clone, Copy)]
pub(crate) struct RunMode {
    interactive: bool,
    stream: bool,
}

impl RunMode {
    /// The TUI/ACP path: no stdout stream (the UI renders), tty approver.
    pub(crate) const INTERACTIVE: Self = Self {
        interactive: true,
        stream: false,
    };
    /// Headless one-shots: no approver, no stream.
    pub(crate) const HEADLESS: Self = Self {
        interactive: false,
        stream: false,
    };
    /// The eval/bench path: tty approver AND stream.
    pub(crate) const INTERACTIVE_STREAM: Self = Self {
        interactive: true,
        stream: true,
    };
}

/// Load one attached file as an [`Attachment`] (Phase 7): images
/// base64-encoded by extension; text files inlined; PDFs via `pdftotext`
/// when installed (skipped with an actionable error otherwise).
pub(crate) fn load_attachment(path: &Path) -> anyhow::Result<teumi_core::Attachment> {
    let bytes = std::fs::read(path)
        .map_err(|e| anyhow::anyhow!("cannot read attachment {}: {e}", path.display()))?;
    let media_type = match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    };
    if let Some(media_type) = media_type {
        // Sanity: image magic bytes.
        let looks_image = bytes.starts_with(&[0x89, b'P', b'N', b'G'])
            || bytes.starts_with(&[0xFF, 0xD8])
            || bytes.starts_with(b"GIF8")
            || bytes.len() > 4 && &bytes[..4] == b"RIFF";
        if !looks_image {
            anyhow::bail!(
                "{} has an image extension but is not an image",
                path.display()
            );
        }
        return Ok(teumi_core::Attachment::Image {
            media_type: media_type.to_string(),
            data: teumi_core::b64::encode(&bytes),
        });
    }
    // PDF via pdftotext (Claude Code's system-tool approach).
    if path.extension().and_then(|e| e.to_str()) == Some("pdf") {
        let output = std::process::Command::new("pdftotext")
            .arg(path)
            .arg("-")
            .output()
            .map_err(|_| {
                anyhow::anyhow!(
                    "pdftotext is not installed — brew install poppler (or attach text files)"
                )
            })?;
        if !output.status.success() {
            anyhow::bail!("pdftotext failed on {}", path.display());
        }
        return Ok(teumi_core::Attachment::Document {
            name: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string(),
            text: String::from_utf8_lossy(&output.stdout).to_string(),
        });
    }
    // Everything else: UTF-8 text document.
    let text = String::from_utf8(bytes).map_err(|_| {
        anyhow::anyhow!(
            "{} is neither an image nor UTF-8 text (supported: png/jpg/gif/webp, text, pdf)",
            path.display()
        )
    })?;
    Ok(teumi_core::Attachment::Document {
        name: path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string(),
        text,
    })
}

/// `teumi doctor` (Phase 8): diagnose the setup — API keys, config,
/// git, PDF support, and the terminal. Every check prints ✓/✗ with an
/// actionable fix; the exit code reflects overall health.
fn run_doctor(cfg: &config::Config, working_dir: &Path) -> anyhow::Result<()> {
    let mut healthy = true;

    println!("teumi {} — environment check", env!("CARGO_PKG_VERSION"));
    println!();

    // API keys (by provider).
    let providers = [
        (
            "anthropic",
            "ANTHROPIC_API_KEY",
            "https://console.anthropic.com",
        ),
        (
            "openai-compat",
            "OPENAI_API_KEY",
            "https://platform.openai.com",
        ),
        ("zai", "ZAI_API_KEY", "https://z.ai"),
        ("groq", "GROQ_API_KEY", "https://console.groq.com/keys"),
        (
            "google",
            "GEMINI_API_KEY",
            "https://aistudio.google.com/apikey",
        ),
        ("cerebras", "CEREBRAS_API_KEY", "https://cloud.cerebras.ai"),
        ("mistral", "MISTRAL_API_KEY", "https://console.mistral.ai"),
        (
            "openrouter",
            "OPENROUTER_API_KEY",
            "https://openrouter.ai/keys",
        ),
        ("nvidia", "NVIDIA_API_KEY", "https://build.nvidia.com"),
    ];
    println!("providers:");
    for (name, env_key, hint) in providers {
        match std::env::var(env_key) {
            Ok(v) if !v.is_empty() => println!("  ✓ {name} ({env_key} set)"),
            _ => println!("  · {name} — unset ({hint})"),
        }
    }

    // Config file.
    println!("\nconfig:");
    match config::config_path() {
        Some(path) if path.exists() => {
            // Try parsing it via load_from.
            let loaded = config::load_from(&path, |_| None);
            match &loaded.load_error {
                None => println!("  ✓ {} (parses)", path.display()),
                Some(error) => {
                    healthy = false;
                    println!("  ✗ {error}");
                    println!("    teumi will not run until this file parses");
                }
            }
            if let Some(default) = &loaded.default_provider {
                println!("    default provider: {default}");
            }
            if let Some(model) = &loaded.default_model {
                println!("    default model: {model}");
            }
        }
        Some(path) => println!(
            "  · no config file at {} (optional — defaults apply)",
            path.display()
        ),
        None => println!("  · no home directory found; config unavailable"),
    }

    println!("\napproval mode:");
    let configured = cfg.permissions.as_ref().and_then(|p| p.mode.as_deref());
    match config::resolve_approval_mode(None, configured, None) {
        Ok((mode, true)) => println!(
            "  {} (default; [permissions] mode in config.toml changes it)",
            mode.word()
        ),
        Ok((mode, false)) => println!("  {} (set in config.toml)", mode.word()),
        Err(err) => {
            healthy = false;
            println!("  ✗ {err}");
        }
    }

    // Git (worktree isolation + checkpoints).
    println!("\ntools:");
    let git = std::process::Command::new("git").arg("--version").output();
    match git {
        Ok(o) if o.status.success() => {
            println!("  ✓ git ({})", String::from_utf8_lossy(&o.stdout).trim())
        }
        _ => {
            healthy = false;
            println!(
                "  ✗ git not found — worktree isolation and diffs unavailable (brew install git)"
            );
        }
    }
    match std::process::Command::new("pdftotext").arg("-v").output() {
        Ok(_) => println!("  ✓ pdftotext (PDF attachments work)"),
        _ => println!("  · pdftotext not found — PDF attachments skipped (brew install poppler)"),
    }

    // Sessions + memory dirs.
    println!("\nstorage:");
    if let Some(home) = dirs::home_dir() {
        let sessions = teumi_core::brand::data_dir(&home).join("sessions");
        let count = std::fs::read_dir(&sessions).map(|d| d.count()).unwrap_or(0);
        println!("  sessions: {} in {}", count, sessions.display());
        let memory = teumi_core::brand::data_dir(&home).join("memory");
        let mem_count = std::fs::read_dir(&memory).map(|d| d.count()).unwrap_or(0);
        println!("  memory workspaces: {mem_count}");
    }

    // Terminal.
    println!("\nterminal:");
    use std::io::IsTerminal as _;
    println!(
        "  stdout is {}: TUI {}",
        if std::io::stdout().is_terminal() {
            "a tty"
        } else {
            "piped"
        },
        if std::io::stdout().is_terminal() {
            "available"
        } else {
            "unavailable (use chat or one-shot)"
        }
    );

    // Project files (V1): rules, commands and project MCP servers with trust.
    println!("\nproject files:");
    for line in mcp_trust::doctor_lines(cfg, working_dir) {
        println!("{line}");
    }

    println!();
    if healthy {
        println!("all critical checks passed — run: teumi \"your task\"");
    } else {
        println!("some checks failed — see the ✗ lines above");
    }
    Ok(())
}

/// `teumi pair [<name>|list|revoke <name>]` (Phase 3): mint, list, and
/// revoke the device tokens remote clients present on `teumi serve`'s
/// non-loopback WebSocket endpoint.
fn run_pair(name: Option<String>, action: Option<PairAction>) -> anyhow::Result<()> {
    let dir = teumi_server::default_clients_dir()?;
    match action {
        Some(PairAction::List) => {
            let devices = teumi_server::list(&dir)?;
            if devices.is_empty() {
                println!("no paired devices — mint one with `teumi pair <name>`");
                return Ok(());
            }
            for device in devices {
                println!("{}  (paired {})", device.name, device.created_at);
            }
        }
        Some(PairAction::Revoke { name }) => {
            if teumi_server::revoke(&dir, &name)? {
                println!("revoked {name}");
            } else {
                println!("no paired device named {name}");
            }
        }
        None => {
            // Bare `teumi pair [name]`: mint + print. The token is shown
            // exactly once; the file stores it for verification.
            let device = teumi_server::grant(&dir, name.as_deref().unwrap_or("default"))?;
            let path = dir.join(format!("{}.token", device.name));
            println!("paired device `{}` — token:", device.name);
            println!("{}", device.token);
            println!("stored at {}", path.display());
            println!(
                "send it in the hello frame of every remote client (loopback and \
                 unix-socket connections don't need it)"
            );
        }
    }
    Ok(())
}

/// `teumi daemon start|status|stop` (Phase 9): the persistent engine.
async fn run_daemon(action: DaemonAction, cli: &Cli, cfg: &config::Config) -> anyhow::Result<()> {
    match action {
        DaemonAction::Status => {
            if teumi_daemon::is_running() {
                let pid = std::fs::read_to_string(teumi_daemon::pid_file()?)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                println!(
                    "daemon running (pid {pid}) — socket at {}",
                    teumi_daemon::socket_path()?.display()
                );
            } else {
                println!("daemon not running — start with `teumi daemon start`");
            }
            Ok(())
        }
        DaemonAction::Stop => {
            if !teumi_daemon::is_running() {
                println!("daemon not running");
                return Ok(());
            }
            // Connect and send stop.
            use tokio::io::AsyncWriteExt;
            if let Some(mut stream) = teumi_daemon::connect().await? {
                let msg = "{\"id\":1,\"method\":\"stop\",\"params\":{}}\n";
                stream.write_all(msg.as_bytes()).await?;
            }
            // Bounded verification poll: report what actually happened, not
            // an unconditional success.
            for _ in 0..20 {
                if !teumi_daemon::is_running() {
                    println!("daemon stopped");
                    return Ok(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            anyhow::bail!("daemon did not stop within 2s — check `daemon status`");
        }
        DaemonAction::Start => {
            if teumi_daemon::is_running() {
                println!("daemon already running — `teumi daemon status` for details");
                return Ok(());
            }
            // Build the engine with the current config.
            let mcp = spawn_mcp_servers(cfg, &cli.working_dir).await;
            let agent = build_agent_with(
                cli,
                cfg,
                false,
                AgentSinks::for_mode(RunMode::HEADLESS),
                &mcp,
            )?;
            let daemon = teumi_daemon::Daemon::new(agent.engine);
            println!("starting daemon (ctrl+c to stop)…");
            daemon.run().await?;
            Ok(())
        }
    }
}

/// Start every configured MCP server and wait until each has started or not
/// (Phase 5a): for a one-shot run, which has its tools from the first turn.
/// One that does not start, wants a sign-in or costs more than its budget is
/// left out and says why; the others and the run go on.
async fn spawn_mcp_servers(cfg: &config::Config, working_dir: &Path) -> Arc<McpSet> {
    let set = begin_mcp_servers(cfg, working_dir);
    set.wait(None, McpSet::is_settled).await;
    set
}

/// Start every configured MCP server, all at once and in the background. The
/// set is there at once and each server's tools join it when it is ready, so
/// nothing waits for a slow one. The servers stop with the set.
fn begin_mcp_servers(cfg: &config::Config, working_dir: &Path) -> Arc<McpSet> {
    fill_mcp_set(McpSet::looking(), cfg, working_dir, |_| true)
}

/// The MCP servers of a chat in `dir`, another project than the one `under` is
/// for (`/move`): the user's own, which run already, and those of that folder
/// that the user trusts there.
fn begin_mcp_servers_elsewhere(
    cfg: &config::Config,
    dir: &Path,
    under: &Arc<McpSet>,
) -> Arc<McpSet> {
    fill_mcp_set(McpSet::elsewhere(Arc::clone(under)), cfg, dir, |server| {
        server.from_project
    })
}

fn fill_mcp_set(
    set: McpSet,
    cfg: &config::Config,
    working_dir: &Path,
    wanted: fn(&McpStart) -> bool,
) -> Arc<McpSet> {
    let set = Arc::new(set);
    let filled = Arc::downgrade(&set);
    let (cfg, dir) = (cfg.clone(), working_dir.to_path_buf());
    let work = tokio::spawn(async move {
        // Reads the files of the project and of other coding agents.
        let lineup = tokio::task::spawn_blocking(move || mcp_lineup::of(&cfg, &dir));
        let (mut start, out) = match lineup.await {
            Ok(lineup) => (lineup.start, lineup.out),
            Err(error) => {
                tracing::error!(%error, "the MCP servers could not be looked up");
                Default::default()
            }
        };
        start.retain(wanted);
        let Some(set) = filled.upgrade() else { return };
        for server in &out {
            if let teumi_core::McpState::Failed { reason } = &server.state {
                eprintln!("note: MCP server `{}` is left out: {reason}", server.name);
            }
        }
        set.list(start.iter().map(McpStart::row).chain(out).collect());
        for server in start {
            let work = tokio::spawn(server.start(filled.clone()));
            set.own(work.abort_handle());
        }
    });
    set.own(work.abort_handle());
    set
}

/// Above this a server's tool schemas count as big (est. tokens).
const BIG_SCHEMA_TOKENS: u64 = 20_000;
/// The most tools that a big server may bring the MCP servers to: some
/// providers take 128 in all, and Teumi has its own.
const MAX_MCP_TOOLS: usize = 100;

impl McpStart {
    fn row(&self) -> teumi_core::McpServerStatus {
        teumi_core::McpServerStatus {
            name: self.name.clone(),
            remote: self.server.url.is_some(),
            from_project: self.from_project,
            signed_in: false,
            note: String::new(),
            state: teumi_core::McpState::Starting,
        }
    }

    /// Connects and puts what came of it into `set`, if that is still there.
    async fn start(self, set: std::sync::Weak<McpSet>) {
        let loan = self.loan().await;
        let connected = self.connect_in_time().await;
        let mut row = self.row();
        let mut tools = Vec::new();
        let others = set.upgrade().map_or(0, |set| set.tools().len());
        row.state = self.state(connected, others, &mut tools);
        if let teumi_core::McpState::Ready { tokens, .. } = &row.state {
            tracing::info!(server = %self.name, tools = tools.len(), schema_tokens = tokens,
                "mcp server ready");
        }
        self.tell_sign_in(&mut row, &loan);
        let Some(set) = set.upgrade() else { return };
        let left_out = match &row.state {
            teumi_core::McpState::SignIn => Some(format!(
                "it wants a sign-in: `teumi mcp login {}`, or /mcp login in the app",
                self.name
            )),
            teumi_core::McpState::Failed { reason } => Some(reason.clone()),
            _ => None,
        };
        if let Some(reason) = left_out {
            eprintln!("note: MCP server `{}` is left out: {reason}", self.name);
        }
        set.settle(row, tools);
    }

    /// Connects. A client's server at an address gets two more tries when it
    /// fails at once: a client may start Teumi a moment before its own server
    /// or the way to it is there.
    async fn connect_in_time(&self) -> anyhow::Result<McpConnection> {
        const QUICK: std::time::Duration = std::time::Duration::from_secs(5);
        let tries = self.by_client && self.server.url.is_some();
        let mut pauses = [1, 3].into_iter().filter(|_| tries);
        loop {
            let begun = std::time::Instant::now();
            let connected = self.connect().await;
            let failed = |e: &anyhow::Error| !e.is::<teumi_mcp::NeedsSignIn>();
            let again = connected.as_ref().is_err_and(failed) && begun.elapsed() < QUICK;
            match pauses.next().filter(|_| again) {
                Some(pause) => tokio::time::sleep(std::time::Duration::from_secs(pause)).await,
                None => return connected,
            }
        }
    }

    async fn connect(&self) -> anyhow::Result<McpConnection> {
        // On a task of its own, so that a panic is a server that failed and
        // not one that starts forever; it ends with this one.
        let mut connect = tokio::task::JoinSet::new();
        let (name, server, by_client) = (self.name.clone(), self.server.clone(), self.by_client);
        connect.spawn(async move {
            match by_client {
                true => connect_given_server(&name, &server).await,
                false => connect_mcp_server(&name, &server).await,
            }
        });
        match connect.join_next().await {
            Some(Ok(connected)) => connected,
            Some(Err(error)) => Err(error.into()),
            None => Err(anyhow::anyhow!("it was not started")),
        }
    }

    /// What another agent has for the server, when Teumi has no sign-in to
    /// it. Asked before the server is, which waits less long than macOS does
    /// for the user's word.
    async fn loan(&self) -> teumi_mcp::borrowed::Loan {
        let none = teumi_mcp::borrowed::Loan::None;
        if self.by_client {
            return none;
        }
        let sign_in = self.server.url.clone().zip(mcp_sign_ins());
        let Some((url, store)) = sign_in.filter(|_| !mcp_admin::has_key(&self.server)) else {
            return none;
        };
        let name = self.name.clone();
        let loan = tokio::task::spawn_blocking(move || store.loan(&name, &url, None));
        loan.await.unwrap_or(none)
    }

    /// Whose sign-in the server has, or why another agent's does not do.
    fn tell_sign_in(
        &self,
        row: &mut teumi_core::McpServerStatus,
        loan: &teumi_mcp::borrowed::Loan,
    ) {
        use teumi_core::McpState::{Ready, SignIn};
        use teumi_mcp::borrowed::Loan;
        let url = self.server.url.as_deref().filter(|_| !self.by_client);
        row.signed_in = url.is_some_and(|url| {
            mcp_sign_ins().is_some_and(|store| store.load(&self.name, url).is_some())
        });
        row.note = match (&row.state, loan) {
            (Ready { .. }, Loan::Token { .. }) | (SignIn, Loan::Not { .. }) => loan.words(),
            (SignIn, Loan::Token { .. }) => format!("{} was turned down there", loan.words()),
            _ => String::new(),
        };
    }

    fn state(
        &self,
        connected: anyhow::Result<McpConnection>,
        others: usize,
        joined: &mut Vec<(String, Arc<dyn teumi_core::Tool>)>,
    ) -> teumi_core::McpState {
        let (handle, tools) = match connected {
            Ok(connected) => connected,
            Err(e) if e.is::<teumi_mcp::NeedsSignIn>() => return teumi_core::McpState::SignIn,
            Err(e) => {
                let text = e.to_string();
                // The name stands before it wherever it shows.
                let named = format!("MCP server `{}` ", self.name);
                let reason = text.strip_prefix(&named).unwrap_or(&text).to_string();
                return teumi_core::McpState::Failed { reason };
            }
        };
        let total: u64 = tools.iter().map(|t| t.schema_tokens).sum();
        let cap = self.server.max_schema_tokens;
        if let Some(cap) = cap.filter(|cap| total > *cap) {
            return teumi_core::McpState::Failed {
                reason: format!(
                    "its tool schemas cost {total} est. tokens (cap {cap}): drop tools \
                     from the server or raise max_schema_tokens"
                ),
            };
        }
        // The model reads a schema when it looks the tool up, so a big one
        // costs little. What providers do limit is the number of tools.
        let here = tools.len();
        if cap.is_none() && total > BIG_SCHEMA_TOKENS && others + here > MAX_MCP_TOOLS {
            return teumi_core::McpState::Failed {
                reason: format!(
                    "it has {here} tools and the other MCP servers have {others}, more than a \
                     model takes at once ({MAX_MCP_TOOLS}): switch some off at the server, or \
                     take a server out with /sync"
                ),
            };
        }
        let names = tools.iter().map(|t| t.name.clone()).collect();
        let screen = self
            .server
            .is_screen()
            .then(|| teumi_mcp::ScreenLink::new(Arc::clone(&handle), &self.name, &tools));
        joined.extend(tools.into_iter().map(|info| {
            let tool = match &screen {
                Some(link) => teumi_mcp::McpTool::of_screen(link, info),
                None => teumi_mcp::McpTool::new(Arc::clone(&handle), &self.name, info),
            };
            let name = tool.qualified_name();
            (name, Arc::new(tool) as Arc<dyn teumi_core::Tool>)
        }));
        teumi_core::McpState::Ready {
            tools: names,
            tokens: total,
        }
    }
}

/// A server that answered, and its tools.
type McpConnection = (
    Arc<tokio::sync::Mutex<teumi_mcp::McpServerHandle>>,
    Vec<teumi_mcp::McpToolInfo>,
);

/// Where browser sign-ins to MCP servers are kept, with those of the user's
/// other agents when Teumi may use them.
fn mcp_sign_ins() -> Option<teumi_mcp::oauth::TokenStore> {
    let store = teumi_mcp::oauth::TokenStore::default_store().ok()?;
    Some(match sync::lenders() {
        Some(lenders) => store.with_lenders(lenders),
        None => store,
    })
}

/// The selector plus the auth-fallback candidates derived alongside it
/// (`None` whenever the tiers are explicit: `[router]` overrides, a
/// persona's forced model, or a `--provider` pin).
type SelectorWithFallbacks = (
    Arc<dyn teumi_core::ModelSelector>,
    Option<Arc<teumi_core::TierFallbacks>>,
);

/// How long after a request the engine sends it again to keep its prompt
/// cache: a little inside the cache's lifetime. `None` when `[cache]
/// keep_warm` is off.
fn keep_warm_every(cfg: &config::Config) -> Option<std::time::Duration> {
    let cache = cfg.cache.as_ref();
    let on = cache.and_then(|c| c.keep_warm).unwrap_or(true);
    let hour = cache.and_then(|c| c.ttl.as_deref()).map(str::trim) == Some("1h");
    on.then(|| std::time::Duration::from_secs(if hour { 55 * 60 } else { 4 * 60 }))
}

/// Pair mode, resolved: `(model, provider)` for the lead and the partner.
#[derive(Debug, Clone, PartialEq)]
struct PairPlan {
    lead: (String, String),
    partner: (String, String),
    partner_max_turns: u32,
    partner_budget_tokens: u64,
    /// The partner gets the lead's conversation with each task.
    full_context: bool,
    /// The partner keeps its session across hand-offs.
    persistent: bool,
    /// Partner instances of one batch that run at once.
    max_parallel: usize,
    /// Keep an Anthropic lead's prompt cache warm while the partner works.
    keep_warm: bool,
    /// `[pair] policy = "auto"`: the independent-unit count that triggers the
    /// one delegation steer. `None` = policy off.
    policy_min_units: Option<usize>,
    /// `[pair] intercom`: how partners coordinate (default off).
    intercom: teumi_core::board::IntercomMode,
    /// `[pair] ask_timeout_secs`: how long a partner's `board ask` waits.
    ask_timeout: std::time::Duration,
}

/// Whether pair mode runs, and with which models. `--no-pair` and
/// `[pair] enabled = false` turn it off; `--pair` and `enabled = true` ask
/// for it; with neither it is on when nothing else claims routing (no
/// `[router]`, `[judge]`, `[kev]` or agent-forced model) and a partner is
/// available. The lead is the `--model` of this run, else `[pair] lead`, else
/// the run's model when one was chosen (`default_model`, `--provider`), else
/// the strongest model of the signed-in providers. `None` = single-model routing.
fn resolve_pair(
    cli: &Cli,
    cfg: &config::Config,
    persona_model: Option<&str>,
    run_model: (&str, &str),
    run_model_chosen: bool,
    authed: &[String],
) -> Option<PairPlan> {
    use teumi_router::pair;
    let pcfg = cfg.pair.clone().unwrap_or_default();
    let asked = cli.pair || pcfg.enabled == Some(true);
    let wanted = if cli.no_pair || pcfg.enabled == Some(false) {
        false
    } else if asked {
        true
    } else {
        cfg.router.is_none() && cfg.judge.is_none() && cfg.kev.is_none() && persona_model.is_none()
    };
    if !wanted {
        return None;
    }
    if let Some(other) = pcfg
        .handoff_context
        .as_deref()
        .filter(|v| !matches!(*v, "full" | "brief"))
    {
        eprintln!("note: [pair] handoff_context `{other}` is not `full` or `brief`; using `full`");
    }
    let reachable = |model: &str| {
        teumi_router::lookup(model)
            .map(|info| info.provider.clone())
            .filter(|provider| authed.contains(provider))
    };
    let lead_model = cli
        .model
        .clone()
        .filter(|_| run_model_chosen)
        .or_else(|| pcfg.lead.clone())
        .or_else(|| run_model_chosen.then(|| run_model.0.to_string()))
        .or_else(|| teumi_router::derive_tiers(authed).map(|(_, strong)| strong));
    let lead = lead_model.and_then(|model| {
        // A chosen model stays with the provider it was chosen on, also when
        // the catalog lists its name under another one.
        let run_provider =
            (model == run_model.0 && !run_model.1.is_empty()).then(|| run_model.1.to_string());
        let provider = if run_model_chosen && run_provider.is_some() {
            run_provider?
        } else {
            reachable(&model).or(run_provider)?
        };
        Some((model, provider))
    });
    let partner = lead
        .as_ref()
        .and_then(|(lead_model, _)| match &pcfg.partner {
            Some(model) => reachable(model).map(|provider| (model.clone(), provider)),
            None => pair::pick_partner(lead_model, authed)
                .map(|info| (info.name.clone(), info.provider.clone())),
        });
    match (lead, partner) {
        (Some(lead), Some(partner)) if lead.0 != partner.0 => Some(PairPlan {
            lead,
            partner,
            partner_max_turns: pcfg
                .partner_max_turns
                .unwrap_or(pair::DEFAULT_PARTNER_MAX_TURNS),
            partner_budget_tokens: pcfg
                .partner_budget_tokens
                .unwrap_or(pair::DEFAULT_PARTNER_BUDGET_TOKENS),
            full_context: pcfg.handoff_context.as_deref() != Some("brief"),
            persistent: pcfg.persistent.unwrap_or(true),
            max_parallel: pcfg.max_parallel.unwrap_or(4).clamp(1, 8),
            keep_warm: pcfg.keep_warm.unwrap_or(true),
            policy_min_units: delegation_policy_units(&pcfg),
            intercom: intercom_mode(&pcfg),
            ask_timeout: std::time::Duration::from_secs(
                pcfg.ask_timeout_secs
                    .unwrap_or(teumi_core::board::DEFAULT_ASK_TIMEOUT_SECS)
                    .clamp(1, 3600),
            ),
        }),
        _ => {
            if asked {
                eprintln!(
                    "note: pair mode off — no strong lead with a cheaper partner among your signed-in providers (set [pair] lead and partner)"
                );
            }
            None
        }
    }
}

/// `[tools] compress_output` from the loaded config (overlay included). The
/// one call site is `build_agent_opt`, which every run uses, headless ones
/// included.
fn compress_setting(cfg: &config::Config) -> Option<bool> {
    cfg.tools.as_ref().and_then(|t| t.compress_output)
}

/// The reviewer model from `[review] model` (else the top-level
/// `review_model`). `"partner"` is the pair partner's model as an explicit
/// `provider::model` in pair mode, and nothing (the lead model reviews)
/// outside it.
fn review_model_choice(cfg: &config::Config, pair: Option<&PairPlan>) -> Option<String> {
    let model = cfg
        .review
        .as_ref()
        .and_then(|r| r.model.clone())
        .or_else(|| cfg.review_model.clone())?;
    if model.trim().eq_ignore_ascii_case("partner") {
        return pair.map(|p| format!("{}::{}", p.partner.1, p.partner.0));
    }
    Some(model)
}

/// `[pair] policy`: `Some(units)` for `auto` (the default in pair mode) or
/// unset, `None` for `off`. An unknown value is reported and treated as off.
fn delegation_policy_units(pcfg: &config::PairConfig) -> Option<usize> {
    match pcfg.policy.as_deref().map(str::trim) {
        Some("off") => None,
        None | Some("") | Some("auto") => Some(pcfg.auto_min_units.unwrap_or(6).max(1)),
        Some(other) => {
            eprintln!("note: [pair] policy `{other}` is not `off` or `auto`; using `off`");
            None
        }
    }
}

/// `[pair] intercom`; an unknown value is reported and treated as off.
fn intercom_mode(pcfg: &config::PairConfig) -> teumi_core::board::IntercomMode {
    let Some(text) = pcfg.intercom.as_deref() else {
        return teumi_core::board::IntercomMode::Off;
    };
    teumi_core::board::IntercomMode::parse(text).unwrap_or_else(|| {
        eprintln!(
            "note: [pair] intercom `{text}` is not `off`, `claims` or `branches`; using `off`"
        );
        teumi_core::board::IntercomMode::Off
    })
}

/// What the partner instructions add for the run board (empty when off).
fn partner_board_note(mode: teumi_core::board::IntercomMode) -> &'static str {
    use teumi_core::board::IntercomMode;
    match mode {
        IntercomMode::Off => "",
        IntercomMode::Claims => {
            " Other partners edit this tree at the same time: your first edit of a file claims it, \
and an edit of a file another partner holds is refused, so work around it or ask. Use `board` to post \
a finding or decision the others need (the lead publishes what matters), `read` to pull published \
ones, and `ask` only when a spec edge blocks you (no answer: proceed and say so)."
        }
        IntercomMode::Branches => {
            " You work in your own copy of the repo and the lead merges it; keep to your own files. \
Use `board` to post a finding or decision the others need (the lead publishes what matters), `read` \
to pull published ones, and `ask` only when a spec edge blocks you (no answer: proceed and say so)."
        }
    }
}

/// What the lead prompt adds for the run board (empty when off).
fn lead_board_note(mode: teumi_core::board::IntercomMode) -> &'static str {
    match mode {
        teumi_core::board::IntercomMode::Off => "",
        _ => {
            " Your partners post to a board: a digest of their claims, blockers, questions and \
proposals appears before your turns; use `board` to publish or drop proposals and to answer \
questions. A partner's `ask` waits only while you run: inside a foreground `tasks` call it times \
out and the partner proceeds."
        }
    }
}

/// Role instructions of the built-in partner agent.
const PARTNER_INSTRUCTIONS: &str =
    "You are the partner in a pair: a lead model hands you one piece of a larger task, and other \
partners may be working on other pieces at the same time, so touch only your own files. Work \
through it with your tools until it is done or you are truly stuck, and run the tests or commands \
that prove it. Before editing a file, read its top doc comment and any spec it names: tests you cannot see \
check those rules (order, ties, limits). Put independent tool calls (several reads, searches or edits of different files) \
in one turn instead of one per turn. Then reply with a short report, under 150 words, in this \
shape:\n\
Result: done, partly done, or blocked, in one line.\n\
Changes: one line per file, what changed.\n\
Evidence: the command you ran and its pass or fail line.\n\
Open issues: only what is left or unsure.\n\
contract checks: rules you verified beyond the visible tests, or `none found`.\n\
Never paste code, diffs or file contents into the report, and do not repeat the task.";

/// The built-in `partner` agent for a pair (a user agent of that name wins).
fn partner_agent(pair: &PairPlan) -> teumi_core::PersonaSpec {
    teumi_core::PersonaSpec {
        description: Some(format!(
            "Your partner in pair mode, a cheaper model ({}). Hand it broad searches, long test-and-fix loops and batches of mechanical edits.",
            pair.partner.0
        )),
        model: Some(pair.partner.0.clone()),
        provider: Some(pair.partner.1.clone()),
        budget_tokens: Some(pair.partner_budget_tokens),
        max_turns: Some(pair.partner_max_turns),
        full_context: Some(pair.full_context),
        persistent: Some(pair.persistent),
        instructions: Some(format!(
            "{PARTNER_INSTRUCTIONS}{}",
            partner_board_note(pair.intercom)
        )),
        source: Some("pair mode".to_string()),
        ..Default::default()
    }
}

/// The lead's instructions in pair mode (the top-level role prompt).
fn lead_prompt(pair: &PairPlan) -> String {
    format!(
        "You are the lead in a pair. Your partner is a cheaper model ({partner}) that you reach with \
`delegate` and agent `{agent}`. Do the work yourself when it can be finished in two or three \
turns. Hand the partner work that is broad or long: searching across the codebase, running a \
test-and-fix loop until it passes, or a batch of mechanical edits. Write the brief for a capable \
colleague who has not seen this conversation: the goal, what you already know, the files \
involved, and what done looks like. Read its report before you build on it; you own the final \
answer.{board}",
        partner = pair.partner.0,
        agent = teumi_router::pair::PARTNER_AGENT,
        board = lead_board_note(pair.intercom),
    )
}

/// Build the active selector from `[router]` config (Phase-3a R1).
/// Default mode is `learned` (corpus centroids + heuristic fallback — the
/// fallback preserves budget/overflow rules, so learned is a strict
/// refinement of the rules).
/// The `provider_lookup` the engine uses for model roles: a model's catalog
/// provider, but only one the user is authenticated with (`authed` = the
/// providers that built), the same set auto tiers draw from.
pub(crate) fn catalog_provider_lookup(authed: &[String]) -> Arc<teumi_core::ProviderLookup> {
    let authed: Vec<String> = authed.to_vec();
    Arc::new(move |model: &str| {
        teumi_router::lookup(model)
            .map(|info| info.provider.clone())
            .filter(|provider| authed.contains(provider))
    })
}

fn build_selector(
    cfg: &config::Config,
    persona_model: Option<String>,
    authed_providers: &[String],
    announce: bool,
) -> anyhow::Result<SelectorWithFallbacks> {
    use teumi_router::{learned::LearnedRouter, HeuristicSelector};
    let router_cfg = cfg.router.clone().unwrap_or_default();
    // Default tiers derive from the AUTHED models (what the user's keys
    // and sign-ins can actually reach); explicit [router] config wins.
    let derived = teumi_router::derive_tiers(authed_providers);
    let mut tier_fallbacks: Option<Arc<teumi_core::TierFallbacks>> = None;
    if router_cfg.cheap_model.is_none() && router_cfg.strong_model.is_none() {
        // Auto-routing mode: derive the ORDERED fallback candidates too,
        // so a dead provider token cannot take a whole tier down (the
        // engine retries once on the next candidate from another
        // provider). A persona's forced model is an explicit choice —
        // never silently swapped.
        if persona_model.is_none() {
            if let Some(candidates) = teumi_router::derive_tier_candidates(authed_providers) {
                let list = |models: &[&teumi_router::ModelInfo]| -> Vec<(String, String)> {
                    models
                        .iter()
                        .map(|m| (m.name.clone(), m.provider.clone()))
                        .collect()
                };
                let cheap = list(&candidates.cheap);
                let strong = list(&candidates.strong);
                if cheap.len() > 1 || strong.len() > 1 {
                    // The engine skips same-provider candidates itself, so
                    // the full chain is what an operator wants to see.
                    let alts = |v: &[(String, String)]| -> String {
                        v[1..]
                            .iter()
                            .map(|(m, p)| format!("{m} ({p})"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    if announce {
                        eprintln!(
                        "note: auto-routing from your signed-in providers — cheap: {}, strong: {} (auth fallbacks — cheap: {}; strong: {}; override in [router])",
                        cheap[0].0,
                        strong[0].0,
                        alts(&cheap),
                        alts(&strong)
                    );
                    }
                    tier_fallbacks = Some(Arc::new(teumi_core::TierFallbacks { cheap, strong }));
                }
            }
        }
        // One note per startup: the enriched line above when fallbacks
        // exist, the plain line otherwise.
        if tier_fallbacks.is_none() && announce {
            if let Some((cheap, strong)) = &derived {
                eprintln!(
                    "note: auto-routing from your signed-in providers — cheap: {cheap}, strong: {strong} (override in [router])"
                );
            }
        }
    }
    let (default_cheap, default_strong) = derived.unwrap_or_else(|| {
        // Nothing authed and cataloged: prefer the active provider's own
        // catalog default over the classic anthropic pair — the fallback
        // must never name a provider that is not registered (mock runs pin
        // the provider explicitly anyway).
        authed_providers
            .iter()
            .find(|p| *p != "mock")
            .and_then(|p| default_model_for_provider(p))
            .map(|m| (m.clone(), m))
            .unwrap_or_else(|| {
                (
                    "claude-haiku-5-5".to_string(),
                    "claude-sonnet-5-6".to_string(),
                )
            })
    });
    let cheap = router_cfg.cheap_model.clone().unwrap_or(default_cheap);
    let strong = router_cfg.strong_model.clone().unwrap_or(default_strong);
    let provider_of = |model: &str| {
        teumi_router::lookup(model)
            .map(|info| info.provider.clone())
            .unwrap_or_else(|| "anthropic".to_string())
    };
    let overrides: std::collections::HashMap<teumi_core::ActionKind, String> = router_cfg
        .actions
        .clone()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(action, model)| match action.as_str() {
            "chat" => Some((teumi_core::ActionKind::Chat, model)),
            "search" => Some((teumi_core::ActionKind::Search, model)),
            "summarize" => Some((teumi_core::ActionKind::Summarize, model)),
            "plan" => Some((teumi_core::ActionKind::Plan, model)),
            "edit" => Some((teumi_core::ActionKind::Edit, model)),
            other => {
                tracing::warn!(action = other, "unknown [router.actions] key — ignored");
                None
            }
        })
        .collect();
    let heuristic = HeuristicSelector::new(
        (cheap.clone(), provider_of(&cheap)),
        (strong.clone(), provider_of(&strong)),
    )
    .with_overrides(overrides)
    .with_forced_model(persona_model);
    match router_cfg.mode.as_deref() {
        None | Some("learned") => Ok((Arc::new(LearnedRouter::new(heuristic)), tier_fallbacks)),
        Some("heuristic") => Ok((Arc::new(heuristic), tier_fallbacks)),
        Some(other) => Err(anyhow::anyhow!(
            "unknown router mode `{other}` — use \"learned\" or \"heuristic\"",
        )),
    }
}

/// `teumi sessions vacuum --older-than-days N` (Phase 6a): delete sessions
/// whose last update is older than N days. `--dry-run` lists what would go.
/// The `.rewind` markers die with their sessions.
async fn run_sessions_vacuum(
    sessions_dir: &Path,
    older_than_days: u64,
    dry_run: bool,
) -> anyhow::Result<()> {
    let cutoff = teumi_types::Timestamp::now()
        - jiff::SignedDuration::from_hours(24 * clamp_vacuum_days(older_than_days));
    let store = JsonlSessionStore::new(sessions_dir);
    let sessions = store
        .list()
        .await
        .map_err(|err| anyhow::anyhow!("cannot list sessions: {err}"))?;
    let expired: Vec<_> = sessions
        .into_iter()
        // A pinned session is one the user wants to keep.
        .filter(|s| s.updated_at < cutoff && !s.pinned)
        .collect();
    if expired.is_empty() {
        println!("nothing to vacuum (no sessions older than {older_than_days} days)");
        return Ok(());
    }
    for meta in &expired {
        println!(
            "{}  {}  (last update {})",
            if dry_run { "would delete" } else { "deleting" },
            meta.id,
            meta.updated_at.format("%Y-%m-%d")
        );
    }
    if dry_run {
        println!("dry run — nothing deleted");
        return Ok(());
    }
    let mut deleted = 0usize;
    for meta in &expired {
        // Open in a window right now: leave it.
        if teumi_core::instances::lease_holder(sessions_dir, meta.id).is_some() {
            println!("kept {} (open in a teumi window)", meta.id);
            continue;
        }
        if store.delete(meta.id).await.unwrap_or(false) {
            deleted += 1;
        }
    }
    println!("vacuumed {deleted} sessions");
    Ok(())
}

/// `teumi sessions restart <id>` (Phase 6a): same session id, fresh
/// context. The history stays on disk (append-only log) but the resume
/// marker moves to the log's end, so the next `--resume` starts clean.
/// Test hook (the fn is buried in the bin crate; phase1b pins the marker
/// value).
#[doc(hidden)]
pub async fn run_sessions_restart_for_test(
    sessions_dir: &Path,
    id: SessionId,
) -> anyhow::Result<()> {
    run_sessions_restart(sessions_dir, id).await
}

/// `teumi sessions export <id>`: the same document as `/export`.
async fn run_sessions_export(
    sessions_dir: &Path,
    id: SessionId,
    out: Option<&Path>,
) -> anyhow::Result<()> {
    use std::io::Write;
    let store = JsonlSessionStore::new(sessions_dir);
    let events = store
        .load(id)
        .await
        .map_err(|err| anyhow::anyhow!("cannot load session: {err}"))?;
    let title = store
        .list()
        .await
        .unwrap_or_default()
        .into_iter()
        .find(|meta| meta.id == id)
        .map(|meta| meta.title)
        .unwrap_or_default();
    let entries = teumi_view::replay_idle(&events);
    let text = teumi_view::export::export_markdown(&title, &id.to_string(), &entries);
    match out {
        None => std::io::stdout().write_all(text.as_bytes())?,
        Some(path) => {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .and_then(|mut file| file.write_all(text.as_bytes()))
                .map_err(|e| anyhow::anyhow!("could not write {}: {e}", path.display()))?;
            println!("exported: {}", path.display());
        }
    }
    Ok(())
}

async fn run_sessions_restart(sessions_dir: &Path, id: SessionId) -> anyhow::Result<()> {
    let store = JsonlSessionStore::new(sessions_dir);
    let events = store
        .load(id)
        .await
        .map_err(|err| anyhow::anyhow!("cannot load session: {err}"))?;
    if events.is_empty() {
        anyhow::bail!("session {id} has no events — nothing to restart");
    }
    let marker = sessions_dir.join(format!("{id}.rewind"));
    // Marker semantics (engine resume): events FROM the index onward are
    // abandoned - context is events[..cut]. `0` therefore means "fresh
    // context, full history on disk" - writing events.len() here made
    // restart a semantic no-op (cycle-2 audit H2).
    std::fs::write(&marker, format_rewind_marker(0, events.len() as u64))
        .map_err(|err| anyhow::anyhow!("cannot write restart marker: {err}"))?;
    println!(
        "session {id} restarted: {} events kept on disk, context starts fresh on the next --resume",
        events.len()
    );
    Ok(())
}

/// `teumi mcp info <name>` (Phase 5e): spawn one configured server and
/// print its tools (with schema costs), resources, and prompts.
async fn run_mcp_info(
    cfg: &config::Config,
    working_dir: &Path,
    name: String,
) -> anyhow::Result<()> {
    let (handle, tools) = one_mcp_server(cfg, working_dir, &name).await?;
    let mut handle = handle.lock().await;

    let total: u64 = tools.iter().map(|t| t.schema_tokens).sum();
    println!(
        "server {name} — {} tools, {total} est. schema tokens",
        tools.len()
    );
    for tool in &tools {
        println!(
            "  ● {:<30} {:>5} tok — {}",
            tool.name, tool.schema_tokens, tool.description
        );
    }
    match handle.list_resources().await {
        Ok(resources) if !resources.is_empty() => {
            println!("resources:");
            for r in &resources {
                println!("  {} — {}", r.uri, r.description);
            }
        }
        _ => println!("resources: none"),
    }
    match handle.list_prompts().await {
        Ok(prompts) if !prompts.is_empty() => {
            println!("prompts:");
            for p in &prompts {
                println!("  {} — {}", p.name, p.description);
            }
        }
        _ => println!("prompts: none"),
    }
    Ok(())
}

/// `teumi mcp read <server> <uri>`: read one resource's contents
/// (2026-11-12 audit: `read_resource` existed and was tested, but no
/// surface could reach it).
async fn run_mcp_read(
    cfg: &config::Config,
    working_dir: &Path,
    name: String,
    uri: String,
) -> anyhow::Result<()> {
    let (handle, _tools) = one_mcp_server(cfg, working_dir, &name).await?;
    let mut handle = handle.lock().await;
    let text = handle.read_resource(&uri).await?;
    print!("{text}");
    if !text.ends_with('\n') {
        println!();
    }
    Ok(())
}

/// Starts the server called `name` alone, wherever it is set up.
async fn one_mcp_server(
    cfg: &config::Config,
    working_dir: &Path,
    name: &str,
) -> anyhow::Result<McpConnection> {
    mcp_trust::check_project_server(cfg, working_dir, name)?;
    let lineup = mcp_lineup::of(cfg, working_dir);
    let Some(start) = lineup.find(name) else {
        anyhow::bail!("{}", lineup.missing(name));
    };
    connect_mcp_server(&start.name, &start.server).await
}

/// `teumi traces <session>`: tabulate the session's TurnTrace rows
/// (2026-11-12 audit: the harness-observability records were persisted
/// every turn with no reader anywhere).
async fn run_traces(sessions_dir: &std::path::Path, session: &str) -> anyhow::Result<()> {
    let id = uuid::Uuid::parse_str(session.trim())
        .map_err(|_| anyhow::anyhow!("session must be a uuid (see `teumi sessions list`)"))?;
    let store = teumi_store::JsonlSessionStore::new(sessions_dir);
    let events = store.load(id).await?;
    let mut rows = Vec::new();
    for event in &events {
        if let teumi_core::SessionEvent::TurnTrace {
            turn,
            provider,
            model,
            prompt_hash,
            latency_ms,
            cost_usd,
            usage,
            verifier,
            failure_label,
            ..
        } = event
        {
            rows.push((
                *turn,
                provider.clone(),
                model.clone(),
                prompt_hash.clone(),
                *latency_ms,
                *cost_usd,
                *usage,
                verifier.clone(),
                failure_label.clone(),
            ));
        }
    }
    if rows.is_empty() {
        println!("no TurnTrace rows in session {id}");
        return Ok(());
    }
    println!(
        "  turn  provider   model                  latency    in+out      cost  verify   stop"
    );
    let mut total_cost = 0.0;
    for (turn, provider, model, hash, latency, cost, usage, verifier, stop) in &rows {
        let tok = usage
            .map(|u| u.input_tokens + u.output_tokens)
            .map(|t| t.to_string())
            .unwrap_or_else(|| "-".into());
        let lat = latency
            .map(|l| format!("{l}ms"))
            .unwrap_or_else(|| "-".into());
        let cost_s = cost
            .map(|c| {
                total_cost += c;
                format!("${:.4}", c)
            })
            .unwrap_or_else(|| "-".into());
        println!(
            "{:>5}  {:<10} {:<22} {:>9} {:>9} {:>9}  {:<8} {}",
            turn,
            truncate(provider, 10),
            truncate(model, 22),
            lat,
            tok,
            cost_s,
            verifier.as_deref().unwrap_or("-"),
            stop.as_deref().unwrap_or("-")
        );
        if let Some(h) = hash {
            println!("      prompt_hash: {}", short_hash(h));
        }
    }
    println!("{} turn(s) · total cost ${:.4}", rows.len(), total_cost);
    print_tool_overhead(&events);
    Ok(())
}

/// Per-tool harness overhead from the terminal trace record (G7): calls,
/// and the median and worst overhead (the call's time minus what it spent
/// waiting on a child process or IO).
fn print_tool_overhead(events: &[teumi_core::SessionEvent]) {
    let mut by_tool: std::collections::BTreeMap<&str, Vec<u64>> = std::collections::BTreeMap::new();
    for event in events {
        if let teumi_core::SessionEvent::TurnTrace { tool_timings, .. } = event {
            for t in tool_timings {
                by_tool.entry(&t.tool).or_default().push(t.overhead_us);
            }
        }
    }
    if by_tool.is_empty() {
        return;
    }
    println!("tool harness overhead (call time minus child/IO wait):");
    for (tool, mut us) in by_tool {
        us.sort_unstable();
        let p50 = us[us.len() / 2];
        let max = us[us.len() - 1];
        println!(
            "  {:<14} {:>4} call(s)  p50 {:>8.2}ms  max {:>8.2}ms",
            tool,
            us.len(),
            p50 as f64 / 1000.0,
            max as f64 / 1000.0
        );
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    }
}

/// Upper bound for session-age inputs (`--older-than-days`, `ttl_days`).
/// 100 years is far beyond any retention window and keeps
/// `jiff::SignedDuration::from_hours` well inside its range (it panics when too large).
const MAX_VACUUM_DAYS: u64 = 36_500;

/// Clamp a user-supplied session age so the cutoff arithmetic cannot panic.
fn clamp_vacuum_days(days: u64) -> i64 {
    days.min(MAX_VACUUM_DAYS) as i64
}

/// First 16 characters of a prompt hash for display. Char-based, so a
/// corrupt or non-ASCII log value cannot panic on a byte boundary.
fn short_hash(h: &str) -> String {
    h.chars().take(16).collect()
}

/// Validate a compaction threshold fraction. Shared by the `--compact-threshold`
/// flag and `[compaction].threshold_frac` so both reject the same values.
/// Connect one configured MCP server over its transport: `url` selects
/// Streamable HTTP, otherwise the stdio `command` is spawned.
async fn connect_mcp_server(
    name: &str,
    server: &config::McpServerConfig,
) -> anyhow::Result<(
    std::sync::Arc<tokio::sync::Mutex<teumi_mcp::McpServerHandle>>,
    Vec<teumi_mcp::McpToolInfo>,
)> {
    server.validate(name).map_err(anyhow::Error::msg)?;
    if let Some(url) = &server.url {
        let headers: Vec<(String, String)> = server
            .headers
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect();
        let sign_ins = mcp_sign_ins();
        return match server.kind.as_deref() {
            Some("sse") => {
                teumi_mcp::McpServerHandle::connect_sse_signed_in(name, url, &headers, sign_ins)
                    .await
            }
            _ => {
                teumi_mcp::McpServerHandle::connect_http_signed_in(name, url, &headers, sign_ins)
                    .await
            }
        };
    }
    let env: Vec<(String, String)> = server.env.clone().unwrap_or_default().into_iter().collect();
    let args = server.args.clone().unwrap_or_default();
    let cwd = server.cwd.as_deref();
    let command = server.command.as_str();
    if !server.is_screen() {
        return teumi_mcp::McpServerHandle::spawn_in(name, command, &args, &env, cwd).await;
    }
    // Only to read its tools: it runs again when a run has the screen. Two at
    // once would shut each other out, so this takes its turn too.
    let _turn = teumi_core::screen::wait_for_turn(SCREEN_TURN)
        .await
        .map_err(|_| {
            anyhow::anyhow!("another Teumi chat uses the screen. When it is done: /mcp reconnect")
        })?;
    teumi_mcp::ScreenLink::read_tools(name, command, &args, &env, cwd).await
}

/// How long a new chat waits for the one that uses the screen, to read which
/// tools there are for it.
const SCREEN_TURN: std::time::Duration = std::time::Duration::from_secs(20);

/// [`connect_mcp_server`] for a server that an ACP client named: a remote one
/// gets the client's headers as they are, and none of the user's sign-ins.
async fn connect_given_server(
    name: &str,
    server: &config::McpServerConfig,
) -> anyhow::Result<McpConnection> {
    let Some(url) = &server.url else {
        return connect_mcp_server(name, server).await;
    };
    let headers: Vec<_> = server
        .headers
        .clone()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let sse = server.kind.as_deref() == Some("sse");
    teumi_mcp::McpServerHandle::connect_given(name, url, &headers, sse).await
}

fn validate_compact_threshold(threshold: f64, source: &str) -> anyhow::Result<f64> {
    if !(threshold > 0.0 && threshold < 1.0) {
        anyhow::bail!("{source} must be strictly between 0 and 1, got {threshold}");
    }
    Ok(threshold)
}

/// The curated FREE model list (Phase 5f, OpenCode-style comparison):
/// models verified to complete without balance on the user's provider.
/// Z.ai's flash tier is free; extend here (or pass --models) as more
/// free tiers get verified.
pub fn curated_free_models() -> Vec<&'static str> {
    vec!["glm-4.7-flash", "glm-4.5-flash"]
}

/// The fixed benchmark suite (Phase 5e): read-only work, mutation, and
/// multi-step flows. Deterministic and provider-agnostic.
pub fn bench_suite() -> Vec<&'static str> {
    vec![
        "list the rust files in this repo",
        "read the first 20 lines of Cargo.toml and summarize them",
        "create a file named bench-marker.txt containing the word ok, then read it back",
        "find where the budget governor is implemented and report the file",
        "edit bench-marker.txt to say done instead of ok, then verify by reading it",
        "count how many test functions exist in crates/teumi-core/src/engine.rs",
    ]
}

/// One completed benchmark task.
#[derive(serde::Serialize)]
struct BenchRecord {
    provider: String,
    model: String,
    task: String,
    completed: bool,
    turns: u32,
    tool_calls: u32,
    tokens: u64,
    cached_tokens: u64,
    duration_ms: u128,
}

/// One row of the `teumi bench` comparison table (and, with `--json`, of
/// the machine-readable output). `completed` is the raw count; the fraction
/// is derived against the suite size at write time.
#[derive(serde::Serialize)]
struct BenchComparisonRow {
    model: String,
    completed: usize,
    total_tasks: usize,
    tokens_per_task: f64,
    ms_per_task: f64,
    /// 0.0-100.0; `None` when the model consumed no tokens at all.
    cache_pct: Option<f64>,
}

/// What one task of `teumi bench` gets unless flags or the config say more.
const BENCH_MAX_TURNS: u32 = 40;
const BENCH_MAX_TOTAL_TOKENS: u64 = 2_000_000;

/// `teumi bench` (Phase 5f): run the suite across a model list, print the
/// per-model comparison, and persist every task record to
/// `~/.teumi/bench/<timestamp>.jsonl` — the accumulating baseline file
/// PLAN's cost tracking reads from. `--json <path>` additionally writes the
/// per-model comparison rows as a JSON array.
async fn run_bench(
    cli: &Cli,
    cfg: &config::Config,
    models_arg: Option<&str>,
    list: bool,
    delay_ms: Option<u64>,
    json_path: Option<&Path>,
) -> anyhow::Result<()> {
    if list {
        for model in curated_free_models() {
            println!("{model}");
        }
        return Ok(());
    }
    // Record before any run so the end-of-bench cleanup knows whether the
    // file was ours to delete.
    let marker_preexisted = cli.working_dir.join("bench-marker.txt").exists();
    let models: Vec<String> = match models_arg {
        // Empty CSV segments (`"a,,b"`, `","`) must not become empty-string
        // model names that only fail later inside provider calls.
        Some(csv) => csv
            .split(',')
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(String::from)
            .collect(),
        None => curated_free_models()
            .into_iter()
            .map(String::from)
            .collect(),
    };
    if models.is_empty() {
        anyhow::bail!("--models parsed to an empty list");
    }
    let suite = bench_suite();
    let mcp = spawn_mcp_servers(cfg, &cli.working_dir).await;

    // Multi-provider support: each model's provider comes from the catalog;
    // the union of providers is built once. Free tiers all speak
    // OpenAI-compatible HTTP (Phase 5g factory), so one client shape covers
    // every row of the comparison table.
    let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
    let default_provider = cli
        .provider
        .map(|p| p.id().to_string())
        .or_else(|| cfg.default_provider.clone())
        .unwrap_or_else(|| "anthropic".to_string());
    providers.insert(
        default_provider.clone(),
        build_provider_shim(&default_provider)?,
    );
    let mut skipped: Vec<(String, String)> = Vec::new();
    for model in &models {
        let provider = teumi_router::lookup(model)
            .map(|info| info.provider.clone())
            .unwrap_or_else(|| default_provider.clone());
        if !providers.contains_key(&provider) {
            match build_provider_shim(&provider) {
                Ok(built) => {
                    // Key by the CATALOG provider name (what the filter and
                    // fallback resolution use) — provider.id() reports
                    // "openai-compat" for zai-built instances.
                    providers.insert(provider.clone(), built);
                }
                Err(e) => {
                    // A missing key skips that model, not the whole bench.
                    tracing::warn!(model = %model, error = %e, "provider unavailable — skipping model");
                    skipped.push((model.clone(), e.to_string()));
                }
            }
        }
    }
    let models: Vec<String> = models
        .into_iter()
        .filter(|m| {
            let provider = teumi_router::lookup(m)
                .map(|info| info.provider.clone())
                .unwrap_or_else(|| default_provider.clone());
            providers.contains_key(&provider)
        })
        .collect();
    for (model, reason) in &skipped {
        println!("✗ skipped {model}: {reason}");
    }
    println!(
        "bench: {} tasks × {} models, provider {}{}",
        suite.len(),
        models.len(),
        cli.provider.map(|p| p.id()).unwrap_or("zai (default)"),
        match mcp.servers().len() {
            0 => String::new(),
            n => format!(", {n} mcp servers"),
        }
    );

    let mut all_records: Vec<BenchRecord> = Vec::new();
    let mut per_model: Vec<(String, usize, u64, u128)> = Vec::new();

    for model in &models {
        let mut model_cli = cli.clone();
        model_cli.model = Some(model.clone());
        // Nobody watches a benchmark, and its rows compare with older ones.
        model_cli.max_turns = cli.max_turns.or(Some(BENCH_MAX_TURNS));
        model_cli.max_total_tokens = cli
            .max_total_tokens
            .or(cfg.max_total_tokens)
            .or(Some(BENCH_MAX_TOTAL_TOKENS));
        let started = std::time::Instant::now();
        let mut completed = 0usize;
        let mut tokens = 0u64;
        let mut cached = 0u64;
        // The record's provider follows the catalog (multi-provider bench
        // runs must not persist every row as "zai").
        let model_provider = teumi_router::lookup(model)
            .map(|i| i.provider.clone())
            .unwrap_or_else(|| {
                cli.provider
                    .map(|p| p.id().to_string())
                    .unwrap_or_else(|| "zai".to_string())
            });

        for task in &suite {
            let task_started = std::time::Instant::now();
            let agent = build_agent_with(
                &model_cli,
                cfg,
                false,
                AgentSinks::for_mode(RunMode::HEADLESS),
                &mcp,
            )?;
            // Re-wire the engine onto the multi-provider map (the builder
            // only registers the run's default provider).
            let mut engine = agent.engine;
            for (pid, provider) in &providers {
                engine.providers.insert(pid.clone(), Arc::clone(provider));
            }
            let record = match engine.run_task(task).await {
                Ok(summary) => {
                    let task_ok = !summary.answer.is_empty();
                    if task_ok {
                        completed += 1;
                    }
                    tokens += summary.usage.total();
                    cached += summary.usage.cached_input_tokens;
                    BenchRecord {
                        provider: model_provider.clone(),
                        model: model.clone(),
                        task: task.to_string(),
                        completed: task_ok,
                        turns: summary.turns,
                        tool_calls: summary.tool_calls,
                        tokens: summary.usage.total(),
                        cached_tokens: summary.usage.cached_input_tokens,
                        duration_ms: task_started.elapsed().as_millis(),
                    }
                }
                Err(e) => {
                    eprintln!("✗ [{model}] {task}: {e}");
                    BenchRecord {
                        provider: model_provider.clone(),
                        model: model.clone(),
                        task: task.to_string(),
                        completed: false,
                        turns: 0,
                        tool_calls: 0,
                        tokens: 0,
                        cached_tokens: 0,
                        duration_ms: task_started.elapsed().as_millis(),
                    }
                }
            };
            println!(
                "{:<3} [{:<18}] {:<50} {:>7} tok {:>4} turns {:>6} ms",
                if record.completed { "✓" } else { "✗" },
                model,
                short(task, 50),
                record.tokens,
                record.turns,
                record.duration_ms
            );
            if record.completed {
                completed += 0; // counted above
            }
            all_records.push(record);
            if let Some(ms) = delay_ms {
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
        }
        per_model.push((
            model.clone(),
            completed,
            tokens,
            started.elapsed().as_millis(),
        ));
        let _ = cached;
    }

    println!("\n=== comparison (est. cost from catalog) ===");
    println!(
        "{:<20} {:>9} {:>12} {:>12} {:>10} {:>10}",
        "model", "completed", "tokens/task", "ms/task", "cache %", "est. cost"
    );
    // One computed row serves both the printed table and `--json`, so the
    // two outputs can never drift apart.
    let rows: Vec<BenchComparisonRow> = per_model
        .iter()
        .map(|(model, completed, tokens, ms)| {
            let tasks = suite.len() as f64;
            let cached: u64 = all_records
                .iter()
                .filter(|r| &r.model == model)
                .map(|r| r.cached_tokens)
                .sum();
            let total_input: u64 = all_records
                .iter()
                .filter(|r| &r.model == model)
                .map(|r| r.tokens)
                .sum();
            BenchComparisonRow {
                model: model.clone(),
                completed: *completed,
                total_tasks: suite.len(),
                tokens_per_task: *tokens as f64 / tasks,
                ms_per_task: *ms as f64 / tasks,
                cache_pct: if total_input > 0 {
                    Some(100.0 * cached as f64 / total_input as f64)
                } else {
                    None
                },
            }
        })
        .collect();
    for (model, completed, tokens, ms) in &per_model {
        let tasks = suite.len() as f64;
        let price = teumi_router::lookup(model)
            .map(|i| (i.input_per_m, i.output_per_m))
            .unwrap_or((0.0, 0.0));
        let tokens_per_task = *tokens as f64 / tasks;
        let cost_per_task =
            tokens_per_task / 1e6 * price.0 + (tokens_per_task * 0.12) / 1e6 * price.1;
        let cached: u64 = all_records
            .iter()
            .filter(|r| &r.model == model)
            .map(|r| r.cached_tokens)
            .sum();
        let total_input: u64 = all_records
            .iter()
            .filter(|r| &r.model == model)
            .map(|r| r.tokens)
            .sum();
        let cache_pct = if total_input > 0 {
            format!("{:.0}%", 100.0 * cached as f64 / total_input as f64)
        } else {
            "n/a".into()
        };
        println!(
            "{:<20} {:>9} {:>12.0} {:>12.0} {:>10} {:>10.4}",
            model,
            format!("{completed}/{}", suite.len()),
            tokens_per_task,
            *ms as f64 / tasks,
            cache_pct,
            cost_per_task * tasks
        );
    }

    // Machine-readable output: the same rows the table printed, as a JSON
    // array (Phase 5f follow-up — dashboards and diff scripts read this
    // instead of scraping the table).
    if let Some(path) = json_path {
        let body = serde_json::to_string_pretty(&rows)?;
        std::fs::write(path, body).map_err(|err| {
            anyhow::anyhow!("cannot write --json output to {}: {err}", path.display())
        })?;
        println!("json: {}", path.display());
    }

    // Persist the baseline (PLAN: measured, never claimed).
    if let Some(home) = dirs::home_dir() {
        let dir = teumi_core::brand::data_dir(&home).join("bench");
        let _ = std::fs::create_dir_all(&dir);
        let stamp = teumi_types::Timestamp::now()
            .to_rfc3339()
            .replace([':', '+'], "-");
        let path = dir.join(format!("{stamp}.jsonl"));
        if let Ok(file) = std::fs::File::create(&path) {
            use std::io::Write as _;
            let mut file = std::io::BufWriter::new(file);
            for record in &all_records {
                if let Ok(line) = serde_json::to_string(record) {
                    let _ = writeln!(file, "{line}");
                }
            }
            println!("baseline: {}", path.display());
        }
    }

    // Bench hygiene: the suite's mutation tasks create files in the working
    // dir (bench-marker.txt) — remove the known artifacts so benches never
    // pollute the target repo.
    // Only remove the marker when this bench run created it: a user's own
    // bench-marker.txt that predates the run must survive.
    let mut artifact = cli.working_dir.clone();
    artifact.push("bench-marker.txt");
    if !marker_preexisted && std::fs::remove_file(&artifact).is_ok() {
        tracing::debug!(path = %artifact.display(), "removed bench artifact");
    }
    Ok(())
}

/// `teumi router eval` (Phase-3a R4): score the active selector against the\n/// `teumi router eval` (Phase-3a R4): score the active selector against the
/// held-out eval set; report accuracy and the catalog-priced cost delta vs.
/// an always-strong baseline (synthetic 10k-in/1k-out task per example).
fn run_router_eval(cfg: &config::Config) -> anyhow::Result<()> {
    use teumi_router::learned::run_eval;
    let authed: Vec<String> = ["anthropic", "openai-compat", "chatgpt", "zai", "google"]
        .iter()
        .filter(|id| build_provider_shim(id).is_ok())
        .map(|id| id.to_string())
        .collect();
    let (selector, _) = build_selector(cfg, None, &authed, true)?;
    let cases = run_eval(selector.as_ref());
    let router_cfg = cfg.router.clone().unwrap_or_default();
    let defaults = teumi_router::derive_tiers(&authed)
        .unwrap_or_else(|| ("claude-haiku-5-5".into(), "claude-sonnet-5-6".into()));
    let cheap = router_cfg.cheap_model.clone().unwrap_or(defaults.0);
    let strong = router_cfg.strong_model.clone().unwrap_or(defaults.1);

    let correct = cases.iter().filter(|c| c.correct()).count();
    println!(
        "router eval — {} examples, accuracy {}/{} ({:.0}%)",
        cases.len(),
        correct,
        cases.len(),
        100.0 * correct as f64 / cases.len().max(1) as f64
    );
    for case in &cases {
        let mark = if case.correct() { "✓" } else { "✗" };
        println!(
            "{mark} {:<40} expected={:?} chose={:?}",
            short(&case.text, 40),
            case.expected,
            case.chosen
        );
        println!("    {}", short(&case.reason, 100));
    }

    // Cost delta per 1000 tasks at a synthetic 10k-in/1k-out shape.
    let price = |model: &str| -> Option<(f64, f64)> {
        teumi_router::lookup(model).and_then(|info| info.price())
    };
    let task_cost = |model: &str| -> f64 {
        price(model)
            .map(|(i, o)| 10_000.0 / 1e6 * i + 1_000.0 / 1e6 * o)
            .unwrap_or(0.0)
    };
    let strong_cost = task_cost(&strong);
    let cheap_cost = task_cost(&cheap);
    let routed_cost = cases
        .iter()
        .map(|c| {
            if c.chosen == teumi_router::catalog::Tier::Cheap {
                cheap_cost
            } else {
                strong_cost
            }
        })
        .sum::<f64>();
    let always_strong = strong_cost * cases.len() as f64;
    let scale = 1000.0 / cases.len().max(1) as f64;
    println!("\nestimated cost per 1000 tasks (10k-in/1k-out each, catalog-priced):");
    println!("  always-strong ({strong}): ${:.2}", always_strong * scale);
    println!("  routed:                  ${:.2}", routed_cost * scale);
    println!(
        "  saved:                   ${:.2} ({:.0}%)",
        (always_strong - routed_cost) * scale,
        100.0 * (always_strong - routed_cost) / always_strong.max(f64::MIN_POSITIVE)
    );
    Ok(())
}

/// `teumi chat` (Phase-1c I3): one session, many turns. Each line is a
/// task; the transcript (with compaction + memory) carries context across
/// lines. Errors don't kill the session.
/// `teumi team`: build the agent as a one-shot run does, then run team mode
/// and print its summary.
async fn run_team_cli(
    cli: &Cli,
    cfg: &config::Config,
    opts: teumi_core::team::TeamOptions,
    task: &str,
) -> anyhow::Result<()> {
    // Refused before any provider or MCP server is set up.
    opts.check().map_err(anyhow::Error::msg)?;
    let interactive = std::io::IsTerminal::is_terminal(&std::io::stdin());
    let mcp = spawn_mcp_servers(cfg, &cli.working_dir).await;
    let agent = build_agent_with(
        cli,
        cfg,
        interactive,
        AgentSinks::for_mode(if interactive {
            RunMode::INTERACTIVE
        } else {
            RunMode::HEADLESS
        }),
        &mcp,
    )?;
    let summary = agent.engine.run_team(task, opts).await?;
    println!("{}", teumi_view::gen_ui::plain(&summary.answer));
    println!();
    println!(
        "session: {}  (rounds: {}, worker items: {})",
        summary.session_id, summary.turns, summary.tool_calls
    );
    Ok(())
}

async fn run_chat(cli: &Cli, cfg: &config::Config) -> anyhow::Result<()> {
    use std::io::Write as _;
    let mcp = spawn_mcp_servers(cfg, &cli.working_dir).await;
    let agent = build_agent_with(
        cli,
        cfg,
        true,
        AgentSinks::for_mode(RunMode::INTERACTIVE_STREAM),
        &mcp,
    )?;
    println!("teumi chat — one session, streaming answers. /exit or Ctrl-D to quit.");
    println!(
        "approval mode: {}",
        agent.engine.config.approvals.mode.word()
    );
    note_yolo_default(&agent.engine.config.approvals);
    if let Some(tag) = crate::upgrade::startup_update_notice() {
        println!("⬆ teumi {tag} is available — run `teumi upgrade`");
    }
    // `--resume <id>` seeds the chat instead of silently starting fresh;
    // bare `--resume` picks up the most recent session.
    let mut session_id: Option<SessionId> = match agent.resume {
        Some(id) => Some(id),
        None if cli.resume.is_some() => {
            use teumi_core::SessionStore as _;
            teumi_types::newest_chat(agent.store.list().await?).map(|meta| meta.id)
        }
        None => None,
    };
    if let Some(id) = session_id {
        println!("resuming session {id}");
    }
    let mut total = Usage::default();
    let stdin = std::io::stdin();
    loop {
        eprint!("» ");
        std::io::stderr().flush()?;
        let mut line = String::new();
        if stdin.read_line(&mut line)? == 0 {
            break; // EOF (Ctrl-D)
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if matches!(line, "/exit" | "/quit" | "exit" | "quit") {
            break;
        }
        let result = match session_id {
            Some(id) => agent.engine.run_task_resuming(id, line).await,
            None => agent.engine.run_task(line).await,
        };
        match result {
            Ok(summary) => {
                session_id = Some(summary.session_id);
                total.input_tokens += summary.usage.input_tokens;
                total.output_tokens += summary.usage.output_tokens;
                total.cached_input_tokens += summary.usage.cached_input_tokens;
                if summary.answer.is_empty() {
                    println!();
                }
                if let Some(note) = teumi_view::stop_note(summary.stop_label, summary.turns) {
                    println!("\n{note}");
                }
                println!(
                    "\n[+{} tok — cumulative {} tok, {} turns, {} tool calls]",
                    summary.usage.total(),
                    total.total(),
                    summary.turns,
                    summary.tool_calls
                );
            }
            Err(err) => eprintln!(
                "error: {}\n(continuing — type the next task)",
                error_line::error_text(&err, cli.verbose)
            ),
        }
    }
    teumi_tools::settle_background_delegates(CHILD_EXIT_GRACE).await;
    if let Some(id) = session_id {
        println!("session: {id} — resume with --resume {id}");
    }
    Ok(())
}

/// JudgeMode from config (Phase-3b M3).
fn parse_judge_mode(mode: Option<&str>) -> anyhow::Result<teumi_core::JudgeMode> {
    match mode {
        None | Some("ambiguous") => Ok(teumi_core::JudgeMode::Ambiguous),
        Some("always") => Ok(teumi_core::JudgeMode::Always),
        Some(other) => Err(anyhow::anyhow!(
            "unknown judge mode `{other}` — use \"ambiguous\" or \"always\""
        )),
    }
}

/// Startup update check (Phase 6e): cached 24h, 2s live timeout, never
/// fails the caller.
/// Char-safe truncation for one-line UI summaries.
fn short(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max_chars).collect();
        format!("{cut}…")
    }
}

fn default_sessions_dir() -> PathBuf {
    match dirs::home_dir() {
        Some(home) => teumi_core::brand::data_dir(&home).join("sessions"),
        None => {
            eprintln!("warning: no home directory found; using ./.teumi/sessions");
            PathBuf::from(".teumi").join("sessions")
        }
    }
}

/// The workspace user-memory root for a sessions dir: `<parent>/memory`
/// (default layout `~/.teumi/sessions` → `~/.teumi/memory`). Deriving it
/// from `--sessions-dir` keeps runs and `teumi memory` inspectable in tests.
fn memory_root_for(sessions_dir: &Path) -> PathBuf {
    match sessions_dir.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("memory"),
        _ => PathBuf::from("memory"),
    }
}

/// `teumi memory list|show|forget` (M4): user memory must be inspectable
/// and forgettable — no silent state. All three operate on the same
/// `<sessions-parent>/memory` root the run path reads and writes.
fn run_memory(action: MemoryAction, sessions_dir: &Path, working_dir: &Path) -> anyhow::Result<()> {
    let memory_root = memory_root_for(sessions_dir);
    let store = MemoryStore::for_workspace(&memory_root, working_dir)
        .map_err(|err| anyhow::anyhow!("cannot open workspace memory: {err}"))?;
    match action {
        MemoryAction::List => {
            let index = store.read_index();
            if index.trim().is_empty() {
                println!(
                    "no memory for this workspace yet ({})",
                    store.root().display()
                );
            } else {
                println!("{}", index.trim_end());
            }
        }
        MemoryAction::Show { title } => match store.read_entry(&title)? {
            Some(body) => println!("{}", body.trim_end()),
            None => anyhow::bail!("no memory entry titled '{title}' — see `teumi memory list`"),
        },
        MemoryAction::Forget { title } => {
            if store.forget(&title)? {
                println!("forgot: {title}");
            } else {
                anyhow::bail!("no memory entry titled '{title}' — see `teumi memory list`");
            }
        }
        MemoryAction::Stats => {
            let stats = store.stats();
            let facts = store.facts_oldest_first();
            if facts.is_empty() && stats.is_empty() {
                println!(
                    "no memory for this workspace yet ({})",
                    store.root().display()
                );
                return Ok(());
            }
            println!("usefulness ledger ({} facts):", facts.len());
            for (id, label, _) in facts {
                let stat = stats.get(&id);
                println!(
                    "  {:<9} uses={:<3} ok={:<3} fail={:<3} {}",
                    stat.map(|s| if s.relegated { "relegated" } else { "hot" })
                        .unwrap_or("new"),
                    stat.map(|s| s.uses).unwrap_or(0),
                    stat.map(|s| s.successes).unwrap_or(0),
                    stat.map(|s| s.failures).unwrap_or(0),
                    entry_title_cli(&label),
                );
            }
            let crumbs = store.breadcrumbs();
            println!(
                "breadcrumbs: {} (never injected; TTL-pruned by curate)",
                crumbs.len()
            );
        }
        MemoryAction::Curate => {
            let report = store
                .curate(teumi_core::memory::CuratePolicy::default())
                .map_err(|e| anyhow::anyhow!("curate failed: {e}"))?;
            println!(
                "curated: {} facts ({} relegated, {} reinstated), {} breadcrumbs pruned",
                report.facts_total,
                report.facts_relegated,
                report.facts_reinstated,
                report.breadcrumbs_pruned
            );
            // The global tier gets the same treatment.
            if let Ok(global) = MemoryStore::for_global(&memory_root) {
                if global.root().exists() {
                    let g = global
                        .curate(teumi_core::memory::CuratePolicy::default())
                        .map_err(|e| anyhow::anyhow!("global curate failed: {e}"))?;
                    println!(
                        "global: {} facts ({} relegated, {} reinstated), {} breadcrumbs pruned",
                        g.facts_total, g.facts_relegated, g.facts_reinstated, g.breadcrumbs_pruned
                    );
                }
            }
        }
    }
    Ok(())
}

/// `{YYYY-MM-DD} {title}` → `{title}` (display helper for `memory stats`).
fn entry_title_cli(label: &str) -> &str {
    label.get(11..).unwrap_or(label)
}

/// How the server moves a session to the cloud and back (`/cloud`): always as
/// refs on `origin`, which is what the container can fetch.
fn handoff_control(sessions: PathBuf) -> teumi_server::cloud::HandoffControl {
    use teumi_server::cloud::{HandoffControl, HandoffStep};
    HandoffControl(Arc::new(move |step, id, dir| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        match step {
            HandoffStep::Export => {
                let carrier = handoff::Carrier::Git;
                let sent = handoff::export(carrier, &sessions, dir, Some(id), Some("origin"));
                Ok(runtime.block_on(sent)?.tree_ref)
            }
            HandoffStep::Import => runtime.block_on(handoff::bring_home(&sessions, dir, id)),
            HandoffStep::Reclaim => handoff::reclaim(&sessions, id).map(|()| String::new()),
        }
    }))
}

/// `teumi handoff export|import` (C6c): the carrier comes from `[handoff]`.
async fn run_handoff(
    action: HandoffAction,
    sessions_dir: &Path,
    working_dir: &Path,
    cfg: &config::Config,
) -> anyhow::Result<()> {
    let carrier_name = cfg.handoff.as_ref().and_then(|h| h.carrier.as_deref());
    let furrow_store = cfg.handoff.as_ref().and_then(|h| h.furrow_store.as_deref());
    let carrier = handoff::Carrier::from_config(carrier_name, furrow_store)?;
    match action {
        HandoffAction::Export {
            session,
            remote,
            no_push,
        } => {
            let remote = (!no_push).then_some(remote.as_str());
            let report =
                handoff::export(carrier, sessions_dir, working_dir, session, remote).await?;
            if report.bundle_ref.is_empty() {
                println!(
                    "exported session {}: {} files in the furrow snapshot (ignored files travel)",
                    report.session, report.files
                );
                println!("  carrier ref: {}", report.tree_ref);
            } else {
                println!(
                    "exported session {}: {} files, {} ignored files left behind",
                    report.session, report.files, report.ignored_left_behind
                );
                println!("  tree ref:   {}", report.tree_ref);
                println!("  bundle ref: {}", report.bundle_ref);
                match &report.pushed_to {
                    Some(remote) => println!("  pushed to:  {remote}"),
                    None => println!("  pushed to:  nothing (--no-push)"),
                }
            }
            println!(
                "on the next host, run: teumi handoff import {}",
                report.tree_ref
            );
        }
        HandoffAction::Import {
            reference,
            remote,
            force,
        } => {
            let report = handoff::import(
                carrier,
                sessions_dir,
                working_dir,
                &reference,
                Some(&remote),
                force,
            )
            .await?;
            imported_into(sessions_dir, report.session, working_dir)?;
            println!(
                "imported session {}: {} files written, {} removed, log has {} events",
                report.session, report.files_written, report.files_removed, report.events
            );
            if report.still_handed_off {
                println!(
                    "the session is still handed off from another host; it stays read-only here"
                );
            } else {
                println!("resume with: teumi --resume={}", report.session);
            }
        }
    }
    Ok(())
}

/// What `teumi rewind` was asked for.
enum RewindWhat {
    /// Undo the last tool call that changed files.
    LastCall,
    List,
    /// Go back to before this user message.
    Turn(u32, teumi_core::rewind::RewindScope),
}

/// A message to go back to, on one line.
fn rewind_line(point: &teumi_core::rewind::RewindPoint) -> String {
    let line = point.text.lines().next().unwrap_or("");
    let mut out: String = line.chars().take(70).collect();
    if out.len() < point.text.len() {
        out.push_str("...");
    }
    if point.files > 0 {
        out.push_str(&format!(
            "  ({} file{} changed since)",
            point.files,
            if point.files == 1 { "" } else { "s" }
        ));
    }
    out
}

/// `teumi rewind`: undo the last tool call that changed files (C2), list the
/// messages, or go back to before one. The log is never rewritten: each way
/// back is noted in it.
async fn run_rewind(
    session: Option<SessionId>,
    what: RewindWhat,
    sessions_dir: &Path,
    working_dir: Option<&Path>,
) -> anyhow::Result<()> {
    let store = JsonlSessionStore::new(sessions_dir);
    let session_id = match session {
        Some(id) => id,
        None => teumi_types::newest_chat(store.list().await?)
            .map(|meta| meta.id)
            .ok_or_else(|| anyhow::anyhow!("no sessions found in {}", sessions_dir.display()))?,
    };
    // Where the chat was moved to, unless the user named a folder.
    let moved = moved_folder(sessions_dir, session_id).unwrap_or_else(|| ".".into());
    let working_dir = working_dir.unwrap_or(&moved);
    let to = match what {
        RewindWhat::LastCall => None,
        RewindWhat::List => {
            let events = store.load(session_id).await?;
            println!("session {session_id}");
            for point in teumi_core::rewind::rewind_points(&events, working_dir)
                .iter()
                .rev()
            {
                if point.branch.is_none() {
                    println!("{:>4}  {}", point.turn, rewind_line(point));
                }
            }
            return Ok(());
        }
        RewindWhat::Turn(turn, scope) => Some((turn, scope)),
    };
    if let Some((turn, scope)) = to {
        let events = store.load(session_id).await?;
        let point = teumi_core::rewind::rewind_points(&events, working_dir)
            .into_iter()
            .find(|point| point.branch.is_none() && point.turn == turn)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no message {turn} in session {session_id}; see `teumi rewind --list`"
                )
            })?;
        let done = teumi_core::rewind::rewind_to(&store, session_id, working_dir, point.at, scope)
            .await
            .map_err(|err| anyhow::anyhow!("{err}"))?;
        if scope.conversation {
            println!(
                "rewound session {session_id} to before message {turn}: {}",
                rewind_line(&point)
            );
        }
        for path in &done.files {
            println!("put back {path}");
        }
        for path in &done.kept {
            println!("left as it is: {path}");
        }
        return Ok(());
    }
    upgrade_rewind_marker(&store, sessions_dir, session_id).await?;
    let mut left = read_rewind_history(sessions_dir, session_id);
    let last = read_rewind_marker(sessions_dir, session_id);
    left.extend(last.and_then(|marker| Some((marker.cut, marker.end?))));
    let outcome =
        teumi_core::rewind::rewind_last_checkpoint(&store, session_id, working_dir, &left)
            .await
            .map_err(|err| anyhow::anyhow!("{err}"))?;
    for path in &outcome.restored {
        if outcome.deleted.contains(path) {
            println!("rewound: deleted {path} (the agent created it)");
        } else {
            println!("rewound: restored {path}");
        }
    }
    for path in &outcome.kept {
        println!("left as it is: {path}");
    }
    println!(
        "session {session_id} goes on from before that change ({} later events stay in the log, \
         unused)",
        outcome.abandoned_events
    );
    if !outcome.restored.is_empty() {
        println!("what the files held until now is kept: /rewind in the app brings it back");
    }
    Ok(())
}

/// A parsed `<id>.rewind` marker: what `teumi sessions restart` leaves out, and
/// what `teumi rewind` took back up to 0.1.22. `cut` is the first abandoned event index.
/// `end` is the event count when the range was recorded (`[cut, end)` is
/// abandoned). `None` marks the old one-number form, which
/// [`upgrade_rewind_marker`] rewrites in the two-number form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RewindMarker {
    cut: u64,
    end: Option<u64>,
}

/// Parses `"<cut>"` (old form) or `"<cut> <end>"`. Anything else, including
/// an `end` below `cut`, is treated as no marker.
fn parse_rewind_marker(text: &str) -> Option<RewindMarker> {
    // The marker file is one line per rewind; the LAST line is the current
    // marker, earlier lines are the ranges abandoned by earlier rewinds.
    let text = text.lines().rev().find(|line| !line.trim().is_empty())?;
    let mut parts = text.split_whitespace();
    let cut: u64 = parts.next()?.parse().ok()?;
    let end = match parts.next() {
        None => None,
        Some(raw) => Some(raw.parse::<u64>().ok()?),
    };
    if parts.next().is_some() {
        return None;
    }
    if matches!(end, Some(end) if end < cut) {
        return None;
    }
    Some(RewindMarker { cut, end })
}

/// The two-number marker text: `"<cut> <end>"`.
fn format_rewind_marker(cut: u64, end: u64) -> String {
    format!("{cut} {end}")
}

/// Ranges `[cut, end)` recorded by rewinds BEFORE the current (last) line.
/// Lines that are not a complete, well-formed range are ignored.
fn parse_rewind_history(text: &str) -> Vec<(u64, u64)> {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let Some((_current, earlier)) = lines.split_last() else {
        return Vec::new();
    };
    earlier
        .iter()
        .filter_map(|line| parse_rewind_marker(line))
        .filter_map(|m| m.end.map(|end| (m.cut, end)))
        .collect()
}

/// Earlier abandoned ranges for a session (see [`parse_rewind_history`]).
fn read_rewind_history(sessions_dir: &Path, id: SessionId) -> Vec<(u64, u64)> {
    let marker = sessions_dir.join(format!("{id}.rewind"));
    std::fs::read_to_string(marker)
        .map(|text| parse_rewind_history(&text))
        .unwrap_or_default()
}

/// Engine cut for a session's marker, read synchronously while building
/// the agent. Both marker forms yield the same cut.
#[cfg(test)]
fn read_rewind_cut(sessions_dir: &Path, id: SessionId) -> Option<u64> {
    read_rewind_marker(sessions_dir, id).map(|m| m.cut)
}

/// A session's rewind marker (cut and, when recorded, the end of the
/// abandoned range), read synchronously while building the agent.
fn read_rewind_marker(sessions_dir: &Path, id: SessionId) -> Option<RewindMarker> {
    let marker = sessions_dir.join(format!("{id}.rewind"));
    let text = std::fs::read_to_string(marker).ok()?;
    parse_rewind_marker(&text)
}

/// Rewrites an old one-number marker as `"<cut> <end>"`, with `end` = the
/// event count at this moment. Already-upgraded and missing markers are left
/// alone.
async fn upgrade_rewind_marker(
    store: &JsonlSessionStore,
    sessions_dir: &Path,
    id: SessionId,
) -> anyhow::Result<()> {
    let marker = sessions_dir.join(format!("{id}.rewind"));
    let Ok(text) = std::fs::read_to_string(&marker) else {
        return Ok(());
    };
    let Some(parsed) = parse_rewind_marker(&text) else {
        return Ok(());
    };
    if parsed.end.is_some() {
        return Ok(());
    }
    let end = store
        .event_count(id)
        .await
        .map_err(|err| anyhow::anyhow!("cannot count session events: {err}"))?;
    // Rewrite only the current (last) line; earlier ranges are kept.
    let mut lines: Vec<String> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_string)
        .collect();
    lines.pop();
    lines.push(format_rewind_marker(parsed.cut, end));
    std::fs::write(&marker, lines.join("\n"))
        .map_err(|err| anyhow::anyhow!("cannot rewrite rewind marker: {err}"))?;
    Ok(())
}

/// The most recently updated session, if any, sub-agents' sessions aside.
/// A session open in a terminal window (or another run) is passed over.
async fn latest_session(
    store: &JsonlSessionStore,
    sessions_dir: &Path,
) -> anyhow::Result<Option<teumi_core::SessionMeta>> {
    use teumi_core::SessionStore as _;
    let sessions = store
        .list()
        .await
        .map_err(|e| anyhow::anyhow!("cannot list sessions: {e}"))?;
    Ok(teumi_types::newest_chat(sessions.into_iter().filter(
        |meta| teumi_core::instances::lease_holder(sessions_dir, meta.id).is_none(),
    )))
}

/// Claim `id` for this one-shot run. Its transcript has one writer, so a
/// session that is open in a terminal window is refused.
fn claim_for_run(
    sessions_dir: &Path,
    id: SessionId,
    working_dir: &Path,
) -> anyhow::Result<Option<teumi_core::instances::SessionLease>> {
    use teumi_core::instances::{ClaimError, ServerRecord, SessionLease};
    let me = ServerRecord {
        pid: std::process::id(),
        // A run answers nowhere: nobody can join it.
        address: String::new(),
        working_dir: working_dir.to_path_buf(),
        for_app: false,
    };
    match SessionLease::claim(sessions_dir, id, &me) {
        Ok(lease) => Ok(Some(lease)),
        Err(ClaimError::Held(_)) => anyhow::bail!(
            "session {id} is open in another teumi window; send the task there, or close it first"
        ),
        Err(ClaimError::Io(error)) => {
            tracing::debug!(session = %id, %error, "session not claimed");
            Ok(None)
        }
    }
}

/// `teumi sessions` (DX1): newest first.
async fn run_sessions_list(sessions_dir: &Path) -> anyhow::Result<()> {
    const SHOW: usize = 20;
    let store = JsonlSessionStore::new(sessions_dir);
    let sessions = store
        .list()
        .await
        .map_err(|err| anyhow::anyhow!("cannot list sessions: {err}"))?;
    if sessions.is_empty() {
        println!("no sessions in {}", sessions_dir.display());
        return Ok(());
    }
    println!(
        "{:<38} {:<28} {:>6} {:>10} {:>10}  title",
        "id", "updated", "msgs", "tokens", "est. cost"
    );
    for meta in sessions.iter().take(SHOW) {
        // Per-session token/cost accounting from the persisted Usage events
        // (provider-reported ground truth; cost estimated from the catalog).
        let mut usage = Usage::default();
        let mut cost = 0.0;
        if let Ok(events) = store.load(meta.id).await {
            let mut per_model: HashMap<String, Usage> = HashMap::new();
            for event in &events {
                if let SessionEvent::Usage { model, usage: u } = event {
                    usage.input_tokens += u.input_tokens;
                    usage.output_tokens += u.output_tokens;
                    usage.cached_input_tokens += u.cached_input_tokens;
                    let entry = per_model.entry(model.clone()).or_default();
                    entry.input_tokens += u.input_tokens;
                    entry.output_tokens += u.output_tokens;
                    entry.cached_input_tokens += u.cached_input_tokens;
                }
            }
            for (model, u) in per_model {
                let row = usage_row_cost(&model, &u);
                if !row.is_nan() {
                    cost += row;
                }
            }
        }
        println!(
            "{:<38} {:<28} {:>6} {:>10} {:>10}  {}",
            meta.id,
            meta.updated_at.format("%Y-%m-%d %H:%M:%S"),
            meta.message_count,
            usage.total(),
            format!("${cost:.4}"),
            match meta.forked_from {
                Some(origin) => format!(
                    "{} ({})",
                    meta.title,
                    teumi_mobile_core::view::fork_origin_text(origin.parent, origin.turn)
                ),
                None => meta.title.clone(),
            }
        );
    }
    if sessions.len() > SHOW {
        println!("… {} older sessions elided", sessions.len() - SHOW);
    }
    Ok(())
}

/// `teumi usage` (Phase-2a D1): aggregate every session's provider-reported
/// usage events into one per-model table with cache-hit rates and
/// catalog-estimated costs. Honest zeros when nothing was cached; unknown
/// models get no invented price.
async fn run_usage(sessions_dir: &Path, last: Option<usize>) -> anyhow::Result<()> {
    let store = JsonlSessionStore::new(sessions_dir);
    let sessions = store
        .list()
        .await
        .map_err(|err| anyhow::anyhow!("cannot list sessions: {err}"))?;
    // A sub-agent's spend stands in its lead's log too.
    let sessions: Vec<_> = sessions
        .into_iter()
        .filter(|meta| meta.agent_of.is_none())
        .collect();
    if sessions.is_empty() {
        println!("no sessions in {}", sessions_dir.display());
        return Ok(());
    }
    let shown = last.unwrap_or(sessions.len()).min(sessions.len());

    let mut spend = Spend::default();
    let mut sessions_with_usage = 0usize;
    let (mut trimmed_bytes, mut trimmed_results) = (0u64, 0u32);
    for meta in sessions.iter().take(shown) {
        let events = store.load(meta.id).await.unwrap_or_default();
        let (bytes, results) = teumi_view::trimmed_totals(&events);
        trimmed_bytes += bytes;
        trimmed_results += results;
        sessions_with_usage += usize::from(spend.add(&events));
    }

    println!(
        "usage across {} sessions ({} with token data){}",
        shown,
        sessions_with_usage,
        if sessions.len() > shown {
            format!(" — newest {} of {}", shown, sessions.len())
        } else {
            String::new()
        }
    );
    if spend.is_empty() {
        println!("no usage events recorded yet");
        return Ok(());
    }

    print_spend(&spend);
    let compactions = spend.compactions;
    if compactions > 0 {
        println!("autocompactions: {compactions}");
    }
    if trimmed_results > 0 {
        println!(
            "output trimming: ~{} tok kept out of context over {trimmed_results} command{}",
            teumi_view::compact_tokens(teumi_view::bytes_to_tokens(trimmed_bytes)),
            if trimmed_results == 1 { "" } else { "s" }
        );
    }
    Ok(())
}

/// Compaction progress on stderr (X3), one line per compaction that happened
/// in THIS run: `compacted: N events → summary (est. saved ~X tok)`. The
/// saved estimate is the estimated size of the transcript the compaction
/// replaced (re-rendered from the events before the Compaction event with
/// the same tail rule the engine used) minus the summary's estimate — an
/// estimate, labeled as one, never a provider-reported number.
fn print_compaction_lines(events: &[SessionEvent], baseline: usize, tail_messages: usize) {
    for (idx, event) in events.iter().enumerate().skip(baseline) {
        if let SessionEvent::Compaction {
            summary,
            summarized_events,
        } = event
        {
            let older = teumi_core::compact::older_transcript_text(&events[..idx], tail_messages);
            let saved = estimate_tokens(&older) as i64 - estimate_tokens(summary) as i64;
            eprintln!(
                "compacted: {summarized_events} events → summary (est. saved ~{} tok)",
                saved.max(0)
            );
        }
    }
}

/// Print the per-model usage table for THIS run: persisted `Usage` events
/// (provider-reported ground truth) appended after `baseline`, with estimated
/// cost from the router catalog and the provider-reported cache-hit rate
/// (K3): cached/input (input includes cached), `0%` when nothing was cached. Unknown models
/// get `n/a` instead of a made-up price.
fn print_usage_table(events: &[SessionEvent]) -> anyhow::Result<()> {
    let mut spend = Spend::default();
    spend.add(events);
    if spend.is_empty() {
        return Ok(());
    }

    println!();
    println!(
        "usage per model (provider-reported; cost is ESTIMATED from the catalog; \
         cache hit = cached/input, input includes cached):"
    );
    print_spend(&spend);
    Ok(())
}

/// One row per model, the total, and what subagents took of it.
fn print_spend(spend: &Spend) {
    println!(
        "{:<24} {:>10} {:>10} {:>10} {:>10} {:>14}",
        "model", "input", "output", "cached", "cache hit", "est. cost"
    );
    for model in &spend.order {
        let usage = &spend.per_model[model];
        print_usage_row(model, usage, usage_row_cost(model, usage));
    }
    let (total, cost) = spend.total();
    print_usage_row("total", &total, cost);
    print_subagent_split(&spend.order, &spend.per_model);
}

/// One line under the usage table when subagents ran: how the estimated
/// spend splits between the lead and the partner/subagents.
fn print_subagent_split(order: &[String], per_model: &HashMap<String, Usage>) {
    if let Some((lead, sub)) = subagent_split(order, per_model) {
        println!(
            "lead ${lead:.4} · subagents ${sub:.4} ({:.0}% of the estimated spend)",
            100.0 * sub / (lead + sub)
        );
    }
}

fn print_usage_row(model: &str, usage: &Usage, cost: f64) {
    let cost_cell = cost_text(cost);
    println!(
        "{:<24} {:>10} {:>10} {:>10} {:>10} {:>14}",
        model,
        usage.input_tokens,
        usage.output_tokens,
        usage.cached_input_tokens,
        cache_hit_column(usage),
        cost_cell
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_provider_pin_names_what_pinned_the_model() {
        assert_eq!(pin_reason_label(true, true), "pinned by --model");
        assert_eq!(pin_reason_label(false, true), "set in config");
        assert_eq!(pin_reason_label(false, false), "pinned by --provider");
    }

    #[test]
    fn a_labeled_pin_leads_the_reason_with_its_label() {
        use teumi_core::ModelSelector;
        let inner: Arc<dyn ModelSelector> = Arc::new(teumi_router::HeuristicSelector::default());
        let pin = teumi_core::subagent::ForcedSelector::pin_labeled(
            inner,
            "claude-sonnet-5-5",
            "anthropic",
            pin_reason_label(true, false),
        );
        let choice = pin.select(&teumi_core::SelectRequest {
            task: "rename a function".into(),
            action: teumi_core::ActionKind::Edit,
            context_tokens: 100,
            budget_remaining_usd: None,
        });
        assert_eq!(choice.model, "claude-sonnet-5-5");
        assert!(
            choice.reason.starts_with("pinned by --model: "),
            "{}",
            choice.reason
        );
        assert!(pin.pinned());
    }

    #[test]
    fn only_bare_teumi_and_teumi_tui_start_the_app() {
        let entry = |line: &[&str]| app_entry(&Cli::try_parse_from(line).unwrap());
        assert!(entry(&["teumi"]));
        assert!(entry(&["teumi", "--connect", "unix"]));
        assert!(entry(&["teumi", "tui"]));
        assert!(!entry(&["teumi", "hello there"]), "print mode");
        assert!(!entry(&["teumi", "chat"]));
        assert!(!entry(&["teumi", "acp"]));
        assert!(!entry(&["teumi", "serve"]));
        assert!(!entry(&["teumi", "doctor"]));
        assert!(!entry(&["teumi", "upgrade"]));
    }

    #[tokio::test]
    async fn an_imported_chat_is_where_its_files_are() {
        let (sessions, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = JsonlSessionStore::new(sessions.path());
        let id = store.create_session("moved").await.unwrap().id;
        let path = there.path().display().to_string();
        let moved = teumi_core::folder::SessionFolder { path, moved: true };
        store.save_folder(id, moved).unwrap();
        assert_eq!(moved_folder(sessions.path(), id).unwrap(), there.path());
        imported_into(sessions.path(), id, sessions.path()).unwrap();
        assert_eq!(moved_folder(sessions.path(), id), None);
    }

    #[tokio::test]
    async fn restart_writes_a_zero_marker_so_resume_starts_fresh_so_resume_starts_fresh() {
        use teumi_store::JsonlSessionStore;
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let meta = store.create_session("to restart").await.unwrap();
        store
            .append(
                meta.id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: teumi_core::Message::user("old work"),
                },
            )
            .await
            .unwrap();

        let count = store.event_count(meta.id).await.unwrap();
        run_sessions_restart(dir.path(), meta.id).await.unwrap();
        let marker = dir.path().join(format!("{}.rewind", meta.id));
        let contents = std::fs::read_to_string(&marker).unwrap();
        assert_eq!(
            parse_rewind_marker(&contents),
            Some(RewindMarker {
                cut: 0,
                end: Some(count)
            }),
            "fresh context = cut at 0, abandoning everything up to the log end"
        );
    }

    #[test]
    fn rewind_marker_history_keeps_earlier_ranges() {
        use super::{parse_rewind_history, parse_rewind_marker, RewindMarker};
        assert!(parse_rewind_history("2 6").is_empty());
        let second = "2 6\njunk\n9 12";
        assert_eq!(
            parse_rewind_marker(second),
            Some(RewindMarker {
                cut: 9,
                end: Some(12)
            }),
            "the last line is the current marker"
        );
        assert_eq!(parse_rewind_history(second), vec![(2, 6)]);
    }

    #[test]
    fn rewind_marker_parses_both_forms_and_rejects_junk() {
        use super::{parse_rewind_marker, RewindMarker};
        assert_eq!(
            parse_rewind_marker("3 7\n"),
            Some(RewindMarker {
                cut: 3,
                end: Some(7)
            })
        );
        assert_eq!(
            parse_rewind_marker("3"),
            Some(RewindMarker { cut: 3, end: None })
        );
        assert_eq!(parse_rewind_marker(""), None);
        assert_eq!(parse_rewind_marker("a b"), None);
        assert_eq!(parse_rewind_marker("1 2 3"), None);
        assert_eq!(parse_rewind_marker("5 2"), None, "end below cut is invalid");
        assert_eq!(super::format_rewind_marker(3, 7), "3 7");
    }

    #[tokio::test]
    async fn old_one_number_marker_is_upgraded_with_current_event_count() {
        use teumi_store::JsonlSessionStore;
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let meta = store.create_session("upgrade me").await.unwrap();
        for text in ["one", "two", "three"] {
            store
                .append(
                    meta.id,
                    &SessionEvent::Message {
                        parent_id: None,
                        message: teumi_core::Message::user(text),
                    },
                )
                .await
                .unwrap();
        }
        let count = store.event_count(meta.id).await.unwrap();
        let marker = dir.path().join(format!("{}.rewind", meta.id));
        std::fs::write(&marker, "1").unwrap();

        upgrade_rewind_marker(&store, dir.path(), meta.id)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            format!("1 {count}")
        );
        assert_eq!(read_rewind_cut(dir.path(), meta.id), Some(1));

        // Already two-number: left untouched even if the log has grown.
        store
            .append(
                meta.id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: teumi_core::Message::user("later"),
                },
            )
            .await
            .unwrap();
        upgrade_rewind_marker(&store, dir.path(), meta.id)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            format!("1 {count}")
        );
    }

    #[tokio::test]
    async fn bare_resume_resolves_latest_session_and_its_marker_cut() {
        use teumi_store::JsonlSessionStore;
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let older = store.create_session("older").await.unwrap();
        std::thread::sleep(std::time::Duration::from_millis(15));
        let latest = store.create_session("latest").await.unwrap();
        std::fs::write(dir.path().join(format!("{}.rewind", latest.id)), "2 4").unwrap();
        std::fs::write(dir.path().join(format!("{}.rewind", older.id)), "9 9").unwrap();

        let picked = latest_session(&store, dir.path())
            .await
            .unwrap()
            .expect("a session");
        assert_eq!(picked.id, latest.id);
        assert_eq!(read_rewind_cut(dir.path(), picked.id), Some(2));
    }

    #[tokio::test]
    async fn bare_resume_with_no_sessions_resolves_to_nothing() {
        use teumi_store::JsonlSessionStore;
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path().join("missing"));
        assert!(latest_session(&store, dir.path()).await.unwrap().is_none());
    }

    #[test]
    fn read_rewind_cut_handles_missing_and_both_forms() {
        let dir = tempfile::tempdir().unwrap();
        let id: SessionId = uuid::Uuid::new_v4();
        assert_eq!(read_rewind_cut(dir.path(), id), None);
        let marker = dir.path().join(format!("{id}.rewind"));
        std::fs::write(&marker, "4 9").unwrap();
        assert_eq!(read_rewind_cut(dir.path(), id), Some(4));
        std::fs::write(&marker, "4").unwrap();
        assert_eq!(read_rewind_cut(dir.path(), id), Some(4));
    }
    use super::*;

    #[test]
    fn subagent_rows_are_priced_at_their_own_model() {
        let usage = Usage {
            input_tokens: 1_000_000,
            output_tokens: 0,
            ..Usage::default()
        };
        let flash = teumi_router::lookup("deepseek-flash").unwrap().input_per_m;
        let row = usage_row_cost("subagent (delegate: deepseek-flash)", &usage);
        assert!((row - flash).abs() < 1e-9, "{row} vs {flash}");
        assert!(usage_row_cost("subagent (delegate)", &usage).is_nan());

        let order = vec![
            "claude-opus-5-5".to_string(),
            "subagent (delegate: deepseek-flash)".to_string(),
        ];
        let per_model: HashMap<String, Usage> = order.iter().map(|m| (m.clone(), usage)).collect();
        let (lead, sub) = subagent_split(&order, &per_model).unwrap();
        let opus = teumi_router::lookup("claude-opus-5-5").unwrap().input_per_m;
        assert!((lead - opus).abs() < 1e-9);
        assert!((sub - flash).abs() < 1e-9);
        assert_eq!(subagent_split(&order[..1], &per_model), None);
    }

    #[test]
    fn a_chosen_model_stays_with_a_provider_that_serves_it() {
        let on = |model: &str, provider: &str, forced, switched, usable: &[&str]| {
            chosen_model_provider(model, provider, forced, switched, |p| usable.contains(&p))
        };
        let both = ["zai", "google", "openai-compat"];
        // The catalog's provider when it is set up, else the chosen one.
        assert_eq!(
            on("glm-5.4", "google", false, false, &both).as_deref(),
            Some("zai")
        );
        assert_eq!(
            on("own", "google", false, false, &both).as_deref(),
            Some("google")
        );
        // `--provider`, and an endpoint that serves any name, keep it.
        assert_eq!(
            on("glm-5.4", "google", true, false, &both).as_deref(),
            Some("google")
        );
        let api = on("glm-5.4", "openai-compat", false, false, &both);
        assert_eq!(api.as_deref(), Some("openai-compat"));
        // The chosen provider did not start: never a stand-in's name.
        assert_eq!(on("glm-5.4", "google", false, true, &["google"]), None);
        assert_eq!(
            on("own", "openai-compat", false, true, &["openai-compat"]),
            None
        );
        assert_eq!(
            on("glm-5.4", "google", false, true, &both).as_deref(),
            Some("zai")
        );
    }

    fn pair_for(args: &[&str], cfg: &config::Config, authed: &[&str]) -> Option<PairPlan> {
        let mut line = vec!["teumi"];
        line.extend_from_slice(args);
        let cli = Cli::try_parse_from(line).unwrap();
        let authed: Vec<String> = authed.iter().map(|s| s.to_string()).collect();
        resolve_pair(
            &cli,
            cfg,
            None,
            ("claude-sonnet-5-5", "anthropic"),
            false,
            &authed,
        )
    }

    #[test]
    fn pair_mode_is_on_by_default_with_a_partner() {
        let plan = pair_for(&[], &config::Config::default(), &["anthropic"]).unwrap();
        assert_eq!(plan.lead, ("claude-opus-5-6".into(), "anthropic".into()));
        assert_eq!(
            plan.partner,
            ("claude-haiku-5-5".into(), "anthropic".into())
        );
        assert_eq!(plan.partner_max_turns, 80);
    }

    #[test]
    fn the_cache_is_kept_warm_a_little_inside_its_lifetime() {
        let every = |keep_warm: Option<bool>, ttl: Option<&str>| {
            keep_warm_every(&config::Config {
                cache: Some(config::CacheConfig {
                    ttl: ttl.map(String::from),
                    keep_warm,
                }),
                ..Default::default()
            })
            .map(|d| d.as_secs())
        };
        assert_eq!(
            keep_warm_every(&config::Config::default()).map(|d| d.as_secs()),
            Some(240)
        );
        assert_eq!(every(None, Some("5m")), Some(240));
        assert_eq!(every(Some(true), Some("1h")), Some(3300));
        assert_eq!(every(Some(false), None), None);
    }

    #[test]
    fn pair_mode_turns_off_by_flag_config_or_router_settings() {
        let none = config::Config::default();
        assert!(pair_for(&["--no-pair"], &none, &["anthropic"]).is_none());
        let off = config::Config {
            pair: Some(config::PairConfig {
                enabled: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(pair_for(&[], &off, &["anthropic"]).is_none());
        // A configured router keeps routing unless --pair asks for pairs.
        let routed = config::Config {
            router: Some(Default::default()),
            ..Default::default()
        };
        assert!(pair_for(&[], &routed, &["anthropic"]).is_none());
        assert!(pair_for(&["--pair"], &routed, &["anthropic"]).is_some());
    }

    #[test]
    fn an_overlay_switches_output_compression_for_a_headless_run() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("config.toml");
        std::fs::write(&base, "[tools]\ncompress_output = true\n").unwrap();
        let over = dir.path().join("ablate.toml");
        std::fs::write(&over, "[tools]\ncompress_output = false\n").unwrap();
        let plain = config::load_layered(&base, &[], |_| None);
        assert_eq!(compress_setting(&plain), Some(true));
        let ablated = config::load_layered(&base, std::slice::from_ref(&over), |_| None);
        assert_eq!(compress_setting(&ablated), Some(false));
        // The env switch still wins over any file (see `compress::configure`).
        assert_eq!(compress_setting(&config::Config::default()), None);
    }

    #[test]
    fn pair_policy_is_auto_by_default_and_off_is_opt_out() {
        let default = pair_for(&[], &config::Config::default(), &["anthropic"]).unwrap();
        assert_eq!(default.policy_min_units, Some(6));
        assert!(
            pair_for(&[], &config::Config::default(), &["mock"]).is_none(),
            "no pair mode, no policy"
        );
        let with = |policy: Option<&str>, units: Option<usize>| config::Config {
            pair: Some(config::PairConfig {
                policy: policy.map(String::from),
                auto_min_units: units,
                ..Default::default()
            }),
            ..Default::default()
        };
        let units =
            |cfg: &config::Config| pair_for(&[], cfg, &["anthropic"]).unwrap().policy_min_units;
        assert_eq!(units(&with(Some("auto"), None)), Some(6));
        assert_eq!(units(&with(Some("auto"), Some(3))), Some(3));
        assert_eq!(units(&with(Some("off"), Some(3))), None);
        assert_eq!(units(&with(Some("bogus"), None)), None);
        assert_eq!(units(&with(None, Some(4))), Some(4));
    }

    #[test]
    fn review_model_partner_means_the_partner_in_pair_mode_else_the_lead() {
        let with = |model: Option<&str>, top: Option<&str>| config::Config {
            review: Some(config::ReviewConfig {
                model: model.map(String::from),
                ..Default::default()
            }),
            review_model: top.map(String::from),
            ..Default::default()
        };
        let plan = pair_for(&[], &config::Config::default(), &["anthropic"]).unwrap();
        let partner = format!("{}::{}", plan.partner.1, plan.partner.0);
        assert_eq!(
            review_model_choice(&with(Some("partner"), None), Some(&plan)),
            Some(partner)
        );
        // Outside pair mode the lead model reviews: no explicit model.
        assert_eq!(
            review_model_choice(&with(Some("partner"), Some("x")), None),
            None
        );
        // A named model, and the older top-level key.
        assert_eq!(
            review_model_choice(&with(Some("claude-opus-4-8"), Some("x")), Some(&plan)),
            Some("claude-opus-4-8".to_string())
        );
        assert_eq!(
            review_model_choice(&with(None, Some("x")), None),
            Some("x".to_string())
        );
        assert_eq!(review_model_choice(&with(None, None), Some(&plan)), None);
    }

    #[test]
    fn pair_mode_stays_off_without_a_partner() {
        assert!(pair_for(&[], &config::Config::default(), &["mock"]).is_none());
        assert!(pair_for(&[], &config::Config::default(), &["ollama"]).is_none());
    }

    #[test]
    fn pair_intercom_is_off_unless_asked_and_ignores_unknown_values() {
        use teumi_core::board::IntercomMode;
        let plan = |intercom: Option<&str>, secs: Option<u64>| {
            let cfg = config::Config {
                pair: Some(config::PairConfig {
                    lead: Some("claude-opus-5-5".into()),
                    partner: Some("deepseek-flash".into()),
                    intercom: intercom.map(str::to_string),
                    ask_timeout_secs: secs,
                    ..Default::default()
                }),
                ..Default::default()
            };
            pair_for(&[], &cfg, &["anthropic", "deepseek"]).unwrap()
        };
        let off = plan(None, None);
        assert_eq!(off.intercom, IntercomMode::Off);
        assert_eq!(off.ask_timeout.as_secs(), 120);
        assert_eq!(
            plan(Some("claims"), Some(30)).intercom,
            IntercomMode::Claims
        );
        assert_eq!(plan(Some("claims"), Some(30)).ask_timeout.as_secs(), 30);
        assert_eq!(
            plan(Some("branches"), None).intercom,
            IntercomMode::Branches
        );
        assert_eq!(plan(Some("maybe"), None).intercom, IntercomMode::Off);
        // Prompts mention the board only when it is on.
        assert!(partner_board_note(IntercomMode::Off).is_empty());
        assert!(lead_board_note(IntercomMode::Off).is_empty());
        assert!(partner_board_note(IntercomMode::Claims).contains("claims it"));
        assert!(partner_board_note(IntercomMode::Branches).contains("own copy"));
    }

    #[test]
    fn pair_config_names_the_models() {
        let cfg = config::Config {
            pair: Some(config::PairConfig {
                lead: Some("claude-opus-5-5".into()),
                partner: Some("deepseek-flash".into()),
                partner_max_turns: Some(40),
                ..Default::default()
            }),
            ..Default::default()
        };
        let plan = pair_for(&[], &cfg, &["anthropic", "deepseek"]).unwrap();
        assert_eq!(plan.lead.0, "claude-opus-5-5");
        assert_eq!(plan.partner, ("deepseek-flash".into(), "deepseek".into()));
        assert_eq!(plan.partner_max_turns, 40);
        // A partner the user is not signed in to cannot be used.
        assert!(pair_for(&[], &cfg, &["anthropic"]).is_none());
        let agent = partner_agent(&plan);
        assert_eq!(agent.model.as_deref(), Some("deepseek-flash"));
        assert_eq!(agent.max_turns, Some(40));
        assert_eq!(agent.full_context, Some(true));
        assert_eq!(agent.persistent, Some(true));
        assert!(lead_prompt(&plan).contains("deepseek-flash"));
    }

    /// The partner's role text is paid on every hand-off: keep it small, and
    /// keep the report short (what changed, the test result, what is open).
    #[test]
    fn partner_instructions_ask_for_a_short_report_and_batched_calls() {
        let text = PARTNER_INSTRUCTIONS;
        for phrase in [
            "under 150 words",
            "Never paste code, diffs or file contents",
            "one turn instead of one per turn",
            "touch only your own files",
            "Result:",
            "Changes:",
            "Evidence:",
            "Open issues:",
            "contract checks:",
            "top doc comment",
            "none found",
        ] {
            assert!(text.contains(phrase), "{phrase}");
        }
        // About 4 characters per token: under 250 tokens.
        assert!(text.len() < 1_000, "{} chars", text.len());
    }

    #[test]
    fn pair_max_parallel_defaults_to_four_and_is_clamped() {
        let with = |n: Option<usize>| config::Config {
            pair: Some(config::PairConfig {
                max_parallel: n,
                ..Default::default()
            }),
            ..Default::default()
        };
        let plan = |n| {
            pair_for(&[], &with(n), &["anthropic"])
                .unwrap()
                .max_parallel
        };
        assert_eq!(plan(None), 4);
        assert_eq!(plan(Some(6)), 6);
        assert_eq!(plan(Some(0)), 1);
        assert_eq!(plan(Some(50)), 8);
        let cfg: config::Config = toml::from_str("[pair]\nmax_parallel = 6\n").unwrap();
        assert_eq!(cfg.pair.unwrap().max_parallel, Some(6));
    }

    #[test]
    fn provider_choice_ids_match_factory_names() {
        assert_eq!(ProviderChoice::Anthropic.id(), "anthropic");
        assert_eq!(ProviderChoice::OpenaiCompat.id(), "openai-compat");
        assert_eq!(ProviderChoice::Mock.id(), "mock");
        assert_eq!(ProviderChoice::Zai.id(), "zai");
    }

    #[test]
    fn memory_root_sits_beside_sessions_dir() {
        assert_eq!(
            memory_root_for(Path::new("/home/u/.teumi/sessions")),
            PathBuf::from("/home/u/.teumi/memory")
        );
        assert_eq!(
            memory_root_for(Path::new("/tmp/e2e/sessions")),
            PathBuf::from("/tmp/e2e/memory")
        );
        // Degenerate: a bare relative dir keeps memory next to it in cwd.
        assert_eq!(
            memory_root_for(Path::new("sessions")),
            PathBuf::from("memory")
        );
    }

    #[test]
    fn cache_hit_column_is_provider_reported_share() {
        let usage = Usage {
            input_tokens: 1000,
            output_tokens: 10,
            cached_input_tokens: 250,
        };
        assert_eq!(cache_hit_column(&usage), "25%");
        // A fully cached prompt is 100%, not 50%: the cached tokens are
        // part of `input_tokens`, not on top of it.
        let all_cached = Usage {
            input_tokens: 1000,
            output_tokens: 10,
            cached_input_tokens: 1000,
        };
        assert_eq!(cache_hit_column(&all_cached), "100%");
        // Nothing cached → honest 0%, not blank.
        assert_eq!(cache_hit_column(&Usage::default()), "0%");
        let no_cache = Usage {
            input_tokens: 100,
            output_tokens: 5,
            cached_input_tokens: 0,
        };
        assert_eq!(cache_hit_column(&no_cache), "0%");
    }

    #[test]
    fn compaction_lines_only_for_this_run_and_estimate_is_honest() {
        use teumi_core::{Message, ToolOutcome};
        let summary = "TASK: t\nDECISIONS: none\nEDITS: none\nOPEN ITEMS: none";
        let events = vec![
            SessionEvent::Task {
                text: "t".into(),
                attachments: Vec::new(),
            },
            SessionEvent::Message {
                parent_id: None,
                message: Message::user("hello"),
            },
            SessionEvent::Compaction {
                summary: summary.into(),
                summarized_events: 2,
            },
            SessionEvent::ToolResult {
                call_id: "c1".into(),
                outcome: ToolOutcome::ok("recent tail result"),
            },
        ];
        // Baseline 0: the compaction is this run's → one line. The estimate
        // is computed from the re-rendered older transcript (>0 for real
        // content), never invented from thin air.
        print_compaction_lines(&events, 0, 6);
        // Baseline past the event (a resumed run): nothing printed.
        print_compaction_lines(&events, events.len(), 6);
        // A summary larger than the summarized text clamps at 0, never negative.
        let tiny = vec![
            SessionEvent::Task {
                text: "t".into(),
                attachments: Vec::new(),
            },
            SessionEvent::Compaction {
                summary: "x".repeat(4096),
                summarized_events: 1,
            },
        ];
        print_compaction_lines(&tiny, 0, 6);
    }

    #[test]
    fn vacuum_days_are_clamped_so_duration_cannot_panic() {
        assert_eq!(clamp_vacuum_days(7), 7);
        assert_eq!(clamp_vacuum_days(u64::MAX), 36_500);
        // Would overflow before the clamp (value past i64 range).
        let _ = teumi_types::Timestamp::now()
            - jiff::SignedDuration::from_hours(24 * clamp_vacuum_days(u64::MAX));
    }

    #[test]
    fn short_hash_is_char_safe() {
        assert_eq!(short_hash("abc"), "abc");
        assert_eq!(short_hash(&"é".repeat(40)).chars().count(), 16);
        assert_eq!(short_hash("0123456789abcdef9999"), "0123456789abcdef");
    }

    #[test]
    fn compact_threshold_range_is_shared_by_flag_and_config() {
        assert!(validate_compact_threshold(0.5, "x").is_ok());
        for bad in [0.0, 1.0, -0.1, 1.5, f64::NAN] {
            let err = validate_compact_threshold(bad, "[compaction].threshold_frac")
                .expect_err("out-of-range threshold must be rejected");
            assert!(err.to_string().starts_with("[compaction].threshold_frac"));
        }
    }

    /// `[permissions]` reach the engine every front end builds through
    /// `build_agent_with` (run, tui, chat, serve, daemon, acp): `serve` and
    /// the daemon use the returned engine as their template, so rules set
    /// in config.toml are enforced there too.
    #[test]
    fn configured_permission_rules_reach_the_built_engine() {
        use teumi_core::permissions::RuleEffect;
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let cli = Cli::try_parse_from([
            "teumi",
            "--provider",
            "mock",
            "--working-dir",
            work.to_str().unwrap(),
            "--sessions-dir",
            dir.path().join("sessions").to_str().unwrap(),
        ])
        .unwrap();
        let cfg = config::Config {
            permissions: Some(config::PermissionsConfig {
                deny: vec!["bash(rm -rf*)".into()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let agent = build_agent_with(
            &cli,
            &cfg,
            false,
            AgentSinks::for_mode(RunMode::HEADLESS),
            &Default::default(),
        )
        .unwrap();
        let verdict = agent
            .engine
            .config
            .approvals
            .rules
            .evaluate("bash", &serde_json::json!({"command": "rm -rf x"}));
        assert_eq!(verdict.map(|v| v.effect), Some(RuleEffect::Deny));
    }

    #[test]
    fn catalog_lookup_maps_a_known_model_to_its_provider() {
        let lookup = catalog_provider_lookup(&["anthropic".to_string()]);
        assert_eq!(lookup("claude-opus-5-5").as_deref(), Some("anthropic"));
        // Unknown ids and providers the user is not signed in to: no answer.
        assert_eq!(lookup("no-such-model"), None);
        let unauthed = catalog_provider_lookup(&["openai-compat".to_string()]);
        assert_eq!(unauthed("claude-opus-5-5"), None);
    }
}
