//! Subscription auth (Phase 5d X3, EXPERIMENTAL): Anthropic OAuth for
//! Claude-subscription holders, so `--provider anthropic` can run on a
//! Pro/Max plan instead of API keys.
//!
//! Flow (PKCE, RFC 7636): `teumi auth login claude` prints the authorize
//! URL and opens a localhost callback listener; the code exchanges at
//! api.anthropic.com and refreshes at platform.claude.com (Claude Code /
//! omp wire). Tokens persist 0600 under `~/.teumi/auth/`.
//!
//! Live Pro/Max verification still needs a subscription account. ToS-gray:
//! third-party use of subscription auth is not something Anthropic
//! guarantees; API keys remain the first-class path (PLAN §3.6).

use crate::AuthAction;
use anyhow::anyhow;
use teumi_core::accounts;

// OAuth (PKCE, localhost callback, token storage) lives in
// `teumi_core::auth::oauth` — shared with the TUI's interactive flow.

// ── Commands ──────────────────────────────────────────────────────────────

/// `teumi auth` family: token/OAuth management for every provider.
pub(super) async fn run_auth(action: AuthAction, provider: Option<&str>) -> anyhow::Result<()> {
    match action {
        AuthAction::Login { backup } => match login_route(provider)? {
            LoginRoute::Claude if backup => Err(anyhow!(
                "Teumi keeps one Claude sign-in; `--backup` is for `--provider chatgpt`"
            )),
            LoginRoute::Claude => claude_login().await,
            LoginRoute::ChatGpt => chatgpt_sign_in(backup).await,
        },
        AuthAction::Add => add_provider_wizard().await,
        AuthAction::Set {
            provider_id,
            key,
            backup,
        } => {
            let key = read_key_arg(key)?;
            match backup {
                true => add_key(&provider_id, &key),
                false => set_key(&provider_id, &key),
            }
        }
        AuthAction::First {
            provider_id,
            number,
        } => make_first(&provider_id, number),
        AuthAction::Status => {
            print_status()?;
            Ok(())
        }
        AuthAction::Logout { provider_id, which } => match (provider_id, which) {
            (Some(provider), which) => logout_of(&provider, which.as_deref()),
            (None, _) => logout(None),
        },
    }
}

/// The sign-in `teumi auth login` runs. The global `--provider` flag picks
/// it; omitted keeps the Claude subscription login it has always run.
#[derive(Debug, PartialEq, Eq)]
enum LoginRoute {
    Claude,
    ChatGpt,
}

fn login_route(provider: Option<&str>) -> anyhow::Result<LoginRoute> {
    match provider {
        None | Some("anthropic") => Ok(LoginRoute::Claude),
        Some("chatgpt") => Ok(LoginRoute::ChatGpt),
        Some(other) => Err(anyhow!(
            "`auth login` signs in to anthropic or chatgpt, not `{other}` \
             (API keys: `teumi auth set {other}`)"
        )),
    }
}

/// The `auth status` cell for the ChatGPT sign-in: masked token only.
fn chatgpt_status(
    stored: anyhow::Result<Option<teumi_core::auth::oauth::chatgpt::ChatGptAuth>>,
) -> String {
    match stored {
        Ok(Some(auth)) => format!("{} (OAuth)", teumi_core::auth::mask_key(&auth.access_token)),
        Ok(None) => "— (run `teumi auth login --provider chatgpt`)".to_string(),
        Err(e) => format!("unreadable ({e}) — run `teumi auth login --provider chatgpt`"),
    }
}

/// The ChatGPT sign-in that goes first; with none that can be read, what is
/// wrong with the one in the usual place.
fn first_sign_in() -> anyhow::Result<Option<teumi_core::auth::oauth::chatgpt::ChatGptAuth>> {
    match accounts::Store::open()?.sign_ins().into_iter().next() {
        Some(first) => Ok(Some(first.auth)),
        None => teumi_core::auth::oauth::chatgpt::load(),
    }
}

/// Resolve the `auth set` key argument: an explicit value wins; omitted or
/// `-` reads one line from stdin — piped secrets never touch shell history
/// or `ps` output.
fn read_key_arg(key: Option<String>) -> anyhow::Result<String> {
    match key {
        Some(k) if k != "-" => Ok(k),
        _ => {
            // On a terminal the key is typed with echo off; piped stdin
            // stays a plain line read.
            let key = crate::secret::read_secret("  key (input hidden): ")?;
            if key.is_empty() {
                anyhow::bail!("no key provided — pass it on stdin or as the argument");
            }
            Ok(key)
        }
    }
}

/// Interactive: pick a provider (or Claude OAuth), paste a token. The
/// first-run onboarding screen reuses the same registry.
async fn add_provider_wizard() -> anyhow::Result<()> {
    use std::io::Write;
    let options = crate::onboarding::provider_options();
    let mut stdout = std::io::stdout();
    writeln!(stdout)?;
    writeln!(stdout, "  add a provider")?;
    writeln!(stdout)?;
    for opt in &options {
        writeln!(stdout, "   {:>2} {:<18} {}", opt.number, opt.name, opt.note)?;
    }
    writeln!(
        stdout,
        "   g  ChatGPT (OpenAI)      sign in with your ChatGPT plan"
    )?;
    writeln!(stdout, "   o  Claude subscription   OAuth in the browser")?;
    writeln!(
        stdout,
        "   z  Z.ai (GLM Plan)      sign in — mints an API key"
    )?;
    writeln!(stdout)?;
    write!(stdout, "  choice: ")?;
    stdout.flush()?;

    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let choice = line.trim();
    if choice.eq_ignore_ascii_case("o") {
        return claude_login().await;
    }
    if choice.eq_ignore_ascii_case("g") {
        return chatgpt_login().await;
    }
    if choice.eq_ignore_ascii_case("z") {
        return zai_login().await;
    }
    let num: u8 = choice
        .parse()
        .map_err(|_| anyhow!("invalid choice: {choice}"))?;
    let opt = options
        .iter()
        .find(|o| o.number == num)
        .ok_or_else(|| anyhow!("no provider {num}"))?;

    writeln!(stdout)?;
    writeln!(stdout, "  get a key at: {}", opt.key_url)?;
    // Hidden on a terminal (the prompt goes to stderr with the echo off).
    let key = crate::secret::read_secret(&format!("  paste {} (input hidden): ", opt.env_var))?;
    if key.is_empty() {
        anyhow::bail!("no key provided");
    }
    set_key(opt.provider_id, &key)
}

/// Web search keys for the `web_search` tool, accepted by `auth set` next to
/// the providers. They are not providers: no chat model, no wizard entry.
/// Returns (display name, env var) for a search id.
fn search_key_env(id: &str) -> Option<(&'static str, &'static str)> {
    match id {
        "brave" => Some(("Brave Search", "BRAVE_API_KEY")),
        "tavily" => Some(("Tavily", "TAVILY_API_KEY")),
        "exa" => Some(("Exa", "EXA_API_KEY")),
        _ => None,
    }
}

/// Non-interactive: `teumi auth set <provider> <key>`.
fn set_key(provider: &str, key: &str) -> anyhow::Result<()> {
    if key.trim().is_empty() {
        anyhow::bail!("empty key");
    }
    if let Some((name, env_var)) = search_key_env(provider) {
        let path = crate::onboarding::env_file()?;
        teumi_core::auth::set_key_in_env_file(&path, env_var, key)?;
        std::env::set_var(env_var, key);
        println!(
            "✓ saved {} - {name} key stored in {} (0600); web_search uses it when no earlier key is set",
            crate::secret::mask(key),
            path.display()
        );
        return Ok(());
    }
    let opt = crate::onboarding::option_for_provider(provider).ok_or_else(|| {
        anyhow!("unknown provider `{provider}` — run `teumi auth add` to pick one")
    })?;
    let path = crate::onboarding::env_file()?;
    teumi_core::auth::set_key_in_env_file(&path, opt.env_var, key)?;
    // The current process picks it up too (matches onboarding behavior).
    std::env::set_var(opt.env_var, key);
    accounts::forget_key(opt.env_var, key);
    println!(
        "✓ saved {} - {} key stored in {} (0600) — provider `{}` is ready",
        crate::secret::mask(key),
        opt.name,
        path.display(),
        opt.provider_id
    );
    Ok(())
}

/// A provider that has keys, by its id.
fn with_keys(provider: &str) -> anyhow::Result<teumi_core::auth::ProviderInfo> {
    crate::onboarding::option_for_provider(provider).ok_or_else(|| {
        anyhow!("unknown provider `{provider}`: `teumi auth status` shows the ones there are")
    })
}

/// `auth set <provider> --backup`: a key after the ones that are there.
fn add_key(provider: &str, key: &str) -> anyhow::Result<()> {
    if search_key_env(provider).is_some() {
        anyhow::bail!("`{provider}` is for web search, which has one key");
    }
    let opt = with_keys(provider)?;
    let path = crate::onboarding::env_file()?;
    let saved = accounts::add_key(&path, opt.env_var, key.trim())?;
    let what = if saved.renewed {
        "is there already"
    } else {
        "saved"
    };
    println!(
        "\u{2713} {} key {} {what} ({}), {} in all",
        opt.name,
        saved.number,
        crate::secret::mask(key),
        saved.total
    );
    Ok(())
}

/// `auth first <provider> <number>`.
fn make_first(provider: &str, number: usize) -> anyhow::Result<()> {
    if provider == accounts::CHATGPT {
        let chosen = accounts::Store::open()?.make_first(number)?;
        println!("\u{2713} {} goes first", chosen.label);
        return Ok(());
    }
    let opt = with_keys(provider)?;
    let path = crate::onboarding::env_file()?;
    accounts::make_key_first(&path, opt.env_var, number, opt.name)?;
    println!("\u{2713} {} key {number} goes first", opt.name);
    Ok(())
}

/// `auth logout <provider> [number | all]`. With several, which one is the
/// user's to say.
fn logout_of(provider: &str, which: Option<&str>) -> anyhow::Result<()> {
    let rows = match provider {
        accounts::CHATGPT => accounts::rows(provider),
        other => accounts::rows(with_keys(other)?.provider_id),
    };
    let number = match which {
        Some("all") => None,
        Some(number) => Some(number.parse::<usize>().map_err(|_| {
            anyhow!("`{number}` is not a number of `teumi auth status`, nor `all`")
        })?),
        None if rows.len() > 1 => {
            let list: Vec<String> = rows.iter().map(account_line).collect();
            anyhow::bail!(
                "there are {}:\n{}\nsay which one: `teumi auth logout {provider} <number>`, or `all`",
                rows.len(),
                list.join("\n")
            );
        }
        None => None,
    };
    let Some(number) = number else {
        return logout(Some(provider));
    };
    if provider == accounts::CHATGPT {
        let gone = accounts::Store::open()?.remove(number)?;
        println!("\u{2713} signed out of {}", gone.label);
        return Ok(());
    }
    let opt = with_keys(provider)?;
    let path = crate::onboarding::env_file()?;
    accounts::remove_key(&path, opt.env_var, number, opt.name)?;
    println!("\u{2713} {} key {number} removed", opt.name);
    Ok(())
}

/// One of several, as `auth status` lists it.
fn account_line(row: &accounts::Row) -> String {
    format!("  {}. {} - {}", row.number, row.label, row.state)
}

/// The list under a provider that has several.
fn print_accounts(provider: &str) {
    let rows = accounts::rows(provider);
    if rows.len() > 1 {
        rows.iter()
            .for_each(|row| println!("{}", account_line(row)));
    }
}

fn print_status() -> anyhow::Result<()> {
    println!("provider          key");
    for opt in crate::onboarding::provider_options() {
        let (source, value) = teumi_core::auth::key_source(opt.env_var);
        let shown = match source {
            teumi_core::auth::KeySource::ProcessEnv => {
                format!("{} (process env)", teumi_core::auth::mask_key(&value))
            }
            teumi_core::auth::KeySource::EnvFile => {
                format!("{} (saved)", teumi_core::auth::mask_key(&value))
            }
            teumi_core::auth::KeySource::None => "—".to_string(),
        };
        println!("{:<17} {}", format!("{} ", opt.name), shown);
        print_accounts(opt.provider_id);
    }
    match teumi_core::auth::oauth::load_tokens()? {
        Some(tokens) => println!(
            "{:<17} {} (OAuth)",
            "Claude subscription ",
            teumi_core::auth::mask_key(&tokens.access_token)
        ),
        None => println!("{:<17} — (run `teumi auth login`)", "Claude subscription "),
    }
    println!(
        "{:<17} {}",
        "ChatGPT sign-in ",
        chatgpt_status(first_sign_in())
    );
    print_accounts(accounts::CHATGPT);
    Ok(())
}

fn logout(provider: Option<&str>) -> anyhow::Result<()> {
    match provider {
        // Back-compat: bare `auth logout` clears the Claude OAuth tokens.
        None => match teumi_core::auth::oauth::auth_file() {
            Ok(path) => match std::fs::remove_file(&path) {
                Ok(()) => {
                    println!("tokens deleted ({})", path.display());
                    Ok(())
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    println!("no tokens stored");
                    Ok(())
                }
                Err(e) => Err(anyhow!("cannot delete tokens: {e}")),
            },
            Err(e) => Err(e),
        },
        // The ChatGPT sign-in is OAuth tokens, not a saved key: clear the
        // token file and leave OPENAI_API_KEY alone.
        Some("chatgpt") => {
            if accounts::Store::open()?.remove_all()? {
                println!("✓ ChatGPT sign-in removed");
            } else {
                println!("no ChatGPT sign-in stored");
            }
            Ok(())
        }
        Some(provider) => {
            let opt = crate::onboarding::option_for_provider(provider).ok_or_else(|| {
                anyhow!("unknown provider `{provider}` — run `teumi auth add` to pick one")
            })?;
            let path = crate::onboarding::env_file()?;
            let further = accounts::remove_further_keys(&path, opt.env_var)?;
            if teumi_core::auth::remove_key_from_env_file(&path, opt.env_var)? || further {
                std::env::remove_var(opt.env_var);
                println!("✓ {} key removed", opt.name);
            } else {
                println!("no saved {} key", opt.name);
            }
            Ok(())
        }
    }
}

/// Terminal ChatGPT device flow: prints the code + URL, polls until the
/// browser sign-in completes, saves tokens.
/// Z.ai browser sign-in: mints a durable API key saved as ZAI_API_KEY.
async fn zai_login() -> anyhow::Result<()> {
    use teumi_core::auth::oauth::zai;
    let session = zai::prepare_login()?;
    println!("1. Opening the Z.ai sign-in page in your browser (or paste manually):");
    println!("{}", session.url);
    println!("2. Waiting for the localhost:{} callback …", session.port);

    let code = teumi_core::auth::oauth::wait_for_callback(
        session.port,
        &session.state,
        Some(&session.url),
    )
    .await?;
    let (key, email) = zai::finish(&code, &session.state, session.port).await?;
    let path = teumi_core::auth::env_file().map_err(|e| anyhow!("cannot resolve env file: {e}"))?;
    teumi_core::auth::set_key_in_env_file(&path, "ZAI_API_KEY", &key)?;
    std::env::set_var("ZAI_API_KEY", &key);
    println!(
        "✓ z.ai signed in{} — GLM Coding Plan key saved ({}) — use `--provider zai`",
        email.map(|e| format!(" ({e})")).unwrap_or_default(),
        teumi_core::auth::mask_key(&key)
    );
    Ok(())
}

/// ChatGPT subscription sign-in (Codex device flow). Used by
/// `auth login --provider chatgpt`, the `auth add` wizard and onboarding.
/// Tokens land in `~/.teumi/auth/openai.json`, the same store the Codex
/// import writes and the provider refreshes.
pub(crate) async fn chatgpt_login() -> anyhow::Result<()> {
    chatgpt_sign_in(false).await
}

/// [`chatgpt_login`], in place of the sign-in that is there or after it.
async fn chatgpt_sign_in(backup: bool) -> anyhow::Result<()> {
    use teumi_core::auth::oauth::chatgpt;
    println!(
        "EXPERIMENTAL: ChatGPT subscription sign-in (ToS-gray; OpenAI API keys remain first-class)."
    );
    let device = chatgpt::start().await?;
    teumi_core::auth::open_browser(&device.verification_uri);
    println!(
        "1. Opening {} in your browser — enter this code there:",
        device.verification_uri
    );
    println!("   code: {}", device.user_code);
    println!("   (if nothing opened: {})", device.verification_uri);
    println!("2. Waiting for the sign-in…");
    let (tokens, account) = chatgpt::finish(&device).await?;
    let auth = chatgpt::ChatGptAuth {
        access_token: tokens.access_token.clone(),
        refresh_token: tokens.refresh_token.clone(),
        account_id: account,
    };
    let store = accounts::Store::open()?;
    let id_token = tokens.id_token.as_deref();
    let saved = match backup {
        true => store.add(&auth, id_token)?,
        false => store.sign_in(&auth, id_token)?,
    };
    if saved.total > 1 {
        let again = if saved.renewed {
            " again, as before"
        } else {
            ""
        };
        println!(
            "\u{2713} signed in{again}: number {} of {}",
            saved.number, saved.total
        );
        print_accounts(accounts::CHATGPT);
        return Ok(());
    }
    println!(
        "✓ chatgpt signed in ({}) — use `--provider chatgpt` (models gpt-6.3-astra, gpt-6.2-sol)",
        teumi_core::auth::mask_key(&tokens.access_token)
    );
    Ok(())
}

/// Claude subscription OAuth (Claude Code / omp wire). Used by
/// `auth login`, the `auth add` wizard, and first-run onboarding.
pub(crate) async fn claude_login() -> anyhow::Result<()> {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let session = teumi_core::auth::oauth::prepare_login()?;

    // omp-style quiet happy path: print URL, bind callback, then open the
    // browser (open after listen so an instant Approve cannot miss it).
    println!();
    println!("  Open this URL in your browser to sign in with Claude:");
    println!("  {}", session.url);
    println!();
    println!("  Waiting for you to finish in the browser…");
    println!(
        "  If the browser cannot reach this machine, paste the final redirect URL or code#state."
    );
    println!();

    let code = {
        let callback = teumi_core::auth::oauth::wait_for_callback(
            session.port,
            &session.state,
            Some(&session.url),
        );
        tokio::pin!(callback);
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        loop {
            tokio::select! {
                result = &mut callback => break result?,
                line = lines.next_line() => {
                    match line? {
                        Some(pasted) if !pasted.trim().is_empty() => {
                            match teumi_core::auth::oauth::parse_manual_code(
                                &pasted,
                                &session.state,
                            ) {
                                Ok(code) => break code,
                                Err(err) => eprintln!("  paste rejected: {err}"),
                            }
                        }
                        Some(_) => {}
                        None => continue,
                    }
                }
            }
        }
    };
    println!("  Finishing sign-in…");
    let tokens = teumi_core::auth::oauth::exchange_code(&session, &code).await?;
    teumi_core::auth::oauth::save_tokens(&tokens)?;
    println!(
        "  ✓ Anthropic is ready ({}) — Claude subscription signed in",
        teumi_core::auth::mask_key(&tokens.access_token)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{chatgpt_status, login_route, search_key_env, LoginRoute};
    use teumi_core::auth::oauth::chatgpt::ChatGptAuth;

    #[test]
    fn login_routes_by_provider_and_defaults_to_claude() {
        assert_eq!(login_route(None).unwrap(), LoginRoute::Claude);
        assert_eq!(login_route(Some("anthropic")).unwrap(), LoginRoute::Claude);
        assert_eq!(login_route(Some("chatgpt")).unwrap(), LoginRoute::ChatGpt);
        let err = login_route(Some("zai")).unwrap_err().to_string();
        assert!(err.contains("not `zai`"), "{err}");
        assert!(err.contains("teumi auth set zai"), "{err}");
    }

    #[test]
    fn chatgpt_status_shows_a_masked_token_and_never_the_raw_one() {
        let token = "eyJhbGciOiJSUzI1NiJ9.payload-secret-value.sig";
        let signed_in = chatgpt_status(Ok(Some(ChatGptAuth {
            access_token: token.into(),
            refresh_token: Some("rt-secret".into()),
            account_id: "acc-1".into(),
        })));
        assert!(signed_in.ends_with("(OAuth)"), "{signed_in}");
        assert!(!signed_in.contains(token), "{signed_in}");
        assert!(!signed_in.contains("rt-secret"), "{signed_in}");

        let absent = chatgpt_status(Ok(None));
        assert!(
            absent.contains("teumi auth login --provider chatgpt"),
            "{absent}"
        );

        let broken = chatgpt_status(Err(anyhow::anyhow!(
            "stored openai tokens missing account_id"
        )));
        assert!(broken.contains("unreadable"), "{broken}");
    }

    #[test]
    fn chatgpt_is_not_a_key_provider_id() {
        // `logout chatgpt` must not fall through to the key path, which
        // rejects unknown ids (the ChatGPT registry id is openai-compat).
        assert!(crate::onboarding::option_for_provider("chatgpt").is_none());
    }

    #[test]
    fn search_ids_map_to_the_web_search_env_vars() {
        assert_eq!(
            search_key_env("brave").map(|(_, v)| v),
            Some("BRAVE_API_KEY")
        );
        assert_eq!(
            search_key_env("tavily").map(|(_, v)| v),
            Some("TAVILY_API_KEY")
        );
        assert_eq!(search_key_env("exa").map(|(_, v)| v), Some("EXA_API_KEY"));
        assert!(
            search_key_env("zai").is_none(),
            "providers keep their own path"
        );
    }
}
