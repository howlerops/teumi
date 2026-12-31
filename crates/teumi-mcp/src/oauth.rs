//! Signing in to an HTTP MCP server in the browser (the MCP authorization
//! spec: OAuth 2.1 with PKCE, protected resource metadata, and dynamic client
//! registration).
//!
//! A server that wants a sign-in answers 401. [`SignIn::start`] finds its
//! authorization server, registers Teumi there unless config.toml names a
//! client, and gives the address to open; [`SignIn::finish`] waits for the
//! browser and stores the tokens. They live in one owner-only file per server,
//! together with the server's url: a config entry that points somewhere else
//! later never gets them.

use crate::borrowed::{Lenders, Loan};
use anyhow::{anyhow, bail, Context};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use teumi_core::auth::oauth as shared;

const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
/// Metadata and token answers are small.
const MAX_ANSWER: usize = 256 * 1024;
/// Renew this long before the token ends.
const RENEW_EARLY_SECS: u64 = 60;

/// What the store keeps for one server.
#[derive(Clone, Serialize, Deserialize)]
pub struct Tokens {
    /// The MCP server these are for.
    pub url: String,
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Epoch seconds; absent when the server did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    pub token_endpoint: String,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
}

impl std::fmt::Debug for Tokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tokens")
            .field("url", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// Where the tokens are kept: `<dir>/<server>.json`.
#[derive(Clone, Debug)]
pub struct TokenStore {
    dir: PathBuf,
    /// The sign-ins of other agents, when the user lets Teumi use them.
    lenders: Option<Arc<Lenders>>,
}

impl TokenStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            lenders: None,
        }
    }

    /// Beside Teumi's own sign-ins.
    pub fn default_store() -> anyhow::Result<Self> {
        let file = shared::auth_file()?;
        let dir = file.parent().unwrap_or(Path::new("."));
        Ok(Self::new(dir.join("mcp")))
    }

    /// With what the user's other agents saved, for a server that has no
    /// sign-in of its own here.
    pub fn with_lenders(self, lenders: Arc<Lenders>) -> Self {
        Self {
            lenders: Some(lenders),
            ..self
        }
    }

    /// What another agent has for `server`, when Teumi has no sign-in to it.
    /// It may take a while: see [`Lenders::find`].
    pub fn loan(&self, server: &str, url: &str, refused: Option<&str>) -> Loan {
        match &self.lenders {
            Some(lenders) if self.load(server, url).is_none() => lenders.find(url, refused),
            _ => Loan::None,
        }
    }

    fn path(&self, server: &str) -> PathBuf {
        // A server's name is a config key and may hold anything.
        let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
        let name: String = server
            .bytes()
            .map(|b| match char::from(b) {
                c if plain(c) => c.to_string(),
                _ => format!("%{b:02x}"),
            })
            .collect();
        self.dir.join(format!("{name}.json"))
    }

    /// The tokens for `server`, when they were given for this `url`.
    pub fn load(&self, server: &str, url: &str) -> Option<Tokens> {
        let text = std::fs::read_to_string(self.path(server)).ok()?;
        let tokens: Tokens = serde_json::from_str(&text).ok()?;
        (tokens.url == url).then_some(tokens)
    }

    pub fn save(&self, server: &str, tokens: &Tokens) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let text = serde_json::to_string_pretty(tokens)?;
        teumi_core::auth::write_private(&self.path(server), &text)?;
        Ok(())
    }

    /// Whether there was something to remove.
    pub fn remove(&self, server: &str) -> anyhow::Result<bool> {
        match std::fs::remove_file(self.path(server)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn is_loopback(url: &Url) -> bool {
    matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
    )
}

/// An address a sign-in may use: https, or plain http on this machine when the
/// MCP server is there too. One elsewhere has no business on this machine.
fn safe_url(text: &str, what: &str, local: bool) -> anyhow::Result<Url> {
    let url = Url::parse(text).map_err(|_| anyhow!("the server gave an invalid {what}"))?;
    match (url.scheme(), is_loopback(&url)) {
        ("https", false) => Ok(url),
        ("http" | "https", true) if local => Ok(url),
        (_, true) => bail!("the server's {what} points at this computer"),
        _ => bail!("the server's {what} is not https"),
    }
}

fn client(for_url: &Url) -> anyhow::Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        // A redirect could carry a code or a token somewhere else.
        .redirect(reqwest::redirect::Policy::none());
    if is_loopback(for_url) {
        builder = builder.no_proxy();
    }
    Ok(builder.build()?)
}

/// The JSON body of a small answer. Never quotes it: it may hold tokens.
async fn read_json(mut response: reqwest::Response) -> anyhow::Result<Value> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_ANSWER {
            bail!("the answer is too long");
        }
    }
    serde_json::from_slice(&body).map_err(|_| anyhow!("the answer is not JSON"))
}

async fn get_json(url: &Url) -> Option<Value> {
    let response = client(url).ok()?.get(url.clone()).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    read_json(response).await.ok()
}

/// `url` with a well-known `name` before its path, then without the path.
fn well_known(url: &Url, name: &str) -> Vec<Url> {
    let path = url.path().trim_end_matches('/');
    let at = |path: String| {
        let mut url = url.clone();
        url.set_path(&path);
        url.set_query(None);
        url.set_fragment(None);
        url
    };
    let mut out = vec![at(format!("/.well-known/{name}{path}"))];
    if !path.is_empty() {
        out.push(at(format!("/.well-known/{name}")));
    }
    out
}

/// `resource_metadata="..."` of a `WWW-Authenticate` header.
fn resource_metadata(header: &str) -> Option<String> {
    let rest = &header[header.find("resource_metadata=")? + "resource_metadata=".len()..];
    let value = match rest.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        None => rest.split([',', ' ']).next()?,
    };
    Some(value.to_string())
}

/// What a sign-in needs to know about the server that gives the tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Endpoints {
    authorize: Url,
    token: Url,
    register: Option<Url>,
    scope: Option<String>,
}

/// The authorization server of the MCP server at `url`: named by its resource
/// metadata, or the server itself (the spec's older form).
async fn discover(url: &Url) -> anyhow::Result<Endpoints> {
    let local = is_loopback(url);
    let challenge = challenge(url).await;
    let mut places = Vec::new();
    if let Some(named) = challenge.as_deref().and_then(resource_metadata) {
        places.push(safe_url(&named, "sign-in address", local)?);
    }
    places.extend(well_known(url, "oauth-protected-resource"));
    let mut resource = Value::Null;
    for place in &places {
        if let Some(found) = get_json(place).await {
            resource = found;
            break;
        }
    }
    let issuer = match resource["authorization_servers"][0].as_str() {
        Some(named) => safe_url(named, "sign-in address", local)?,
        None => {
            let mut origin = url.clone();
            origin.set_path("/");
            origin.set_query(None);
            origin
        }
    };
    let mut places = well_known(&issuer, "oauth-authorization-server");
    places.extend(well_known(&issuer, "openid-configuration"));
    // OpenID puts the name after the path as well.
    let mut after = issuer.clone();
    after.set_path(&format!(
        "{}/.well-known/openid-configuration",
        issuer.path().trim_end_matches('/')
    ));
    places.push(after);
    let mut meta = Value::Null;
    for place in &places {
        if let Some(found) = get_json(place).await {
            if found["authorization_endpoint"].is_string() {
                meta = found;
                break;
            }
        }
    }
    let endpoint = |name: &str, usual: &str| match meta[name].as_str() {
        Some(text) => safe_url(text, "sign-in address", local),
        None => {
            let mut url = issuer.clone();
            url.set_path(usual);
            Ok(url)
        }
    };
    let known = meta.is_object();
    if known {
        let methods = meta["code_challenge_methods_supported"].as_array();
        if methods.is_some_and(|m| !m.iter().any(|m| m == "S256")) {
            bail!("the server's sign-in does not support PKCE, which Teumi needs");
        }
    }
    let register = if known && !meta["registration_endpoint"].is_string() {
        None
    } else {
        Some(endpoint("registration_endpoint", "/register")?)
    };
    let scopes = resource["scopes_supported"].as_array();
    let scope = scopes.map(|scopes| {
        let names: Vec<&str> = scopes.iter().filter_map(Value::as_str).collect();
        names.join(" ")
    });
    Ok(Endpoints {
        authorize: endpoint("authorization_endpoint", "/authorize")?,
        token: endpoint("token_endpoint", "/token")?,
        register,
        scope: scope.filter(|scope| !scope.is_empty()),
    })
}

/// The `WWW-Authenticate` header of an unauthorized request.
async fn challenge(url: &Url) -> Option<String> {
    let request = client(url).ok()?.post(url.clone()).json(&json!({
        "jsonrpc": "2.0", "id": 0, "method": "ping",
    }));
    let accept = "application/json, text/event-stream";
    let response = request.header("accept", accept).send().await.ok()?;
    let header = response.headers().get("www-authenticate")?;
    header.to_str().ok().map(str::to_string)
}

/// The app a sign-in goes by, for a server that lets in only apps registered
/// there beforehand. With nothing set Teumi registers itself.
#[derive(Clone, Default)]
pub struct App {
    pub id: Option<String>,
    /// May be `${NAME}`, a variable that holds it.
    pub secret: Option<String>,
    /// The redirect address the app was registered with, on this machine and
    /// with a port: `http://localhost:3118/callback`.
    pub redirect: Option<String>,
    /// Instead of all that the server offers.
    pub scope: Option<String>,
}

/// Ids of apps at Slack that are Claude Code's and Cursor's, which their users
/// have in their settings. With one of them the server would take Teumi for
/// that tool.
const APPS_OF_OTHERS: [&str; 2] = ["1601185624273.8899143856786", "3660753192626.8903469228982"];

/// Whether an app is one that another coding tool signs in with.
pub fn is_of_another_tool(client_id: &str) -> bool {
    APPS_OF_OTHERS.contains(&client_id.trim())
}

/// Where the browser comes back to with an app that names no address.
fn usual_redirect() -> String {
    format!("http://127.0.0.1:{}/callback", shared::CALLBACK_PORT)
}

/// The port and the text of a redirect address that comes back to
/// [`shared::wait_for_callback`].
fn redirect_port(redirect: &str) -> anyhow::Result<u16> {
    let url = Url::parse(redirect)
        .ok()
        .filter(|url| url.scheme() == "http" && is_loopback(url) && url.path() == "/callback");
    url.and_then(|url| url.port())
        .ok_or_else(|| anyhow!("its redirect address must be like http://localhost:3118/callback"))
}

/// A sign-in on its way.
pub struct SignIn {
    server: String,
    url: String,
    /// The address the user opens.
    pub open: String,
    /// With an app of the user's own: where the browser comes back to, which
    /// the app has to allow. Its page says no when it does not, and nobody
    /// tells Teumi.
    pub comes_back_to: Option<String>,
    callback: shared::Callback,
    state: String,
    verifier: String,
    redirect: String,
    token: Url,
    client_id: String,
    client_secret: Option<String>,
}

impl SignIn {
    pub async fn start(server: &str, url: &str, app: &App) -> anyhow::Result<Self> {
        let address = safe_url(url, "address", true)?;
        let endpoints = discover(&address).await?;
        if app.id.as_deref().is_some_and(is_of_another_tool) {
            bail!(
                "the oauth_client_id it is set up with is another tool's own (Claude Code's or \
                 Cursor's), and Teumi does not sign in as that. {}",
                make_an_app(server)
            );
        }
        // An app is registered with one address: another port is refused.
        let redirect = app.redirect.clone();
        let redirect = redirect.or_else(|| app.id.is_some().then(usual_redirect));
        let port = redirect.as_deref().map(redirect_port).transpose()?;
        let callback =
            shared::Callback::hold(port)
                .await
                .map_err(|error| match (&redirect, port) {
                    (Some(redirect), Some(port)) => anyhow!(
                    "the browser has to come back to {redirect}, and another program uses port \
                     {port}: close that one and try again"
                ),
                    _ => error,
                })?;
        let redirect =
            redirect.unwrap_or_else(|| format!("http://127.0.0.1:{}/callback", callback.port));
        let (client_id, client_secret) = match (&app.id, &endpoints.register) {
            (Some(id), _) => {
                let secret = app.secret.as_deref().map(|secret| {
                    let var = teumi_core::brand::env_var;
                    crate::http::expand_env_templates("oauth_client_secret", secret, var)
                });
                (
                    id.clone(),
                    secret
                        .transpose()
                        .map_err(|e| anyhow!(e.replacen("header ", "", 1)))?,
                )
            }
            (None, Some(register)) => register_client(server, register, &redirect).await?,
            (None, None) => bail!("{}", wants_an_app(server)),
        };
        let (verifier, challenge) = shared::pkce_pair(None)?;
        let state = shared::random_token()?;
        let mut open = endpoints.authorize.clone();
        {
            let mut query = open.query_pairs_mut();
            query
                .append_pair("response_type", "code")
                .append_pair("client_id", &client_id)
                .append_pair("redirect_uri", &redirect)
                .append_pair("code_challenge", &challenge)
                .append_pair("code_challenge_method", "S256")
                .append_pair("state", &state)
                .append_pair("resource", url);
            if let Some(scope) = app.scope.as_ref().or(endpoints.scope.as_ref()) {
                query.append_pair("scope", scope);
            }
        }
        Ok(Self {
            server: server.to_string(),
            url: url.to_string(),
            open: open.into(),
            comes_back_to: app.id.is_some().then(|| redirect.clone()),
            callback,
            state,
            verifier,
            redirect,
            token: endpoints.token,
            client_id,
            client_secret,
        })
    }

    /// Opens the browser when asked, waits for it to come back, and stores the
    /// tokens.
    pub async fn finish(self, store: &TokenStore, open_browser: bool) -> anyhow::Result<()> {
        self.finish_within(store, open_browser, shared::CALLBACK_TIMEOUT)
            .await
    }

    /// [`Self::finish`], for a user who has `limit` to answer in the browser.
    pub async fn finish_within(
        self,
        store: &TokenStore,
        open_browser: bool,
        limit: Duration,
    ) -> anyhow::Result<()> {
        let open = open_browser.then_some(self.open.as_str());
        let code = self.callback.wait(&self.state, open, limit).await?;
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &self.redirect),
            ("client_id", &self.client_id),
            ("code_verifier", &self.verifier),
            ("resource", &self.url),
        ];
        if let Some(secret) = &self.client_secret {
            form.push(("client_secret", secret));
        }
        let answer = post_form(&self.token, &form)
            .await
            .context("the sign-in did not finish")?;
        let tokens = Tokens {
            url: self.url.clone(),
            token_endpoint: self.token.to_string(),
            client_id: self.client_id.clone(),
            client_secret: self.client_secret.clone(),
            access_token: String::new(),
            refresh_token: None,
            expires_at: None,
        };
        store.save(&self.server, &with_answer(tokens, &answer)?)
    }
}

/// A server that does not register Teumi, and what to do about it.
fn wants_an_app(server: &str) -> String {
    format!(
        "it lets in only apps that were registered there beforehand, and Teumi cannot register \
         itself. {}",
        make_an_app(server)
    )
}

fn make_an_app(server: &str) -> String {
    format!(
        "Create an app of your own there with the redirect address {}, then set url, \
         oauth_client_id and, if the app has a secret, oauth_client_secret = \"${{A_VARIABLE}}\" in \
         [mcp.servers.{server}] of config.toml",
        usual_redirect()
    )
}

/// `tokens` with what a token endpoint answered. A refresh token that is not
/// replaced stays.
fn with_answer(tokens: Tokens, answer: &Value) -> anyhow::Result<Tokens> {
    let text = |name: &str| answer[name].as_str().map(str::to_string);
    // Slack says no with a 200.
    let no_token = || match answer["error"].as_str() {
        Some(code) => anyhow!("the server gave no token: {}", short(code)),
        None => anyhow!("the server gave no token"),
    };
    Ok(Tokens {
        access_token: text("access_token").ok_or_else(no_token)?,
        refresh_token: text("refresh_token").or(tokens.refresh_token),
        expires_at: answer["expires_in"].as_u64().map(|secs| now() + secs),
        ..tokens
    })
}

async fn post_form(url: &Url, form: &[(&str, &str)]) -> anyhow::Result<Value> {
    // reqwest's own form body needs a feature this build does not have.
    let mut body = Url::parse("http://form")?;
    body.query_pairs_mut().extend_pairs(form);
    let response = client(url)?
        .post(url.clone())
        .header("content-type", "application/x-www-form-urlencoded")
        .header("accept", "application/json")
        .body(body.query().unwrap_or_default().to_string())
        .send()
        .await
        .map_err(|e| anyhow!("no answer: {}", e.without_url()))?;
    let status = response.status();
    let answer = read_json(response).await;
    if status.is_success() {
        return answer;
    }
    // OAuth's error codes are short words, safe to show.
    let code = answer.ok().and_then(|a| a["error"].as_str().map(short));
    bail!("HTTP {} {}", status.as_u16(), code.unwrap_or_default())
}

fn short(text: &str) -> String {
    let plain = |c: &char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ' ');
    text.chars().filter(plain).take(60).collect()
}

async fn register_client(
    server: &str,
    register: &Url,
    redirect: &str,
) -> anyhow::Result<(String, Option<String>)> {
    let response = client(register)?
        .post(register.clone())
        .json(&json!({
            "client_name": "Teumi",
            "redirect_uris": [redirect],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        }))
        .send()
        .await
        .map_err(|e| anyhow!("no answer: {}", e.without_url()))?;
    if !response.status().is_success() {
        let status = response.status().as_u16();
        bail!("{} (it answered HTTP {status})", wants_an_app(server));
    }
    let answer = read_json(response).await?;
    let id = answer["client_id"]
        .as_str()
        .ok_or_else(|| anyhow!("the server registered Teumi without a client id"))?;
    let secret = answer["client_secret"].as_str().map(str::to_string);
    Ok((id.to_string(), secret))
}

/// The bearer an HTTP server gets, renewed when it is about to end.
#[derive(Clone, Debug)]
pub(crate) struct Bearer {
    store: TokenStore,
    server: String,
    url: String,
}

impl Bearer {
    pub(crate) fn new(store: TokenStore, server: &str, url: &str) -> Self {
        Self {
            store,
            server: server.to_string(),
            url: url.to_string(),
        }
    }

    pub(crate) fn server(&self) -> &str {
        &self.server
    }

    /// The access token, if there is a sign-in. `refused` names one that the
    /// server just turned down.
    pub(crate) async fn token(&self, refused: Option<&str>) -> Option<String> {
        // Read every time: another window may have renewed it.
        let Some(tokens) = self.store.load(&self.server, &self.url) else {
            return self.borrowed(refused).await;
        };
        let ends = |at: u64| at <= now() + RENEW_EARLY_SECS;
        let refused = |tokens: &Tokens| refused == Some(&*tokens.access_token);
        let good = |tokens: &Tokens| !refused(tokens) && !tokens.expires_at.is_some_and(ends);
        if good(&tokens) {
            return Some(tokens.access_token);
        }
        // One window at a time: many servers take a refresh token once, and
        // end the whole sign-in when it comes again.
        let file = self.store.path(&self.server);
        let _turn = teumi_core::auth::RefreshFileLock::acquire(&file).await;
        let tokens = self.store.load(&self.server, &self.url)?;
        if good(&tokens) {
            return Some(tokens.access_token);
        }
        match self.renew(&tokens).await {
            Ok(tokens) => Some(tokens.access_token),
            Err(error) => {
                tracing::warn!(server = %self.server, %error, "the MCP sign-in was not renewed");
                (!refused(&tokens)).then_some(tokens.access_token)
            }
        }
    }

    /// The token of another agent's sign-in, which is not renewed here.
    async fn borrowed(&self, refused: Option<&str>) -> Option<String> {
        self.store.lenders.as_ref()?;
        let (this, refused) = (self.clone(), refused.map(str::to_string));
        let find = move || this.store.loan(&this.server, &this.url, refused.as_deref());
        match tokio::task::spawn_blocking(find).await.ok()? {
            Loan::Token { token, .. } => Some(token),
            _ => None,
        }
    }

    async fn renew(&self, tokens: &Tokens) -> anyhow::Result<Tokens> {
        let refresh = tokens
            .refresh_token
            .as_deref()
            .ok_or_else(|| anyhow!("the server gave no way to renew it"))?;
        let mut form = vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh),
            ("client_id", &tokens.client_id),
            ("resource", &tokens.url),
        ];
        if let Some(secret) = &tokens.client_secret {
            form.push(("client_secret", secret));
        }
        let local = Url::parse(&tokens.url).is_ok_and(|url| is_loopback(&url));
        let endpoint = safe_url(&tokens.token_endpoint, "sign-in address", local)?;
        let answer = post_form(&endpoint, &form).await?;
        let tokens = with_answer(tokens.clone(), &answer)?;
        self.store.save(&self.server, &tokens)?;
        Ok(tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_places_to_look_follow_the_spec() {
        let url = Url::parse("https://a.test/mcp/v1?x=1").unwrap();
        let found: Vec<String> = well_known(&url, "oauth-protected-resource")
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            found,
            [
                "https://a.test/.well-known/oauth-protected-resource/mcp/v1",
                "https://a.test/.well-known/oauth-protected-resource"
            ]
        );
        let header = r#"Bearer error="x", resource_metadata="https://a.test/meta""#;
        assert_eq!(
            resource_metadata(header).as_deref(),
            Some("https://a.test/meta")
        );
        assert_eq!(resource_metadata("Bearer"), None);
        assert!(safe_url("http://a.test/token", "address", true).is_err());
        assert!(safe_url("http://127.0.0.1:9/token", "address", true).is_ok());
        assert!(safe_url("http://127.0.0.1:9/token", "address", false).is_err());
    }

    #[test]
    fn a_redirect_comes_back_to_this_machine() {
        let port = |text: &str| redirect_port(text).ok();
        assert_eq!(port("http://localhost:3118/callback"), Some(3118));
        assert_eq!(port("http://127.0.0.1:3118/callback"), Some(3118));
        for bad in [
            "http://localhost/callback",
            "http://localhost:3118/other",
            "https://evil.test:3118/callback",
            "3118",
        ] {
            assert_eq!(port(bad), None, "{bad}");
        }
    }

    /// Several windows find that the token has run out at the same moment.
    #[tokio::test]
    async fn a_sign_in_is_renewed_by_one_window() {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let n = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = stream.read(&mut [0; 4096]);
                std::thread::sleep(Duration::from_millis(100));
                // It takes a refresh token once.
                let (status, body) = match n {
                    0 => ("200 OK", r#"{"access_token":"new","expires_in":3600}"#),
                    _ => ("400 Bad Request", r#"{"error":"invalid_grant"}"#),
                };
                let length = body.len();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                     content-length: {length}\r\nconnection: close\r\n\r\n{body}"
                );
            }
        });
        let dir =
            std::env::temp_dir().join(format!("teumi-renew-{}-{}", std::process::id(), now()));
        let store = TokenStore::new(&dir);
        let old = Tokens {
            url: format!("{address}/mcp"),
            access_token: "old".into(),
            refresh_token: Some("once".into()),
            expires_at: Some(now()),
            token_endpoint: format!("{address}/token"),
            client_id: "me".into(),
            client_secret: None,
        };
        store.save("s", &old).unwrap();
        let window = || Bearer::new(store.clone(), "s", &old.url);
        let (a, b, c) = (window(), window(), window());
        let got = tokio::join!(a.token(None), b.token(None), c.token(Some("old")));
        let new = || Some("new".to_string());
        assert_eq!(got, (new(), new(), new()));
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tokens_stay_with_the_address_they_were_given_for() {
        let dir = std::env::temp_dir().join(format!("teumi-mcp-{}-{}", std::process::id(), now()));
        let store = TokenStore::new(&dir);
        let tokens = Tokens {
            url: "https://a.test/mcp".into(),
            access_token: "s3cret".into(),
            refresh_token: Some("again".into()),
            expires_at: None,
            token_endpoint: "https://a.test/token".into(),
            client_id: "me".into(),
            client_secret: None,
        };
        store.save("../a b", &tokens).unwrap();
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "inside its folder"
        );
        let load = |url: &str| store.load("../a b", url).map(|t| t.access_token);
        assert_eq!(load("https://a.test/mcp").as_deref(), Some("s3cret"));
        assert_eq!(load("https://evil.test/mcp"), None);
        assert!(!format!("{tokens:?}").contains("s3cret"));

        let renewed = with_answer(tokens, &json!({"access_token": "two", "expires_in": 60}));
        let renewed = renewed.unwrap();
        assert_eq!(renewed.refresh_token.as_deref(), Some("again"));
        assert!(renewed.expires_at.is_some());
        assert!(store.remove("../a b").unwrap());
        assert!(!store.remove("../a b").unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
