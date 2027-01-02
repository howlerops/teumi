//! L2 — Teumi configuration: optional TOML file + environment overrides.
//!
//! Precedence: env > file > none. A missing file is normal. A file that
//! exists but cannot be read or does not parse (TOML syntax, or a value of
//! the wrong type) is recorded in [`Config::load_error`] and stops every
//! command that runs the model ([`Config::check`]): falling back to defaults
//! would silently drop the file's deny rules, hooks and budgets. Unknown
//! tables and keys are not an error (older and newer files must keep
//! loading); they are named in one warning line per file. A malformed
//! numeric env var warns and is ignored (the file value survives). Nothing
//! in this module panics.
//!
//! File location: `~/.config/teumi/config.toml`. Env keys:
//! `TEUMI_DEFAULT_PROVIDER`, `TEUMI_DEFAULT_MODEL`,
//! `TEUMI_MAX_INPUT_TOKENS`, `TEUMI_MAX_TOTAL_TOKENS`. An empty env value
//! counts as unset (so wrappers can pass through unset vars harmlessly).
//!
//! API keys (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `OPENAI_BASE_URL`, …) are
//! read by the provider factory (teumi-providers, P3), not here.

use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Runtime configuration for the CLI. Every field is optional; when a field
/// is absent the engine defaults apply (`teumi_core::EngineConfig`).
#[derive(Deserialize, Default, Debug, Clone, PartialEq)]
pub struct Config {
    /// Provider id, e.g. "anthropic", "openai-compat", "mock".
    pub default_provider: Option<String>,
    /// Model name, e.g. "claude-sonnet-5-6".
    pub default_model: Option<String>,
    /// Per-turn assembled-context cap (pre-flight token estimate).
    pub max_input_tokens: Option<u64>,
    /// Cumulative token budget for a whole task run.
    pub max_total_tokens: Option<u64>,
    /// `false`: a run that goes round in circles is neither asked about it
    /// nor stopped ([`teumi_core::EngineConfig::stuck_check`]).
    #[serde(default)]
    pub stuck_check: Option<bool>,
    /// `lessons = false`: commands that cannot work in a project are not
    /// counted over its chats, and no fix is offered to remember
    /// ([`teumi_core::EngineConfig::lessons`]).
    pub lessons: Option<bool>,
    /// Verify-failure escalation model id (engine `escalate_on_check_failure`):
    /// when the finish gate exhausts its feedback rounds with verification
    /// still failing, the run gets ONE extra model turn on this model whose
    /// answer replaces the run answer on success. Unset = never escalate.
    #[serde(default)]
    pub escalate_on_check_failure: Option<String>,
    /// Reviewer model id (engine `reviewer`): when set, a run that changed
    /// files ends with an independent review of the diff on this model.
    /// `None` (default) = no review pass.
    #[serde(default)]
    pub review_model: Option<String>,
    /// Reasoning effort for model turns: `low`, `medium`, `high`, `xhigh` or
    /// `max`. Kept raw here so a bad value is a startup error (see
    /// [`resolve_effort`]), not a silent fallback to defaults. Unset = the
    /// provider default. `--effort` overrides it.
    #[serde(default)]
    pub effort: Option<String>,
    /// Ask supporting providers for a readable reasoning summary (H7b).
    /// Default `false`. Only Anthropic models in its supported table honour
    /// it (adaptive thinking, `display: "summarized"`); it changes what the
    /// reasoning display can show, not billing. See docs/CONFIG.md.
    #[serde(default)]
    pub reasoning_summary: bool,
    /// Output-token cap per model response (reasoning included). Unset =
    /// the catalog's limit for the model (at most 64000), else 8192.
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    /// Fix rounds the reviewer may request per run (default 1).
    #[serde(default)]
    pub review_max_rounds: Option<u32>,
    /// Named model roles (H7c): `[roles] plan / subagent / critic / summary`,
    /// each an optional model id. See [`model_roles`].
    #[serde(default)]
    pub roles: Option<RolesConfig>,
    /// Lifecycle hooks around tool calls (Phase-1c I4): `pre_tool` may veto
    /// (non-zero exit blocks the tool), `post_tool` observes. Shell commands
    /// receiving the `TEUMI_TOOL_*` env contract.
    #[serde(default)]
    pub hooks: Option<HooksConfig>,
    /// Autocompaction tuning (Phase-2a D2); CLI flags override these.
    #[serde(default)]
    pub compaction: Option<CompactionConfig>,
    /// `[cache]`: prompt-cache lifetime (`ttl = "5m"` or `"1h"`).
    #[serde(default)]
    pub cache: Option<CacheConfig>,
    /// Tool behaviour (`[tools]`): output trimming for `bash` and the bash
    /// interceptor.
    #[serde(default)]
    pub tools: Option<ToolsConfig>,
    /// `[review]` section: how the end-of-run review runs.
    #[serde(default)]
    pub review: Option<ReviewConfig>,
    /// The project's verify command (Phase-2a D3): when set, the `verify`
    /// tool is registered and the agent is told to run it after edits.
    #[serde(default)]
    pub verify: Option<VerifyConfig>,
    /// Router tuning (Phase-3a R1): tier models, mode, per-action overrides.
    #[serde(default)]
    pub router: Option<RouterConfig>,
    /// Pair mode: a strong lead hands broad or long work to a cheap partner.
    #[serde(default)]
    pub pair: Option<PairConfig>,
    /// LLM routing judge (Phase-3b M3): any OpenAI-compatible provider as a
    /// pure routing agent (e.g. Ollama + a 0.5B model locally).
    #[serde(default)]
    pub judge: Option<JudgeConfig>,
    /// Kev / TypeSafe Jev SystemOne endpoint (Phase-3b M2): a local or
    /// hosted decision model (wire-compatible APIs).
    #[serde(default)]
    pub kev: Option<KevConfig>,
    /// MCP servers (Phase 5a): stdio servers whose tools join the registry
    /// as `mcp__<server>__<tool>`, with per-server schema token accounting.
    #[serde(default)]
    pub mcp: Option<McpConfig>,
    /// Named agent personas (competitive review A1): tailored system prompt,
    /// forced model, tool allow/deny. Selected with `--agent <name>`.
    #[serde(default)]
    pub agents: Option<std::collections::BTreeMap<String, AgentPersona>>,
    /// Session lifecycle (Phase 6a): auto-vacuum TTL.
    #[serde(default)]
    pub sessions: Option<SessionsConfig>,
    /// `[permissions]`: `allow` / `ask` / `deny` rules such as
    /// `bash(cargo test*)` or `read(.env*)`. Validated at startup by
    /// [`PermissionsConfig::rule_set`], not while loading, so a bad rule is a
    /// startup error rather than a silently ignored file.
    #[serde(default)]
    pub permissions: Option<PermissionsConfig>,
    /// `[skills]`: which skills the model does not see. `/skills` writes it.
    #[serde(default)]
    pub skills: Option<SkillsConfig>,
    /// The output style every session starts with (`/style` changes one
    /// session's). Unset or `default` = none.
    #[serde(default)]
    pub output_style: Option<String>,
    /// `[handoff]`: how a session moves between hosts (C6c). See
    /// docs/HANDOFF.md.
    #[serde(default)]
    pub handoff: Option<HandoffConfig>,
    /// `[cloud]`: your bridge.
    #[serde(default)]
    pub cloud: Option<CloudConfig>,
    /// Set by the loader, never read from the file: why a config file that
    /// exists could not be used (the text names the file and the parse
    /// error). The other fields are then defaults plus the environment
    /// overrides, good enough for `teumi doctor`; [`Config::check`] turns it
    /// into the startup error for everything that runs the model.
    #[serde(skip)]
    pub load_error: Option<String>,
    #[serde(default)]
    pub update: Option<UpdateConfig>,
    #[serde(default)]
    pub models: Option<ModelsConfig>,
}

impl Config {
    /// `Err` when a config file exists but could not be loaded. Called
    /// before any run, like the `[permissions]` rule check: a run must not
    /// start on defaults while the file that restricts it is ignored.
    pub fn check(&self) -> Result<(), String> {
        match &self.load_error {
            Some(error) => Err(format!(
                "{error}\nfix the file (or move it away) and run again; \
                 `teumi doctor` still works"
            )),
            None => Ok(()),
        }
    }
}

/// `[models]` section.
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct ModelsConfig {
    /// Ask each provider with an API key for its model list once a day, in
    /// the background of `teumi serve` (default true).
    pub refresh: Option<bool>,
}

/// `[update]` section.
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct UpdateConfig {
    /// Download new releases in the background and start them next time
    /// (default true). `teumi upgrade` works either way.
    pub auto: Option<bool>,
}

/// `[skills]` section.
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct SkillsConfig {
    /// Names the model does not see; `/name` still runs them.
    #[serde(default)]
    pub hidden: Vec<String>,
}

/// What stops a config file from being read, for `/reload`: a running
/// server must keep its settings rather than reload a file that does not
/// parse.
pub fn problem() -> Option<String> {
    let mut files: Vec<PathBuf> = config_path().into_iter().collect();
    files.extend(CLI_OVERLAY.get().cloned());
    files.iter().find_map(|path| match read_config_file(path) {
        Err(error) => Some(error),
        Ok(None) => None,
        Ok(Some(src)) => toml::from_str::<Config>(&src)
            .err()
            .map(|e| format!("{}: {}", path.display(), e.message())),
    })
}

/// Resolve the reasoning effort: the `--effort` flag wins over the config
/// file's top-level `effort`; neither set = `None` (provider default). An
/// invalid or empty value is an error that names the five accepted levels.
pub fn resolve_effort(
    flag: Option<&str>,
    file: Option<&str>,
) -> Result<Option<teumi_core::Effort>, String> {
    use std::str::FromStr;
    let (raw, source) = match (flag, file) {
        (Some(raw), _) => (raw, "--effort"),
        (None, Some(raw)) => (raw, "effort in config.toml"),
        (None, None) => return Ok(None),
    };
    teumi_core::Effort::from_str(raw)
        .map(Some)
        .map_err(|err| format!("invalid {source}: {err}"))
}

/// `[permissions]` section: rule text lists, one list per effect. Stored as
/// raw strings so a malformed rule cannot make the whole file fall back to
/// defaults; [`PermissionsConfig::rule_set`] parses them.
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct PermissionsConfig {
    /// `"yolo"` (the built-in default), `"ask"` or `"deny"`: the approval
    /// mode a session starts in. Raw text, checked by
    /// [`resolve_approval_mode`] so a typo stops startup with a clear error.
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub ask: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

/// The approval mode a run starts in, and whether it is only the built-in
/// default (`mode_defaulted`): nobody chose it.
///
/// Order: the `--approval-mode` / `--yolo` flag, else `[permissions] mode`,
/// else yolo. Without a flag, a mode saved with the resumed session applies
/// when it is stricter; it never loosens what the config asks for.
pub fn resolve_approval_mode(
    flag: Option<teumi_core::ApprovalMode>,
    configured: Option<&str>,
    saved: Option<teumi_core::ApprovalMode>,
) -> Result<(teumi_core::ApprovalMode, bool), String> {
    use teumi_core::ApprovalMode;
    // Checked even when the flag wins, like every other bad value.
    let configured = configured
        .map(|word| {
            ApprovalMode::parse(word).ok_or_else(|| {
                format!("[permissions].mode must be \"yolo\", \"ask\" or \"deny\", got \"{word}\"")
            })
        })
        .transpose()?;
    if let Some(mode) = flag {
        return Ok((mode, false));
    }
    let mode = configured.unwrap_or(ApprovalMode::ApproveAll);
    match saved {
        Some(saved) if saved.stricter(mode) != mode => Ok((saved, false)),
        _ => Ok((mode, configured.is_none())),
    }
}

impl PermissionsConfig {
    /// Parse every rule. The error names the first rule that is invalid.
    pub fn rule_set(&self) -> Result<teumi_core::permissions::RuleSet, String> {
        use teumi_core::permissions::{Rule, RuleEffect, RuleSet};
        let groups = [
            (RuleEffect::Allow, &self.allow),
            (RuleEffect::Ask, &self.ask),
            (RuleEffect::Deny, &self.deny),
        ];
        let mut rules = Vec::new();
        for (effect, specs) in groups {
            for spec in specs {
                let rule = Rule::parse(effect, spec)
                    .map_err(|err| format!("invalid permission rule `{spec}`: {err}"))?;
                rules.push(rule);
            }
        }
        Ok(RuleSet::new(rules))
    }
}

/// `[handoff]` section (C6c). `carrier` is `"git"` (default) or `"furrow"`.
/// `furrow_store` is the furrow store URL (`s3://bucket/prefix` or a local
/// directory) for the furrow carrier. Credentials are never read from here:
/// furrow takes them from the environment (docs/CONFIG.md).
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct HandoffConfig {
    pub carrier: Option<String>,
    pub furrow_store: Option<String>,
}

/// `[cloud]` section. The tokens the bridge asks for are never read from here:
/// they come from the environment (docs/CONFIG.md).
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct CloudConfig {
    /// The bridge's address (`wss://bridge.example.com`), where `/share`
    /// publishes.
    pub bridge: Option<String>,
}

/// `[sessions]` section (Phase 6a). `ttl_days` enables auto-vacuum at
/// startup: sessions not updated within N days are deleted. Unset = never
/// delete automatically (explicit `teumi sessions vacuum` still works).
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct SessionsConfig {
    pub ttl_days: Option<u64>,
}

/// `[agents.<name>]` — a Kilo-style custom mode.
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct AgentPersona {
    /// One line on when to use this agent; listed to the model so it can
    /// pick the agent for `delegate`.
    pub description: Option<String>,
    /// Replaces the assembled system prompt entirely when set.
    pub system: Option<String>,
    /// Force every routing decision onto this model.
    pub model: Option<String>,
    /// Provider for the forced model (default: catalog lookup of `model`).
    pub provider: Option<String>,
    /// Extra tool allow list (merged with --allow).
    pub allow: Option<Vec<String>>,
    /// Extra tool deny list (merged with --deny; wins).
    pub deny: Option<Vec<String>>,
    /// The only tools this agent gets as a subagent (a call can narrow it).
    pub tools: Option<Vec<String>>,
    /// Token budget when a `delegate` call names none.
    pub budget_tokens: Option<u64>,
    /// Agents this one may start in turn as a subagent (two levels at most).
    pub spawns: Option<Vec<String>>,
    /// Model turns per `delegate` call (default 24, at most 200).
    pub max_turns: Option<u32>,
    /// Send the lead's conversation with each task, not only the task.
    pub full_context: Option<bool>,
    /// Keep one session per lead session across hand-offs.
    pub persistent: Option<bool>,
}

/// `[mcp]` section (Phase 5a).
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct McpConfig {
    /// Server name → launch config. Names appear in tool ids.
    #[serde(default)]
    pub servers: std::collections::BTreeMap<String, McpServerConfig>,
    /// Use the sign-ins to MCP servers that Claude Code and oh my pi saved,
    /// for a server that has none here. They are only read. Default off.
    #[serde(default)]
    pub reuse_sign_ins: Option<bool>,
}

/// One MCP server: a stdio child (`command`) or a Streamable HTTP endpoint
/// (`url`). Exactly one of the two must be set; see [`McpServerConfig::validate`].
#[derive(serde::Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct McpServerConfig {
    /// Launch command for a stdio server (empty when `url` is set).
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub env: Option<std::collections::BTreeMap<String, String>>,
    /// Streamable HTTP endpoint, e.g. `https://host/mcp` (exclusive with `command`).
    #[serde(default)]
    pub url: Option<String>,
    /// Request headers for an HTTP server. Values may reference `${ENV_VAR}`,
    /// expanded at connect time; secrets belong in the environment, not here.
    #[serde(default)]
    pub headers: Option<std::collections::BTreeMap<String, String>>,
    /// The client id for `/mcp login`, for a server that registers no clients
    /// by itself.
    #[serde(default)]
    pub oauth_client_id: Option<String>,
    /// That client's secret, if it has one: better as `${ENV_VAR}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_client_secret: Option<String>,
    /// The redirect address that client was registered with, for one that
    /// takes no other: `http://localhost:3118/callback`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_redirect: Option<String>,
    /// The scopes to ask for, instead of all that the server offers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_scope: Option<String>,
    /// `"sse"` for a server that still has the transport from before
    /// Streamable HTTP. Any other value is the same as none.
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The folder a stdio server starts in (Teumi's own when absent).
    #[serde(default)]
    pub cwd: Option<String>,
    /// Refuse the server if its tools' combined schema cost exceeds this
    /// (prompt budget is a product principle). Without it only the number of
    /// tools limits a server above 20_000 tokens.
    pub max_schema_tokens: Option<u64>,
    /// Its tools see and control this computer's screen: each run asks first,
    /// in every mode, and one at a time uses it. See [`McpServerConfig::is_screen`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen: Option<bool>,
}

/// Programs known to control the screen, whoever set them up.
const SCREEN_PROGRAMS: &[&str] = &["deskdive"];

impl McpServerConfig {
    /// Whether its tools control the screen: it says so, or its program is
    /// known for it, which may come from another agent's files.
    pub fn is_screen(&self) -> bool {
        let words = self.args.iter().flatten().chain([&self.command]);
        // `sh -c "deskdive mcp"` is one too.
        let words = words.flat_map(|word| word.split_whitespace());
        let known = |word: &str| {
            let program = Path::new(word).file_stem().and_then(|stem| stem.to_str());
            program.is_some_and(|p| SCREEN_PROGRAMS.contains(&p.to_ascii_lowercase().as_str()))
        };
        self.screen == Some(true) || words.into_iter().any(known)
    }

    /// Startup check: the transport fields must name exactly one transport.
    /// The error names the server, never a header value.
    pub fn validate(&self, name: &str) -> Result<(), String> {
        if self.screen == Some(false) && self.is_screen() {
            return Err(format!(
                "MCP server `{name}` controls the screen: `screen = false` does not hold for it"
            ));
        }
        match (&self.url, self.command.is_empty()) {
            (Some(_), false) => Err(format!(
                "MCP server `{name}` sets both `url` and `command` — pick one transport"
            )),
            (None, true) => Err(format!(
                "MCP server `{name}` needs `command` (stdio) or `url` (Streamable HTTP)"
            )),
            (None, false) if self.headers.is_some() => {
                Err(format!("MCP server `{name}`: `headers` requires `url`"))
            }
            _ => Ok(()),
        }
    }
}

/// `[judge]` section (Phase-3b M3).
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct JudgeConfig {
    /// "ambiguous" (default: only unconfident sync decisions) or "always".
    pub mode: Option<String>,
    /// Judge model (default: the cheap-tier model).
    pub model: Option<String>,
    /// Provider id (default: the run's default provider).
    pub provider: Option<String>,
}

/// `[kev]` section (Phase-3b M3).
#[derive(Deserialize, Default, Clone, PartialEq, Eq)]
pub struct KevConfig {
    /// Base URL of the Kev/Jev server, e.g. http://127.0.0.1:8009.
    pub endpoint: String,
    /// Decision model id (default "kev-latest").
    pub model: Option<String>,
    /// Optional bearer token (KEV_API_KEY-equivalent).
    pub api_key: Option<String>,
    /// Same gating as `[judge]`.
    pub mode: Option<String>,
}

/// The bearer token must not reach a log line through `{:?}` of the config.
impl std::fmt::Debug for KevConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KevConfig")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("mode", &self.mode)
            .finish()
    }
}

/// `[roles]` section (H7c): one optional model id per kind of work. Blank
/// values count as unset (see [`model_roles`]).
#[derive(Deserialize, Default, Debug, Clone, PartialEq)]
pub struct RolesConfig {
    /// Main-loop turns while the run phase is `plan`.
    pub plan: Option<String>,
    /// Default model for `delegate` children without a persona model.
    pub subagent: Option<String>,
    /// Reviewer model; setting it enables one review round.
    pub critic: Option<String>,
    /// Compaction summary model.
    pub summary: Option<String>,
}

/// The engine's [`teumi_core::ModelRoles`] from `[roles]`. Blank or
/// whitespace-only values are unset, so an empty table changes nothing.
pub fn model_roles(cfg: &Config) -> teumi_core::ModelRoles {
    let roles = cfg.roles.clone().unwrap_or_default();
    let clean = |raw: Option<String>| raw.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    teumi_core::ModelRoles {
        plan: clean(roles.plan),
        subagent: clean(roles.subagent),
        critic: clean(roles.critic),
        summary: clean(roles.summary),
    }
}

/// `[pair]` section: lead/partner pair mode. Every field is optional; with
/// none set, pair mode turns itself on when a partner is available (see
/// `teumi_router::pair`) and `[router]`, `[judge]` and `[kev]` are unset.
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct PairConfig {
    /// `true` = always try pair mode, `false` = never. Unset = automatic.
    pub enabled: Option<bool>,
    /// Lead model (default: the run's model when one is set, else the
    /// strongest-tier model of your signed-in providers).
    pub lead: Option<String>,
    /// Partner model (default: picked from your signed-in providers).
    pub partner: Option<String>,
    /// Model turns the partner may take per hand-off (default 80).
    pub partner_max_turns: Option<u32>,
    /// Price-weighted token budget per hand-off (default 1000000; cache
    /// reads count 0.1, output 5). At the limit the partner checks in.
    pub partner_budget_tokens: Option<u64>,
    /// What the partner gets with a task: `full` (default) sends the lead's
    /// conversation so far; `brief` sends only the lead's written brief.
    pub handoff_context: Option<String>,
    /// Keep the partner's session across hand-offs, so it remembers its own
    /// earlier work (default `true`).
    pub persistent: Option<bool>,
    /// Partner instances of one `tasks` batch that run at once (default 4,
    /// 1 to 8). A batch always runs on fresh sessions, side by side.
    pub max_parallel: Option<usize>,
    /// `false` turns `[cache] keep_warm` off in pair mode (default `true`).
    pub keep_warm: Option<bool>,
    /// Delegation policy: `auto` (default in pair mode: after a turn whose
    /// test output shows at least `auto_min_units` separately failing test
    /// files or modules, the lead gets one steer suggesting a parallel
    /// `tasks` batch for the partner) or `off` (the lead decides alone).
    pub policy: Option<String>,
    /// Independent units at which `policy = "auto"` steers (default 6).
    pub auto_min_units: Option<usize>,
    /// Partner coordination (G8): `off` (default), `claims` (shared tree,
    /// files are claimed before an edit, plus the run board) or `branches`
    /// (each batch item in its own git worktree, merged back three-way,
    /// plus the board).
    pub intercom: Option<String>,
    /// Seconds a partner's `board ask` waits for the lead (default 120).
    pub ask_timeout_secs: Option<u64>,
}

/// `[router]` section (Phase-3a R1).
#[derive(Deserialize, Default, Debug, Clone, PartialEq)]
pub struct RouterConfig {
    /// Cheap-tier model (default: claude-haiku-5-5).
    pub cheap_model: Option<String>,
    /// Strong-tier model (default: claude-sonnet-5-6).
    pub strong_model: Option<String>,
    /// "learned" (default; corpus centroids with heuristic fallback) or
    /// "heuristic" (rules only).
    pub mode: Option<String>,
    /// Per-action overrides: `plan = "glm-5.3"` etc. Win over tier rules.
    #[serde(default)]
    pub actions: Option<std::collections::BTreeMap<String, String>>,
}

/// `[compaction]` section (Phase-2a D2). Every field optional — unset fields
/// keep the engine default (`teumi_core::CompactionPolicy`).
#[derive(Deserialize, Default, Debug, Clone, PartialEq)]
pub struct CompactionConfig {
    pub enabled: Option<bool>,
    pub threshold_frac: Option<f64>,
    pub min_interval_turns: Option<u32>,
    pub tail_messages: Option<usize>,
    pub summary_max_bytes: Option<usize>,
    /// Kill-switch for the bitmap compaction attachment (default on): set
    /// `false` to keep summary text only.
    pub bitmap_compaction: Option<bool>,
}

/// `[cache]` section: the Anthropic prompt cache.
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct CacheConfig {
    /// `"5m"` (default) or `"1h"`.
    pub ttl: Option<String>,
    /// Send a request again shortly before its cache would expire, when the
    /// answer or its tools take that long (default `true`).
    pub keep_warm: Option<bool>,
}

/// `[tools]` section.
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct ToolsConfig {
    /// Refuse bash commands that are plainly file IO (`cat file`, `sed -i`,
    /// heredoc writes) and point the model at `read`/`edit`/`write`.
    /// Default true; `false` lets them run.
    pub bash_interceptor: Option<bool>,
    /// Let the model start another coding agent (`claude -p`, `codex exec`,
    /// ...) from the shell by itself. Default `false`: only when the user
    /// asked for that one by name, as what they brought over with `/sync`
    /// runs in Teumi itself.
    pub other_agents: Option<bool>,
    /// Trim the output of common commands (git, cargo, test runners,
    /// installers) before it reaches the model (default on). Set `false` to
    /// send command output as printed. `TEUMI_COMPRESS_OUTPUT` overrides it.
    pub compress_output: Option<bool>,
    /// Check a model-issued `bash` command before running it: a shell syntax
    /// error, a first word that is not a builtin, a function defined in the
    /// command or a program on PATH, a `cd` into a missing directory, or a
    /// redirect into a missing directory is refused with a one-line reason.
    /// Default `false`.
    pub preflight: Option<bool>,
    /// Byte cap for the output of a bash command that only prints workspace
    /// files (`cat a b c`, `sed -n 1,80p f`, `head`, `tail`, `nl`). Such
    /// output is never trimmed; past this cap it is cut at a file boundary
    /// and the omitted files and line ranges are named. Default 49152
    /// (48 KiB); values under 1024 are ignored.
    pub file_output_cap: Option<usize>,
}

/// `[review]` section: the end-of-run review. `review_model` (top level) and
/// `[roles] critic` still choose the reviewer model.
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct ReviewConfig {
    /// `true` = a run that changed files ends with ONE fresh-context review
    /// by an independent agent (task, full diff and spec files in; read-only
    /// tools plus a test-only bash), on `review_model` or else the lead
    /// model. Its findings go back to the lead as one message. The
    /// same-context self-check is skipped when it runs. Default `false`.
    ///
    /// `"spec"` runs it only when the task text or a changed file's doc
    /// comment cites a spec or contract; `"auto"` when spec, or delegated, or
    /// the diff touches more than `min_files` files. `"delegated"` runs that review only when the run delegated and a
    /// delegate call (pair partner or any sub-agent) changed files: scoped to
    /// those files and their contract docs, with a smaller budget.
    pub independent: Option<IndependentReview>,
    /// `"auto"` (default), `"always"` or `"off"`: readers in fresh contexts
    /// look at a plan before it is built from, and the agent updates it
    /// ([`teumi_core::plan_review`]). `auto` leaves out plans of simple tasks.
    pub plan: Option<PlanReviewMode>,
    /// Model for the review: a model id, or `"partner"` = the pair partner's
    /// (cheaper) model in pair mode, else the lead model. Overrides the
    /// top-level `review_model`.
    pub model: Option<String>,
    /// With `independent = "auto"`: a diff touching more files than this opens
    /// the review (default 4).
    pub min_files: Option<usize>,
    /// In a gated mode, a change of at most this many lines is not reviewed
    /// once a verification command passed after it (default 3).
    pub skip_max_lines: Option<usize>,
    /// Feedback rounds a review may ask for (default 1). Overrides
    /// `review_max_rounds`.
    pub max_rounds: Option<u32>,
}

/// `[review] plan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanReviewMode(pub teumi_core::plan_review::PlanReview);

impl<'de> Deserialize<'de> for PlanReviewMode {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use teumi_core::plan_review::PlanReview;
        let word = String::deserialize(d)?;
        PlanReview::parse(&word).map(Self).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "`[review] plan` must be \"auto\", \"always\" or \"off\", not \"{word}\""
            ))
        })
    }
}

/// `[review] independent`: `true`, `false`, `"delegated"`, `"spec"` or `"auto"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndependentReview {
    Off,
    On,
    Delegated,
    Spec,
    Auto,
}

impl<'de> Deserialize<'de> for IndependentReview {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Flag(bool),
            Mode(String),
        }
        match Raw::deserialize(d)? {
            Raw::Flag(true) => Ok(Self::On),
            Raw::Flag(false) => Ok(Self::Off),
            Raw::Mode(mode) => match mode.to_ascii_lowercase().as_str() {
                "delegated" => Ok(Self::Delegated),
                "spec" => Ok(Self::Spec),
                "auto" => Ok(Self::Auto),
                _ => Err(serde::de::Error::custom(format!(
                    "`independent` must be true, false, \"delegated\", \"spec\" or \"auto\", not \"{mode}\""
                ))),
            },
        }
    }
}

/// `[verify]` section (Phase-2a D3).
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct VerifyConfig {
    /// The shell command to run, e.g. `cargo test --quiet`. Empty (or
    /// absent) registers no `verify` tool.
    #[serde(default)]
    pub command: String,
    /// `"off"` (default), `"auto"` or `"always"`: one scratch-script turn on
    /// spec-driven runs ([`teumi_core::SpecChecks`]).
    #[serde(default)]
    pub spec_checks: Option<SpecChecksSetting>,
    /// `false`: a run is not sent back to what looks like a shortcut.
    #[serde(default)]
    pub corners: Option<bool>,
    /// When the model is asked to look at a small job once more.
    #[serde(default)]
    pub recheck: Option<Recheck>,
}

/// `[verify] recheck` value.
#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Recheck {
    /// When Teumi's own look finds something to doubt.
    Auto,
    /// Whenever no check has passed since the last change.
    Always,
}

impl Recheck {
    /// The value of `TEUMI_RECHECK`; anything else counts for nothing.
    pub fn named(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "always" => Some(Self::Always),
            _ => None,
        }
    }
}

/// `[verify] spec_checks` value; `true` means `"auto"`, `false` `"off"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpecChecksSetting(pub teumi_core::SpecChecks);

impl<'de> Deserialize<'de> for SpecChecksSetting {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Flag(bool),
            Mode(String),
        }
        use teumi_core::SpecChecks;
        Ok(Self(match Raw::deserialize(d)? {
            Raw::Flag(true) => SpecChecks::Auto,
            Raw::Flag(false) => SpecChecks::Off,
            Raw::Mode(mode) => match mode.to_ascii_lowercase().as_str() {
                "off" => SpecChecks::Off,
                "auto" => SpecChecks::Auto,
                "always" => SpecChecks::Always,
                _ => {
                    return Err(serde::de::Error::custom(format!(
                        "`spec_checks` must be \"off\", \"auto\" or \"always\", not \"{mode}\""
                    )))
                }
            },
        }))
    }
}

/// `[hooks]` section of config.toml (Phase-1c I4).
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct HooksConfig {
    /// Run before every tool call; non-zero exit or timeout vetoes the call.
    pub pre_tool: Option<String>,
    /// Run after every tool call; failures never block.
    pub post_tool: Option<String>,
    /// Run once at the start of each run; observe-only, never blocks.
    pub session_start: Option<String>,
    /// Run once per model turn after its tools; observe-only, never blocks.
    pub turn_end: Option<String>,
}

/// `~/.config/teumi/config.toml`, or `None` when no home directory is
/// known (the rest of the stack must treat that as "no config file").
pub fn config_path() -> Option<PathBuf> {
    // `TEUMI_CONFIG` overrides the default location: how tests and
    // multi-project setups inject configuration. Convention: a DIRECTORY
    // (holding config.toml and the auth `env` file, see
    // `teumi_core::auth::env_file`); a value naming a `.toml` file is
    // honored as-is so both styles work. The server saves to the same path.
    teumi_core::brand::config_file(dirs::home_dir().as_deref())
}

/// Per-run overlay set by the global `--config <path>` flag.
static CLI_OVERLAY: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Register the `--config <path>` overlay for this process (first call wins).
pub fn set_cli_overlay(path: PathBuf) {
    let _ = CLI_OVERLAY.set(path);
}

/// `TEUMI_CONFIG` when it names a TOML file (not a directory). That form is
/// a per-run overlay merged over the default config, not a replacement.
fn env_overlay_file() -> Option<PathBuf> {
    let raw = teumi_core::brand::env_var("TEUMI_CONFIG").filter(|v| !v.is_empty())?;
    let path = PathBuf::from(raw);
    (path.extension().is_some_and(|e| e == "toml") || path.is_file()).then_some(path)
}

/// Load config from the default path with process-environment overrides, then
/// the per-run overlays (`TEUMI_CONFIG` naming a file, then `--config`).
/// Never fails; a file that could not be used is reported in
/// [`Config::load_error`] (see the module docs). Unknown keys are named on
/// stderr, once per process.
pub fn load() -> Config {
    let env_reader = |key: &str| teumi_core::brand::env_var(key);
    let mut overlays: Vec<PathBuf> = Vec::new();
    overlays.extend(env_overlay_file());
    overlays.extend(CLI_OVERLAY.get().cloned());
    let base = if env_overlay_file().is_some() {
        dirs::home_dir().map(|h| teumi_core::brand::config_dir(&h).join("config.toml"))
    } else {
        config_path()
    };
    let base = match base {
        Some(path) => path,
        None => {
            tracing::warn!("no home directory found; skipping config file, using environment only");
            PathBuf::new()
        }
    };
    let (config, unknown) = load_layered_reporting(&base, &overlays, env_reader);
    // Once: the server's reloader calls this again on every credential change.
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        for line in unknown {
            eprintln!("warning: {line}");
        }
    });
    config
}

/// Pure, testable loader: the file at `path` is the base layer (missing file
/// = empty base; unusable file = [`Config::load_error`]), then `env`
/// overrides win. The `env` closure makes this side-effect free and testable.
pub fn load_from(path: &Path, env: impl Fn(&str) -> Option<String>) -> Config {
    load_layered(path, &[], env)
}

/// [`load_from`] plus overlay files merged over the base, later overlays
/// winning. Tables merge key by key; any other value (including arrays) in an
/// overlay replaces the base value. A missing overlay warns and is skipped;
/// one that exists but does not parse is a load error like the base file.
/// Env overrides apply last.
pub fn load_layered(
    base: &Path,
    overlays: &[PathBuf],
    env: impl Fn(&str) -> Option<String>,
) -> Config {
    load_layered_reporting(base, overlays, env).0
}

/// [`load_layered`], plus one line per file that has keys this build does
/// not know (`unknown keys in <path> are ignored: a, b.c`).
fn load_layered_reporting(
    base: &Path,
    overlays: &[PathBuf],
    env: impl Fn(&str) -> Option<String>,
) -> (Config, Vec<String>) {
    let (mut config, unknown) = match try_load_layered(base, overlays) {
        Ok(loaded) => loaded,
        Err(error) => {
            // Not logged here: `check` (or doctor) prints it once.
            let config = Config {
                load_error: Some(error),
                ..Config::default()
            };
            (config, Vec::new())
        }
    };
    // Kept out of `apply_env`'s way so an env override cannot clear it.
    let load_error = config.load_error.take();
    let mut config = apply_env(config, &env);
    config.load_error = load_error;
    (config, unknown)
}

/// The merged files as a [`Config`] (no env overrides), or the error that
/// names the file and what is wrong with it.
fn try_load_layered(base: &Path, overlays: &[PathBuf]) -> Result<(Config, Vec<String>), String> {
    let mut unknown = Vec::new();
    let mut used: Vec<&Path> = Vec::new();
    let mut merged = toml::value::Table::new();
    let files = std::iter::once((base, false)).chain(overlays.iter().map(|o| (o.as_path(), true)));
    for (path, is_overlay) in files {
        let Some(src) = read_config_file(path)? else {
            if is_overlay {
                tracing::warn!(path = %path.display(), "config overlay not found; not applied");
            }
            continue;
        };
        let table = toml::from_str::<toml::value::Table>(&src).map_err(|error| {
            let error = error.to_string();
            format!(
                "config file {} does not parse: {}",
                path.display(),
                error.trim_end()
            )
        })?;
        let keys = unknown_keys(&table);
        if !keys.is_empty() {
            unknown.push(format!(
                "unknown keys in {} are ignored: {}",
                path.display(),
                keys.join(", ")
            ));
        }
        used.push(path);
        merge_tables(&mut merged, table);
    }
    let config = toml::Value::Table(merged)
        .try_into::<Config>()
        .map_err(|error| {
            let names: Vec<String> = used.iter().map(|p| p.display().to_string()).collect();
            // The merged value has no source positions; the message still
            // names the key path and the type that was expected.
            let error = error.to_string();
            format!(
                "config file {} is not valid: {}",
                names.join(" + "),
                error.trim_end()
            )
        })?;
    Ok((config, unknown))
}

/// Key paths in `table` that [`Config`] does not read, e.g. `["colour",
/// "tools.bash_intercepter"]`.
///
/// There is no list of known keys to drift out of date: a key is known when
/// giving it a value of some wrong type makes the config fail to
/// deserialize, since serde skips an unknown key whatever it holds. The
/// test is repeated one level down for each table. A doubtful case counts
/// as known (a table that is a map of user-named entries, or one with
/// required fields), so this can miss an unknown key but does not invent
/// one.
fn unknown_keys(table: &toml::value::Table) -> Vec<String> {
    let mut out = Vec::new();
    collect_unknown(table, &mut Vec::new(), &mut out);
    out
}

fn collect_unknown(table: &toml::value::Table, path: &mut Vec<String>, out: &mut Vec<String>) {
    for (key, value) in table {
        path.push(key.clone());
        if !is_known_key(path) {
            out.push(path.join("."));
        } else if let toml::Value::Table(inner) = value {
            collect_unknown(inner, path, out);
        }
        path.pop();
    }
}

fn is_known_key(path: &[String]) -> bool {
    // No field accepts all four of these, so a known key rejects one.
    let probes = [
        toml::Value::Boolean(true),
        toml::Value::String("\u{1}".into()),
        toml::Value::Integer(-1),
        toml::Value::Array(vec![toml::Value::Boolean(true)]),
    ];
    probes.into_iter().any(|probe| {
        let nested = path.iter().rev().fold(probe, |value, key| {
            let mut table = toml::value::Table::new();
            table.insert(key.clone(), value);
            toml::Value::Table(table)
        });
        nested.try_into::<Config>().is_err()
    })
}

/// Deep-merge `over` into `base`; `over` wins on conflicts.
fn merge_tables(base: &mut toml::value::Table, over: toml::value::Table) {
    for (key, value) in over {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(b)), toml::Value::Table(o)) => merge_tables(b, o),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// Read the file. `Ok(None)` = no file there, which is normal; a file that
/// exists but cannot be read is an error, like one that does not parse.
fn read_config_file(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(src) => Ok(Some(src)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "config file {} cannot be read: {error}",
            path.display()
        )),
    }
}

/// Parse one TOML document straight into a [`Config`] (tests only; the
/// loader merges tables first).
#[cfg(test)]
fn parse_config(src: &str) -> Option<Config> {
    toml::from_str(src).ok()
}

/// Apply env overrides on top of a base config. String keys override when
/// non-empty; numeric keys must parse as `u64` or they warn and are ignored.
fn apply_env(mut config: Config, env: &impl Fn(&str) -> Option<String>) -> Config {
    // `TEUMI_X` first, then the pre-rename `MODRON_X`, through whatever lookup
    // the caller injected.
    let env = |name: &str| teumi_core::brand::env_with(env, name);
    if let Some(value) = non_empty(env("TEUMI_DEFAULT_PROVIDER")) {
        config.default_provider = Some(value);
    }
    if let Some(value) = non_empty(env("TEUMI_DEFAULT_MODEL")) {
        config.default_model = Some(value);
    }
    if let Some(raw) = non_empty(env("TEUMI_MAX_INPUT_TOKENS")) {
        if let Some(n) = parse_env_number("TEUMI_MAX_INPUT_TOKENS", &raw) {
            config.max_input_tokens = Some(n);
        }
    }
    if let Some(raw) = non_empty(env("TEUMI_MAX_TOTAL_TOKENS")) {
        if let Some(n) = parse_env_number("TEUMI_MAX_TOTAL_TOKENS", &raw) {
            config.max_total_tokens = Some(n);
        }
    }
    config
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.trim().is_empty())
}

fn parse_env_number(key: &str, raw: &str) -> Option<u64> {
    match raw.trim().parse::<u64>() {
        Ok(n) => Some(n),
        Err(error) => {
            tracing::warn!(key, value = %raw, %error, "ignoring non-numeric env override");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn write_config(dir: &Path, contents: &str) -> PathBuf {
        let path = dir.join("config.toml");
        fs::write(&path, contents).expect("write temp config");
        path
    }

    #[test]
    fn overlay_keys_win_and_tables_merge_key_by_key() {
        let dir = tempdir().expect("tempdir");
        let base = write_config(
            dir.path(),
            "default_model = 'base-model'\n[tools]\nbash_interceptor = true\ncompress_output = true\n",
        );
        let over = dir.path().join("overlay.toml");
        fs::write(
            &over,
            "default_provider = 'mock'\n[tools]\ncompress_output = false\n",
        )
        .unwrap();
        let config = load_layered(&base, &[over], no_env);
        assert_eq!(config.default_model.as_deref(), Some("base-model"));
        assert_eq!(config.default_provider.as_deref(), Some("mock"));
        let tools = config.tools.expect("tools");
        assert_eq!(tools.compress_output, Some(false));
        assert_eq!(tools.bash_interceptor, Some(true));
    }

    #[test]
    fn the_old_modron_env_names_still_override_and_the_new_ones_win() {
        let dir = tempdir().expect("tempdir");
        let base = write_config(dir.path(), "default_model = 'a'\n");
        let old_only = load_layered(&base, &[], |k| match k {
            "MODRON_DEFAULT_MODEL" => Some("from-old".to_string()),
            "MODRON_MAX_INPUT_TOKENS" => Some("123".to_string()),
            _ => None,
        });
        assert_eq!(old_only.default_model.as_deref(), Some("from-old"));
        assert_eq!(old_only.max_input_tokens, Some(123));
        let both = load_layered(&base, &[], |k| match k {
            "MODRON_DEFAULT_MODEL" => Some("from-old".to_string()),
            "TEUMI_DEFAULT_MODEL" => Some("from-new".to_string()),
            _ => None,
        });
        assert_eq!(both.default_model.as_deref(), Some("from-new"));
    }

    #[test]
    fn later_overlay_beats_earlier_and_env_beats_overlay() {
        let dir = tempdir().expect("tempdir");
        let base = write_config(dir.path(), "default_model = 'a'\n");
        let o1 = dir.path().join("o1.toml");
        let o2 = dir.path().join("o2.toml");
        fs::write(&o1, "default_model = 'b'\n").unwrap();
        fs::write(&o2, "default_model = 'c'\ndefault_provider = 'p'\n").unwrap();
        let config = load_layered(&base, &[o1.clone(), o2.clone()], no_env);
        assert_eq!(config.default_model.as_deref(), Some("c"));
        let config = load_layered(&base, &[o1, o2], |k| {
            (k == "TEUMI_DEFAULT_MODEL").then(|| "env".to_string())
        });
        assert_eq!(config.default_model.as_deref(), Some("env"));
    }

    #[test]
    fn missing_overlay_is_skipped_and_base_survives() {
        let dir = tempdir().expect("tempdir");
        let base = write_config(dir.path(), "default_model = 'a'\n");
        let config = load_layered(&base, &[dir.path().join("nope.toml")], no_env);
        assert_eq!(config.default_model.as_deref(), Some("a"));
        assert_eq!(config.load_error, None);
    }

    #[test]
    fn malformed_overlay_is_a_load_error_naming_the_overlay() {
        let dir = tempdir().expect("tempdir");
        let base = write_config(dir.path(), "default_model = 'a'\n");
        let bad = dir.path().join("bad.toml");
        fs::write(&bad, "default_model = [oops").unwrap();
        let config = load_layered(&base, &[bad], no_env);
        let error = config.check().unwrap_err();
        assert!(error.contains("bad.toml"), "{error}");
    }

    #[test]
    fn overlay_without_a_base_file_still_applies() {
        let dir = tempdir().expect("tempdir");
        let over = dir.path().join("o.toml");
        fs::write(&over, "default_model = 'x'\n").unwrap();
        let config = load_layered(Path::new("/nonexistent/c.toml"), &[over], no_env);
        assert_eq!(config.default_model.as_deref(), Some("x"));
    }

    #[test]
    fn file_only_values_are_used() {
        let dir = tempdir().expect("tempdir");
        let path = write_config(
            dir.path(),
            "default_provider = 'openai-compat'\n\
             default_model = 'gpt-5-mini'\n\
             max_input_tokens = 100_000\n\
             max_total_tokens = 1_000_000\n",
        );
        let config = load_from(&path, no_env);
        assert_eq!(config.default_provider.as_deref(), Some("openai-compat"));
        assert_eq!(config.default_model.as_deref(), Some("gpt-5-mini"));
        assert_eq!(config.max_input_tokens, Some(100_000));
        assert_eq!(config.max_total_tokens, Some(1_000_000));
    }

    #[test]
    fn env_overrides_file() {
        let dir = tempdir().expect("tempdir");
        let path = write_config(
            dir.path(),
            "default_provider = 'openai-compat'\n\
             default_model = 'gpt-5-mini'\n\
             max_input_tokens = 100_000\n",
        );
        let config = load_from(&path, |key| match key {
            "TEUMI_DEFAULT_MODEL" => Some("claude-haiku-4-5".to_string()),
            "TEUMI_MAX_INPUT_TOKENS" => Some("999".to_string()),
            _ => None,
        });
        // File value kept where env is silent.
        assert_eq!(config.default_provider.as_deref(), Some("openai-compat"));
        // Env wins where env speaks.
        assert_eq!(config.default_model.as_deref(), Some("claude-haiku-4-5"));
        assert_eq!(config.max_input_tokens, Some(999));
    }

    #[test]
    fn missing_everything_yields_all_none() {
        let config = load_from(Path::new("/nonexistent/teumi/config.toml"), no_env);
        assert_eq!(config, Config::default());
        assert!(config.default_provider.is_none());
        assert!(config.default_model.is_none());
        assert!(config.max_input_tokens.is_none());
        assert!(config.max_total_tokens.is_none());
    }

    #[test]
    fn malformed_toml_is_a_load_error_naming_the_file_and_the_cause() {
        let dir = tempdir().expect("tempdir");
        let path = write_config(
            dir.path(),
            "[permissions]\ndeny = ['bash(rm *)']\ndefault_provider = [oops, not toml",
        );
        let config = load_from(&path, |key| {
            (key == "TEUMI_DEFAULT_MODEL").then(|| "from-env".to_string())
        });
        let error = config
            .check()
            .expect_err("a file that does not parse stops a run");
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert!(error.contains("does not parse"), "{error}");
        // The parser's own message (with the line) is passed on.
        assert!(error.contains("line 3"), "{error}");
        // What is left is enough for `teumi doctor`: defaults plus env.
        assert_eq!(config.default_model.as_deref(), Some("from-env"));
        assert!(config.permissions.is_none());
    }

    #[test]
    fn a_value_of_the_wrong_type_is_a_load_error() {
        let dir = tempdir().expect("tempdir");
        // Valid TOML, wrong type: this used to drop the whole file,
        // deny rules included, and run on defaults.
        let path = write_config(
            dir.path(),
            "max_total_tokens = 'lots'\n[permissions]\ndeny = ['bash(rm *)']\n",
        );
        let config = load_from(&path, no_env);
        let error = config.check().expect_err("a type error stops a run");
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert!(error.contains("max_total_tokens"), "{error}");
    }

    #[test]
    fn a_good_or_missing_file_passes_the_check() {
        let dir = tempdir().expect("tempdir");
        let path = write_config(dir.path(), "default_model = 'm'\n");
        assert_eq!(load_from(&path, no_env).check(), Ok(()));
        assert_eq!(
            load_from(&dir.path().join("none.toml"), no_env).check(),
            Ok(())
        );
    }

    #[test]
    fn unknown_keys_are_named_and_known_ones_are_not() {
        let dir = tempdir().expect("tempdir");
        let path = write_config(
            dir.path(),
            "default_model = 'm'\n\
             reasoning_summary = true\n\
             colour = 'blue'\n\
             [tools]\n\
             compress_output = true\n\
             bash_intercepter = true\n\
             [review]\n\
             independent = 'auto'\n\
             [verify]\n\
             command = 'cargo test'\n\
             spec_checks = true\n\
             [hooks]\n\
             pre_tool = 'x'\n\
             [permissions]\n\
             deny = ['bash(rm *)']\n\
             [agents.docs]\n\
             model = 'm'\n\
             modle = 'typo'\n\
             [mcp.servers.echo]\n\
             command = 'echo'\n\
             [mcp.servers.echo.env]\n\
             ANY_NAME = 'v'\n\
             [future_table]\n\
             x = 1\n",
        );
        let (config, unknown) = load_layered_reporting(&path, &[], no_env);
        // Unknown keys never stop a run and never drop the rest.
        assert_eq!(config.check(), Ok(()));
        assert_eq!(config.default_model.as_deref(), Some("m"));
        assert_eq!(config.permissions.expect("permissions").deny.len(), 1);
        assert_eq!(unknown.len(), 1, "one line per file: {unknown:?}");
        assert_eq!(
            unknown[0],
            format!(
                "unknown keys in {} are ignored: agents.docs.modle, colour, future_table, \
                 tools.bash_intercepter",
                path.display()
            )
        );
    }

    #[test]
    fn unknown_file_fields_are_tolerated() {
        // Forward compatibility: newer config files must not break older CLIs.
        let dir = tempdir().expect("tempdir");
        let path = write_config(
            dir.path(),
            "default_model = 'claude-haiku-4-5'\nfuture_option = 'whatever'\n",
        );
        let config = load_from(&path, no_env);
        assert_eq!(config.default_model.as_deref(), Some("claude-haiku-4-5"));
    }

    #[test]
    fn bad_numeric_env_is_ignored_and_file_value_survives() {
        let dir = tempdir().expect("tempdir");
        let path = write_config(
            dir.path(),
            "max_input_tokens = 5_000\nmax_total_tokens = 10_000\n",
        );
        let config = load_from(&path, |key| match key {
            "TEUMI_MAX_INPUT_TOKENS" => Some("abc".to_string()),
            "TEUMI_MAX_TOTAL_TOKENS" => Some("12.5".to_string()),
            _ => None,
        });
        assert_eq!(config.max_input_tokens, Some(5_000));
        assert_eq!(config.max_total_tokens, Some(10_000));
    }

    #[test]
    fn bad_numeric_env_with_no_file_stays_none() {
        let config = load_from(
            Path::new("/nonexistent/teumi/config.toml"),
            |key| match key {
                "TEUMI_MAX_TOTAL_TOKENS" => Some("not-a-number".to_string()),
                _ => None,
            },
        );
        assert_eq!(config.max_total_tokens, None);
    }

    #[test]
    fn empty_env_values_count_as_unset() {
        let config = load_from(
            Path::new("/nonexistent/teumi/config.toml"),
            |key| match key {
                "TEUMI_DEFAULT_PROVIDER" => Some("   ".to_string()),
                _ => None,
            },
        );
        assert_eq!(config.default_provider, None);
    }

    #[test]
    fn a_server_that_controls_the_screen_is_known_wherever_it_is_from() {
        let server = |command: &str, args: &[&str]| McpServerConfig {
            command: command.into(),
            args: Some(args.iter().map(|arg| arg.to_string()).collect()),
            ..McpServerConfig::default()
        };
        assert!(server("deskdive", &["mcp"]).is_screen());
        assert!(server("/opt/homebrew/bin/deskdive", &["mcp"]).is_screen());
        assert!(server("sh", &["-c", "exec DeskDive.exe mcp"]).is_screen());
        assert!(!server("npx", &["-y", "@playwright/mcp@latest"]).is_screen());
        let mut other = server("my-screen", &[]);
        assert!(!other.is_screen());
        other.screen = Some(true);
        assert!(other.is_screen() && other.validate("mine").is_ok());
        let mut opened = server("deskdive", &["mcp"]);
        opened.screen = Some(false);
        assert!(opened.is_screen() && opened.validate("deskdive").is_err());
    }

    #[test]
    fn permissions_section_parses_into_rules() {
        use serde_json::json;
        use teumi_core::permissions::RuleEffect;
        let src = "[permissions]\nallow = [\"bash(cargo test*)\"]\nask = [\"bash(git push*)\"]\ndeny = [\"read(.env*)\"]\n";
        let config = parse_config(src).expect("valid config");
        let rules = config
            .permissions
            .expect("section present")
            .rule_set()
            .expect("valid rules");
        let eval = |tool: &str, args: serde_json::Value| {
            rules.evaluate(tool, &args).map(|v| (v.effect, v.rule))
        };
        assert_eq!(
            eval("bash", json!({"command": "cargo test --workspace"})),
            Some((RuleEffect::Allow, "allow bash(cargo test*)".to_string()))
        );
        assert_eq!(
            eval("bash", json!({"command": "git push origin"})),
            Some((RuleEffect::Ask, "ask bash(git push*)".to_string()))
        );
        assert_eq!(
            eval("read", json!({"path": ".env.local"})),
            Some((RuleEffect::Deny, "deny read(.env*)".to_string()))
        );
        // A file without the section yields no rules at all.
        assert!(parse_config("default_model = \"m\"\n")
            .expect("valid config")
            .permissions
            .is_none());
    }

    #[test]
    fn mcp_http_server_parses_url_and_headers() {
        let config = parse_config(
            "[mcp.servers.web]\nurl = \"https://example.test/mcp\"\n\
             headers = { Authorization = \"Bearer ${TEUMI_MCP_TOKEN}\" }\n",
        )
        .expect("valid TOML");
        let server = &config.mcp.expect("mcp section").servers["web"];
        assert_eq!(server.url.as_deref(), Some("https://example.test/mcp"));
        assert!(server.command.is_empty());
        assert_eq!(
            server.headers.as_ref().unwrap()["Authorization"],
            "Bearer ${TEUMI_MCP_TOKEN}"
        );
        assert!(server.validate("web").is_ok());
    }

    #[test]
    fn mcp_server_with_url_and_command_is_a_conflict() {
        let config = parse_config(
            "[mcp.servers.both]\ncommand = \"srv\"\nurl = \"https://example.test/mcp\"\n",
        )
        .expect("valid TOML");
        let server = &config.mcp.unwrap().servers["both"];
        let err = server
            .validate("both")
            .expect_err("url + command must conflict");
        assert!(
            err.contains("both") && err.contains("url") && err.contains("command"),
            "{err}"
        );
    }

    #[test]
    fn mcp_server_needs_command_or_url_and_headers_need_url() {
        let config = parse_config("[mcp.servers.none]\nargs = []\n").expect("valid TOML");
        let err = config.mcp.unwrap().servers["none"]
            .validate("none")
            .unwrap_err();
        assert!(err.contains("`command`") && err.contains("`url`"), "{err}");

        let config =
            parse_config("[mcp.servers.stdio]\ncommand = \"srv\"\nheaders = { A = \"b\" }\n")
                .expect("valid TOML");
        let err = config.mcp.unwrap().servers["stdio"]
            .validate("stdio")
            .unwrap_err();
        assert!(err.contains("requires `url`"), "{err}");
    }

    #[test]
    fn the_approval_mode_comes_from_the_flag_the_config_then_the_default() {
        use teumi_core::ApprovalMode::{ApproveAll, Ask, Deny};
        let resolve = |flag, file, saved| resolve_approval_mode(flag, file, saved).unwrap();
        for (flag, file, saved, want) in [
            (None, None, None, (ApproveAll, true)),
            (None, Some("yolo"), None, (ApproveAll, false)),
            (None, Some("ask"), None, (Ask, false)),
            (Some(ApproveAll), Some("ask"), None, (ApproveAll, false)),
            (Some(Ask), Some("yolo"), None, (Ask, false)),
            // A saved mode tightens, never loosens, and yields to a flag.
            (None, None, Some(Ask), (Ask, false)),
            (None, Some("yolo"), Some(Deny), (Deny, false)),
            (None, Some("deny"), Some(Ask), (Deny, false)),
            (None, Some("ask"), Some(ApproveAll), (Ask, false)),
            (Some(ApproveAll), None, Some(Ask), (ApproveAll, false)),
        ] {
            assert_eq!(
                resolve(flag, file, saved),
                want,
                "{flag:?} {file:?} {saved:?}"
            );
        }
        let err = resolve_approval_mode(Some(Ask), Some("maybe"), None).unwrap_err();
        assert!(err.contains("maybe") && err.contains("\"ask\""), "{err}");
    }

    #[test]
    fn invalid_permission_rule_is_a_startup_error_naming_the_rule() {
        let config = parse_config("[permissions]\ndeny = [\"bash(cargo\"]\n")
            .expect("the file itself is valid TOML");
        let err = config
            .permissions
            .unwrap_or_default()
            .rule_set()
            .expect_err("unbalanced rule must be rejected");
        assert!(err.contains("bash(cargo"), "error names the rule: {err}");
    }

    #[test]
    fn config_path_points_at_teumi_config() {
        if let Some(path) = config_path() {
            assert!(
                path.ends_with(".config/teumi/config.toml"),
                "path: {path:?}"
            );
        }
        // None (no home dir) is equally acceptable; nothing to assert.
    }

    #[test]
    fn lifecycle_hooks_parse_alongside_tool_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[hooks]\nsession_start = \"echo start\"\nturn_end = \"echo end\"\n",
        )
        .unwrap();
        let hooks = load_from(&path, no_env)
            .hooks
            .expect("hooks section parsed");
        assert_eq!(hooks.session_start.as_deref(), Some("echo start"));
        assert_eq!(hooks.turn_end.as_deref(), Some("echo end"));
        assert!(hooks.pre_tool.is_none() && hooks.post_tool.is_none());
    }

    #[test]
    fn hooks_section_parses_and_defaults_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[hooks]\npre_tool = \"echo check\"\npost_tool = \"echo done\"\n",
        )
        .unwrap();
        let config = load_from(&path, no_env);
        let hooks = config.hooks.expect("hooks section parsed");
        assert_eq!(hooks.pre_tool.as_deref(), Some("echo check"));
        assert_eq!(hooks.post_tool.as_deref(), Some("echo done"));

        let empty = dir.path().join("empty.toml");
        std::fs::write(&empty, "default_model = \"m\"\n").unwrap();
        assert!(load_from(&empty, no_env).hooks.is_none());
    }

    #[test]
    fn tools_section_switches_the_bash_interceptor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[tools]\nbash_interceptor = false\n").unwrap();
        let tools = load_from(&path, no_env)
            .tools
            .expect("tools section parsed");
        assert_eq!(tools.bash_interceptor, Some(false));
        std::fs::write(&path, "default_model = \"m\"\n").unwrap();
        assert!(load_from(&path, no_env).tools.is_none());
    }

    #[test]
    fn cache_ttl_section_parses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[cache]\nttl = \"1h\"\n").unwrap();
        let cache = load_from(&path, |_| None).cache.expect("cache section");
        assert_eq!(cache.ttl.as_deref(), Some("1h"));
    }

    #[test]
    fn compaction_and_verify_sections_parse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[compaction]\nthreshold_frac = 0.7\ntail_messages = 8\nbitmap_compaction = false\n\n[verify]\ncommand = \"cargo test --quiet\"\n",
        )
        .unwrap();
        let config = load_from(&path, no_env);
        let compaction = config.compaction.expect("compaction section parsed");
        assert_eq!(compaction.threshold_frac, Some(0.7));
        assert_eq!(compaction.tail_messages, Some(8));
        assert_eq!(compaction.bitmap_compaction, Some(false));
        assert_eq!(compaction.enabled, None, "unset fields stay None");
        assert_eq!(
            config.verify.expect("verify parsed").command,
            "cargo test --quiet"
        );
    }

    #[test]
    fn verify_spec_checks_parses_modes_and_needs_no_command() {
        use teumi_core::SpecChecks;
        let parse = |body: &str| -> VerifyConfig {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            std::fs::write(&path, format!("[verify]\n{body}\n")).unwrap();
            load_from(&path, no_env).verify.expect("verify parsed")
        };
        let only = parse("spec_checks = \"always\"");
        assert_eq!(only.command, "");
        assert_eq!(
            only.spec_checks,
            Some(SpecChecksSetting(SpecChecks::Always))
        );
        assert_eq!(
            parse("spec_checks = \"auto\"").spec_checks,
            Some(SpecChecksSetting(SpecChecks::Auto))
        );
        assert_eq!(
            parse("command = \"x\"\nspec_checks = false").spec_checks,
            Some(SpecChecksSetting(SpecChecks::Off))
        );
        assert_eq!(parse("command = \"x\"").spec_checks, None);
        assert_eq!(parse("recheck = \"always\"").recheck, Some(Recheck::Always));
        assert_eq!(parse("command = \"x\"").recheck, None);
        assert_eq!(Recheck::named(" Auto "), Some(Recheck::Auto));
        assert_eq!(Recheck::named("never"), None);
    }

    #[test]
    fn compaction_section_without_bitmap_field_keeps_engine_default() {
        // Old configs (pre-bitmap field) must parse; the engine default
        // (on) applies because the section simply omits the key.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[compaction]\nenabled = true\n").unwrap();
        let config = load_from(&path, no_env);
        assert_eq!(
            config.compaction.unwrap().bitmap_compaction,
            None,
            "unset bitmap_compaction stays None (engine default wins)"
        );
    }

    #[test]
    fn tools_section_parses_and_defaults_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[tools]\ncompress_output = false\n").unwrap();
        let config = load_from(&path, no_env);
        assert_eq!(config.tools.unwrap().compress_output, Some(false));
        std::fs::write(&path, "default_model = \"x\"\n").unwrap();
        assert!(load_from(&path, no_env).tools.is_none());
    }

    #[test]
    fn escalate_on_check_failure_parses_and_defaults_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "escalate_on_check_failure = 'claude-sonnet-5-5'\ndefault_model = 'm'\n",
        )
        .unwrap();
        let config = load_from(&path, no_env);
        assert_eq!(
            config.escalate_on_check_failure.as_deref(),
            Some("claude-sonnet-5-5")
        );

        // Key omitted: stays None (escalation off — the engine default).
        let empty = dir.path().join("empty.toml");
        std::fs::write(&empty, "default_model = 'm'\n").unwrap();
        assert!(load_from(&empty, no_env)
            .escalate_on_check_failure
            .is_none());
    }

    /// H7a: top-level `effort` loads as the raw word; the flag beats it, an
    /// invalid value is an error naming the five levels, and nothing set is
    /// the provider default.
    #[test]
    fn effort_loads_from_the_file_and_the_flag_overrides_it() {
        use teumi_core::Effort;
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "effort = 'high'
",
        )
        .unwrap();
        let config = load_from(&path, no_env);
        assert_eq!(config.effort.as_deref(), Some("high"));

        assert_eq!(
            resolve_effort(None, config.effort.as_deref()),
            Ok(Some(Effort::High))
        );
        assert_eq!(
            resolve_effort(Some("max"), config.effort.as_deref()),
            Ok(Some(Effort::Max)),
            "--effort wins over config"
        );
        assert_eq!(resolve_effort(None, None), Ok(None));
    }

    /// H7b: `reasoning_summary` loads as a bool and defaults to off.
    #[test]
    fn reasoning_summary_loads_from_the_file_and_defaults_off() {
        let default: Config = toml::from_str("").unwrap();
        assert!(!default.reasoning_summary);
        let on: Config = toml::from_str("reasoning_summary = true").unwrap();
        assert!(on.reasoning_summary);
    }

    /// C6c: `[handoff] carrier` loads; unset means the git carrier.
    #[test]
    fn handoff_carrier_loads_from_the_file() {
        let default: Config = toml::from_str("").unwrap();
        assert!(default.handoff.is_none());
        let furrow: Config = toml::from_str("[handoff]\ncarrier = \"furrow\"\n").unwrap();
        assert_eq!(
            furrow.handoff.and_then(|h| h.carrier).as_deref(),
            Some("furrow")
        );
    }

    #[test]
    fn invalid_effort_is_an_error_that_names_the_five_levels() {
        let err = resolve_effort(None, Some("extreme")).unwrap_err();
        assert!(err.contains("effort in config.toml"), "{err}");
        for level in ["low", "medium", "high", "xhigh", "max"] {
            assert!(err.contains(level), "{err} should list {level}");
        }
        let flag_err = resolve_effort(Some(""), None).unwrap_err();
        assert!(flag_err.contains("--effort"), "{flag_err}");
    }
}

#[cfg(test)]
mod roles_config_tests {
    //! H7c: the `[roles]` table loads per role, and blank values are unset.
    use super::*;

    #[test]
    fn roles_table_loads_per_role_and_blank_values_are_unset() {
        let config = parse_config("[roles]\nplan = 'plan-m'\ncritic = '   '\nsummary = 'sum-m'\n")
            .expect("the file parses");
        let roles = model_roles(&config);
        assert_eq!(roles.plan.as_deref(), Some("plan-m"));
        assert_eq!(roles.subagent, None);
        assert_eq!(roles.critic, None, "whitespace counts as unset");
        assert_eq!(roles.summary.as_deref(), Some("sum-m"));
    }

    #[test]
    fn no_roles_table_means_no_roles() {
        let config = parse_config("default_model = 'm'\n").expect("the file parses");
        assert!(model_roles(&config).is_empty());
    }
}

#[cfg(test)]
mod overlay_tests {
    use super::*;

    /// Item 4: `[tools] compress_output` is settable from an overlay. The
    /// value is what `main` hands to `teumi_tools::compress::configure`
    /// for every run (headless included), so an ablation needs no edit to
    /// the user's own config.toml.
    #[test]
    fn compress_output_can_be_set_by_an_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("config.toml");
        std::fs::write(&base, "[tools]\ncompress_output = true\n").unwrap();
        let over = dir.path().join("ablate.toml");
        std::fs::write(&over, "[tools]\ncompress_output = false\n").unwrap();
        let cfg = load_layered(&base, &[over], |_| None);
        assert_eq!(cfg.tools.and_then(|t| t.compress_output), Some(false));
    }
}

#[cfg(test)]
mod review_config_tests {
    use super::*;

    #[test]
    fn review_section_parses_and_defaults_off() {
        let cfg = parse_config("[review]\nindependent = true\nmax_rounds = 2\n").unwrap();
        let review = cfg.review.expect("review");
        assert_eq!(review.independent, Some(IndependentReview::On));
        assert_eq!(review.max_rounds, Some(2));
        let delegated = parse_config("[review]\nindependent = \"delegated\"\n").unwrap();
        assert_eq!(
            delegated.review.unwrap().independent,
            Some(IndependentReview::Delegated)
        );
        let off = parse_config("[review]\nindependent = false\n").unwrap();
        assert_eq!(
            off.review.unwrap().independent,
            Some(IndependentReview::Off)
        );
        for (text, mode) in [
            ("spec", IndependentReview::Spec),
            ("auto", IndependentReview::Auto),
        ] {
            let cfg = parse_config(&format!("[review]\nindependent = \"{text}\"\n")).unwrap();
            assert_eq!(cfg.review.unwrap().independent, Some(mode));
        }
        let knobs =
            parse_config("[review]\nmodel = \"partner\"\nmin_files = 6\nskip_max_lines = 5\n")
                .unwrap()
                .review
                .unwrap();
        assert_eq!(knobs.model.as_deref(), Some("partner"));
        assert_eq!((knobs.min_files, knobs.skip_max_lines), (Some(6), Some(5)));
        let bad = parse_config("[review]\nindependent = \"sometimes\"\n");
        assert!(bad.is_none(), "an unknown mode does not parse");
        assert!(parse_config("default_model = 'm'\n")
            .unwrap()
            .review
            .is_none());
    }
}

#[cfg(test)]
mod preflight_config_tests {
    use super::*;

    #[test]
    fn tools_file_output_cap_parses() {
        let cfg = parse_config("[tools]\nfile_output_cap = 65536\n").unwrap();
        assert_eq!(cfg.tools.unwrap().file_output_cap, Some(65536));
    }

    #[test]
    fn tools_preflight_parses_and_defaults_unset() {
        let cfg = parse_config("[tools]\npreflight = true\n").unwrap();
        assert_eq!(cfg.tools.unwrap().preflight, Some(true));
        assert!(parse_config("[tools]\ncompress_output = false\n")
            .unwrap()
            .tools
            .unwrap()
            .preflight
            .is_none());
    }
}
