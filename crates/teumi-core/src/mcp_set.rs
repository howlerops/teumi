//! The MCP servers of a process and the tools they bring. A server may take
//! any time to start, so nothing waits for one: the set is handed out first
//! and filled while the process works. Every engine that shares the set (each
//! session, a run in progress, its subagents) has a tool from the moment its
//! server is ready.
//!
//! A set may lie over another one ([`McpSet::over`]): a session with servers
//! of its own has those and the ones of the process.

use crate::{McpServerStatus, McpState, Tool};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tokio::time::Instant;

/// How long the model waits for a server it wants a tool of.
pub const TOOL_WAIT: Duration = Duration::from_secs(15);

#[derive(Default)]
struct State {
    /// The list of servers itself is still being read.
    looking: bool,
    servers: Vec<McpServerStatus>,
    /// By the name the model calls them.
    tools: BTreeMap<String, Arc<dyn Tool>>,
    /// The servers that did not start and are being tried again. Their rows
    /// stay as they are: what the model is told of them, and with it the
    /// cached start of its request, changes only once one is there.
    again: BTreeSet<String>,
    /// How often `tools` changed, or what the model is told of the servers.
    revision: u64,
}

pub struct McpSet {
    state: Mutex<State>,
    /// Told at every change.
    changed: watch::Sender<()>,
    /// The work that fills the set; it ends with it.
    work: Mutex<Vec<AbortHandle>>,
    /// The set this one lies over. A server of this one hides the one of the
    /// same name there, with all its tools.
    under: Option<Arc<McpSet>>,
    /// What the set below has from its own folder is not seen here.
    elsewhere: bool,
}

impl Default for McpSet {
    /// A set with no servers, and none to come.
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            changed: watch::Sender::new(()),
            work: Mutex::default(),
            under: None,
            elsewhere: false,
        }
    }
}

impl std::fmt::Debug for McpSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.servers()).finish()
    }
}

impl Drop for McpSet {
    fn drop(&mut self) {
        for work in lock(&self.work).drain(..) {
            work.abort();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether `tool` has the name of a tool of `server`.
pub(crate) fn is_of(tool: &str, server: &str) -> bool {
    let rest = tool.strip_prefix("mcp__");
    rest.and_then(|rest| rest.strip_prefix(server))
        .is_some_and(|rest| rest.starts_with("__"))
}

impl McpSet {
    /// A set whose servers are not known yet: [`Self::list`] names them.
    pub fn looking() -> Self {
        let set = Self::default();
        lock(&set.state).looking = true;
        set
    }

    /// A set with the servers of `under` and its own, which are still to be
    /// named ([`Self::list`]).
    pub fn over(under: Arc<McpSet>) -> Self {
        let mut set = Self::looking();
        set.under = Some(under);
        set
    }

    /// [`Self::over`] for a session in another project than `under` is for: of
    /// that one it has the user's own servers, and none of its project's.
    pub fn elsewhere(under: Arc<McpSet>) -> Self {
        let mut set = Self::over(under);
        set.elsewhere = true;
        set
    }

    /// Names the servers; each one is [`McpState::Starting`] until
    /// [`Self::settle`] says what came of it.
    pub fn list(&self, servers: Vec<McpServerStatus>) {
        {
            let mut state = lock(&self.state);
            state.servers = servers;
            state.looking = false;
        }
        self.changed.send_replace(());
    }

    /// `server` started or did not. `tools` are its tools, by the name the
    /// model calls them.
    pub fn settle(&self, server: McpServerStatus, tools: Vec<(String, Arc<dyn Tool>)>) {
        {
            let mut state = lock(&self.state);
            let again = state.again.remove(&server.name);
            if again && matches!(server.state, McpState::Failed { .. }) {
                drop(state);
                self.changed.send_replace(());
                return;
            }
            state.tools.extend(tools);
            state.revision += 1;
            if let Some(row) = state.servers.iter_mut().find(|s| s.name == server.name) {
                *row = server;
            }
        }
        self.changed.send_replace(());
    }

    /// Marks `server` as tried again until [`Self::settle`], when it is one of
    /// this set that did not start and that nobody tries again now. Whether it
    /// was.
    pub fn start_again(&self, server: &str) -> bool {
        let mut state = lock(&self.state);
        let failed =
            |s: &McpServerStatus| s.name == server && matches!(s.state, McpState::Failed { .. });
        state.servers.iter().any(failed) && state.again.insert(server.to_string())
    }

    /// Whether `server` did not start and is being tried again.
    pub fn is_tried_again(&self, server: &str) -> bool {
        let own = lock(&self.state).again.contains(server);
        own || (!self.has_own(server)
            && self
                .under
                .as_ref()
                .is_some_and(|under| under.is_tried_again(server)))
    }

    /// `work` stops when the set is dropped.
    pub fn own(&self, work: AbortHandle) {
        lock(&self.work).push(work);
    }

    /// How each server stands, in the order they were named.
    pub fn servers(&self) -> Vec<McpServerStatus> {
        let mut servers = lock(&self.state).servers.clone();
        let theirs = self.under.iter().flat_map(|under| under.servers());
        let theirs: Vec<_> = theirs.filter(|s| !self.hides(s)).collect();
        servers.extend(theirs);
        servers
    }

    /// Whether `server` is one of this set and not only of the one under it.
    fn has_own(&self, server: &str) -> bool {
        lock(&self.state).servers.iter().any(|s| s.name == server)
    }

    /// Whether a server of the set below is not seen here.
    fn hides(&self, theirs: &McpServerStatus) -> bool {
        self.has_own(&theirs.name) || (self.elsewhere && theirs.from_project)
    }

    /// Whether the servers are still being looked up.
    pub fn is_looking(&self) -> bool {
        lock(&self.state).looking || self.under.as_ref().is_some_and(|under| under.is_looking())
    }

    /// The servers that are still starting.
    pub fn starting(&self) -> Vec<String> {
        let servers = self.servers().into_iter();
        let starting = servers.filter(|s| s.state == McpState::Starting);
        starting.map(|s| s.name).collect()
    }

    /// Whether a server may still bring tools.
    pub fn is_settled(&self) -> bool {
        !self.is_looking() && self.starting().is_empty()
    }

    /// Changes whenever tools join or a server turns out not to run.
    pub fn revision(&self) -> u64 {
        let under = self.under.as_ref().map_or(0, |under| under.revision());
        lock(&self.state).revision + under
    }

    pub fn tool(&self, name: &str) -> Option<Arc<dyn Tool>> {
        let own = lock(&self.state).tools.get(name).cloned();
        own.or_else(|| {
            let under = self.under.as_ref()?;
            self.shows(under, name).then(|| under.tool(name)).flatten()
        })
    }

    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.by_name().into_values().collect()
    }

    fn by_name(&self) -> BTreeMap<String, Arc<dyn Tool>> {
        let mut tools = lock(&self.state).tools.clone();
        if let Some(under) = &self.under {
            for (name, tool) in under.by_name() {
                if !tools.contains_key(&name) && self.shows(under, &name) {
                    tools.insert(name, tool);
                }
            }
        }
        tools
    }

    /// Whether `tool` of `under` is to be seen here: its server is not hidden.
    fn shows(&self, under: &Self, tool: &str) -> bool {
        under.server_of(tool).is_none_or(|s| !self.hides(&s))
    }

    /// The server a tool's name points to, whether it has the tool or not.
    pub fn server_of(&self, tool: &str) -> Option<McpServerStatus> {
        let servers = self.servers().into_iter();
        servers
            .filter(|s| is_of(tool, &s.name))
            // `mcp__a__b__c` is the tool of a server `a__b` when there is one.
            .max_by_key(|s| s.name.len())
    }

    /// Waits until `done` holds for the set or `limit` has passed (none: as
    /// long as it takes). Whether it holds.
    pub async fn wait(&self, limit: Option<Duration>, done: impl Fn(&Self) -> bool) -> bool {
        let deadline = limit.map(|limit| Instant::now() + limit);
        // Before the first look, so that no change is missed.
        let mut changed = self.changed.subscribe();
        let mut under = self.under.as_ref().map(|under| under.changed.subscribe());
        loop {
            if done(self) {
                return true;
            }
            // The senders are ours: they outlive the wait.
            let next = async {
                match &mut under {
                    None => drop(changed.changed().await),
                    Some(under) => tokio::select! {
                        _ = changed.changed() => {}
                        _ = under.changed() => {}
                    },
                }
            };
            match deadline {
                None => next.await,
                Some(deadline) => {
                    if tokio::time::timeout_at(deadline, next).await.is_err() {
                        return done(self);
                    }
                }
            }
        }
    }

    /// The tool `name`, after a wait for its server when that one is still
    /// starting: a conversation taken up again names tools of before.
    pub async fn tool_when_ready(&self, name: &str) -> Option<Arc<dyn Tool>> {
        if !name.starts_with("mcp__") {
            return None;
        }
        let settled = |set: &Self| {
            !set.is_looking()
                && set
                    .server_of(name)
                    .is_none_or(|s| s.state != McpState::Starting && !set.is_tried_again(&s.name))
        };
        self.wait(Some(TOOL_WAIT), settled).await;
        self.tool(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Result, ToolCtx, ToolOutcome, ToolSpec};

    struct Named(&'static str);

    #[async_trait::async_trait]
    impl Tool for Named {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.0.into(),
                description: String::new(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, _: serde_json::Value, _: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome::ok("ran"))
        }
    }

    fn server(name: &str, state: McpState) -> McpServerStatus {
        McpServerStatus {
            name: name.into(),
            remote: false,
            from_project: false,
            signed_in: false,
            note: String::new(),
            state,
        }
    }

    fn ready(name: &str) -> McpServerStatus {
        let state = McpState::Ready {
            tools: vec!["t".into()],
            tokens: 1,
        };
        server(name, state)
    }

    fn tool(name: &'static str) -> Vec<(String, Arc<dyn Tool>)> {
        vec![(name.into(), Arc::new(Named(name)))]
    }

    #[tokio::test]
    async fn a_call_waits_for_its_own_server_and_for_no_other() {
        let set = Arc::new(McpSet::looking());
        let call = tokio::spawn({
            let set = Arc::clone(&set);
            async move { set.tool_when_ready("mcp__quick__t").await.is_some() }
        });
        tokio::task::yield_now().await;
        set.list(vec![
            server("hung", McpState::Starting),
            server("quick", McpState::Starting),
        ]);
        tokio::task::yield_now().await;
        assert!(!call.is_finished());
        let before = set.revision();
        set.settle(ready("quick"), tool("mcp__quick__t"));
        assert!(call.await.unwrap());
        assert_ne!(set.revision(), before);
        assert_eq!(set.starting(), ["hung"]);
        assert!(!set.is_settled());
        // A server that did not start holds nothing up.
        let failed = McpState::Failed { reason: "x".into() };
        set.settle(server("hung", failed), Vec::new());
        assert!(set.is_settled());
        assert!(set.tool_when_ready("mcp__hung__t").await.is_none());
    }

    /// What the model is told changes only when the server is there.
    #[tokio::test]
    async fn a_server_that_did_not_start_is_tried_again_without_a_word() {
        let set = Arc::new(McpSet::looking());
        let failed = |reason: &str| {
            let reason = reason.into();
            server("late", McpState::Failed { reason })
        };
        set.list(vec![ready("quick"), server("late", McpState::Starting)]);
        assert!(!set.start_again("late"));
        set.settle(failed("first"), Vec::new());
        let before = (set.revision(), set.servers());
        assert!(!set.start_again("quick") && !set.start_again("other"));
        assert!(set.start_again("late") && !set.start_again("late"));
        // Who wants its tool waits for it.
        let call = tokio::spawn({
            let set = Arc::clone(&set);
            async move { set.tool_when_ready("mcp__late__t").await.is_some() }
        });
        tokio::task::yield_now().await;
        assert!(!call.is_finished() && set.starting().is_empty());
        set.settle(failed("second"), Vec::new());
        assert!(!call.await.unwrap());
        assert_eq!((set.revision(), set.servers()), before);

        assert!(set.start_again("late"));
        set.settle(ready("late"), tool("mcp__late__t"));
        assert_ne!(set.revision(), before.0);
        assert!(set.tool("mcp__late__t").is_some() && !set.start_again("late"));
    }

    #[tokio::test]
    async fn a_hung_server_is_given_up_on() {
        let set = McpSet::looking();
        set.list(vec![server("hung", McpState::Starting)]);
        let limit = Some(Duration::from_millis(20));
        assert!(!set.wait(limit, McpSet::is_settled).await);
    }

    #[test]
    fn a_session_elsewhere_has_none_of_the_servers_of_the_project_it_left() {
        let under = Arc::new(McpSet::default());
        let mut project = ready("theirs");
        project.from_project = true;
        under.list(vec![ready("mine"), project.clone()]);
        under.settle(ready("mine"), tool("mcp__mine__t"));
        under.settle(project, tool("mcp__theirs__t"));
        let set = McpSet::elsewhere(Arc::clone(&under));
        set.list(vec![ready("here")]);
        set.settle(ready("here"), tool("mcp__here__t"));
        let names: Vec<_> = set.servers().into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["here", "mine"]);
        assert!(set.tool("mcp__mine__t").is_some() && set.tool("mcp__here__t").is_some());
        assert!(set.tool("mcp__theirs__t").is_none());
        assert_eq!(set.tools().len(), 2);
        assert!(under.tool("mcp__theirs__t").is_some());
    }

    #[test]
    fn a_tool_belongs_to_the_server_with_the_longest_name_that_fits() {
        let set = McpSet::default();
        set.list(vec![ready("a"), ready("a__b")]);
        assert_eq!(set.server_of("mcp__a__b__c").unwrap().name, "a__b");
        assert_eq!(set.server_of("mcp__a__c").unwrap().name, "a");
        assert!(set.server_of("bash").is_none());
    }

    #[test]
    fn a_child_has_the_tools_it_may_use_and_those_that_join_later() {
        let set = Arc::new(McpSet::default());
        set.list(vec![
            server("a", McpState::Starting),
            server("b", McpState::Starting),
        ]);
        let mut parent = crate::ToolRegistry::new();
        parent.set_mcp(Arc::clone(&set));
        let only = ["mcp__a__t".to_string(), "read".to_string()];
        let mut child = crate::ToolRegistry::new();
        child.share_mcp(&parent, Some(&only));
        // Its own child cannot widen that.
        let mut nested = crate::ToolRegistry::new();
        nested.share_mcp(&child, Some(&["mcp__b__t".to_string()]));
        assert_eq!(parent.starting_mcp(), ["a", "b"]);
        assert_eq!(child.starting_mcp(), ["a"]);
        assert!(nested.starting_mcp().is_empty());

        set.settle(ready("a"), tool("mcp__a__t"));
        set.settle(ready("b"), tool("mcp__b__t"));
        let names = |tools: &crate::ToolRegistry| -> Vec<String> {
            tools.specs().into_iter().map(|spec| spec.name).collect()
        };
        assert_eq!(names(&parent), ["mcp__a__t", "mcp__b__t"]);
        assert_eq!(names(&child), ["mcp__a__t"]);
        assert!(names(&nested).is_empty());
        assert!(child.get("mcp__b__t").is_none());
        assert!(child.is_on_demand("mcp__a__t"));
    }

    #[tokio::test]
    async fn a_set_over_another_has_both_and_hides_what_has_its_name() {
        let under = Arc::new(McpSet::looking());
        let set = Arc::new(McpSet::over(Arc::clone(&under)));
        set.list(vec![server("a", McpState::Starting)]);
        assert!(set.is_looking());
        // A change of the one under it ends a wait too.
        let call = tokio::spawn({
            let set = Arc::clone(&set);
            async move { set.tool_when_ready("mcp__b__t").await.is_some() }
        });
        tokio::task::yield_now().await;
        under.list(vec![ready("a"), server("b", McpState::Starting)]);
        let before = set.revision();
        under.settle(ready("a"), tool("mcp__a__old"));
        under.settle(ready("b"), tool("mcp__b__t"));
        assert!(call.await.unwrap());
        assert_ne!(set.revision(), before);

        let names = |set: &McpSet| -> Vec<String> {
            let tools = set.tools().into_iter();
            tools.map(|tool| tool.spec().name).collect()
        };
        assert_eq!(set.starting(), ["a"]);
        assert_eq!(names(&set), ["mcp__b__t"]);
        assert!(set.tool("mcp__a__old").is_none());
        set.settle(ready("a"), tool("mcp__a__t"));
        assert_eq!(names(&set), ["mcp__a__t", "mcp__b__t"]);
        assert_eq!(set.servers().len(), 2);
        assert!(set.is_settled());
        // Nothing of it reaches the one under it.
        assert_eq!(names(&under), ["mcp__a__old", "mcp__b__t"]);
    }

    #[tokio::test]
    async fn the_work_ends_with_the_set() {
        let set = McpSet::looking();
        let work = tokio::spawn(std::future::pending::<()>());
        set.own(work.abort_handle());
        drop(set);
        assert!(work.await.unwrap_err().is_cancelled());
    }
}
