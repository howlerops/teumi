//! `teumi eval review`: does the reviewer find the bugs this repository once
//! had (see [`crate::bug_cases`])? And `teumi eval climb`: make a prompt better
//! against a score, one change at a time, and keep a change only when it also
//! holds on cases it was not made from.
//!
//! Both cost money, so both need `--max-usd` and stop before it is passed.

use crate::bug_cases::{self, BugCase};
use anyhow::{bail, ensure, Context};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use teumi_core::changes::{self, Checkout};
use teumi_core::review::{self, Focus};
use teumi_core::{estimate_tokens, usage_cost_usd, ActionKind, Engine, SelectRequest, Usage};
use teumi_view::short;
use tokio::io::AsyncWriteExt;

/// Room for one answer of the prompt under test, and for a new prompt.
const ANSWER_TOKENS: u32 = 2_000;
const PROMPT_TOKENS: u32 = 4_000;
/// Fewer cases say nothing about the next one.
const MIN_CASES: usize = 6;
/// Every third case is held out.
const HELD_OUT: usize = 3;
/// Changes in a row that did not help before it stops.
const PLATEAU: u32 = 3;
/// Failed cases the next change is made from, and characters of each part.
const SHOWN: usize = 5;
const SHOWN_CHARS: usize = 1_500;
/// What a finding beside the bug costs a review's score, and at most.
const NOISE: f64 = 0.05;
const MAX_NOISE: f64 = 0.5;
/// Share of the money left one review may use: it stops at the turn that
/// passes its cap, not before it.
const REVIEW_SHARE: f64 = 0.9;

const IMPROVE: &str = "You improve a prompt that is scored on test cases. You get the prompt, \
     cases it does badly on, and changes that were tried and did not help. Find what the failures \
     have in common and make ONE change to the prompt for it. Write rules that hold for cases \
     you have not seen: never put a test case, its answer or its names into the prompt. Keep \
     what works, and keep it short. Reply with one line that starts with `CHANGE: ` and says what \
     you changed and why, then a line `PROMPT:`, then the whole new prompt and nothing after it.";

/// One line of `--cases`.
#[derive(Clone, Debug, Deserialize)]
struct PromptCase {
    input: String,
    #[serde(default)]
    expect: String,
}

/// What is run and scored.
enum Flow {
    /// The prompt answers an input; a command, or the expected words, judge.
    Prompt {
        cases: Vec<PromptCase>,
        judge: Option<String>,
        dir: PathBuf,
    },
    /// The prompt is the project's rules for `/review`; past bugs judge.
    Review { cases: Vec<BugCase>, repo: PathBuf },
}

/// How one case went.
#[derive(Clone, Debug, Default)]
struct Outcome {
    score: f64,
    /// What was asked, wanted and got, for whoever improves the prompt.
    about: String,
}

/// The money: what is left of the limit, and what a call may cost.
struct Purse {
    limit: f64,
    spent: f64,
    /// USD per million tokens, in and out.
    price: (f64, f64),
}

/// The limit is reached: the work so far counts, no more is done.
#[derive(Debug)]
struct Spent;

impl Purse {
    fn left(&self) -> f64 {
        (self.limit - self.spent).max(0.0)
    }

    /// Refuse a call that could cost more than is left.
    fn afford(&self, tokens_in: u64, tokens_out: u32) -> Result<(), Spent> {
        let most =
            (tokens_in as f64 * self.price.0 + f64::from(tokens_out) * self.price.1) / 1_000_000.0;
        if most > self.left() {
            return Err(Spent);
        }
        Ok(())
    }

    fn pay(&mut self, usage: &Usage) {
        self.spent += usage_cost_usd(self.price, usage);
    }
}

/// What the user set.
pub(crate) struct Plan {
    max_usd: f64,
    /// The price of the model that runs, per million tokens in and out.
    price: (f64, f64),
}

impl Plan {
    /// Whatever may run has to have a price, or the limit means nothing.
    pub fn new(engine: &Engine, max_usd: f64) -> anyhow::Result<Self> {
        ensure!(
            max_usd.is_finite() && max_usd > 0.0,
            "--max-usd takes a number of dollars above 0"
        );
        let price = |model: &str| {
            let lookup = engine.config.price_lookup.as_ref();
            lookup.and_then(|price| price(model)).with_context(|| {
                format!("no price is known for {model}, so --max-usd could not be kept")
            })
        };
        let model = engine.selector.select(&SelectRequest {
            task: String::new(),
            action: ActionKind::Chat,
            context_tokens: 0,
            budget_remaining_usd: None,
        });
        if let Some(reviewer) = &engine.config.reviewer {
            let model = &reviewer.model;
            price(model.rsplit("::").next().unwrap_or(model))?;
        }
        Ok(Self {
            max_usd,
            price: price(&model.model)?,
        })
    }

    fn purse(&self) -> Purse {
        Purse {
            limit: self.max_usd,
            spent: 0.0,
            price: self.price,
        }
    }
}

type Outcomes = Result<Outcome, Stop>;

/// Why a case has no score.
enum Stop {
    Spent,
    Failed(anyhow::Error),
}

impl From<Spent> for Stop {
    fn from(_: Spent) -> Self {
        Stop::Spent
    }
}

impl Flow {
    fn len(&self) -> usize {
        match self {
            Flow::Prompt { cases, .. } => cases.len(),
            Flow::Review { cases, .. } => cases.len(),
        }
    }

    /// Run `prompt` on case `at`.
    async fn run(&self, engine: &Engine, purse: &mut Purse, prompt: &str, at: usize) -> Outcomes {
        match self {
            Flow::Prompt { cases, judge, dir } => {
                let case = &cases[at];
                let tokens = estimate_tokens(prompt) + estimate_tokens(&case.input);
                purse.afford(tokens, ANSWER_TOKENS)?;
                let (got, _, usage) = engine
                    .ask_once(prompt, &case.input, ANSWER_TOKENS)
                    .await
                    .map_err(|e| Stop::Failed(e.into()))?;
                purse.pay(&usage);
                let (score, note) = judged(judge.as_deref(), dir, case, &got)
                    .await
                    .map_err(Stop::Failed)?;
                let cut = |text: &str| short(text, SHOWN_CHARS);
                let mut about = format!("Input:\n{}\n\nAnswer:\n{}\n", cut(&case.input), cut(&got));
                if !case.expect.is_empty() {
                    about.push_str(&format!("\nWanted:\n{}\n", cut(&case.expect)));
                }
                if !note.is_empty() {
                    about.push_str(&format!("\nThe judge says: {}\n", cut(&note)));
                }
                Ok(Outcome { score, about })
            }
            Flow::Review { cases, repo } => {
                review_case(engine, purse, repo, &cases[at], prompt).await
            }
        }
    }
}

/// The score of an answer: what the command says, else whether the expected
/// words are in it.
async fn judged(
    judge: Option<&str>,
    dir: &Path,
    case: &PromptCase,
    got: &str,
) -> anyhow::Result<(f64, String)> {
    let Some(judge) = judge else {
        let there = got.to_lowercase().contains(&case.expect.to_lowercase());
        return Ok((f64::from(u8::from(there)), String::new()));
    };
    let mut child = tokio::process::Command::new("bash")
        .args(["-c", judge])
        .current_dir(dir)
        .env("EVAL_INPUT", &case.input)
        .env("EVAL_EXPECT", &case.expect)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        // A judge that reads nothing closes it; that is its business.
        let _ = stdin.write_all(got.as_bytes()).await;
    }
    let out = child.wait_with_output().await?;
    let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let number = said
        .lines()
        .last()
        .and_then(|l| l.trim().parse::<f64>().ok());
    let score = match number {
        Some(number) if number.is_finite() => number.clamp(0.0, 1.0),
        _ => f64::from(u8::from(out.status.success())),
    };
    Ok((score, said))
}

/// Review the change that brought a bug in, with `rules`, and see whether the
/// bug is found. The reviewer reads that commit's files and nothing later.
async fn review_case(
    engine: &Engine,
    purse: &mut Purse,
    repo: &Path,
    case: &BugCase,
    rules: &str,
) -> Outcomes {
    let failed = |said: String| Stop::Failed(anyhow::anyhow!(said));
    let change = changes::read(repo, &case.commit, review::MAX_DIFF_BYTES)
        .await
        .map_err(failed)?;
    let prompt = review::target_review_prompt(&change, rules, "");
    purse.afford(estimate_tokens(&prompt), ANSWER_TOKENS)?;
    let checkout = Checkout::of(repo, &case.commit).await.map_err(failed)?;
    let mut engine = engine.clone();
    engine.config.working_dir = checkout.path().to_path_buf();
    engine.config.max_cost_usd = Some(purse.left() * REVIEW_SHARE);
    let session = engine
        .store
        .create_session("review eval")
        .await
        .map_err(|e| Stop::Failed(e.into()))?;
    let report = teumi_core::subagent::target_review(
        &engine,
        session.id,
        "review eval",
        &prompt,
        Focus::Everything,
        checkout.path(),
        false,
    )
    .await
    .map_err(|e| Stop::Failed(e.into()))?;
    purse.spent += report.spend_usd;
    let (_, findings) = review::parse_independent_review(&report.brief);
    let is_it =
        |f: &&teumi_types::Finding| f.path.as_deref().is_some_and(|p| case.is_at(p, f.line));
    let hits = findings.iter().filter(is_it).count();
    let others = findings.len() - hits;
    let score = match hits {
        0 => 0.0,
        _ => 1.0 - (NOISE * others as f64).min(MAX_NOISE),
    };
    let about = format!(
        "The change: {}\nThe bug it brought in is at {}; a later commit fixed it: \"{}\"\nThe \
         reviewer {} and reported {others} other findings.\nIts reply:\n{}\n",
        change.title,
        case.places(),
        case.subject,
        if hits > 0 { "found it" } else { "missed it" },
        short(&report.brief, SHOWN_CHARS),
    );
    Ok(Outcome { score, about })
}

fn mean(outcomes: &[(usize, Outcome)]) -> f64 {
    if outcomes.is_empty() {
        return 0.0;
    }
    outcomes.iter().map(|(_, o)| o.score).sum::<f64>() / outcomes.len() as f64
}

fn percent(score: f64) -> String {
    format!("{:.0}%", score * 100.0)
}

/// Run `prompt` on `cases`; `None` when the money ran out on the way.
async fn score(
    flow: &Flow,
    engine: &Engine,
    purse: &mut Purse,
    prompt: &str,
    cases: &[usize],
) -> anyhow::Result<Option<Vec<(usize, Outcome)>>> {
    let mut out = Vec::new();
    for at in cases {
        match flow.run(engine, purse, prompt, *at).await {
            Ok(outcome) => out.push((*at, outcome)),
            Err(Stop::Spent) => return Ok(None),
            Err(Stop::Failed(error)) => return Err(error),
        }
    }
    Ok(Some(out))
}

/// What came of a climb.
#[derive(Debug, PartialEq)]
struct Climbed {
    prompt: String,
    /// Scores on the cases changes were made from, and on those held out.
    before: (f64, f64),
    after: (f64, f64),
    kept: u32,
    spent: f64,
    why: &'static str,
}

async fn climb(
    flow: &Flow,
    engine: &Engine,
    plan: &Plan,
    start: &str,
    rounds: u32,
    say: &(dyn Fn(String) + Sync),
) -> anyhow::Result<Climbed> {
    ensure!(
        flow.len() >= MIN_CASES,
        "{} cases are too few to climb on, it takes {MIN_CASES}",
        flow.len()
    );
    let (held, train): (Vec<usize>, Vec<usize>) =
        (0..flow.len()).partition(|at| at % HELD_OUT == HELD_OUT - 1);
    let mut purse = plan.purse();
    const TOO_LITTLE: &str = "--max-usd does not cover one run over all cases";
    let mut best = score(flow, engine, &mut purse, start, &train)
        .await?
        .context(TOO_LITTLE)?;
    let held_now = score(flow, engine, &mut purse, start, &held)
        .await?
        .context(TOO_LITTLE)?;
    let before = (mean(&best), mean(&held_now));
    let (mut prompt, mut now, mut kept) = (start.to_string(), before, 0);
    say(format!(
        "as it is: {} on {} cases, {} on {} held out (${:.2})",
        percent(now.0),
        train.len(),
        percent(now.1),
        held.len(),
        purse.spent
    ));
    let mut useless: Vec<String> = Vec::new();
    let mut in_a_row = 0;
    let mut why = "all rounds are used";
    for round in 1..=rounds {
        if now.0 >= 1.0 {
            why = "nothing is left to improve";
            break;
        }
        if in_a_row == PLATEAU {
            why = "the last changes did not help";
            break;
        }
        let ask = improve_ask(&prompt, &best, &useless);
        let tokens = estimate_tokens(IMPROVE) + estimate_tokens(&ask);
        if purse.afford(tokens, PROMPT_TOKENS).is_err() {
            why = "--max-usd is reached";
            break;
        }
        let (reply, _, usage) = engine.ask_once(IMPROVE, &ask, PROMPT_TOKENS).await?;
        purse.pay(&usage);
        let Some((change, new)) = parse_change(&reply) else {
            in_a_row += 1;
            say(format!("{round}. no new prompt in the reply"));
            continue;
        };
        let Some(on_train) = score(flow, engine, &mut purse, &new, &train).await? else {
            why = "--max-usd is reached";
            break;
        };
        let mut then = (mean(&on_train), now.1);
        let better = then.0 > now.0;
        if better {
            let Some(on_held) = score(flow, engine, &mut purse, &new, &held).await? else {
                why = "--max-usd is reached";
                break;
            };
            then.1 = mean(&on_held);
        }
        let holds = better && then.1 >= now.1;
        let verdict = match (better, holds) {
            (true, true) => "kept",
            (true, false) => "dropped, worse on the held out",
            _ => "dropped, no better",
        };
        say(format!(
            "{round}. {verdict}: {} then {}, held out {} then {}: {} (${:.2})",
            percent(now.0),
            percent(then.0),
            percent(now.1),
            percent(then.1),
            short(&change, 120),
            purse.spent
        ));
        if holds {
            (prompt, best, now) = (new, on_train, then);
            kept += 1;
            in_a_row = 0;
        } else {
            useless.push(change);
            in_a_row += 1;
        }
    }
    Ok(Climbed {
        prompt,
        before,
        after: now,
        kept,
        spent: purse.spent,
        why,
    })
}

fn improve_ask(prompt: &str, outcomes: &[(usize, Outcome)], useless: &[String]) -> String {
    let mut worst: Vec<&Outcome> = outcomes.iter().map(|(_, o)| o).collect();
    worst.sort_by(|a, b| a.score.total_cmp(&b.score));
    let now = if prompt.trim().is_empty() {
        "(empty)"
    } else {
        prompt
    };
    let mut out = format!("The prompt:\n<prompt>\n{now}\n</prompt>\n");
    for outcome in worst.iter().filter(|o| o.score < 1.0).take(SHOWN) {
        let score = percent(outcome.score);
        out.push_str(&format!(
            "\n<case score=\"{score}\">\n{}</case>\n",
            outcome.about
        ));
    }
    if !useless.is_empty() {
        out.push_str("\nTried, and it did not help:\n");
        for change in useless {
            out.push_str(&format!("- {change}\n"));
        }
    }
    out
}

/// `CHANGE: ...`, `PROMPT:` and the new prompt.
fn parse_change(reply: &str) -> Option<(String, String)> {
    let (head, prompt) = reply.split_once("\nPROMPT:")?;
    let change = head
        .lines()
        .find_map(|l| l.trim().strip_prefix("CHANGE:"))?;
    let prompt = prompt.trim();
    (!prompt.is_empty()).then(|| (change.trim().to_string(), format!("{prompt}\n")))
}

/// `teumi eval review`.
pub(crate) async fn run_review(
    engine: Option<(&Engine, &Plan)>,
    repo: &Path,
    cases: usize,
    rules: Option<&Path>,
) -> anyhow::Result<()> {
    let cases = find_cases(repo, cases)?;
    let rules = match rules {
        Some(path) => read(path)?,
        None => review::project_review_rules(repo),
    };
    let Some((engine, plan)) = engine else {
        for case in &cases {
            println!("{}  bug at {}", short(&case.commit, 9), case.places());
            println!(
                "           fixed by {} {}",
                short(&case.fix, 9),
                case.subject
            );
        }
        println!(
            "\n{} past bugs to test the reviewer on. Nothing was run: --max-usd <limit> runs it.",
            cases.len()
        );
        return Ok(());
    };
    let flow = Flow::Review {
        cases: cases.clone(),
        repo: repo.to_path_buf(),
    };
    let mut purse = plan.purse();
    let mut done = Vec::new();
    for (at, case) in cases.iter().enumerate() {
        let outcome = match flow.run(engine, &mut purse, &rules, at).await {
            Ok(outcome) => outcome,
            Err(Stop::Spent) => {
                println!("stopped: --max-usd is reached");
                break;
            }
            // One review that failed says nothing about the others.
            Err(Stop::Failed(error)) => {
                println!("-     {} not reviewed: {error}", short(&case.commit, 9));
                continue;
            }
        };
        println!(
            "{:<5} {} {} (${:.2})",
            if outcome.score > 0.0 { "found" } else { "miss" },
            case.places(),
            short(&case.subject, 80),
            purse.spent
        );
        done.push((at, outcome));
    }
    ensure!(!done.is_empty(), "no review was finished");
    let found = done.iter().filter(|(_, o)| o.score > 0.0).count();
    println!(
        "\nfound {found} of {} past bugs, score {} (${:.2})",
        done.len(),
        percent(mean(&done)),
        purse.spent
    );
    println!("A found bug counts 100%, less 5% for each finding beside it.");
    Ok(())
}

/// `teumi eval climb`.
pub(crate) async fn run_climb(
    engine: &Engine,
    plan: &Plan,
    prompt: &Path,
    from: Source<'_>,
    rounds: u32,
    dir: &Path,
) -> anyhow::Result<()> {
    let flow = match from {
        Source::File { cases, judge } => Flow::Prompt {
            cases: read_cases(&read(cases)?, judge.is_some())?,
            judge: judge.map(String::from),
            dir: dir.to_path_buf(),
        },
        Source::PastBugs(cases) => Flow::Review {
            cases: find_cases(dir, cases)?,
            repo: dir.to_path_buf(),
        },
    };
    // Rules for reviews may well start from nothing.
    let start = match &flow {
        Flow::Review { .. } if !prompt.exists() => String::new(),
        _ => read(prompt)?,
    };
    let done = climb(&flow, engine, plan, &start, rounds, &|line| {
        println!("{line}")
    })
    .await?;
    println!(
        "\n{} of the changes kept; {} to {}, held out {} to {}. Stopped because {} (${:.2}).",
        done.kept,
        percent(done.before.0),
        percent(done.after.0),
        percent(done.before.1),
        percent(done.after.1),
        done.why,
        done.spent
    );
    if done.kept > 0 {
        let out = beside(prompt);
        std::fs::write(&out, &done.prompt).with_context(|| format!("writing {}", out.display()))?;
        println!(
            "The better one is in {}; {} is as it was.",
            out.display(),
            prompt.display()
        );
    }
    Ok(())
}

/// Where the cases of a climb come from.
pub(crate) enum Source<'a> {
    File {
        cases: &'a Path,
        judge: Option<&'a str>,
    },
    PastBugs(usize),
}

/// `prompt.md` -> `prompt.climbed.md`.
fn beside(prompt: &Path) -> PathBuf {
    let stem = prompt.file_stem().unwrap_or_default().to_string_lossy();
    let ext = prompt.extension().map(|e| e.to_string_lossy());
    prompt.with_file_name(match ext {
        Some(ext) => format!("{stem}.climbed.{ext}"),
        None => format!("{stem}.climbed"),
    })
}

fn read(path: &Path) -> anyhow::Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
}

fn find_cases(repo: &Path, most: usize) -> anyhow::Result<Vec<BugCase>> {
    let cases = bug_cases::find(repo, most)?;
    ensure!(
        !cases.is_empty(),
        "no past bug found in this repository's history: it takes commits whose subject says fix \
         or bug, of at most 40 changed lines"
    );
    Ok(cases)
}

fn read_cases(text: &str, judged: bool) -> anyhow::Result<Vec<PromptCase>> {
    let mut out = Vec::new();
    for (at, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let case: PromptCase =
            serde_json::from_str(line).with_context(|| format!("case on line {}", at + 1))?;
        if case.expect.is_empty() && !judged {
            bail!(
                "the case on line {} has no `expect`, and there is no --judge",
                at + 1
            );
        }
        out.push(case);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use teumi_core::testing::{InMemoryStore, MockProvider, StaticSelector};
    use teumi_core::{EngineConfig, ModelProvider, StopReason, ToolRegistry, TurnResponse};

    fn says(text: &str) -> TurnResponse {
        TurnResponse {
            text: text.into(),
            stop_reason: StopReason::EndTurn,
            tool_calls: Vec::new(),
            usage: Usage {
                input_tokens: 1_000,
                output_tokens: 100,
                ..Usage::default()
            },
            provider_blocks: Vec::new(),
        }
    }

    fn engine(script: &[&str]) -> (Engine, Arc<MockProvider>) {
        let script = script.iter().map(|text| says(text)).collect();
        let mock = Arc::new(MockProvider::with_script(script));
        let provider = Arc::clone(&mock) as Arc<dyn ModelProvider>;
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("m", "mock")),
            providers: [("mock".to_string(), provider)].into(),
            tools: Arc::new(ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config: EngineConfig {
                price_lookup: Some(Arc::new(|_: &str| Some((1.0, 10.0)))),
                ..EngineConfig::default()
            },
        };
        (engine, mock)
    }

    fn plan(max_usd: f64) -> Plan {
        Plan {
            max_usd,
            price: (1.0, 10.0),
        }
    }

    fn flow() -> Flow {
        let case = |n: usize| format!("{{\"input\": \"case {n}\", \"expect\": \"yes\"}}\n");
        Flow::Prompt {
            cases: read_cases(&(0..6).map(case).collect::<String>(), false).unwrap(),
            judge: None,
            dir: std::env::temp_dir(),
        }
    }

    #[tokio::test]
    async fn a_change_stays_only_when_it_holds_on_unseen_cases() {
        // Four cases to learn from, two held out.
        let (y, n) = ("Yes.", "no");
        let script = [
            // As it is: 1 of 4, 1 of 2.
            vec![y, n, n, n, y, n],
            // Better on the four, worse on the two.
            vec!["CHANGE: learn them\nPROMPT:\nsecond", y, y, y, n, n, n],
            // Better on both.
            vec!["CHANGE: a rule\nPROMPT:\nthird\nline", y, y, n, n, y, y],
            // No better: the two are not asked.
            vec!["CHANGE: another\nPROMPT:\nfourth", y, n, n, n],
        ]
        .concat();
        let (engine, mock) = engine(&script);
        let done = climb(&flow(), &engine, &plan(1.0), "first\n", 3, &|_| {})
            .await
            .unwrap();
        assert_eq!(done.prompt, "third\nline\n");
        assert_eq!(done.before, (0.25, 0.5));
        assert_eq!(done.after, (0.5, 1.0));
        assert_eq!((done.kept, done.why), (1, "all rounds are used"));
        assert!((done.spent - 0.002 * script.len() as f64).abs() < 1e-9);
        let asked = mock.requests();
        assert_eq!(asked.len(), script.len());
        let improve = &asked[6].messages[0].content;
        assert!(
            improve.contains("case 1") && !improve.contains("case 2"),
            "{improve}"
        );
        let next = &asked[13].messages[0].content;
        assert!(next.contains("- learn them") && next.contains("first"));
    }

    #[tokio::test]
    async fn it_stops_before_the_limit() {
        // One call may cost 0.02 (2,000 tokens out), and does cost 0.002.
        let (engine, mock) = engine(&["no"; 40]);
        let done = climb(&flow(), &engine, &plan(0.025), "first", 9, &|_| {}).await;
        assert!(done.unwrap_err().to_string().contains("--max-usd"));
        assert_eq!(mock.requests().len(), 3);
        let done = climb(&flow(), &engine, &plan(0.04), "first", 9, &|_| {})
            .await
            .unwrap();
        assert_eq!((done.kept, done.why), (0, "--max-usd is reached"));
    }

    #[tokio::test]
    async fn a_review_scores_when_it_finds_the_bug() {
        let repo = crate::bug_cases::tests::repo();
        let cases = bug_cases::find(repo.path(), 5).unwrap();
        let (engine, mock) = engine(&[
            "VERDICT: NEEDS_FIX\nP0 a.rs:4 - reads past the end. Fix: len - 1\nP2 a.rs:90 - x. \
             Fix: y",
            "VERDICT: PASS\nno findings",
        ]);
        let (case, mut purse) = (&cases[0], plan(1.0).purse());
        let dir = repo.path();
        let Ok(found) = review_case(&engine, &mut purse, dir, case, "Look at indexes.").await
        else {
            panic!("no outcome")
        };
        assert!((found.score - 0.95).abs() < 1e-9);
        let asked = &mock.requests()[0].messages[0].content;
        assert!(asked.contains("asks of its reviewers:\nLook at indexes."));
        assert!(asked.contains("v[v.len()]") && !asked.contains("off by one"));
        let Ok(missed) = review_case(&engine, &mut purse, dir, case, "").await else {
            panic!("no outcome")
        };
        assert_eq!(missed.score, 0.0);
        assert!(missed.about.contains("missed it") && missed.about.contains("a.rs:4"));
        assert!(purse.spent > 0.0);
    }

    #[tokio::test]
    async fn a_judge_gives_a_number_or_an_exit_code() {
        let case = PromptCase {
            input: "in".into(),
            expect: "out".into(),
        };
        for (judge, want) in [
            ("read x; test \"$x\" = \"$EVAL_INPUT-$EVAL_EXPECT\"", 1.0),
            ("echo 'half right'; echo 0.5", 0.5),
            ("echo 7", 1.0),
            ("exit 3", 0.0),
        ] {
            let dir = std::env::temp_dir();
            let (score, _) = judged(Some(judge), &dir, &case, "in-out\n").await.unwrap();
            assert_eq!(score, want, "{judge}");
        }
    }
}
