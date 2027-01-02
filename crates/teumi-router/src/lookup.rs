//! What counts as a clear look-up: the only messages the picker gives to the
//! cheap model by itself.
//!
//! The two mistakes don't weigh the same. A look-up on the strong model costs
//! a few cents; hard work on the cheap model costs the user a second round. So
//! a message has to show that it only wants to know something: it begins like a
//! look-up, is short, and holds no word of work or judgment. All others, and
//! every language the lists don't know, stay with the strong model.

/// A longer message says more than one thing.
const MAX_CHARS: usize = 200;

/// What people say before they come to the point.
const OPENERS: &[&str] = &[
    "hey", "hi", "hello", "morning", "ok", "okay", "so", "and", "also", "now", "then", "please",
    "pls", "just", "quickly", "quick", "question", "sorry", "sry", "thanks", "thx", "btw",
];

/// How a look-up begins. A `*` stands for any one word. "Show a spinner" is a
/// feature, so `show` needs a word after it that points to something there.
const STARTS: &[&str] = &[
    "where",
    "who",
    "when",
    "which",
    "what",
    "what's",
    "whats",
    "list",
    "show me",
    "show us",
    "show the",
    "show all",
    "show my",
    "show our",
    "print the",
    "print all",
    "display the",
    "display all",
    "count",
    "find",
    "grep",
    "search",
    "read",
    "open",
    "summarize",
    "summarise",
    "describe",
    "tell me",
    "look up",
    "how many",
    "how much",
    "how long",
    "how big",
    "how old",
    "how often",
    "is there",
    "are there",
    "do we have",
    "do we use",
    "does this * use",
    "does it use",
    "did anyone",
    "did we",
    "give me the",
    "give me a list",
    "give me a summary",
    "what is",
    "remind me",
    "how do i run",
    "how do we run",
    "how do i start",
    "how do we start",
];

/// Words that ask for a change, a cause or a judgment, whatever the sentence
/// begins with. A `*` at the end stands for the rest of the word.
const WORK: &[&str] = &[
    // change something
    "add",
    "adapt",
    "adjust",
    "apply",
    "build",
    "change",
    "clean*",
    "convert",
    "correct*",
    "create",
    "delete",
    "drop",
    "extend",
    "extract",
    "fix*",
    "handle",
    "implement*",
    "improve*",
    "insert",
    "make",
    "merge",
    "migrate",
    "move",
    "optimi*",
    "patch",
    "port*ing",
    "put",
    "refactor*",
    "remove",
    "rename",
    "repair*",
    "replace",
    "resolve",
    "restore",
    "revert",
    "rewrite",
    "simplify",
    "solve",
    "sort",
    "split",
    "swap",
    "switch",
    "turn",
    "undo",
    "update",
    "upgrade",
    "write",
    // find a cause
    "because",
    "broke*",
    "bug*",
    "cause*",
    "crash*",
    "debug*",
    "deadlock*",
    "error-prone",
    "fail*",
    "fault*",
    "flaky",
    "happen*",
    "hang*",
    "investigate",
    "issue*",
    "leak*",
    "problem*",
    "race*",
    "reason*",
    "slow*",
    "strange",
    "weird",
    "why",
    "wrong*",
    // judge something
    "advice",
    "advise",
    "affect*",
    "allowed",
    "approach*",
    "assum*",
    "bad",
    "best",
    "better",
    "break*",
    "compare",
    "consider*",
    "could",
    "danger*",
    "design*",
    "doesn't",
    "duplicat*",
    "edge",
    "forget*",
    "forgot*",
    "good",
    "if",
    "impact*",
    "incorrect*",
    "instead",
    "isn't",
    "aren't",
    "lose",
    "lost",
    "mean*",
    "miss*",
    "need*",
    "odd",
    "off",
    "opinion",
    "plan*",
    "prefer*",
    "propose*",
    "recommend*",
    "redundant",
    "review*",
    "right",
    "risk*",
    "safe*",
    "secur*",
    "should*",
    "skip*",
    "structure*",
    "suggest*",
    "suspicious",
    "think",
    "trade*",
    "unsafe",
    "unused",
    "unnecessary",
    "vulnerab*",
    "without",
    "worst",
    "worth",
    "would",
];

/// "What did you change" and "don't change anything" ask for no change.
fn no_order(words: &[&str], at: usize) -> bool {
    words[at] == "change"
        && (at >= 1 && words[at - 1] == "don't" || at >= 2 && words[at - 2] == "did")
}

/// Whether `text` clearly asks to look something up and nothing else.
pub fn is_clear_lookup(text: &str) -> bool {
    let text = text.trim();
    if text.chars().count() > MAX_CHARS || text.contains('\n') {
        return false;
    }
    let words = words(&unquoted(text));
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let asked = after_openers(&words);
    STARTS.iter().any(|start| begins(asked, start))
        && !(0..asked.len())
            .any(|at| !no_order(asked, at) && WORK.iter().any(|work| is(asked[at], work)))
}

/// The text without what stands in quotes or backticks: a name there says
/// nothing about what is asked.
fn unquoted(text: &str) -> String {
    let mut out = String::new();
    let mut open: Option<char> = None;
    for c in text.chars() {
        match open {
            Some(end) if c == end => open = None,
            Some(_) => {}
            None => match c {
                '"' | '`' => open = Some(c),
                '\u{201c}' => open = Some('\u{201d}'),
                _ => out.push(c),
            },
        }
    }
    out
}

fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace('\u{2019}', "'")
        .split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '-'))
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// The words after greetings and "could you".
fn after_openers<'a>(mut words: &'a [&'a str]) -> &'a [&'a str] {
    loop {
        words = match words {
            ["could" | "can" | "would" | "will", "you" | "u", rest @ ..] => rest,
            [first, rest @ ..] if OPENERS.contains(first) => rest,
            _ => return words,
        };
    }
}

fn begins(words: &[&str], start: &str) -> bool {
    let mut words = words.iter();
    start
        .split(' ')
        .all(|part| words.next().is_some_and(|w| part == "*" || *w == part))
}

fn is(word: &str, pattern: &str) -> bool {
    match pattern.split_once('*') {
        Some((head, tail)) => {
            word.len() >= head.len() + tail.len() && word.starts_with(head) && word.ends_with(tail)
        }
        None => word == pattern,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_only_wants_to_know_something_is_a_look_up() {
        for text in [
            "where are the env vars read",
            "Hey, could you show me the last ten commits?",
            "ok and which files did you change",
            "find the config parser",
            "how many crates are in the workspace",
            "which commit was called \"refactor the billing module\"?",
            "what does parse_date do? don't change anything",
        ] {
            assert!(is_clear_lookup(text), "{text}");
        }
    }

    #[test]
    fn work_judgment_and_doubt_stay_with_the_strong_model() {
        for text in [
            "implement rate limiting",
            "could you please fix the login",
            "find the bug in parser.go",
            "show me what's wrong with this query",
            "which index is missing for this query",
            "what would break if ids became strings",
            "find the old helper and remove it",
            "make the upload resumable",
            "show a spinner while it loads",
            "yes",
            "the second one",
            "修复登录页面的崩溃问题",
            "Behebe den Fehler beim Speichern",
            "",
            "can two people book the same seat?",
            "where is it read?\nAnd put a cache in front of it",
        ] {
            assert!(!is_clear_lookup(text), "{text}");
        }
    }

    #[test]
    fn a_long_message_is_no_clear_look_up() {
        assert!(!is_clear_lookup(&format!(
            "where is {}",
            "x".repeat(MAX_CHARS)
        )));
    }
}
