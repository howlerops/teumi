//! Cut corners in what a run changed (`[verify] corners`): code left
//! unfinished, tests switched off or taken out, checks silenced. Found by
//! reading the lines the run added, without a model call; the finish gate
//! sends the agent back to them once.

use crate::rewind::changed_since_last_prompt;
use crate::SessionEvent;
use std::collections::HashMap;
use std::path::Path;
use teumi_types::closing::SHORTCUTS_PREFIX;

/// Places named in one message.
const MOST: usize = 12;
/// Characters of a line shown.
const LINE_CHARS: usize = 100;
/// Lines below a mark that may say why it is there.
const NEXT_LINES: usize = 5;

/// Files whose lines are read. Prose may well say TODO.
const CODE: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "py", "go", "java", "kt", "kts", "swift", "rb",
    "php", "c", "h", "cc", "cpp", "hpp", "cs", "scala", "sh", "bash", "zsh", "vue", "svelte", "ex",
    "exs", "lua", "dart", "zig", "sql",
];

/// Lowercase marks in an added line, and what they say.
const MARKS: &[(&str, &[&str])] = &[
    (
        "not finished",
        &[
            "todo!(",
            "unimplemented!(",
            "notimplementederror",
            "notimplementedexception",
            "not implemented",
            "not yet implemented",
        ],
    ),
    (
        "a test that does not run",
        &[
            "#[ignore",
            "it.skip(",
            "test.skip(",
            "describe.skip(",
            "xit(",
            "xdescribe(",
            "it.only(",
            "test.only(",
            "describe.only(",
            "pytest.mark.skip",
            "pytest.mark.xfail",
            "unittest.skip",
            "t.skip(",
            "@disabled",
            "@ignore",
        ],
    ),
    (
        "a check switched off",
        &[
            "#[allow(",
            "eslint-disable",
            "@ts-ignore",
            "@ts-nocheck",
            "@ts-expect-error",
            "# type: ignore",
            "# noqa",
            "pylint: disable",
            "//nolint",
            "@suppresswarnings",
            "rubocop:disable",
            "biome-ignore",
        ],
    ),
    (
        "an error thrown away",
        &[
            "except: pass",
            "catch {}",
            "catch (e) {}",
            "catch (_) {}",
            "catch (err) {}",
            "|| true",
        ],
    ),
];

/// The same in a comment, where they mean what they say.
const COMMENT_MARKS: &[&str] = &[
    "todo",
    "fixme",
    "xxx",
    "hack",
    "for now",
    "placeholder",
    "in a real implementation",
    "in production,",
    "simplified version",
    "existing code",
    "rest of the code",
    "rest unchanged",
];

/// How a test starts, by language family.
const TESTS: &[&str] = &[
    "#[test]",
    "#[tokio::test",
    "def test_",
    "it(",
    "test(",
    "func test",
];

/// One place that looks like a shortcut.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Corner {
    /// `path:line`, or `path`.
    at: String,
    /// The line, when one is meant.
    line: Option<String>,
    why: String,
}

/// What the last prompt's run changed that looks like a shortcut.
pub(crate) fn find(
    events: &[SessionEvent],
    working_dir: &Path,
    commands: &[String],
) -> Vec<Corner> {
    let mut found = Vec::new();
    let mut changed = changed_since_last_prompt(events, working_dir);
    changed.retain(|(path, ..)| is_code(path));
    renamed(&mut changed);
    for (path, before, after) in changed {
        in_file(&path, &before, after.as_deref(), &mut found);
    }
    for command in commands.iter().filter(|c| c.contains("--no-verify")) {
        found.push(Corner {
            at: "a command".into(),
            line: Some(shown(command)),
            why: "it skipped the repository's checks".into(),
        });
    }
    found
}

/// Whether a file holds code, by its name.
pub(crate) fn is_code(path: &str) -> bool {
    let known = Path::new(path).extension().and_then(|e| e.to_str());
    known.is_some_and(|e| CODE.contains(&e.to_ascii_lowercase().as_str()))
}

/// A file that is gone and a new one that holds most of its words are one
/// file with another name: what the old one held stood there before.
fn renamed(changed: &mut Vec<(String, String, Option<String>)>) {
    let gone = |(_, before, after): &(String, String, Option<String>)| {
        after.is_none() && !before.trim().is_empty()
    };
    while let Some((old, new)) = changed
        .iter()
        .enumerate()
        .filter(|(_, file)| gone(file))
        .find_map(|(old, (_, before, _))| {
            let new = changed.iter().position(|(_, was, now)| {
                was.is_empty() && now.as_ref().is_some_and(|now| alike(before, now))
            })?;
            Some((old, new))
        })
    {
        changed[new].1 = std::mem::take(&mut changed[old].1);
        changed.remove(old);
    }
}

/// Whether at least half of the words of either text are in the other one
/// too, as often: the share at which git calls it a rename. Words and not
/// lines, since a rename often goes through every line.
fn alike(a: &str, b: &str) -> bool {
    let words = |text: &str| {
        let mut count: HashMap<String, usize> = HashMap::new();
        let split = text.split(|c: char| !c.is_alphanumeric());
        for word in split.filter(|word| !word.is_empty()) {
            *count.entry(word.to_string()).or_default() += 1;
        }
        count
    };
    let (a, b) = (words(a), words(b));
    let both = |(word, n): (&String, &usize)| b.get(word).map_or(0, |m| *n.min(m));
    let shared: usize = a.iter().map(both).sum();
    let most = a.values().sum::<usize>().max(b.values().sum());
    most > 0 && shared * 2 >= most
}

fn in_file(path: &str, before: &str, after: Option<&str>, found: &mut Vec<Corner>) {
    let after_text = after.unwrap_or_default();
    let gone = tests(before).saturating_sub(tests(after_text));
    if gone > 0 {
        let count = if gone == 1 {
            "a test".into()
        } else {
            format!("{gone} tests")
        };
        found.push(Corner {
            at: path.into(),
            line: None,
            why: match after {
                Some(_) => format!("{count} fewer than before"),
                None => format!("deleted, with {count} in it"),
            },
        });
    }
    // Lines that were there before are not this run's, wherever they stand.
    let mut old: HashMap<&str, usize> = HashMap::new();
    for line in before.lines() {
        *old.entry(line.trim()).or_default() += 1;
    }
    for (i, line) in after_text.lines().enumerate() {
        let line = line.trim();
        if let Some(left) = old.get_mut(line).filter(|left| **left > 0) {
            *left -= 1;
            continue;
        }
        let next = || after_text.lines().skip(i + 1).take(NEXT_LINES);
        let rightly = only_line_length(line) || expects_an_error(path, line, next());
        if let Some(why) = mark(line).filter(|_| !rightly) {
            found.push(Corner {
                at: format!("{path}:{}", i + 1),
                line: Some(shown(line)),
                why: why.into(),
            });
        }
    }
}

/// Whether all that a line switches off is the rule on its length, as beside
/// a long link: a matter of form.
fn only_line_length(line: &str) -> bool {
    const FORM: &[&str] = &[
        "e501",
        "w505",
        "line-too-long",
        "max-len",
        "layout/linelength",
    ];
    let lower = line.to_lowercase();
    let rules = [
        "# noqa:",
        "pylint: disable=",
        "rubocop:disable",
        "eslint-disable-line",
        "eslint-disable-next-line",
    ]
    .iter()
    .find_map(|start| lower.split_once(start));
    let Some((code, rules)) = rules else {
        return false;
    };
    // What follows the rules is a reason (`-- a link`, `# a link`).
    let rules = rules.split(" -- ").next().unwrap_or_default();
    let rules = rules.split('#').next().unwrap_or_default();
    let rules = rules.trim().trim_end_matches("*/");
    let mut rules = rules
        .split([',', ' '])
        .filter(|rule| !rule.is_empty())
        .peekable();
    rules.peek().is_some() && rules.all(|rule| FORM.contains(&rule)) && mark(code).is_none()
}

/// Whether `@ts-expect-error` stands in a test above a call that has to fail:
/// the wrong type is what is tested. Beside anything else it hides one.
fn expects_an_error<'a>(path: &str, line: &str, next: impl Iterator<Item = &'a str>) -> bool {
    const FAILS: &[&str] = &[
        "tothrow",
        ".throws(",
        ".rejects",
        "assertthrows",
        "expecterror",
    ];
    let path = path.to_lowercase();
    let in_a_test = path.contains("test") || path.contains("spec");
    if !in_a_test || !line.to_lowercase().contains("@ts-expect-error") {
        return false;
    }
    // The statement below it, up to where it ends.
    let mut open = true;
    next.take_while(|line| std::mem::replace(&mut open, !line.trim_end().ends_with(';')))
        .any(|line| {
            let line = line.to_lowercase();
            FAILS.iter().any(|fails| line.contains(fails))
        })
}

fn mark(line: &str) -> Option<&'static str> {
    let lower = line.to_lowercase();
    let known = MARKS
        .iter()
        .find(|(_, marks)| marks.iter().any(|mark| stands(&lower, mark)));
    if let Some((why, _)) = known {
        return Some(why);
    }
    let comment = ["//", "# ", "/*", "<!--", "-- "]
        .iter()
        .filter_map(|start| lower.find(start))
        .min()
        .map(|at| &lower[at..])
        .or_else(|| lower.starts_with("* ").then_some(lower.as_str()))?;
    COMMENT_MARKS
        .iter()
        .any(|mark| has_word(comment, mark))
        .then_some("a comment that says it is not finished")
}

/// `mark` in `text`, not as the end of a longer word (`exit(` is no `xit(`).
fn stands(text: &str, mark: &str) -> bool {
    let word = mark.starts_with(char::is_alphanumeric);
    text.match_indices(mark)
        .any(|(at, _)| !word || !text[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_'))
}

/// `mark` in `text`, not inside a longer word.
fn has_word(text: &str, mark: &str) -> bool {
    text.match_indices(mark).any(|(at, _)| {
        let outside = |c: Option<char>| !c.is_some_and(char::is_alphanumeric);
        outside(text[..at].chars().next_back()) && outside(text[at + mark.len()..].chars().next())
    })
}

fn tests(text: &str) -> usize {
    text.lines()
        .filter(|line| {
            let line = line.trim_start().to_lowercase();
            TESTS.iter().any(|start| line.starts_with(start))
        })
        .count()
}

pub(crate) fn shown(line: &str) -> String {
    let mut line: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((cut, _)) = line.char_indices().nth(LINE_CHARS) {
        line.truncate(cut);
        line.push_str("...");
    }
    line
}

/// The places, one line each.
pub(crate) fn lines(found: &[Corner]) -> Vec<String> {
    let one = |corner: &Corner| match &corner.line {
        Some(line) => format!("{}: {}: `{line}`", corner.at, corner.why),
        None => format!("{}: {}", corner.at, corner.why),
    };
    let mut lines: Vec<String> = found.iter().take(MOST).map(one).collect();
    if found.len() > MOST {
        lines.push(format!("and {} more", found.len() - MOST));
    }
    lines
}

/// What the agent is told.
pub(crate) fn message(found: &[Corner], suite_passed: bool) -> String {
    let mut text = format!("{SHORTCUTS_PREFIX} these places in your work look like shortcuts.\n");
    for line in lines(found) {
        text.push_str(&format!("- {line}\n"));
    }
    let suite = if suite_passed {
        "A suite passed since the last edit: do not run it again. \
         After a fix, no long suite again: only the tests it can reach."
    } else {
        "Do not run a suite again that passed since the last edit. \
         After a fix, no long suite again: only the tests it can reach."
    };
    text.push_str(&format!(
        "Do properly what the task asked for there. What is right as it is stays: the task asked \
         for it, or there is a good reason. Then check the rest of the original task the same \
         way. {suite} For what stayed, reply with one sentence that tells the user why, and no \
         recap. If you changed something, reply with your whole summary again, that included."
    ));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn whys(path: &str, before: &str, after: Option<&str>) -> Vec<String> {
        let mut found = Vec::new();
        in_file(path, before, after, &mut found);
        let line = |c: Corner| format!("{}: {}", c.at, c.why);
        found.into_iter().map(line).collect()
    }

    #[test]
    fn only_what_was_added_counts() {
        let before = "fn a() {\n    // TODO: later\n    todo!()\n}\n";
        assert!(whys("a.rs", before, Some(&format!("fn b() {{}}\n{before}"))).is_empty());
        assert_eq!(
            whys(
                "a.rs",
                before,
                Some(&format!("{before}fn b() {{\n    todo!()\n}}\n"))
            ),
            ["a.rs:6: not finished"]
        );
    }

    #[test]
    fn the_usual_shortcuts_are_seen() {
        for (line, why) in [
            ("raise NotImplementedError", "not finished"),
            ("throw new Error('Not implemented')", "not finished"),
            ("#[ignore = \"flaky\"]", "a test that does not run"),
            ("it.skip('adds', () => {})", "a test that does not run"),
            ("let x = y as any; // @ts-ignore", "a check switched off"),
            ("try { go() } catch (e) {}", "an error thrown away"),
            (
                "x = 1  # placeholder",
                "a comment that says it is not finished",
            ),
            (
                " * For now this returns nothing",
                "a comment that says it is not finished",
            ),
        ] {
            assert_eq!(mark(line.trim()), Some(why), "{line}");
        }
        for line in [
            "let todo = list.pop();",
            "// the todolist is sorted",
            "exit(0)",
            "let rest = list.skip(2);",
            "submit(form)",
            "// hacking is not allowed here",
            "fn placeholder() -> String",
        ] {
            assert_eq!(mark(line), None, "{line}");
        }
    }

    #[test]
    fn form_and_tests_of_errors_are_no_shortcuts() {
        let why = |path: &str, text: &str| whys(path, "", Some(text)).len();
        for line in [
            "    https://example.com/a/long/link  # noqa: E501",
            "x = 1  # noqa: E501, W505",
            "x = 1  # noqa: E501  # a link",
            "x = 1  # pylint: disable=line-too-long",
            "// eslint-disable-next-line max-len -- a link",
        ] {
            assert_eq!(why("a.py", line), 0, "{line}");
        }
        for line in [
            "from a import b  # noqa",
            "import a  # noqa: F401",
            "import a  # noqa: E501, F401",
            "x = f()  # type: ignore  # noqa: E501",
            "x = 1  # pylint: disable=broad-except",
            "// eslint-disable-next-line max-len, no-unused-vars",
            "# TODO: later  # noqa: E501",
        ] {
            assert_eq!(why("a.py", line), 1, "{line}");
        }
        let throws = "// @ts-expect-error a relation is no trait\n\
                      expect(() =>\n  make([ChildOf]),\n).toThrow();\n";
        assert_eq!(why("tests/make.test.ts", throws), 0);
        // Outside a test, or above something else, it hides a wrong type.
        assert_eq!(why("src/make.ts", throws), 1);
        let hides = "// @ts-expect-error\nconst a = make(1);\nexpect(() => b()).toThrow();\n";
        assert_eq!(why("tests/make.test.ts", hides), 1);
        let ignores = throws.replace("expect-error", "ignore");
        assert_eq!(why("tests/make.test.ts", &ignores), 1);
    }

    #[test]
    fn tests_that_are_gone_are_named() {
        let two = "#[test]\nfn a() {}\n#[test]\nfn b() {}\n";
        assert_eq!(
            whys("t.rs", two, Some("#[test]\nfn a() {}\n")),
            ["t.rs: a test fewer than before"]
        );
        assert_eq!(
            whys("t.rs", two, None),
            ["t.rs: deleted, with 2 tests in it"]
        );
        assert!(whys("t.rs", two, Some(&format!("// moved\n{two}"))).is_empty());
    }

    #[test]
    fn a_renamed_file_is_not_a_deleted_one() {
        let test = |name: &str| {
            let one = |of: &str| {
                let calls = format!("    b := New{name}()\n    b.Add(\"tea\", 2)\n");
                format!("func Test{name}{of}(t *testing.T) {{\n{calls}    // TODO: more\n}}\n")
            };
            format!(
                "package shop\n\n{}{}{}",
                one("Add"),
                one("Sum"),
                one("Total")
            )
        };
        let file = |path: &str, before: &str, after: Option<String>| {
            (path.to_string(), before.to_string(), after)
        };
        let whys = |mut changed: Vec<(String, String, Option<String>)>| {
            renamed(&mut changed);
            let mut found = Vec::new();
            for (path, before, after) in &changed {
                in_file(path, before, after.as_deref(), &mut found);
            }
            let line = |c: Corner| format!("{}: {}", c.at, c.why);
            found.into_iter().map(line).collect::<Vec<_>>()
        };
        let old = || file("basket_test.go", &test("Basket"), None);
        // Its old TODOs are no new ones either.
        let new = file("cart_test.go", "", Some(test("Cart")));
        assert!(whys(vec![new, old()]).is_empty());
        // One test less on the way is told, at its new place.
        let mut half = test("Cart");
        half.truncate(half.rfind("func").unwrap());
        let got = whys(vec![old(), file("cart_test.go", "", Some(half))]);
        assert_eq!(got, ["cart_test.go: a test fewer than before"]);
        // Another file is another file.
        let other = "package shop\n\nfunc TestNothing(t *testing.T) {}\n".to_string();
        let got = whys(vec![old(), file("cart_test.go", "", Some(other))]);
        assert_eq!(got, ["basket_test.go: deleted, with 3 tests in it"]);
    }

    #[test]
    fn a_long_list_is_cut() {
        let corner = |i| Corner {
            at: format!("a.rs:{i}"),
            line: Some("x".into()),
            why: "y".into(),
        };
        let text = message(&(0..20).map(corner).collect::<Vec<_>>(), false);
        assert!(
            text.contains("- a.rs:11: y: `x`") && text.contains("and 8 more"),
            "{text}"
        );
        assert!(!text.contains("a.rs:12"));
    }
}
