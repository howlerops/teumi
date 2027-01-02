//! R3 — the learned router: a hashing-vectorizer over character 3-grams
//! with per-tier centroids, seeded from a bundled labeled corpus. Avengers-Pro
//! methodology (embed → score → route) with zero dependencies, zero downloads,
//! and deterministic behavior — the offline stand-in for the embedder router
//! (Phase 3 residual: swap the hashing embedder for a real ONNX embedder
//! behind the same seam).
//!
//! Design notes:
//! - Character 3-grams (not words) make routing robust to inflection and
//!   typos ("summraize" still lands near "summarize").
//! - The FNV-1a hash spreads 3-grams over 512 buckets; collision noise is
//!   averaged out by the corpus.
//! - It is a second opinion on the rules ([`crate::lookup`]), never the only
//!   word for the cheap model: 342 messages it had not learned from showed it
//!   sending most hard work there (evals/PERFORMANCE.md, The model picker).
//!   The cheap model needs the rules' yes and no clear "strong" from here.
//!   What neither is sure of runs on the strong model, marked as not
//!   confident, so that a `[judge]` or `[kev]` is asked.

use std::sync::Arc;
use teumi_core::{ActionKind, ModelChoice, ModelSelector, SelectRequest};

use crate::catalog::{lookup, Tier};
use crate::selector::{message_tier, HeuristicSelector};

const BUCKETS: usize = 512;
/// Cosine-margin below which the centroids have no opinion.
const MARGIN: f32 = 0.04;

/// FNV-1a (32-bit) — tiny, dependency-free, good enough spread for n-grams.
fn fnv1a(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &b in bytes {
        hash ^= b as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// The embedding seam (Phase 5d X2): every learned-router decision flows
/// through this trait, so swapping the dependency-free hashing embedder for
/// a real one (ONNX MiniLM-class behind a future feature) is a single
/// constructor change — corpus centroids recompute per embedder.
pub trait Embedder: Send + Sync {
    fn embed(&self, text: &str) -> Vec<f32>;
}

/// The default embedder: L2-normalized hashed char-3-grams. Deterministic,
/// dependency-free, and good enough that the eval set scores 100%.
#[derive(Clone, Debug, Default)]
pub struct HashingEmbedder;

impl Embedder for HashingEmbedder {
    fn embed(&self, text: &str) -> Vec<f32> {
        embed_hashing(text)
    }
}

/// Embed `text` as an L2-normalized hashed char-3-gram vector.
pub fn embed(text: &str) -> Vec<f32> {
    embed_hashing(text)
}

fn embed_hashing(text: &str) -> Vec<f32> {
    let mut v = vec![0.0f32; BUCKETS];
    let normalized: String = format!(" {} ", text.to_lowercase())
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == ' ')
        .collect();
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() >= 3 {
        for gram in chars.windows(3) {
            let s: String = gram.iter().collect();
            v[(fnv1a(s.as_bytes()) as usize) % BUCKETS] += 1.0;
        }
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in &mut v {
            *x /= norm;
        }
    }
    v
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// The bundled labeled corpus: `[cheap]` examples are mechanical work
/// (search/list/read/summarize), `[strong]` examples are judgment work
/// (implement/refactor/fix/plan/design). `eval_*` sections are held out from
/// centroid fitting — they are what `teumi router eval` scores.
const CORPUS_TOML: &str = include_str!("corpus.toml");

#[derive(serde::Deserialize, Debug, Clone)]
struct Corpus {
    #[serde(default)]
    cheap: Vec<Labeled>,
    #[serde(default)]
    strong: Vec<Labeled>,
    #[serde(default)]
    eval_cheap: Vec<Labeled>,
    #[serde(default)]
    eval_strong: Vec<Labeled>,
}

#[derive(serde::Deserialize, Debug, Clone)]
struct Labeled {
    text: String,
}

fn centroid_with(examples: &[String], embedder: &dyn Embedder) -> Vec<f32> {
    let mut sum = vec![0.0f32; BUCKETS];
    for text in examples {
        for (i, x) in embedder.embed(text).iter().enumerate() {
            sum[i] += x;
        }
    }
    let norm = sum.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in &mut sum {
            *x /= norm;
        }
    }
    sum
}

fn corpus() -> &'static Corpus {
    use std::sync::OnceLock;
    static CORPUS: OnceLock<Corpus> = OnceLock::new();
    CORPUS.get_or_init(|| toml::from_str(CORPUS_TOML).expect("bundled routing corpus must parse"))
}

/// The learned selector: nearest-centroid over the configured embedder beside
/// the rules of [`HeuristicSelector`], which also owns the budget, override and
/// overflow rules.
#[derive(Clone)]
pub struct LearnedRouter {
    inner: HeuristicSelector,
    embedder: Arc<dyn Embedder>,
    /// Per-instance centroids: recomputed for whichever embedder is active.
    centroids: std::sync::OnceLock<(Vec<f32>, Vec<f32>)>,
}

impl std::fmt::Debug for LearnedRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LearnedRouter")
            .field("embedder", &"configured")
            .finish()
    }
}

impl LearnedRouter {
    pub fn new(inner: HeuristicSelector) -> Self {
        Self {
            inner,
            embedder: Arc::new(HashingEmbedder),
            centroids: std::sync::OnceLock::new(),
        }
    }

    fn centroids(&self) -> &(Vec<f32>, Vec<f32>) {
        self.centroids.get_or_init(|| {
            let c = corpus();
            let cheap: Vec<String> = c.cheap.iter().map(|l| l.text.clone()).collect();
            let strong: Vec<String> = c.strong.iter().map(|l| l.text.clone()).collect();
            (
                centroid_with(&cheap, self.embedder.as_ref()),
                centroid_with(&strong, self.embedder.as_ref()),
            )
        })
    }

    /// Decide a tier from the corpus centroids. `None` = too close to call
    /// (margin below [`MARGIN`]).
    pub fn decide(&self, text: &str) -> Option<(Tier, f32, f32)> {
        let v = self.embedder.embed(text);
        let (cheap_c, strong_c) = self.centroids();
        let cheap_score = cosine(&v, cheap_c);
        let strong_score = cosine(&v, strong_c);
        let tier = if cheap_score >= strong_score {
            Tier::Cheap
        } else {
            Tier::Strong
        };
        let margin = (cheap_score - strong_score).abs();
        (margin >= MARGIN).then_some((tier, cheap_score, strong_score))
    }
}

impl LearnedRouter {
    /// The model for a message, from its words alone.
    fn by_message(&self, req: &SelectRequest) -> ModelChoice {
        if let Some(choice) = self.inner.pre_tier(req) {
            return choice;
        }
        let (rules, why) = message_tier(&req.task);
        let learned = self.decide(&req.task);
        let heard = match learned {
            Some((tier, cheap, strong)) => {
                format!("learned: cos(cheap)={cheap:.3} cos(strong)={strong:.3} → {tier:?}")
            }
            None => format!("learned: margin below {MARGIN}"),
        };
        let sure_strong = matches!(learned, Some((Tier::Strong, ..)));
        let tier = if sure_strong { Tier::Strong } else { rules };
        let mut choice = self
            .inner
            .select_with_tier(req, tier, format!("{heard}; {why}"));
        choice.confident = sure_strong || rules == Tier::Cheap;
        choice
    }
}

impl ModelSelector for LearnedRouter {
    /// The engine's own mechanical work (a helper's search, a summary) and a
    /// judge's verdict name their action, and that decides.
    fn select(&self, req: &SelectRequest) -> ModelChoice {
        match req.action {
            ActionKind::Chat => self.by_message(req),
            _ => self.inner.select(req),
        }
    }

    fn select_step(&self, req: &SelectRequest) -> ModelChoice {
        self.by_message(req)
    }

    fn fixed(&self) -> Option<(String, String)> {
        self.inner.fixed()
    }
}

/// The held-out eval set (R4): (text, expected tier) pairs, never used for
/// centroid fitting.
pub fn eval_set() -> Vec<(String, Tier)> {
    let c = corpus();
    let mut out: Vec<(String, Tier)> = Vec::new();
    for l in &c.eval_cheap {
        out.push((l.text.clone(), Tier::Cheap));
    }
    for l in &c.eval_strong {
        out.push((l.text.clone(), Tier::Strong));
    }
    out
}

/// Outcome of one eval example (R4 / `teumi router eval`).
#[derive(Debug)]
pub struct EvalCase {
    pub text: String,
    pub expected: Tier,
    pub chosen: Tier,
    pub reason: String,
}

impl EvalCase {
    pub fn correct(&self) -> bool {
        self.expected == self.chosen
    }
}

/// Score `selector` against the held-out eval set.
pub fn run_eval(selector: &dyn ModelSelector) -> Vec<EvalCase> {
    eval_set()
        .into_iter()
        .map(|(text, expected)| {
            let choice = selector.select(&SelectRequest {
                task: text.clone(),
                action: ActionKind::Chat,
                context_tokens: 1_000,
                budget_remaining_usd: None,
            });
            let chosen = match lookup(&choice.model) {
                Some(info) => info.tier,
                None => Tier::Strong,
            };
            EvalCase {
                text,
                expected,
                chosen,
                reason: choice.reason,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedding_is_deterministic_and_normalized() {
        let a = embed("implement rate limiting");
        let b = embed("implement rate limiting");
        assert_eq!(a, b, "same text, same vector");
        let norm: f32 = a.iter().map(|x| x * x).sum();
        assert!((norm - 1.0).abs() < 1e-4, "L2-normalized: {norm}");
    }

    #[test]
    fn similar_texts_have_high_cosine() {
        let a = embed("summarize the readme");
        let b = embed("summarize the readme file");
        let c = embed("implement rate limiting");
        assert!(cosine(&a, &b) > 0.5, "similar: {}", cosine(&a, &b));
        assert!(
            cosine(&a, &c) < cosine(&a, &b),
            "dissimilar text must score lower"
        );
    }

    #[test]
    fn eval_accuracy_at_least_ninety_percent() {
        let router = LearnedRouter::new(HeuristicSelector::default());
        let cases = run_eval(&router);
        assert!(!cases.is_empty(), "eval set must not be empty");
        let correct = cases.iter().filter(|c| c.correct()).count();
        let accuracy = correct as f64 / cases.len() as f64;
        assert!(
            accuracy >= 0.90,
            "eval accuracy {accuracy:.0}% ({correct}/{}): {:?}",
            cases.len(),
            cases.iter().filter(|c| !c.correct()).collect::<Vec<_>>()
        );
    }

    fn request(task: &str, action: ActionKind) -> SelectRequest {
        SelectRequest {
            task: task.to_string(),
            action,
            context_tokens: 1_000,
            budget_remaining_usd: None,
        }
    }

    #[test]
    fn what_nobody_is_sure_of_runs_on_the_strong_model_and_may_be_judged() {
        let router = LearnedRouter::new(HeuristicSelector::default());
        // Deliberately tier-neutral text.
        let choice = router.select(&request("asdf qwerty zzzz", ActionKind::Chat));
        assert_eq!(lookup(&choice.model).unwrap().tier, Tier::Strong);
        assert!(!choice.confident, "{}", choice.reason);
        assert!(
            choice.reason.starts_with("learned: margin below"),
            "{}",
            choice.reason
        );
    }

    #[test]
    fn centroids_alone_never_pick_the_cheap_model() {
        let router = LearnedRouter::new(HeuristicSelector::default());
        let text = "find the bug in parser.go";
        assert!(matches!(router.decide(text), Some((Tier::Cheap, ..))));
        let choice = router.select(&request(text, ActionKind::Chat));
        assert_eq!(lookup(&choice.model).unwrap().tier, Tier::Strong);
    }

    /// A judge's verdict, a helper's search and a summary come as an action.
    /// The router used to read the message again and answer by that.
    #[test]
    fn a_named_action_decides_whatever_the_message_says() {
        let router = LearnedRouter::new(HeuristicSelector::default());
        for task in [
            "find the bug in parser.go",
            "implement rate limiting",
            "list the files",
        ] {
            for (action, tier) in [
                (ActionKind::Search, Tier::Cheap),
                (ActionKind::Summarize, Tier::Cheap),
                (ActionKind::Plan, Tier::Strong),
                (ActionKind::Edit, Tier::Strong),
            ] {
                let choice = router.select(&request(task, action));
                let got = lookup(&choice.model).unwrap().tier;
                assert_eq!(got, tier, "{task} {action:?}: {}", choice.reason);
            }
        }
    }

    #[test]
    fn a_message_keeps_its_model_for_all_its_steps() {
        let router = LearnedRouter::new(HeuristicSelector::default());
        for task in [
            "where is the config read",
            "make the upload resumable",
            "find the bug",
        ] {
            let first = router.select_step(&request(task, ActionKind::Chat)).model;
            for action in [ActionKind::Search, ActionKind::Edit, ActionKind::Chat] {
                assert_eq!(router.select_step(&request(task, action)).model, first);
            }
        }
    }

    #[test]
    fn every_eval_example_routes_to_expected_tier() {
        // The product claim: whatever the path (confident centroid or
        // heuristic fallback), the FINAL decision matches the label.
        let router = LearnedRouter::new(HeuristicSelector::default());
        for case in run_eval(&router) {
            assert!(
                case.correct(),
                "expected {:?}, chose {:?} ({}): {}",
                case.expected,
                case.chosen,
                case.reason,
                case.text
            );
        }
    }

    #[test]
    fn most_eval_examples_are_confident_centroid_calls() {
        // The fallback exists for the weird tail; if MOST examples need it,
        // the corpus is too thin to claim "learned" routing.
        let router = LearnedRouter::new(HeuristicSelector::default());
        let decided = eval_set()
            .iter()
            .filter(|(text, _)| router.decide(text).is_some())
            .count();
        let total = eval_set().len();
        assert!(
            decided * 100 / total >= 70,
            "only {decided}/{total} eval examples clear the margin — corpus too thin"
        );
    }
}
