//! G8 (`[pair] intercom`) end to end with the mock provider: the board tool
//! between a lead and partners, the digest the lead gets once per turn, the
//! claims gate between concurrent partners, and the branches variant's
//! three-way merge with structured conflicts.

use crate::{BashTool, BoardTool, DelegateTool, EditTool, ReplaceTool, WriteTool};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use teumi_core::board::{Board, Intercom, IntercomCtx, IntercomMode, Seat};
use teumi_core::testing::{InMemoryStore, MockProvider, StaticSelector};
use teumi_core::{Engine, EngineConfig, Tool, ToolCtx, ToolRegistry};

fn engine_with(
    mock: Arc<MockProvider>,
    tools: Vec<Arc<dyn Tool>>,
    dir: &Path,
    intercom: Option<IntercomCtx>,
) -> Arc<Engine> {
    engine_with_partner(mock, tools, dir, intercom, Default::default())
}

fn engine_with_partner(
    mock: Arc<MockProvider>,
    tools: Vec<Arc<dyn Tool>>,
    dir: &Path,
    intercom: Option<IntercomCtx>,
    partner: teumi_core::PersonaSpec,
) -> Arc<Engine> {
    let mut providers: HashMap<String, Arc<dyn teumi_core::ModelProvider>> = HashMap::new();
    providers.insert("mock".into(), mock);
    let mut registry = ToolRegistry::new();
    for tool in tools {
        registry.register(tool);
    }
    let mut personas = std::collections::BTreeMap::new();
    personas.insert("partner".to_string(), partner);
    Arc::new(Engine {
        selector: Arc::new(StaticSelector::new("mock-model", "mock")),
        providers,
        tools: Arc::new(registry),
        store: Arc::new(InMemoryStore::default()),
        config: EngineConfig {
            working_dir: dir.to_path_buf(),
            personas,
            approvals: teumi_core::ApprovalPolicy {
                mode: teumi_core::ApprovalMode::ApproveAll,
                ..Default::default()
            },
            intercom,
            ..EngineConfig::default()
        },
    })
}

/// A tool context for `seat` (a partner) or the lead (`None`), on `hub`.
fn ctx_for(hub: &Arc<Intercom>, seat: Option<Seat>, dir: &Path) -> ToolCtx {
    let intercom = IntercomCtx {
        hub: Arc::clone(hub),
        seat,
    };
    let engine = engine_with(
        Arc::new(MockProvider::new()),
        Vec::new(),
        dir,
        Some(intercom),
    );
    ToolCtx {
        working_dir: dir.to_path_buf(),
        sandbox: Default::default(),
        engine: Some(engine),
        session_id: None,
    }
}

fn seat(board: &Arc<Board>, label: &str) -> Seat {
    Seat {
        board: Arc::clone(board),
        author: board.register_partner(label),
    }
}

async fn run(tool: &dyn Tool, ctx: &ToolCtx, args: Value) -> (bool, String) {
    let out = tool.execute(args, ctx).await.unwrap();
    (out.is_error, out.content)
}

fn cursor_of(text: &str) -> u64 {
    text.lines()
        .next()
        .and_then(|l| l.strip_prefix("cursor "))
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no cursor in {text:?}"))
}

#[tokio::test]
async fn partners_post_proposals_and_pull_only_what_the_lead_published() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Intercom::new(IntercomMode::Claims, Duration::from_millis(50));
    let board = hub.begin_run(None, dir.path());
    let (p1, p2) = (seat(&board, "one"), seat(&board, "two"));
    let (lead_ctx, c1, c2) = (
        ctx_for(&hub, None, dir.path()),
        ctx_for(&hub, Some(p1.clone()), dir.path()),
        ctx_for(&hub, Some(p2), dir.path()),
    );

    let (err, said) = run(
        &BoardTool,
        &c1,
        json!({"action": "post", "kind": "finding", "text": "parse() drops the last row", "files": ["a.rs"]}),
    )
    .await;
    assert!(!err && said.contains("proposal"), "{said}");
    let (_, said) = run(
        &BoardTool,
        &c1,
        json!({"action": "post", "kind": "decision", "text": "ids are u64"}),
    )
    .await;
    let decision_id = said.split_whitespace().next().unwrap().to_string();

    // A proposal is not visible to the other partner.
    let (_, read) = run(&BoardTool, &c2, json!({"action": "read", "since": 0})).await;
    assert!(read.contains("(nothing new)"), "{read}");
    let cursor = cursor_of(&read);
    // The lead sees both (as proposals).
    let (_, lead_read) = run(&BoardTool, &lead_ctx, json!({"action": "read"})).await;
    assert!(lead_read.contains("finding (proposed)"), "{lead_read}");
    let finding_id = lead_read
        .lines()
        .find(|l| l.contains("finding (proposed)"))
        .and_then(|l| l.split_whitespace().next())
        .unwrap()
        .to_string();

    // Publish the finding, drop the decision.
    let (err, said) = run(
        &BoardTool,
        &lead_ctx,
        json!({"action": "publish", "ids": [finding_id.clone()]}),
    )
    .await;
    assert!(!err && said.contains("published"), "{said}");
    let (_, said) = run(
        &BoardTool,
        &lead_ctx,
        json!({"action": "drop", "ids": [decision_id.clone(), "f999"]}),
    )
    .await;
    assert!(
        said.contains("dropped") && said.contains("no such entry"),
        "{said}"
    );

    // Pull from the old cursor: the published finding only. The same call
    // twice is the same answer; the new cursor then has nothing.
    let (_, first) = run(&BoardTool, &c2, json!({"action": "read", "since": cursor})).await;
    let (_, again) = run(&BoardTool, &c2, json!({"action": "read", "since": cursor})).await;
    assert_eq!(first, again, "pull is idempotent");
    assert!(
        first.contains(&finding_id) && !first.contains(&decision_id),
        "{first}"
    );
    let (_, none) = run(
        &BoardTool,
        &c2,
        json!({"action": "read", "since": cursor_of(&first)}),
    )
    .await;
    assert!(none.contains("(nothing new)"), "{none}");

    // Roles are enforced.
    let (err, said) = run(
        &BoardTool,
        &c1,
        json!({"action": "publish", "ids": [finding_id]}),
    )
    .await;
    assert!(err && said.contains("only the lead"), "{said}");
    let (err, _) = run(&BoardTool, &lead_ctx, json!({"action": "ask", "text": "x"})).await;
    assert!(err);
}

#[tokio::test]
async fn ask_waits_for_the_lead_and_times_out_with_the_fallback_line() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Intercom::new(IntercomMode::Claims, Duration::from_secs(10));
    let board = hub.begin_run(None, dir.path());
    let partner = seat(&board, "one");
    let c1 = ctx_for(&hub, Some(partner), dir.path());
    let lead_ctx = ctx_for(&hub, None, dir.path());

    let waiting = tokio::spawn(async move {
        run(
            &BoardTool,
            &c1,
            json!({"action": "ask", "text": "tie-break order?"}),
        )
        .await
    });
    // The lead sees the question and answers it.
    let question = loop {
        let (_, read) = run(&BoardTool, &lead_ctx, json!({"action": "read"})).await;
        if let Some(line) = read.lines().find(|l| l.contains(" question")) {
            break line.split_whitespace().next().unwrap().to_string();
        }
        tokio::task::yield_now().await;
    };
    let (err, said) = run(
        &BoardTool,
        &lead_ctx,
        json!({"action": "answer", "question_id": question, "text": "by name"}),
    )
    .await;
    assert!(!err, "{said}");
    let (err, answer) = waiting.await.unwrap();
    assert!(!err && answer.contains("by name"), "{answer}");

    // Nobody answers: the partner gets the fallback line after the timeout.
    let quick = Intercom::new(IntercomMode::Claims, Duration::from_millis(40));
    let board = quick.begin_run(None, dir.path());
    let c = ctx_for(&quick, Some(seat(&board, "two")), dir.path());
    let started = std::time::Instant::now();
    let (err, answer) = run(&BoardTool, &c, json!({"action": "ask", "text": "again?"})).await;
    assert!(!err, "{answer}");
    assert!(
        answer.contains("no answer, proceed with your best reading and say so in your report"),
        "{answer}"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    // The unanswered question is still the lead's to see, marked as given up.
    let digest = board.digest().expect("digest");
    assert!(digest.contains("question"), "{digest}");
    let (_, read) = run(
        &BoardTool,
        &ctx_for(&quick, None, dir.path()),
        json!({"action": "read"}),
    )
    .await;
    assert!(read.contains("again?"), "{read}");
}

fn script_for_digest() -> MockProvider {
    MockProvider::new()
        // lead turn 1: hand a task to the partner
        .then_tool_call("l1", "delegate", json!({"task": "do the part"}))
        // partner: a question and a finding, then done
        .then_tool_call(
            "p1",
            "board",
            json!({"action": "post", "kind": "question", "text": "which tie-break?"}),
        )
        .then_tool_call(
            "p2",
            "board",
            json!({"action": "post", "kind": "finding", "text": "util is shared", "files": ["util.rs"]}),
        )
        .then_text("done")
        // lead turn 2 reads the board; turn 3 ends
        .then_tool_call("l2", "board", json!({"action": "read"}))
        .then_text("all done")
}

fn digest_count(request: &teumi_core::TurnRequest) -> usize {
    request
        .messages
        .iter()
        .filter(|m| m.content.contains("[board digest]"))
        .count()
}

#[tokio::test]
async fn the_lead_gets_one_digest_per_turn_and_none_when_nothing_is_new() {
    let dir = tempfile::tempdir().unwrap();
    let mock = Arc::new(script_for_digest());
    let hub = Intercom::new(IntercomMode::Claims, Duration::from_millis(50));
    let engine = engine_with(
        Arc::clone(&mock),
        vec![
            Arc::new(
                DelegateTool::with_default_agent("partner", "m")
                    .with_intercom(IntercomMode::Claims),
            ),
            Arc::new(BoardTool),
        ],
        dir.path(),
        Some(IntercomCtx::lead(hub)),
    );
    let summary = engine.run_task("go").await.unwrap();
    assert_eq!(summary.answer, "all done");
    let requests = mock.requests();
    assert_eq!(requests.len(), 6, "lead 3 turns + partner 3 turns");
    assert_eq!(digest_count(&requests[0]), 0, "nothing to report yet");
    // The partner never receives a digest.
    for child in &requests[1..4] {
        assert_eq!(digest_count(child), 0);
    }
    // Lead turn 2: exactly one digest with the question and the proposal.
    assert_eq!(digest_count(&requests[4]), 1);
    let digest = requests[4]
        .messages
        .iter()
        .find(|m| m.content.contains("[board digest]"))
        .unwrap()
        .content
        .clone();
    assert!(
        digest.contains("question q") && digest.contains("which tie-break?"),
        "{digest}"
    );
    assert!(
        digest.contains("proposed finding") && digest.contains("util.rs"),
        "{digest}"
    );
    // Lead turn 3: still one (the old one), not a second.
    assert_eq!(
        digest_count(&requests[5]),
        1,
        "no repeat when nothing is new"
    );
}

#[tokio::test]
async fn intercom_off_registers_no_seat_and_writes_no_board() {
    let dir = tempfile::tempdir().unwrap();
    let mock = Arc::new(
        MockProvider::new()
            .then_tool_call("w", "write", json!({"path": "a.txt", "content": "x"}))
            .then_text("report"),
    );
    let engine = engine_with(
        mock,
        vec![
            Arc::new(DelegateTool::with_default_agent("partner", "m")),
            Arc::new(WriteTool),
        ],
        dir.path(),
        None,
    );
    let ctx = ToolCtx {
        working_dir: dir.path().to_path_buf(),
        sandbox: Default::default(),
        engine: Some(Arc::clone(&engine)),
        session_id: None,
    };
    let (err, said) = run(
        &DelegateTool::with_default_agent("partner", "m"),
        &ctx,
        json!({"task": "write"}),
    )
    .await;
    assert!(!err, "{said}");
    assert!(dir.path().join("a.txt").exists());
    assert!(
        !dir.path().join(".teumi/run").exists(),
        "no board without intercom"
    );
    // The board tool refuses plainly.
    let (err, said) = run(&BoardTool, &ctx, json!({"action": "read"})).await;
    assert!(err && said.contains("off"), "{said}");
    // And the description says nothing about the board.
    let spec = DelegateTool::with_default_agent("partner", "m").spec();
    assert!(!spec.description.contains("board"));
}

#[tokio::test]
async fn claims_refuse_a_second_partner_auto_claim_and_never_block_the_lead() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Intercom::new(IntercomMode::Claims, Duration::from_millis(50));
    let board = hub.begin_run(None, dir.path());
    let (p1, p2) = (seat(&board, "one"), seat(&board, "two"));
    let (c1, c2) = (
        ctx_for(&hub, Some(p1.clone()), dir.path()),
        ctx_for(&hub, Some(p2.clone()), dir.path()),
    );
    let lead_ctx = ctx_for(&hub, None, dir.path());

    // Two partners write the same new file at once: one wins, one is refused
    // with the holder's id.
    let (a, b) = tokio::join!(
        run(
            &WriteTool,
            &c1,
            json!({"path": "shared.txt", "content": "one"})
        ),
        run(
            &WriteTool,
            &c2,
            json!({"path": "shared.txt", "content": "two"})
        ),
    );
    let (won, lost) = if !a.0 { (a, b) } else { (b, a) };
    assert!(!won.0, "{won:?}");
    assert!(lost.0, "the second writer is refused: {lost:?}");
    assert!(
        lost.1.contains("is claimed by p") && lost.1.contains("shared.txt"),
        "{}",
        lost.1
    );
    let holder_is_p1 = std::fs::read_to_string(dir.path().join("shared.txt")).unwrap() == "one";
    let (holder, other) = if holder_is_p1 { (&p1, &p2) } else { (&p2, &p1) };
    assert!(
        lost.1.contains(&holder.author),
        "names the holder: {}",
        lost.1
    );

    // An unclaimed file is claimed by the first edit; the same partner may
    // edit it again; the claim is on the board for the lead.
    let c_other = if holder_is_p1 { &c2 } else { &c1 };
    let c_holder = if holder_is_p1 { &c1 } else { &c2 };
    let (err, said) = run(
        &WriteTool,
        c_other,
        json!({"path": "mine.txt", "content": "m"}),
    )
    .await;
    assert!(!err, "{said}");
    let claims = board.claims_line().unwrap();
    assert!(
        claims.contains("shared.txt") && claims.contains("mine.txt"),
        "{claims}"
    );
    // `replace` and `edit` obey the same gate (nothing written).
    let (err, said) = run(
        &ReplaceTool,
        c_other,
        json!({"pattern": "one|two", "replacement": "x", "path": "shared.txt"}),
    )
    .await;
    assert!(err && said.contains("claimed by"), "{said}");
    let (err, said) = run(
        &EditTool,
        c_other,
        json!({"path": "shared.txt", "old_string": "one", "new_string": "x"}),
    )
    .await;
    assert!(err && said.contains("claimed by"), "{said}");
    assert!(std::fs::read_to_string(dir.path().join("shared.txt")).unwrap() != "x");

    // bash cannot be refused beforehand: the write is found afterwards, the
    // holder is named, and a blocker reaches the lead.
    let (_, said) = run(
        &BashTool,
        c_other,
        json!({"command": "echo changed > shared.txt"}),
    )
    .await;
    assert!(
        said.contains("claim conflicts") && said.contains(&holder.author),
        "{said}"
    );
    let digest = board.digest().expect("digest");
    assert!(
        digest.contains("blocker") && digest.contains("through bash"),
        "{digest}"
    );
    let _ = (other, c_holder);

    // The lead is never blocked by a claim.
    let (err, said) = run(
        &WriteTool,
        &lead_ctx,
        json!({"path": "mine.txt", "content": "lead"}),
    )
    .await;
    assert!(!err || !said.contains("claimed by"), "{said}");

    // Claims end with the item: a finished partner's file is free again.
    board.finish_partner(&other.author);
    let (err, said) = run(
        &WriteTool,
        c_holder,
        json!({"path": "mine.txt", "content": "again"}),
    )
    .await;
    assert!(!err || !said.contains("claimed by"), "{said}");
}

#[tokio::test]
async fn a_delegated_item_claims_what_it_writes_and_releases_at_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Intercom::new(IntercomMode::Claims, Duration::from_millis(50));
    let mock = Arc::new(
        MockProvider::new()
            .then_tool_call("w", "write", json!({"path": "out.txt", "content": "x"}))
            .then_text("report"),
    );
    let engine = engine_with(
        mock,
        vec![
            Arc::new(DelegateTool::with_default_agent("partner", "m")),
            Arc::new(WriteTool),
            Arc::new(BoardTool),
        ],
        dir.path(),
        Some(IntercomCtx::lead(Arc::clone(&hub))),
    );
    let ctx = ToolCtx {
        working_dir: dir.path().to_path_buf(),
        sandbox: Default::default(),
        engine: Some(engine),
        session_id: None,
    };
    let (err, said) = run(
        &DelegateTool::with_default_agent("partner", "m"),
        &ctx,
        json!({"task": "write out.txt"}),
    )
    .await;
    assert!(!err, "{said}");
    let board = hub.existing(None).expect("the item opened a board");
    assert!(board.claims_line().is_none(), "claims end with the item");
    let (_, entries) = board.read_all(0);
    let kinds: Vec<&str> = entries.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, vec!["claim", "release"], "{entries:?}");
    assert!(board.live_partners().is_empty());
}

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q"]);
    git(dir.path(), &["config", "user.email", "t@t"]);
    git(dir.path(), &["config", "user.name", "t"]);
    git(dir.path(), &["config", "commit.gpgsign", "false"]);
    std::fs::write(dir.path().join("base.txt"), "base\n").unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "-qm", "init"]);
    dir
}

fn branches_engine(dir: &Path, mock: MockProvider) -> (Arc<Engine>, ToolCtx, Arc<Intercom>) {
    let hub = Intercom::new(IntercomMode::Branches, Duration::from_millis(50));
    let engine = engine_with(
        Arc::new(mock),
        vec![
            Arc::new(DelegateTool::with_default_agent("partner", "m").with_max_parallel(1)),
            Arc::new(WriteTool),
            Arc::new(BoardTool),
        ],
        dir,
        Some(IntercomCtx::lead(Arc::clone(&hub))),
    );
    let ctx = ToolCtx {
        working_dir: dir.to_path_buf(),
        sandbox: Default::default(),
        engine: Some(Arc::clone(&engine)),
        session_id: None,
    };
    (engine, ctx, hub)
}

fn batch() -> DelegateTool {
    DelegateTool::with_default_agent("partner", "m").with_max_parallel(1)
}

fn worktrees(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir.join(".teumi/worktrees"))
        .map(|rd| {
            rd.filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn branches_merge_clean_items_into_the_leads_tree() {
    let dir = repo();
    let mock = MockProvider::new()
        .then_tool_call(
            "w1",
            "write",
            json!({"path": "a.txt", "content": "from one\n"}),
        )
        .then_text("one done")
        .then_tool_call(
            "w2",
            "write",
            json!({"path": "b.txt", "content": "from two\n"}),
        )
        .then_text("two done");
    let (_engine, ctx, _hub) = branches_engine(dir.path(), mock);
    let (err, said) = run(
        &batch(),
        &ctx,
        json!({"tasks": [{"task": "write a"}, {"task": "write b"}]}),
    )
    .await;
    assert!(!err, "{said}");
    assert!(
        said.contains("Merges (own worktrees): 2 merged, 0 conflicted, 0 not merged."),
        "{said}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "from one\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
        "from two\n"
    );
    assert!(
        worktrees(dir.path()).is_empty(),
        "merged worktrees are removed: {:?}",
        worktrees(dir.path())
    );
    let log = std::process::Command::new("git")
        .args(["log", "--merges", "--oneline"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&log.stdout).lines().count(),
        2,
        "one merge commit per item"
    );
}

#[tokio::test]
async fn a_branch_conflict_is_returned_as_a_list_and_nothing_is_overwritten() {
    let dir = repo();
    let mock = MockProvider::new()
        .then_tool_call(
            "w1",
            "write",
            json!({"path": "x.txt", "content": "first version\nshared\n"}),
        )
        .then_text("one done")
        .then_tool_call(
            "w2",
            "write",
            json!({"path": "x.txt", "content": "second version\nshared\n"}),
        )
        .then_text("two done");
    let (_engine, ctx, _hub) = branches_engine(dir.path(), mock);
    let out = batch()
        .execute(
            json!({"tasks": [{"task": "write x"}, {"task": "write x too"}]}),
            &ctx,
        )
        .await
        .unwrap();
    let said = out.content.clone();
    assert!(!out.is_error, "{said}");
    assert!(said.contains("1 merged, 1 conflicted"), "{said}");
    assert!(
        said.contains("Merge conflicts (nothing was overwritten)"),
        "{said}"
    );
    assert!(said.contains("item 2") && said.contains("x.txt"), "{said}");
    assert!(
        said.contains("ours (your tree)") && said.contains("theirs (item 2)"),
        "{said}"
    );
    assert!(
        said.contains("first version") && said.contains("second version"),
        "{said}"
    );
    // Nothing overwritten: the lead's tree holds item 1's version and is
    // clean (no merge left half done, no markers).
    let text = std::fs::read_to_string(dir.path().join("x.txt")).unwrap();
    assert_eq!(text, "first version\nshared\n");
    let status = std::process::Command::new("git")
        .args(["status", "--porcelain", "--untracked-files=no"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).trim().is_empty());
    // Item 2's branch is kept, with its own version, for the lead to resolve.
    let kept = worktrees(dir.path());
    assert_eq!(kept.len(), 1, "{kept:?}");
    let theirs = std::fs::read_to_string(
        dir.path()
            .join(".teumi/worktrees")
            .join(&kept[0])
            .join("x.txt"),
    )
    .unwrap();
    assert_eq!(theirs, "second version\nshared\n");
    // The structured form rides in the call's meta.
    let merges = &out.meta.unwrap()["intercom_merges"];
    assert_eq!(merges[0]["state"], "merged");
    assert_eq!(merges[1]["state"], "conflict");
    assert_eq!(merges[1]["files"][0]["path"], "x.txt");
}

#[tokio::test]
async fn branches_need_a_git_repo_and_say_so() {
    let dir = tempfile::tempdir().unwrap();
    let (_engine, ctx, _hub) = branches_engine(dir.path(), MockProvider::new());
    let (err, said) = run(
        &batch(),
        &ctx,
        json!({"tasks": [{"task": "a"}, {"task": "b"}]}),
    )
    .await;
    assert!(err && said.contains("git repo"), "{said}");
}

#[test]
fn the_board_file_is_never_a_workspace_change() {
    let dir = repo();
    let board = Board::new(dir.path());
    let snapshot = crate::file_changes::Snapshot::take("echo hi", dir.path());
    let p1 = board.register_partner("one");
    board.post_blocker(&p1, "stuck");
    board.claim(&p1, "base.txt", true).unwrap();
    assert!(board.path().exists());
    assert!(
        snapshot.changes().section.is_none(),
        "bash change detection ignores the board"
    );
    let status = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&status.stdout).trim().is_empty(),
        "git status lists nothing: {}",
        String::from_utf8_lossy(&status.stdout)
    );
}

/// The prompt cost of the feature, measured (see the G8 report).
#[test]
fn the_added_prompt_text_stays_small() {
    let tokens = |s: &str| teumi_core::estimate_tokens(s);
    let spec = BoardTool.spec();
    let schema = serde_json::to_string(&spec.parameters).unwrap();
    let board_tool = tokens(&spec.name) + tokens(&spec.description) + tokens(&schema);
    let note = |mode| tokens(crate::delegate::intercom_note(mode));
    eprintln!(
        "G8 token cost: board tool {board_tool}; delegate note claims {} branches {}",
        note(IntercomMode::Claims),
        note(IntercomMode::Branches)
    );
    assert!(board_tool < 420, "board tool schema is {board_tool} tokens");
    assert!(note(IntercomMode::Branches) < 90);
}

#[tokio::test]
async fn a_paused_branches_item_keeps_its_worktree_and_a_continue_merges_it() {
    let dir = repo();
    let mock = Arc::new(
        MockProvider::new()
            // The item: two turns of work, then its limit and a status.
            .then_tool_call("w1", "write", json!({"path": "a.txt", "content": "a\n"}))
            .then_tool_call("w2", "write", json!({"path": "c.txt", "content": "c\n"}))
            .then_text("Done: a and c. Left: b.")
            // The first continue: two more turns, the limit again.
            .then_tool_call("w3", "write", json!({"path": "b.txt", "content": "b\n"}))
            .then_tool_call("w4", "write", json!({"path": "d.txt", "content": "d\n"}))
            .then_text("Done: b and d. Left: the report.")
            // The second continue: its report.
            .then_text("all done"),
    );
    let hub = Intercom::new(IntercomMode::Branches, Duration::from_millis(50));
    let engine = engine_with_partner(
        mock,
        vec![Arc::new(WriteTool), Arc::new(BoardTool)],
        dir.path(),
        Some(IntercomCtx::lead(Arc::clone(&hub))),
        teumi_core::PersonaSpec {
            max_turns: Some(2),
            ..Default::default()
        },
    );
    let ctx = ToolCtx {
        working_dir: dir.path().to_path_buf(),
        sandbox: Default::default(),
        engine: Some(Arc::clone(&engine)),
        session_id: None,
    };
    let (err, said) = run(
        &batch(),
        &ctx,
        json!({"tasks": [{"task": "write a, b and c"}]}),
    )
    .await;
    assert!(!err, "a pause is not a failure: {said}");
    assert!(said.contains("1 paused at a limit (item 1"), "{said}");
    assert!(said.contains("0 not merged, 1 paused."), "{said}");
    assert!(
        said.contains("not merged yet (paused at its limit)"),
        "{said}"
    );
    assert!(
        !dir.path().join("a.txt").exists(),
        "nothing merged while paused"
    );
    assert_eq!(worktrees(dir.path()).len(), 1, "the worktree is kept");

    let at = said.find("\"continue\": \"").unwrap() + 13;
    let id = said[at..].split('"').next().unwrap().to_string();
    // Paused again: same id, same kept worktree, still nothing merged.
    let (err, said) = run(&batch(), &ctx, json!({"continue": id})).await;
    assert!(!err, "{said}");
    assert!(said.contains("PAUSED at its turn limit"), "{said}");
    assert!(said.contains(&format!("\"continue\": \"{id}\"")), "{said}");
    assert!(said.contains("It keeps working in its worktree"), "{said}");
    assert!(!dir.path().join("b.txt").exists(), "{said}");
    assert_eq!(worktrees(dir.path()).len(), 1, "the worktree is still kept");

    let (err, said) = run(&batch(), &ctx, json!({"continue": id})).await;
    assert!(!err, "{said}");
    assert!(said.contains("all done"), "{said}");
    assert!(
        said.contains("merge: merged into your tree (4 files)"),
        "{said}"
    );
    for (file, body) in [
        ("a.txt", "a\n"),
        ("b.txt", "b\n"),
        ("c.txt", "c\n"),
        ("d.txt", "d\n"),
    ] {
        assert_eq!(
            std::fs::read_to_string(dir.path().join(file)).unwrap(),
            body,
            "{file}"
        );
    }
    assert!(worktrees(dir.path()).is_empty(), "merged worktree removed");
}
