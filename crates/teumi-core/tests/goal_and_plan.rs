//! Goals (`/goal`), the review of a plan (`[review] plan`), and what an
//! approved plan means for the checks at the end of the work.

use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use teumi_core::plan_review::PlanReview;
use teumi_core::testing::{InMemoryStore, StaticSelector};
use teumi_core::{
    ApprovalMode, ApprovalPolicy, Engine, EngineConfig, ModelProvider, Phase, Result, SessionEvent,
    StopReason, Tool, ToolCall, ToolCtx, ToolOutcome, ToolRegistry, ToolSpec, TurnRequest,
    TurnResponse, Usage,
};
use teumi_types::goal::GoalEnd;
use teumi_types::{PlanItem, APPROVED_PLAN_TASK, PLAN_SUFFIX};

/// Answers the lead from its script, and each reader by its own words.
#[derive(Default)]
struct Models {
    lead: Mutex<VecDeque<TurnResponse>>,
    judge: Mutex<VecDeque<&'static str>>,
    /// What the reader answers whose system prompt holds the first words.
    readers: Vec<(&'static str, &'static str)>,
    asked: Mutex<Vec<Arc<TurnRequest>>>,
}

const JUDGE: &str = "You check whether a goal is met";
const READER: &str = "You read a plan before anybody builds from it";

#[async_trait]
impl ModelProvider for Models {
    fn id(&self) -> &str {
        "mock"
    }

    async fn turn(&self, request: Arc<TurnRequest>) -> Result<TurnResponse> {
        self.asked.lock().unwrap().push(Arc::clone(&request));
        if request.system.starts_with(JUDGE) {
            return Ok(say(self
                .judge
                .lock()
                .unwrap()
                .pop_front()
                .expect("a verdict")));
        }
        if request.system.starts_with(READER) {
            let own = |(words, _): &&(&str, &str)| request.system.contains(*words);
            let reply = self.readers.iter().find(own).map(|(_, reply)| *reply);
            return Ok(say(reply.unwrap_or("VERDICT: PASS")));
        }
        let next = self.lead.lock().unwrap().pop_front();
        Ok(next.expect("a turn of the lead"))
    }
}

impl Models {
    fn asked_by(&self, system: &str) -> Vec<Arc<TurnRequest>> {
        let mut all = self.asked.lock().unwrap().clone();
        all.retain(|r| r.system.starts_with(system));
        all
    }

    /// The last message of each request of the lead.
    fn told(&self) -> Vec<String> {
        let all = self.asked.lock().unwrap();
        let lead = all.iter().filter(|r| !r.system.starts_with("You check"));
        let lead = lead.filter(|r| !r.system.starts_with("You read a plan"));
        lead.map(|r| r.messages.last().unwrap().content.clone())
            .collect()
    }
}

fn say(text: &str) -> TurnResponse {
    TurnResponse {
        text: text.into(),
        stop_reason: StopReason::EndTurn,
        tool_calls: Vec::new(),
        usage: Usage::default(),
        provider_blocks: Vec::new(),
    }
}

fn call(name: &str, arguments: serde_json::Value) -> TurnResponse {
    TurnResponse {
        stop_reason: StopReason::ToolUse,
        tool_calls: vec![ToolCall {
            id: format!("{name}-{}", arguments.to_string().len()),
            name: name.into(),
            arguments,
        }],
        ..say("")
    }
}

fn write(path: &str) -> TurnResponse {
    call("write", serde_json::json!({ "path": path }))
}

/// `plan` with these steps; one that begins with `+` is done.
fn plan(steps: &[&str]) -> TurnResponse {
    call("plan", serde_json::json!({ "steps": steps }))
}

struct Fake(&'static str);

#[async_trait]
impl Tool for Fake {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.0.into(),
            description: self.0.into(),
            parameters: serde_json::json!({ "type": "object" }),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolCtx) -> Result<ToolOutcome> {
        if self.0 == "plan" {
            let items = items(args["steps"].as_array().unwrap());
            let (engine, id) = (ctx.engine.as_ref().unwrap(), ctx.session_id.unwrap());
            engine
                .store
                .append(id, &SessionEvent::Plan { items })
                .await?;
        }
        Ok(ToolOutcome::ok("ok"))
    }
}

fn items(steps: &[serde_json::Value]) -> Vec<PlanItem> {
    let item = |step: &serde_json::Value| {
        let text = step.as_str().unwrap();
        PlanItem {
            text: text.trim_start_matches('+').into(),
            done_criteria: format!("a test shows {}", text.trim_start_matches('+')),
            status: if text.starts_with('+') {
                "done"
            } else {
                "pending"
            }
            .into(),
        }
    };
    steps.iter().map(item).collect()
}

fn engine(models: Models, config: EngineConfig) -> (Engine, Arc<Models>) {
    let models = Arc::new(models);
    let mut tools = ToolRegistry::new();
    for name in ["write", "plan", "read", "grep", "glob"] {
        tools.register(Arc::new(Fake(name)));
    }
    let provider = Arc::clone(&models) as Arc<dyn ModelProvider>;
    let engine = Engine {
        selector: Arc::new(StaticSelector::new("m", "mock")),
        providers: [("mock".to_string(), provider)].into(),
        tools: Arc::new(tools),
        store: Arc::new(InMemoryStore::default()),
        config: EngineConfig {
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                ..ApprovalPolicy::default()
            },
            ..config
        },
    };
    (engine, models)
}

fn lead(turns: Vec<TurnResponse>) -> Models {
    Models {
        lead: Mutex::new(turns.into()),
        ..Models::default()
    }
}

fn judged(turns: Vec<TurnResponse>, verdicts: &[&'static str]) -> Models {
    Models {
        judge: Mutex::new(verdicts.iter().copied().collect()),
        ..lead(turns)
    }
}

async fn notes(engine: &Engine, id: teumi_core::SessionId) -> Vec<String> {
    let events = engine.store.load(id).await.unwrap();
    let note = |event| match event {
        SessionEvent::Progress { text } => Some(text),
        _ => None,
    };
    events.into_iter().filter_map(note).collect()
}

#[tokio::test]
async fn a_goal_goes_on_until_a_reviewer_agrees() {
    let turns = vec![
        write("a.rs"),
        say("I made a start."),
        write("b.rs"),
        say("All of it.\nGOAL COMPLETE"),
        write("c.rs"),
        say("Now with ties.\n\n**GOAL COMPLETE**"),
    ];
    let verdicts = [
        "VERDICT: NEEDS_FIX\n- no test for ties. Seen: b.rs:1",
        "VERDICT: PASS",
    ];
    let (engine, models) = engine(judged(turns, &verdicts), EngineConfig::default());
    let run = engine.run_task("/goal all tests pass").await.unwrap();

    assert_eq!(run.goal, Some(GoalEnd::Met));
    assert_eq!(run.answer, "Now with ties.");
    let told = models.told();
    assert!(told[0].starts_with("Goal for this work: all tests pass\n"));
    assert!(told[2].starts_with("Goal not reported as met: all tests pass\n"));
    assert!(told[4].starts_with("Goal check: not met yet."));
    assert!(told[4].contains("- no test for ties. Seen: b.rs:1\n"));
    // The reviewer starts with nothing of the conversation.
    let judges = models.asked_by(JUDGE);
    assert_eq!((judges.len(), judges[1].messages.len()), (2, 1));
    assert!(judges[1].messages[0]
        .content
        .contains("## The goal\nall tests pass"));
    // It is over: the next message is not held to it.
    assert_eq!(engine.store.saved_goal(run.session_id), None);
    let met = "Goal met: a reviewer who had not seen the work checked it.";
    assert_eq!(notes(&engine, run.session_id).await, [met]);
    models.lead.lock().unwrap().push_back(say("Hi."));
    let next = engine.run_task_resuming(run.session_id, "thanks").await;
    assert_eq!(next.unwrap().goal, None);
    assert_eq!(models.told()[6], "Goal for this work: none any more.");
}

/// The fault this replaces: words alone ended a goal.
#[tokio::test]
async fn a_claim_with_nothing_behind_it_does_not_end_a_goal() {
    let claim = || say("All tests pass. \nGOAL COMPLETE");
    let turns = vec![claim(), claim(), claim(), claim()];
    let no = "VERDICT: NEEDS_FIX\n- the tests were never run";
    let (engine, _) = engine(judged(turns, &[no; 4]), EngineConfig::default());
    let run = engine.run_task("/goal all tests pass").await.unwrap();
    assert_eq!(run.goal, Some(GoalEnd::NoProgress(3)));
    // It stays set, so that the user can say what to do.
    let kept = engine.store.saved_goal(run.session_id);
    assert_eq!(kept.as_deref(), Some("all tests pass"));
}

#[tokio::test]
async fn a_goal_ends_when_it_needs_the_user_or_its_rounds_are_up() {
    let turns = vec![say("I can't sign in.\nGOAL BLOCKED: the password")];
    let (blocked, _) = engine(lead(turns), EngineConfig::default());
    let run = blocked.run_task("/goal it is live").await.unwrap();
    assert_eq!(run.goal, Some(GoalEnd::Blocked("the password".into())));
    assert_eq!(
        run.answer,
        "I can't sign in.\nI need you for this: the password"
    );
    assert!(blocked.store.saved_goal(run.session_id).is_some());

    let turns = (0..3).flat_map(|n| [write(&format!("{n}.rs")), say("More to do.")]);
    let config = EngineConfig {
        goal_rounds: 3,
        ..EngineConfig::default()
    };
    let (rounds, _) = engine(lead(turns.collect()), config);
    let run = rounds.run_task("/goal it is done").await.unwrap();
    assert_eq!(run.goal, Some(GoalEnd::Rounds(3, vec![])));
}

#[tokio::test]
async fn a_goal_holds_in_a_session_opened_again_but_not_for_a_question() {
    let turns = vec![say("Which one?\nGOAL BLOCKED: which file")];
    let (engine, models) = engine(judged(turns, &["VERDICT: PASS"]), EngineConfig::default());
    let id = engine.run_task("/goal it builds").await.unwrap().session_id;

    models.lead.lock().unwrap().push_back(say("Two files."));
    let asked = engine
        .run_task_resuming(id, "How many files are there?")
        .await;
    let asked = asked.unwrap();
    assert_eq!((asked.goal, asked.answer.as_str()), (None, "Two files."));

    let more = [write("a.rs"), say("Built.\nGOAL COMPLETE")];
    models.lead.lock().unwrap().extend(more);
    let run = engine.run_task_resuming(id, "a.rs").await.unwrap();
    assert_eq!(run.goal, Some(GoalEnd::Met));
    // It was told once, and still stands in the conversation.
    let last = models.told().pop().unwrap();
    assert_eq!(last, "ok");
}

#[tokio::test]
async fn goals_are_for_the_lead_and_not_for_a_plan() {
    let config = EngineConfig {
        phase: Phase::Plan,
        goal: Some("it is fast".into()),
        ..EngineConfig::default()
    };
    let turns = vec![plan(&["measure it"]), say("That is the plan.")];
    let (engine, _) = engine(lead(turns), config);
    let run = engine.run_task("make it fast").await.unwrap();
    assert_eq!(run.goal, None);
    let kept = engine.store.saved_goal(run.session_id);
    assert_eq!(kept.as_deref(), Some("it is fast"));
}

fn reviewed(setting: PlanReview, phase: Phase) -> EngineConfig {
    EngineConfig {
        plan_review: setting,
        phase,
        ..EngineConfig::default()
    }
}

const FOUND: [(&str, &str); 2] = [
    (
        "word by word",
        "VERDICT: NEEDS_FIX\n- step 2: no undo. Change: add it\n? Should old links work?",
    ),
    ("callers and tests", "VERDICT: PASS"),
];

const BIG: [&str; 4] = [
    "add the table",
    "write the import",
    "add the page",
    "test it",
];

#[tokio::test]
async fn readers_look_at_a_plan_and_the_planner_updates_it() {
    let updated = [
        "add the table",
        "import with undo",
        "add the page",
        "test it",
    ];
    let models = Models {
        readers: FOUND.to_vec(),
        ..lead(vec![
            plan(&BIG),
            say("Here is the plan."),
            plan(&updated),
            say("The plan now has an undo. Should old links work?"),
        ])
    };
    let (engine, models) = engine(models, reviewed(PlanReview::Auto, Phase::Plan));
    let task = format!("import the list {PLAN_SUFFIX}");
    let run = engine.run_task(&task).await.unwrap();

    assert!(run.answer.starts_with("The plan now has an undo."));
    let readers = models.asked_by(READER);
    assert_eq!(readers.len(), 3);
    let shown = &readers[0].messages[0].content;
    assert!(shown.starts_with("## The request\nimport the list\n\n## The plan\n1. [pending] add"));
    let tools = |r: &TurnRequest| r.tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(tools(&readers[0]), ["glob", "grep", "read"]);
    let told = models.told();
    assert!(told[2].starts_with("Plan review:"), "{}", told[2]);
    assert!(told[2].contains("- step 2: no undo. Change: add it\n"));
    assert!(told[2].contains("? Should old links work?\n"));
    // The recorded plan is the updated one.
    let events = engine.store.load(run.session_id).await.unwrap();
    let mut plans = events.iter().filter_map(|event| match event {
        SessionEvent::Plan { items } => Some(items),
        _ => None,
    });
    assert_eq!(plans.next_back().unwrap()[1].text, "import with undo");

    // An answer to the question changes the plan without a second review.
    let answer = [plan(&updated), say("Then they do.")];
    models.lead.lock().unwrap().extend(answer);
    engine
        .run_task_resuming(run.session_id, "yes, they should")
        .await
        .unwrap();
    assert_eq!(models.asked_by(READER).len(), 3);
}

#[tokio::test]
async fn a_simple_plan_is_left_alone_unless_all_are_reviewed() {
    let small = || lead(vec![plan(&["fix the typo"]), say("That is it.")]);
    for (setting, readers) in [
        (PlanReview::Auto, 0),
        (PlanReview::Off, 0),
        (PlanReview::Always, 3),
    ] {
        let (engine, models) = engine(small(), reviewed(setting, Phase::Plan));
        let run = engine.run_task("fix the typo").await.unwrap();
        assert_eq!(models.asked_by(READER).len(), readers, "{setting:?}");
        let note = match readers {
            0 => vec![],
            _ => vec!["Plan review: nothing to change.".to_string()],
        };
        assert_eq!(notes(&engine, run.session_id).await, note);
    }
}

#[tokio::test]
async fn a_plan_made_while_building_is_reviewed_before_the_first_change() {
    let models = Models {
        readers: FOUND.to_vec(),
        ..lead(vec![
            plan(&BIG),
            plan(&BIG),
            write("a.rs"),
            plan(&BIG),
            say("Done."),
        ])
    };
    let (engine, models) = engine(models, reviewed(PlanReview::Auto, Phase::Build));
    engine.run_task("import the list").await.unwrap();
    assert_eq!(models.asked_by(READER).len(), 3);
    // It comes with the plan as it stands, before the next turn.
    let next = models.asked.lock().unwrap()[4].clone();
    let mut said = next.messages.iter().rev().take(2);
    assert!(said.any(|m| m.content.contains("Then go on with the work.")));
}

#[tokio::test]
async fn a_review_by_hand_needs_a_plan_and_no_setting() {
    let models = Models {
        readers: FOUND.to_vec(),
        ..lead(vec![plan(&["fix it"]), say("The plan."), say("Unchanged.")])
    };
    let (engine, models) = engine(models, reviewed(PlanReview::Off, Phase::Plan));
    let none = engine.run_task("/review plan").await.unwrap();
    assert!(none.answer.starts_with("There is no plan to review yet."));
    let id = engine.run_task("fix it").await.unwrap().session_id;
    let run = engine
        .run_task_resuming(id, "/review plan the undo")
        .await
        .unwrap();
    assert_eq!(run.answer, "Unchanged.");
    let readers = models.asked_by(READER);
    assert_eq!(readers.len(), 3);
    let shown = &readers[0].messages[0].content;
    assert!(shown.contains("## The request\nfix it\n"), "{shown}");
    assert!(shown.contains("The user asks you to look at: the undo"));
}

/// The words that start an approved plan say nothing of the work. The checks
/// at its end go by the request behind it and by the plan's own criteria.
#[tokio::test]
async fn an_approved_plan_is_checked_against_its_request_and_criteria() {
    let turns = vec![plan(&["add x"]), say("The plan.")];
    let config = EngineConfig {
        self_check_on_finish: true,
        ..reviewed(PlanReview::Auto, Phase::Plan)
    };
    let (mut engine, models) = engine(judged(turns, &["VERDICT: PASS"]), config);
    let task = format!("add x to the export {PLAN_SUFFIX}");
    let id = engine.run_task(&task).await.unwrap().session_id;

    engine.config.phase = Phase::Build;
    engine.config.live = Default::default();
    engine
        .store
        .save_goal(id, Some("x is exported".into()))
        .unwrap();
    let work = [
        write("a.rs"),
        write("b.rs"),
        say("Added.\nGOAL COMPLETE"),
        plan(&["+add x"]),
        say("All steps are marked."),
    ];
    models.lead.lock().unwrap().extend(work);
    let yes = format!("{APPROVED_PLAN_TASK} Keep it small.");
    let run = engine.run_task_resuming(id, &yes).await.unwrap();
    assert_eq!(
        (run.goal, run.answer.as_str()),
        (Some(GoalEnd::Met), "Added.")
    );
    // The open step came back once.
    let told = models.told();
    let open = "Before finishing: these steps of your plan are still open:\n- add x\n";
    assert_eq!(told.iter().filter(|t| t.starts_with(open)).count(), 1);
    let judge = &models.asked_by(JUDGE)[0].messages[0].content;
    assert!(
        judge.contains("## What was asked\nadd x to the export\n"),
        "{judge}"
    );
    assert!(judge.contains("[pending] add x (done: a test shows add x)"));
    assert!(judge.contains("Keep it small."));
}

#[tokio::test]
async fn the_self_check_goes_by_the_plan_of_the_run() {
    let turns = vec![
        plan(&["+add x"]),
        write("a.rs"),
        write("b.rs"),
        say("Added."),
        say("All good."),
    ];
    let config = EngineConfig {
        self_check_on_finish: true,
        ..EngineConfig::default()
    };
    let (engine, models) = engine(lead(turns), config);
    let run = engine.run_task("add x").await.unwrap();
    assert_eq!(run.answer, "Added.");
    let ask = models.told().pop().unwrap();
    assert!(ask.starts_with("Before finishing: silently re-check the ORIGINAL request"));
    assert!(
        ask.contains("1. [done] add x (done: a test shows add x)\n"),
        "{ask}"
    );
    assert!(ask.contains("write its sentence beside each answer"));
    assert!(ask.contains("took out something useful because a list"));
}

/// Planning that ended in questions, and a "go ahead" that answers none: the
/// plan is recorded before the work, and gets its review there.
#[tokio::test]
async fn a_go_ahead_without_a_plan_records_one_and_has_it_reviewed() {
    let turns = vec![say("Which colours may a note have?")];
    let (mut engine, models) = engine(lead(turns), reviewed(PlanReview::Auto, Phase::Plan));
    let id = engine.run_task("notes get a colour").await.unwrap();
    let id = id.session_id;
    engine.config.phase = Phase::Build;
    engine.config.live = Default::default();
    let steps = [
        "any colour",
        "old notes are grey",
        "print as today",
        "test it",
    ];
    let work = [plan(&steps), write("a.rs"), say("Built.")];
    models.lead.lock().unwrap().extend(work);
    let run = engine.run_task_resuming(id, "go ahead").await.unwrap();
    assert_eq!(run.answer, "Built.");

    let told = models.told();
    assert!(told[1].starts_with("Phase: build"), "{}", told[1]);
    assert!(told[1].contains("No plan was recorded."), "{}", told[1]);
    // Once it is there, nobody asks for it any more.
    assert!(told[2].contains("any colour") && !told[2].contains("No plan was"));
    let readers = models.asked_by(READER);
    assert_eq!(readers.len(), 3);
    let shown = &readers[0].messages[0].content;
    assert!(shown.contains("notes get a colour"), "{shown}");

    // The next message is work like any other.
    models.lead.lock().unwrap().push_back(say("Sure."));
    engine.run_task_resuming(id, "thanks").await.unwrap();
    assert!(!models.told().pop().unwrap().contains("No plan was"));
}

/// A plan that was built is no plan for what is planned next.
#[tokio::test]
async fn planning_after_a_finished_plan_asks_as_the_first_time() {
    let turns = vec![plan(&["+add x"]), say("Done.")];
    let (mut engine, models) = engine(lead(turns), EngineConfig::default());
    let id = engine.run_task("add x").await.unwrap().session_id;
    engine.config.phase = Phase::Plan;
    engine.config.live = Default::default();
    models.lead.lock().unwrap().push_back(say("Which y?"));
    engine.run_task_resuming(id, "now y").await.unwrap();
    let told = models.told().pop().unwrap();
    assert!(told.contains("Then ask the user everything else"), "{told}");
}

/// A reviewer looks at the goal once it is claimed, and a run that waits for
/// the user has nothing to claim: the lead does not look again on its own.
#[tokio::test]
async fn a_goal_needs_no_self_check() {
    let config = EngineConfig {
        self_check_on_finish: true,
        ..EngineConfig::default()
    };
    let turns = vec![
        write("a.rs"),
        write("b.rs"),
        say("Two of three.\nGOAL BLOCKED: the price of the lamp"),
    ];
    let (engine, models) = engine(judged(turns, &["VERDICT: PASS"]), config);
    let run = engine.run_task("/goal all prices are in").await.unwrap();
    assert!(matches!(run.goal, Some(GoalEnd::Blocked(_))));
    let more = [write("a.rs"), write("b.rs"), say("All in.\nGOAL COMPLETE")];
    models.lead.lock().unwrap().extend(more);
    let run = engine.run_task_resuming(run.session_id, "it is 3900");
    assert_eq!(run.await.unwrap().goal, Some(GoalEnd::Met));
    let told = models.told();
    assert!(!told.iter().any(|t| t.starts_with("Before finishing:")));
}

/// Whether work goes by a spec is read off what the user wrote. A plan that
/// says to bring a README up to date is no such word.
#[tokio::test]
async fn the_files_a_plan_names_do_not_make_it_go_by_a_spec() {
    for (asked, checks) in [("add x", 0), ("add x as SPEC.md says", 1)] {
        let steps = ["add x", "say so in README.md"];
        let (mut engine, models) = engine(
            lead(vec![plan(&steps), say("Plan.")]),
            reviewed(PlanReview::Off, Phase::Plan),
        );
        engine.config.spec_checks = teumi_core::SpecChecks::Auto;
        let id = engine.run_task(asked).await.unwrap().session_id;
        engine.config.phase = Phase::Build;
        engine.config.live = Default::default();
        let work = [
            write("a.rs"),
            plan(&["+add x", "+say so in README.md"]),
            say("Added."),
            say("Rules hold."),
        ];
        models.lead.lock().unwrap().extend(work);
        engine.run_task_resuming(id, "go ahead").await.unwrap();
        let told = models.told();
        let spec = told.iter().filter(|t| t.starts_with("Spec check:"));
        assert_eq!(spec.count(), checks, "{asked}: {told:?}");
    }
}
