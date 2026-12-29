//! Delegation policy (`[pair] policy = "auto"`), pure half: cheap signals of
//! independent work in tool output, and the one-shot steer text. No I/O.
//!
//! Basis: delegate only where the work splits into independent components
//! (arXiv 2609.19759), and let measured signals, not the model's mood, decide
//! when a batch is worth suggesting (arXiv 2611.33402).
//!
//! Two signals, both read from the output of the tool calls of one turn:
//! - distinct failing test files or modules (cargo, pytest, jest/vitest, go),
//!   and files with compile errors, in the output of a test or build command;
//! - distinct files a search hit (the `grep` tool, or grep/rg in bash).
//!
//! Only the first counts as independent units. Evidence (evals, 2026-12): a
//! batch paid off when the units were separately failing test files (a
//! 12-module bug farm) and did not when the units were many hits of one
//! mechanical pattern (a 95-site port, where one script does it in a turn and
//! delegating cost 4x). So failing units alone can trigger the delegation
//! steer; wide search spread alone never does. A wide, failure-free search
//! gets a one-time steer to do the edit in one pass instead.
//!
//! Spec-aware routing (Partial Routing, arXiv 2611.33402): a file whose top
//! doc comment states rules (must, never, ties, order, invariant, contract)
//! or names a spec file is "contract-heavy". The steer tells the lead to keep
//! such items or to put the contract text in the partner's brief, and the
//! batch result reminds the lead which items touched such files.

use crate::review::is_verification_command;

/// One tool call of the turn and what it printed.
#[derive(Debug, Clone, Copy)]
pub struct Observation<'a> {
    /// Tool name (`bash`, `grep`, ...).
    pub tool: &'a str,
    /// The `command` argument of a `bash` call.
    pub command: Option<&'a str>,
    /// The tool's output text.
    pub output: &'a str,
}

/// What [`extract_signals`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Signals {
    /// Distinct failing test files or modules (first seen first).
    pub failing_units: Vec<String>,
    /// Distinct files a search hit.
    pub search_files: Vec<String>,
}

impl Signals {
    /// Independent units for delegation: the failing test files or modules.
    /// Search spread does not count.
    pub fn units(&self) -> usize {
        self.failing_units.len()
    }

    /// Files a search hit, when that is wide enough to matter and no failing
    /// test units make delegation the better move.
    pub fn wide_search(&self, min_units: usize) -> usize {
        if self.failing_units.len() >= min_units {
            0
        } else {
            self.search_files.len()
        }
    }
}

/// Signals in the tool calls of one turn. A turn with several test runs or
/// searches counts the one with the most units.
pub fn extract_signals(observations: &[Observation<'_>]) -> Signals {
    let mut signals = Signals::default();
    for obs in observations {
        match obs.tool {
            "grep" => keep_larger(&mut signals.search_files, search_hit_files(obs.output)),
            "bash" => {
                let command = obs.command.unwrap_or("");
                if is_search_command(command) {
                    keep_larger(&mut signals.search_files, search_hit_files(obs.output));
                } else if is_verification_command(command) {
                    keep_larger(&mut signals.failing_units, failing_units(obs.output));
                }
            }
            _ => {}
        }
    }
    signals
}

fn keep_larger(slot: &mut Vec<String>, found: Vec<String>) {
    if found.len() > slot.len() {
        *slot = found;
    }
}

/// Whether the first program of any segment is a text search.
fn is_search_command(command: &str) -> bool {
    command
        .split(['\n', ';', '|', '&'])
        .filter_map(|seg| {
            seg.split_whitespace()
                .find(|w| !w.contains('=') && !matches!(*w, "time" | "sudo" | "env"))
        })
        .any(|prog| {
            matches!(
                prog.rsplit('/').next(),
                Some("grep" | "rg" | "ag" | "ack" | "egrep")
            )
        })
}

fn push_unique(out: &mut Vec<String>, item: String) {
    if !item.is_empty() && !out.contains(&item) {
        out.push(item);
    }
}

/// Distinct failing test files or modules in a test or build run's output.
///
/// - cargo: `test a::b::c ... FAILED` counts module `a::b`; a compile error's
///   ` --> src/x.rs:1:2` counts the file.
/// - pytest: `FAILED tests/test_a.py::test_x - ...` and `ERROR tests/x.py`
///   count the file.
/// - jest / vitest: `FAIL src/a.test.ts` counts the file.
/// - go: `FAIL <tab> pkg <tab> 0.1s` counts the package; `./a.go:3:5: msg`
///   counts the file.
/// - tsc: `src/a.ts(1,2): error TS...` counts the file.
pub fn failing_units(output: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in output.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("test ") {
            if let Some(name) = rest.strip_suffix(" ... FAILED") {
                let module = name.rsplit_once("::").map_or(name, |(m, _)| m);
                push_unique(&mut out, module.trim().to_string());
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("--> ") {
            if let Some(file) = file_with_position(rest) {
                push_unique(&mut out, file);
            }
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("FAILED ")
            .or_else(|| line.strip_prefix("ERROR "))
        {
            let token = rest.split_whitespace().next().unwrap_or("");
            let file = token.split("::").next().unwrap_or("");
            if looks_like_path(file) {
                push_unique(&mut out, file.to_string());
            }
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("FAIL ")
            .or_else(|| line.strip_prefix("FAIL\t"))
        {
            let token = rest
                .split([' ', '\t', '>'])
                .find(|t| !t.is_empty())
                .unwrap_or("");
            // jest/vitest name a file; go names a package after `FAIL\t`.
            if looks_like_path(token) || line.starts_with("FAIL\t") {
                push_unique(&mut out, token.to_string());
            }
            continue;
        }
        if let Some((file, _)) = line.split_once("): error TS") {
            if let Some((path, _)) = file.rsplit_once('(') {
                push_unique(&mut out, path.to_string());
            }
            continue;
        }
        if line.contains(" - error TS") {
            if let Some(file) = file_with_position(line) {
                push_unique(&mut out, file);
            }
            continue;
        }
        // go build: `./a.go:3:5: undefined: x`
        if (line.starts_with("./") || line.starts_with("../")) && line.contains(".go:") {
            if let Some(file) = file_with_position(line) {
                push_unique(&mut out, file);
            }
        }
    }
    out
}

/// `src/a.rs:12:5 ...` -> `src/a.rs`.
fn file_with_position(text: &str) -> Option<String> {
    let mut parts = text.splitn(3, ':');
    let file = parts.next()?.trim();
    let line = parts.next()?;
    let line_digits = line.split_whitespace().next().unwrap_or("");
    (looks_like_path(file)
        && !line_digits.is_empty()
        && line_digits.chars().all(|c| c.is_ascii_digit()))
    .then(|| file.to_string())
}

fn looks_like_path(token: &str) -> bool {
    !token.is_empty()
        && !token.contains(char::is_whitespace)
        && (token.contains('/') || token.contains('.'))
        && !token.starts_with("http")
}

/// Distinct files in search output: `path:12: text` lines, `path:text` lines
/// of a recursive grep, and bare paths (`grep -l`).
pub fn search_hit_files(output: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in output.lines() {
        let line = raw.trim_end();
        if line.is_empty() || line.starts_with('[') || line.starts_with("--") {
            continue;
        }
        let head = match line.split_once(':') {
            Some((head, _)) => head,
            None => line,
        };
        if looks_like_path(head) {
            push_unique(&mut out, head.trim_start_matches("./").to_string());
        }
    }
    out
}

// ---- Contract-heavy files (spec-aware routing) -----------------------------

/// A file whose contract the partner's visible tests may not fully cover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractFlag {
    pub path: String,
    /// Short why: `rules: ties, order` or `names SPEC.md`.
    pub why: String,
}

/// Words in a doc comment that mark a stated rule.
const CONTRACT_WORDS: [&str; 14] = [
    "must",
    "never",
    "always",
    "tie",
    "ties",
    "order",
    "ordering",
    "invariant",
    "invariants",
    "contract",
    "stable",
    "fifo",
    "exactly",
    "guarantee",
];

/// A doc comment this long counts as a contract with a single rule word.
const LONG_DOC_BYTES: usize = 300;
/// Files read per scan, and bytes read of each.
const SCAN_MAX_FILES: usize = 16;
const SCAN_READ_BYTES: usize = 8_000;

/// Whether `path` names a spec-like document (`SPEC.md`, `docs/MIGRATION.md`).
fn is_spec_name(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    (name.ends_with(".md") || name.ends_with(".rst"))
        && ["spec", "migration", "contract", "protocol", "design"]
            .iter()
            .any(|word| name.contains(word))
}

/// Flags `path` (with its text `content`) when it is contract-heavy: a spec
/// document, or a source file whose top doc comment holds at least two
/// distinct rule words, one rule word and over 300 bytes, or the name of a
/// spec file. `None` otherwise. Pure.
pub fn contract_heavy(path: &str, content: &str) -> Option<ContractFlag> {
    if is_spec_name(path) {
        return Some(ContractFlag {
            path: path.to_string(),
            why: "spec document".to_string(),
        });
    }
    let head = crate::review::top_doc_comment(content, 3_000);
    if head.is_empty() {
        return None;
    }
    let lower = head.to_ascii_lowercase();
    let mut hits: Vec<&str> = Vec::new();
    for word in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        if let Some(found) = CONTRACT_WORDS.iter().find(|w| **w == word) {
            if !hits.contains(found) {
                hits.push(found);
            }
        }
    }
    if hits.len() >= 2 || (hits.len() == 1 && head.len() >= LONG_DOC_BYTES) {
        let shown: Vec<&str> = hits.iter().take(3).copied().collect();
        return Some(ContractFlag {
            path: path.to_string(),
            why: format!("rules: {}", shown.join(", ")),
        });
    }
    let spec = crate::review::referenced_spec_paths("", &head)
        .into_iter()
        .find(|p| is_spec_name(p))?;
    Some(ContractFlag {
        path: path.to_string(),
        why: format!("names {spec}"),
    })
}

/// File-like tokens in free text (`src/a.rs`, `pqueue.py:12`): a dot with a
/// short non-numeric extension, no URL scheme, no parent step. First mention
/// first, deduplicated.
pub fn path_tokens(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in text.split(|c: char| c.is_whitespace() || "\"'`()[]{},;:<>=|".contains(c)) {
        let token = raw.trim_end_matches(['.', '/']);
        let token = token
            .strip_prefix("a/")
            .or_else(|| token.strip_prefix("b/"))
            .or_else(|| token.strip_prefix("./"))
            .unwrap_or(token);
        let Some((stem, ext)) = token.rsplit_once('.') else {
            continue;
        };
        if stem.is_empty()
            || token.len() > 200
            || ext.is_empty()
            || ext.len() > 6
            || !ext.chars().all(|c| c.is_ascii_alphanumeric())
            || ext.chars().all(|c| c.is_ascii_digit())
            || token.contains("://")
            || token.starts_with(['/', '~', '-'])
            || token.split('/').any(|part| part == "..")
            || token.contains('*')
        {
            continue;
        }
        if !out.iter().any(|seen| seen == token) {
            out.push(token.to_string());
        }
    }
    out
}

/// The contract-heavy files among `paths` (relative to `dir`): each is read
/// (confined to `dir`, symlinks not followed, a missing file skipped) and
/// judged by [`contract_heavy`]. At most 16 files are read.
pub fn scan_contract_files(dir: &std::path::Path, paths: &[String]) -> Vec<ContractFlag> {
    paths
        .iter()
        .take(SCAN_MAX_FILES)
        .filter_map(|path| {
            let text = crate::engine::read_confined_text(dir, path, SCAN_READ_BYTES)?;
            contract_heavy(path, &text)
        })
        .collect()
}

/// The contract-heavy files that free `text` names, found under `dir`.
pub fn contract_files_in_text(dir: &std::path::Path, text: &str) -> Vec<ContractFlag> {
    let mut tokens = path_tokens(text);
    tokens.truncate(3 * SCAN_MAX_FILES);
    scan_contract_files(dir, &tokens)
}

/// The batch-result reminder for pair mode: which items named or reported
/// on contract-heavy files. `items` holds `(item number, flags)`; items
/// without flags are left out by the caller. `None` when nothing is flagged.
pub fn contract_reminder(items: &[(usize, Vec<ContractFlag>)]) -> Option<String> {
    let rows: Vec<String> = items
        .iter()
        .filter(|(_, flags)| !flags.is_empty())
        .take(6)
        .map(|(n, flags)| {
            let files: Vec<String> = flags
                .iter()
                .take(3)
                .map(|f| format!("{} ({})", f.path, f.why))
                .collect();
            format!("item {n}: {}", files.join(", "))
        })
        .collect();
    if rows.is_empty() {
        return None;
    }
    Some(format!(
        "Contract check: {}. The partner ran only the visible tests. Before you finish, read \
         each file's contract and check the change against it, including rules no visible test \
         covers (ordering, ties, limits).",
        rows.join("; ")
    ))
}

/// The steer for `signals`, or `None`. Short on purpose: it is sent once.
/// `agent` is the partner agent's name.
///
/// - At least `min_units` failing test files or modules: suggest a `tasks`
///   batch for the partner.
/// - Otherwise, a search hitting at least `min_units` files: suggest doing a
///   uniform edit in one pass (a script, `sed`, or a bulk replace tool if one
///   exists) rather than delegating it.
/// - Otherwise nothing: search spread alone never suggests delegation.
pub fn steer_message(
    signals: &Signals,
    min_units: usize,
    agent: &str,
    contracts: &[ContractFlag],
) -> Option<String> {
    let units = signals.units();
    let wide = signals.wide_search(min_units);
    if units < min_units || units == 0 {
        if wide >= min_units && wide > 0 {
            return Some(format!(
                "Hint (sent once): your search hit {wide} files. If the same mechanical edit applies \
                 at every site, do it in one pass (a short script, `sed`, or a bulk replace tool if \
                 you have one) and run the check once; delegating a uniform edit costs more than \
                 doing it. If the sites differ in what they need, carry on without a \
                 word about this hint."
            ));
        }
        return None;
    }
    let what = "failing test files or modules";
    let list = &signals.failing_units;
    let shown: Vec<&str> = list.iter().take(4).map(String::as_str).collect();
    let more = if list.len() > shown.len() {
        format!(", and {} more", list.len() - shown.len())
    } else {
        String::new()
    };
    let heavy = if contracts.is_empty() {
        String::new()
    } else {
        let rows: Vec<String> = contracts
            .iter()
            .take(4)
            .map(|c| format!("{} ({})", c.path, c.why))
            .collect();
        format!(" Contract-heavy here: {}.", rows.join(", "))
    };
    Some(format!(
        "Delegation hint (sent once): {units} {what} look independent ({}{more}). If they do not \
         depend on each other, send them in ONE `delegate` call with a `tasks` batch for agent \
         `{agent}`: one task per unit or small group of units, each brief naming its own files \
         and its own check. Keep an item whose files carry explicit contracts (doc-comment \
         rules, SPEC.md) for yourself, or paste that contract text into its brief; send \
         mechanical items to the partner.{heavy} You stay the owner: review the partner's diffs \
         against those contracts before you finish. If the units are coupled, ignore this and \
         carry on.",
        shown.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bash<'a>(command: &'a str, output: &'a str) -> Observation<'a> {
        Observation {
            tool: "bash",
            command: Some(command),
            output,
        }
    }

    #[test]
    fn cargo_failures_count_modules_not_tests() {
        let out = "test a::x::t1 ... FAILED\ntest a::x::t2 ... FAILED\ntest b::t3 ... FAILED\n\
                   test c::ok ... ok\ntest top ... FAILED\n";
        assert_eq!(failing_units(out), vec!["a::x", "b", "top"]);
    }

    #[test]
    fn pytest_jest_go_and_compilers_count_files() {
        let py = "FAILED tests/test_a.py::test_x - assert\nFAILED tests/test_a.py::test_y\nERROR tests/test_b.py\n";
        assert_eq!(
            failing_units(py),
            vec!["tests/test_a.py", "tests/test_b.py"]
        );
        let js = " FAIL  src/a.test.ts\n FAIL src/b.test.ts > suite > case\n PASS src/c.test.ts\n";
        assert_eq!(failing_units(js), vec!["src/a.test.ts", "src/b.test.ts"]);
        let go = "--- FAIL: TestX (0.00s)\nFAIL\texample.com/p/a\t0.01s\nFAIL\texample.com/p/b\t0.02s\nFAIL\n";
        assert_eq!(
            failing_units(go),
            vec!["example.com/p/a", "example.com/p/b"]
        );
        let rust = "error[E0425]: cannot find value\n  --> src/x.rs:12:5\n   |\nerror: x\n  --> src/y.rs:3:1\n  --> src/x.rs:40:2\n";
        assert_eq!(failing_units(rust), vec!["src/x.rs", "src/y.rs"]);
        let ts = "src/a.ts(3,5): error TS2304: x\nsrc/b.ts(1,1): error TS2304: y\n";
        assert_eq!(failing_units(ts), vec!["src/a.ts", "src/b.ts"]);
        let gob = "./a.go:3:5: undefined: x\n./b.go:9:1: bad\n";
        assert_eq!(failing_units(gob), vec!["./a.go", "./b.go"]);
    }

    #[test]
    fn clean_output_has_no_units() {
        assert!(failing_units("test a ... ok\ntest result: ok. 3 passed\n").is_empty());
        assert!(failing_units("").is_empty());
    }

    #[test]
    fn search_output_counts_distinct_files() {
        let grep_tool =
            "src/a.rs:3: let x = old();\nsrc/a.rs:9: old()\nsrc/b.rs:1: old\n./c.rs:2: old\n";
        assert_eq!(
            search_hit_files(grep_tool),
            vec!["src/a.rs", "src/b.rs", "c.rs"]
        );
        let files_only = "src/a.rs\nsrc/b.rs\n";
        assert_eq!(search_hit_files(files_only), vec!["src/a.rs", "src/b.rs"]);
        assert!(search_hit_files("no matches\n").is_empty());
        assert!(search_hit_files("[capped at 50 matches]\n").is_empty());
    }

    #[test]
    fn extract_reads_tool_and_bash_observations() {
        let hits = "a.rs:1: x\nb.rs:1: x\nc.rs:1: x\n";
        let failing = "FAILED t/a.py::x\nFAILED t/b.py::y\n";
        let obs = [
            Observation {
                tool: "grep",
                command: None,
                output: hits,
            },
            bash("rg -n old src", "d.rs:1: x\n"),
            bash("pytest -x", failing),
            bash("ls", "FAILED t/zzz.py::x\n"),
            Observation {
                tool: "read",
                command: None,
                output: hits,
            },
        ];
        let s = extract_signals(&obs);
        assert_eq!(s.search_files, vec!["a.rs", "b.rs", "c.rs"]);
        assert_eq!(s.failing_units, vec!["t/a.py", "t/b.py"]);
        assert_eq!(s.units(), 2, "only failing units count toward delegation");
        assert_eq!(s.wide_search(3), 3);
        assert_eq!(
            s.wide_search(2),
            0,
            "failing units already make it a delegation case"
        );
    }

    #[test]
    fn steer_needs_enough_units() {
        let few = Signals {
            failing_units: vec!["a".into(); 5],
            search_files: vec![],
        };
        assert_eq!(steer_message(&few, 6, "partner", &[]), None);
        assert_eq!(steer_message(&Signals::default(), 0, "partner", &[]), None);
        let many = Signals {
            failing_units: (0..7).map(|i| format!("m{i}")).collect(),
            search_files: vec![],
        };
        let text = steer_message(&many, 6, "partner", &[]).unwrap();
        assert!(text.contains("7 failing test files or modules"), "{text}");
        assert!(text.contains("m0, m1, m2, m3, and 3 more"), "{text}");
        assert!(text.contains("`tasks` batch") && text.contains("`partner`"));
        assert!(text.contains("review the partner's diffs against those contracts"));
        assert!(text.contains("mechanical items to the partner"));
        assert!(!text.contains("Contract-heavy here"));
        assert!(text.len() < 1_000, "{} chars", text.len());
    }

    #[test]
    fn search_spread_alone_never_suggests_delegation() {
        let s = Signals {
            failing_units: vec!["a".into()],
            search_files: (0..8).map(|i| format!("f{i}.rs")).collect(),
        };
        let text = steer_message(&s, 6, "partner", &[]).unwrap();
        assert!(
            !text.contains("`delegate`") && !text.contains("tasks"),
            "{text}"
        );
        assert!(text.contains("your search hit 8 files"), "{text}");
        assert!(text.contains("one pass"), "{text}");
        // Below the threshold there is nothing to say.
        let few = Signals {
            failing_units: vec![],
            search_files: (0..5).map(|i| format!("f{i}.rs")).collect(),
        };
        assert_eq!(steer_message(&few, 6, "partner", &[]), None);
    }

    #[test]
    fn failing_units_win_over_a_wider_search() {
        let s = Signals {
            failing_units: (0..7).map(|i| format!("m{i}")).collect(),
            search_files: (0..40).map(|i| format!("f{i}.rs")).collect(),
        };
        let text = steer_message(&s, 6, "partner", &[]).unwrap();
        assert!(text.contains("7 failing test files or modules"), "{text}");
        assert!(text.contains("`tasks` batch"), "{text}");
        assert!(!text.contains("one pass"), "{text}");
    }
}

#[cfg(test)]
mod contract_tests {
    use super::*;

    const PQUEUE: &str = "//! A priority queue.\n//!\n//! Contract: `pop` returns the smallest priority first; items with equal\n//! priority come out in insertion order (FIFO ties). It must never panic.\n\npub struct Pq;\n";

    #[test]
    fn a_doc_comment_with_rules_is_contract_heavy() {
        let flag = contract_heavy("src/pqueue.rs", PQUEUE).unwrap();
        assert_eq!(flag.path, "src/pqueue.rs");
        assert!(flag.why.starts_with("rules: "), "{}", flag.why);
        assert!(flag.why.contains("contract"), "{}", flag.why);
    }

    #[test]
    fn mechanical_files_are_not_flagged() {
        assert_eq!(
            contract_heavy("src/a.rs", "//! Helpers.\n\nfn f() {}\n"),
            None
        );
        assert_eq!(contract_heavy("src/b.rs", "fn f() {}\n"), None);
        // One rule word in a short comment is not enough.
        assert_eq!(
            contract_heavy("src/c.rs", "//! Items are ordered.\n\nfn f() {}\n"),
            None
        );
        assert_eq!(contract_heavy("README.md", "# Title\n"), None);
    }

    #[test]
    fn one_rule_word_in_a_long_comment_or_a_spec_name_counts() {
        let long = format!(
            "//! {}\n//! It must hold.\n\nfn f() {{}}\n",
            "x ".repeat(160)
        );
        assert!(contract_heavy("src/d.rs", &long).is_some());
        let named = "//! Parser. Grammar in docs/SPEC.md.\n\nfn f() {}\n";
        let flag = contract_heavy("src/p.rs", named).unwrap();
        assert_eq!(flag.why, "names docs/SPEC.md");
        let py = "\"\"\"Queue.\n\nMust be stable: ties keep insertion order.\n\"\"\"\nx = 1\n";
        assert!(contract_heavy("q.py", py).is_some());
    }

    #[test]
    fn spec_documents_are_heavy_by_name() {
        assert_eq!(
            contract_heavy("docs/MIGRATION.md", "x").unwrap().why,
            "spec document"
        );
        assert!(contract_heavy("SPEC.md", "").is_some());
        assert!(contract_heavy("notes.md", "").is_none());
    }

    #[test]
    fn path_tokens_pick_files_out_of_prose() {
        let text = "Fix src/pqueue.rs:12 and `tests/test_q.py`, see ./SPEC.md. Version 1.2.3 at https://x.io/a.html (a/lib.rs)";
        assert_eq!(
            path_tokens(text),
            vec!["src/pqueue.rs", "tests/test_q.py", "SPEC.md", "lib.rs"]
        );
    }

    #[test]
    fn scanning_reads_only_files_inside_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/pq.rs"), PQUEUE).unwrap();
        std::fs::write(dir.path().join("src/plain.rs"), "fn f() {}\n").unwrap();
        let flags = contract_files_in_text(
            dir.path(),
            "edit src/pq.rs, src/plain.rs, src/missing.rs and ../outside.rs",
        );
        assert_eq!(flags.len(), 1);
        assert_eq!(flags[0].path, "src/pq.rs");
    }

    #[test]
    fn the_steer_names_contract_heavy_files() {
        let s = Signals {
            failing_units: (0..8).map(|i| format!("f{i}.rs")).collect(),
            search_files: vec![],
        };
        let flag = ContractFlag {
            path: "f1.rs".into(),
            why: "rules: ties, order".into(),
        };
        let text = steer_message(&s, 6, "partner", &[flag]).unwrap();
        assert!(
            text.contains("Contract-heavy here: f1.rs (rules: ties, order)."),
            "{text}"
        );
        assert!(text.contains("Keep an item whose files carry explicit contracts"));
    }

    #[test]
    fn the_batch_reminder_lists_flagged_items_only() {
        let flag = |p: &str| ContractFlag {
            path: p.into(),
            why: "rules: ties".into(),
        };
        assert_eq!(contract_reminder(&[(1, vec![]), (2, vec![])]), None);
        let text = contract_reminder(&[
            (1, vec![]),
            (2, vec![flag("src/pq.rs")]),
            (3, vec![flag("a.py")]),
        ])
        .unwrap();
        assert!(
            text.starts_with(
                "Contract check: item 2: src/pq.rs (rules: ties); item 3: a.py (rules: ties)."
            ),
            "{text}"
        );
        assert!(!text.contains("item 1"));
        assert!(text.contains("visible tests"));
    }
}
