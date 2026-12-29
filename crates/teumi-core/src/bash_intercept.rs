//! Bash interceptor: a command that is plainly file IO is refused with a
//! pointer to the `read`, `edit` or `write` tool.
//!
//! Those tools show a reviewable diff in the approval strip, honour the read
//! gate and record a checkpoint; the same IO through a shell shows only shell
//! text. The check is a pure function over the command text and errs toward
//! letting a command through: pipelines, command lists, substitutions and
//! anything it cannot tokenize are never intercepted.

use std::path::Path;

/// Which tool a refused command should have used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redirect {
    /// A plain file read (`cat`, `head`, `tail`).
    Read,
    /// An in-place edit (`sed -i`, `perl -i`).
    Edit,
    /// A heredoc or redirect that writes a workspace file.
    Write,
}

impl Redirect {
    /// The tool the model should call instead.
    pub fn tool(self) -> &'static str {
        match self {
            Redirect::Read => "read",
            Redirect::Edit => "edit",
            Redirect::Write => "write",
        }
    }

    /// The tool result the model sees.
    pub fn message(self) -> &'static str {
        match self {
            Redirect::Read => {
                "refused: use the `read` tool to read files (offset/limit for a range), not cat/head/tail"
            }
            Redirect::Edit => {
                "refused: use the `edit` tool for in-place edits, not sed -i/perl -i; it shows the diff"
            }
            Redirect::Write => {
                "refused: use the `write` tool to create or overwrite files (or `edit` to change one), not shell redirects or heredocs; it shows the diff"
            }
        }
    }
}

/// One lexed piece of a command line.
#[derive(Debug, PartialEq, Eq)]
enum Tok {
    /// A word, quotes removed.
    Word(String),
    /// A shell operator: `|`, `&&`, `;`, `>`, `>>`, `<<`, `2>`, ...
    Op(String),
}

/// Split the first logical line of `command` into words and operators.
/// Returns `None` for anything this module declines to judge: command
/// substitution, process substitution, subshells, unbalanced quotes.
/// A newline outside quotes ends the line; what follows is returned as the
/// remainder (a heredoc body and anything after it).
fn lex_first_line(command: &str) -> Option<(Vec<Tok>, &str)> {
    let mut toks = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = command.char_indices().peekable();
    let mut rest = "";
    let flush = |toks: &mut Vec<Tok>, word: &mut String, in_word: &mut bool| {
        if *in_word {
            toks.push(Tok::Word(std::mem::take(word)));
            *in_word = false;
        }
    };
    while let Some((i, c)) = chars.next() {
        match c {
            '\n' => {
                flush(&mut toks, &mut word, &mut in_word);
                rest = &command[i + 1..];
                break;
            }
            ' ' | '\t' => flush(&mut toks, &mut word, &mut in_word),
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some((_, '\'')) => break,
                        Some((_, ch)) => word.push(ch),
                        None => return None,
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some((_, '"')) => break,
                        Some((_, '\\')) => match chars.next() {
                            Some((_, ch)) => {
                                if !matches!(ch, '"' | '\\' | '$' | '`') {
                                    word.push('\\');
                                }
                                word.push(ch);
                            }
                            None => return None,
                        },
                        Some((_, '$')) if matches!(chars.peek(), Some((_, '('))) => return None,
                        Some((_, '`')) => return None,
                        Some((_, ch)) => word.push(ch),
                        None => return None,
                    }
                }
            }
            '\\' => {
                in_word = true;
                match chars.next() {
                    Some((_, ch)) => word.push(ch),
                    None => return None,
                }
            }
            '`' | '(' | ')' => return None,
            '$' if matches!(chars.peek(), Some((_, '('))) => return None,
            '|' | '&' | ';' | '<' | '>' => {
                // A word of only digits right before a redirect is its fd.
                let mut op = String::new();
                if in_word && c == '>' && word.chars().all(|d| d.is_ascii_digit()) {
                    op.push_str(&std::mem::take(&mut word));
                    in_word = false;
                } else {
                    flush(&mut toks, &mut word, &mut in_word);
                }
                op.push(c);
                while let Some((_, next)) = chars.peek() {
                    if matches!(next, '|' | '&' | '<' | '>' | '-') && op.len() < 4 {
                        // `-` only extends `<<` (`<<-`).
                        if *next == '-' && !op.ends_with("<<") {
                            break;
                        }
                        op.push(*next);
                        chars.next();
                    } else {
                        break;
                    }
                }
                toks.push(Tok::Op(op));
            }
            _ => {
                in_word = true;
                word.push(c);
            }
        }
    }
    flush(&mut toks, &mut word, &mut in_word);
    Some((toks, rest))
}

fn is_glob_or_expansion(arg: &str) -> bool {
    arg.contains(['*', '?', '[', '{', '$', '~', '`'])
}

/// A device, proc or stdin path: not a workspace file.
fn is_special_path(arg: &str) -> bool {
    arg == "-" || arg.starts_with("/dev/") || arg.starts_with("/proc/") || arg.starts_with("/sys/")
}

/// Whether `arg` names a plausible workspace file: a plain relative path
/// that stays inside the tree, or an absolute one under `working_dir`.
fn is_workspace_file(arg: &str, working_dir: Option<&Path>) -> bool {
    if arg.is_empty() || is_glob_or_expansion(arg) || is_special_path(arg) || arg.starts_with('-') {
        return false;
    }
    let path = Path::new(arg);
    if path.is_absolute() {
        return working_dir.is_some_and(|dir| path.starts_with(dir));
    }
    !path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
}

/// `cat FILE`, `head [-n N] FILE`, `tail [-n N] FILE`, nothing else.
fn is_plain_read(words: &[&str], working_dir: Option<&Path>) -> bool {
    let Some((&program, args)) = words.split_first() else {
        return false;
    };
    let mut files = Vec::new();
    let mut iter = args.iter().copied().peekable();
    while let Some(arg) = iter.next() {
        match (program, arg) {
            ("cat", "-n") => {}
            ("head" | "tail", "-n" | "-c") => {
                // The count must follow.
                match iter.next() {
                    Some(n)
                        if n.trim_start_matches('+')
                            .chars()
                            .all(|c| c.is_ascii_digit()) => {}
                    _ => return false,
                }
            }
            ("head" | "tail", flag)
                if flag.len() > 1
                    && flag.starts_with('-')
                    && flag[1..].chars().all(|c| c.is_ascii_digit()) => {}
            (_, flag) if flag.starts_with('-') && flag != "-" => return false,
            (_, file) => files.push(file),
        }
    }
    matches!(program, "cat" | "head" | "tail")
        && !files.is_empty()
        && files.iter().all(|f| is_workspace_file(f, working_dir))
}

/// Workspace files a command printed whole with plain `cat`, for the
/// read-before-edit gate: a model that ran `cat a.js; cat b.js` has seen
/// both files, and refusing its next `write` until it reads them again only
/// costs a turn. Each `;` / `&&` / `||` segment is judged on its own and
/// counts only when it is exactly `cat [-n] FILE...`. A pipe, redirect or
/// background `&` in a segment disqualifies it (the output went elsewhere
/// or was cut), and anything the lexer declines yields nothing. `head` and
/// `tail` never count: they show part of a file.
pub fn shell_read_files(command: &str, working_dir: Option<&Path>) -> Vec<String> {
    let Some((toks, rest)) = lex_first_line(command.trim()) else {
        return Vec::new();
    };
    if !rest.trim().is_empty() {
        return Vec::new();
    }
    let mut files = Vec::new();
    let mut segment: Vec<&str> = Vec::new();
    let mut clean = true;
    let mut finish = |segment: &mut Vec<&str>, clean: &mut bool| {
        if *clean && segment.first() == Some(&"cat") && is_plain_read(segment, working_dir) {
            files.extend(
                segment[1..]
                    .iter()
                    .filter(|arg| **arg != "-n")
                    .map(|arg| (*arg).to_string()),
            );
        }
        segment.clear();
        *clean = true;
    };
    for tok in &toks {
        match tok {
            Tok::Word(word) => segment.push(word),
            Tok::Op(op) if matches!(op.as_str(), ";" | "&&" | "||") => {
                finish(&mut segment, &mut clean);
            }
            Tok::Op(_) => clean = false,
        }
    }
    finish(&mut segment, &mut clean);
    files
}

/// `sed -i ...` / `perl -i ...` (any flag cluster carrying `i`, or
/// `--in-place`).
fn is_in_place_edit(words: &[&str]) -> bool {
    let Some((&program, args)) = words.split_first() else {
        return false;
    };
    if !matches!(program, "sed" | "perl") {
        return false;
    }
    let in_place = args.iter().any(|arg| {
        *arg == "--in-place"
            || arg.starts_with("--in-place=")
            || (arg.starts_with('-')
                && !arg.starts_with("--")
                && arg.len() > 1
                && match program {
                    // sed: `-i`, `-i.bak`, `-ni`, `-Ei`; `-e`/`-f` take a
                    // script, so a cluster up to the first of them counts.
                    "sed" => arg[1..]
                        .chars()
                        .take_while(|c| !matches!(c, 'e' | 'f'))
                        .any(|c| c == 'i'),
                    // perl: `-i`, `-i.bak`, `-pi`, `-pie` (-e ends the cluster).
                    _ => arg[1..]
                        .chars()
                        .take_while(|c| !matches!(c, 'e' | 'E'))
                        .any(|c| c == 'i'),
                })
    });
    in_place
        && args
            .iter()
            .any(|a| !a.starts_with('-') && is_workspace_file(a, None) || a.starts_with("./"))
}

/// Judge one bash command. `Some(redirect)` means refuse it and point the
/// model at `redirect.tool()`; `None` lets it run.
///
/// Intercepted: a lone `cat`/`head`/`tail` of workspace files; `sed -i` /
/// `perl -i`; `cat`/`tee` with a heredoc into a workspace file; and
/// `echo`/`printf` redirected (`>`) into one. Never intercepted: anything
/// with a pipe, `&&`, `||`, `;`, `&`, a substitution or a subshell (so
/// `node --test | grep ok` and `cd x && cat y` pass), appends from
/// `echo`/`printf` (`>>`), and writes outside the working directory
/// (`/tmp`, `/dev/null`, `..`).
pub fn bash_interception(command: &str, working_dir: Option<&Path>) -> Option<Redirect> {
    let (toks, rest) = lex_first_line(command.trim())?;
    // A body after the first line is only legitimate for a heredoc.
    let heredoc = toks
        .iter()
        .any(|t| matches!(t, Tok::Op(op) if op == "<<" || op == "<<-"));
    if !rest.trim().is_empty() && !heredoc {
        return None;
    }
    let mut words: Vec<&str> = Vec::new();
    // (operator, target) pairs for `>` / `>>` redirects; heredoc delimiters.
    let mut redirects: Vec<(&str, &str)> = Vec::new();
    let mut iter = toks.iter().peekable();
    while let Some(tok) = iter.next() {
        match tok {
            Tok::Word(word) => words.push(word),
            Tok::Op(op) => match op.as_str() {
                ">" | ">>" => match iter.next() {
                    Some(Tok::Word(target)) => redirects.push((op.as_str(), target)),
                    _ => return None,
                },
                "<<" | "<<-" => match iter.next() {
                    Some(Tok::Word(_)) => {}
                    _ => return None,
                },
                // `2>&1`, `2>/dev/null`: output plumbing, not a file write.
                other if other.ends_with(">&") => match iter.next() {
                    Some(Tok::Word(_)) => {}
                    _ => return None,
                },
                other
                    if other.len() > 1
                        && other.starts_with(|c: char| c.is_ascii_digit())
                        && other.ends_with('>') =>
                {
                    match iter.next() {
                        Some(Tok::Word(_)) => {}
                        _ => return None,
                    }
                }
                _ => return None,
            },
        }
    }
    let program = *words.first()?;
    // Leading env assignments (`FOO=1 cat x`) are not judged.
    if program.contains('=') {
        return None;
    }

    if redirects.is_empty() && !heredoc {
        if is_plain_read(&words, working_dir) {
            return Some(Redirect::Read);
        }
        if is_in_place_edit(&words) {
            return Some(Redirect::Edit);
        }
        return None;
    }

    // Redirect or heredoc: a write only when the program is a plain writer
    // and the target is a workspace file.
    let target = redirects
        .iter()
        .find(|(op, _)| *op == ">" || *op == ">>")
        .map(|(op, target)| (*op, *target));
    let (op, target) = target.or_else(|| {
        // `tee FILE <<EOF`: the file is a plain argument.
        (program == "tee" && heredoc)
            .then(|| words.iter().skip(1).find(|w| !w.starts_with('-')))
            .flatten()
            .map(|w| (">", *w))
    })?;
    if !is_workspace_file(target, working_dir) {
        return None;
    }
    let writes = match program {
        // `cat > f <<EOF`, `cat <<EOF > f`: only with a heredoc, never `cat a > b`.
        "cat" => heredoc && words.len() == 1,
        "tee" => heredoc,
        // `echo ... > f` overwrites; an append is left alone.
        "echo" | "printf" => op == ">" && !heredoc,
        _ => false,
    };
    writes.then_some(Redirect::Write)
}

/// One file a served `cat`/`head` asks for: the path as written and an
/// optional line limit (`head -n N`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadRequest {
    pub path: String,
    pub limit: Option<u64>,
}

/// The `read` calls that stand in for a plain `cat`/`head` command, or
/// `None` when the command is not one the `read` tool can serve exactly
/// (`tail` shows the end of a file, `head -c` bytes): the caller then lets
/// the command run as-is.
pub fn read_requests(command: &str, working_dir: Option<&Path>) -> Option<Vec<ReadRequest>> {
    if bash_interception(command, working_dir) != Some(Redirect::Read) {
        return None;
    }
    let (toks, _) = lex_first_line(command.trim())?;
    let mut words: Vec<&str> = Vec::new();
    let mut skip_next = false;
    for tok in &toks {
        match tok {
            // `2>/dev/null`, `2>&1`: the word after is a target, not a file.
            Tok::Op(_) => skip_next = true,
            Tok::Word(_) if skip_next => skip_next = false,
            Tok::Word(w) => words.push(w),
        }
    }
    let (&program, args) = words.split_first()?;
    let mut limit = None;
    let mut files = Vec::new();
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        match (program, arg) {
            ("cat", "-n") => {}
            ("head", "-n") => limit = Some(iter.next()?.parse::<u64>().ok()?),
            ("head", flag)
                if flag.len() > 1
                    && flag.starts_with('-')
                    && flag[1..].chars().all(|c| c.is_ascii_digit()) =>
            {
                limit = Some(flag[1..].parse().ok()?)
            }
            ("cat" | "head", flag) if flag.starts_with('-') && flag != "-" => return None,
            (_, file) => files.push(file),
        }
    }
    if !matches!(program, "cat" | "head") || files.is_empty() {
        return None;
    }
    Some(
        files
            .into_iter()
            .map(|path| ReadRequest {
                path: path.to_string(),
                limit,
            })
            .collect(),
    )
}

/// The `write` call that stands in for a shell command that writes a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WritePayload {
    pub path: String,
    pub content: String,
    /// The commands after the heredoc's end, as written. Empty when the
    /// write is the whole command.
    pub rest: String,
}

/// The `write` call that stands in for a heredoc or `echo`/`printf >`
/// redirect, and what the command does after it. `None` when the shell's
/// result could differ from a literal write (an append, an unquoted heredoc
/// or an argument that expands, `echo -e`, `printf` formats): the caller
/// then refuses as before.
pub fn write_payload(command: &str, working_dir: Option<&Path>) -> Option<WritePayload> {
    if bash_interception(command, working_dir) != Some(Redirect::Write) {
        return None;
    }
    let trimmed = command.trim();
    let (toks, rest) = lex_first_line(trimmed)?;
    let first_line = trimmed.lines().next().unwrap_or("");
    let mut words: Vec<&str> = Vec::new();
    let mut target: Option<&str> = None;
    let mut iter = toks.iter();
    while let Some(tok) = iter.next() {
        match tok {
            Tok::Word(w) => words.push(w),
            Tok::Op(op) if op == ">" => {
                if let Some(Tok::Word(t)) = iter.next() {
                    target.get_or_insert(t);
                }
            }
            // An append cannot be a whole-file write.
            Tok::Op(op) if op == ">>" => return None,
            Tok::Op(_) => {
                iter.next();
            }
        }
    }
    let program = *words.first()?;
    let heredoc = toks
        .iter()
        .any(|t| matches!(t, Tok::Op(op) if op == "<<" || op == "<<-"));
    if heredoc {
        let at = first_line.find("<<")?;
        let after = first_line[at + 2..].trim_start_matches('-').trim_start();
        let raw = after.split_whitespace().next()?;
        let quoted = raw.starts_with(['\'', '"']) || raw.starts_with('\\');
        let strip_tabs = first_line[at..].starts_with("<<-");
        let delim = raw.trim_matches(['\'', '"']).trim_start_matches('\\');
        let mut body = String::new();
        let mut closed = false;
        let mut lines = rest.split('\n');
        for line in lines.by_ref() {
            let probe = if strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if probe == delim {
                closed = true;
                break;
            }
            body.push_str(if strip_tabs { probe } else { line });
            body.push('\n');
        }
        if !closed {
            return None;
        }
        let after = lines.collect::<Vec<_>>().join("\n");
        // An unquoted delimiter expands `$`, backticks and backslashes.
        if !quoted && body.contains(['$', '`', '\\']) {
            return None;
        }
        let path = match program {
            "tee" => words
                .iter()
                .skip(1)
                .find(|w| !w.starts_with('-'))
                .copied()?,
            _ => target?,
        };
        return Some(WritePayload {
            path: path.to_string(),
            content: body,
            rest: after.trim().to_string(),
        });
    }
    let args = &words[1..];
    if args
        .iter()
        .any(|a| a.starts_with('-') || a.contains(['$', '`']))
    {
        return None;
    }
    let content = match program {
        "echo" => format!("{}\n", args.join(" ")),
        "printf" => {
            let [format] = args else { return None };
            if format.contains(['\\', '%']) {
                return None;
            }
            (*format).to_string()
        }
        _ => return None,
    };
    Some(WritePayload {
        path: target?.to_string(),
        content,
        rest: String::new(),
    })
}

/// What one file-printing command segment prints, so its output can be
/// accounted for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrintKind {
    /// `cat FILE`: the whole file, unchanged.
    Whole,
    /// `head -n N FILE`.
    Head(u64),
    /// `tail -n N FILE`.
    Tail(u64),
    /// `sed -n 'A,Bp' FILE`; `end: None` is `$`.
    Lines { start: u64, end: Option<u64> },
    /// File text whose exact output length cannot be derived (`cat -n`,
    /// `nl`, `awk`, several files through one `head`, a glob).
    Unknown,
    /// Literal text from `echo` (separator lines between files).
    Text(String),
}

/// One file (or glob) a file-printing command shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePrint {
    /// The path as written, joined to a leading `cd` target. Empty for
    /// [`PrintKind::Text`].
    pub file: String,
    pub kind: PrintKind,
}

/// A path argument that names workspace file content to print: no flags,
/// special paths, `..`, expansions other than globs, or absolute paths
/// outside `working_dir`. Globs (`src/*.ts`) are accepted.
fn is_printable_path(arg: &str, working_dir: Option<&Path>) -> bool {
    if arg.is_empty()
        || arg.starts_with('-')
        || is_special_path(arg)
        || arg.contains(['$', '`', '~', '{'])
    {
        return false;
    }
    let path = Path::new(arg);
    if path.is_absolute() {
        return working_dir.is_some_and(|dir| path.starts_with(dir));
    }
    !path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
}

/// `A,Bp` / `Ap` / `A,$p` from a `sed -n` script.
fn parse_sed_range(script: &str) -> Option<(u64, Option<u64>)> {
    let body = script.strip_suffix('p')?;
    match body.split_once(',') {
        Some((a, "$")) => Some((a.parse().ok()?, None)),
        Some((a, b)) => Some((a.parse().ok()?, Some(b.parse().ok()?))),
        None => {
            let n: u64 = body.parse().ok()?;
            Some((n, Some(n)))
        }
    }
}

/// Judges a command made only of segments that print workspace file content:
/// `cat`, `head`, `tail`, `nl`, `sed -n 'A,Bp'`, `awk '... print ...'` (any
/// number of files, globs allowed), joined by `;` `&&` `||` or newlines, with
/// harmless `cd` and literal `echo` separators. Returns what each prints, in
/// order, or `None` when any segment is something else (a pipe, a redirect to
/// a file, `less`/`more`, a test run, an unparsable line).
///
/// The `bash` tool uses it to send such output through untrimmed: file
/// content is what the model asked to see, and an elided middle costs a turn.
pub fn file_prints(command: &str, working_dir: Option<&Path>) -> Option<Vec<FilePrint>> {
    let mut prints: Vec<FilePrint> = Vec::new();
    let mut base = String::new();
    let mut rest = command.trim();
    let mut any_file = false;
    while !rest.is_empty() {
        let (toks, next) = lex_first_line(rest)?;
        rest = next.trim_start();
        let mut segment: Vec<&str> = Vec::new();
        let mut segments: Vec<Vec<&str>> = Vec::new();
        let mut skip_target = false;
        for tok in &toks {
            match tok {
                Tok::Word(_) if skip_target => skip_target = false,
                Tok::Word(word) => segment.push(word),
                Tok::Op(op) if matches!(op.as_str(), ";" | "&&" | "||") => {
                    segments.push(std::mem::take(&mut segment));
                }
                // `2>/dev/null` and `2>&1` shape nothing.
                Tok::Op(op) if op == "2>" => skip_target = true,
                Tok::Op(op) if op == "2>&" => skip_target = true,
                Tok::Op(_) => return None,
            }
        }
        segments.push(segment);
        for words in segments.into_iter().filter(|w| !w.is_empty()) {
            let (&program, args) = words.split_first()?;
            match program {
                "cd" => {
                    let [dir] = args else { return None };
                    if !is_printable_path(dir, working_dir) || dir.contains(['*', '?', '[']) {
                        return None;
                    }
                    base = (*dir).trim_end_matches('/').to_string();
                }
                "echo"
                    if args
                        .iter()
                        .all(|a| !matches!(*a, "-n" | "-e" | "-E") && !a.contains(['$', '`'])) =>
                {
                    prints.push(FilePrint {
                        file: String::new(),
                        kind: PrintKind::Text(format!("{}\n", args.join(" "))),
                    });
                }
                "cat" | "nl" | "head" | "tail" | "sed" | "awk" => {
                    let mut files: Vec<&str> = Vec::new();
                    let mut kind = PrintKind::Whole;
                    let mut iter = args.iter().copied().peekable();
                    // sed/awk take their script first.
                    match program {
                        "sed" => {
                            if iter.next() != Some("-n") {
                                return None;
                            }
                            let script = iter.next()?;
                            let (start, end) = parse_sed_range(script)?;
                            kind = PrintKind::Lines { start, end };
                        }
                        "awk" => {
                            let script = iter.next()?;
                            if !(script.contains("print") || script.starts_with("NR")) {
                                return None;
                            }
                            kind = PrintKind::Unknown;
                        }
                        "nl" => kind = PrintKind::Unknown,
                        _ => {}
                    }
                    while let Some(arg) = iter.next() {
                        match (program, arg) {
                            ("cat", "-n") => kind = PrintKind::Unknown,
                            ("head" | "tail", "-n") => {
                                let n: u64 = iter.next()?.parse().ok()?;
                                kind = if program == "head" {
                                    PrintKind::Head(n)
                                } else {
                                    PrintKind::Tail(n)
                                };
                            }
                            ("head" | "tail", flag)
                                if flag.len() > 1
                                    && flag.starts_with('-')
                                    && flag[1..].chars().all(|c| c.is_ascii_digit()) =>
                            {
                                let n: u64 = flag[1..].parse().ok()?;
                                kind = if program == "head" {
                                    PrintKind::Head(n)
                                } else {
                                    PrintKind::Tail(n)
                                };
                            }
                            ("nl", flag) if flag.starts_with('-') && flag.len() <= 3 => {}
                            (_, flag) if flag.starts_with('-') && flag != "-" => return None,
                            (_, file) => files.push(file),
                        }
                    }
                    if files.is_empty() || !files.iter().all(|f| is_printable_path(f, working_dir))
                    {
                        return None;
                    }
                    // A stream through several files (head/tail print
                    // headers, sed numbers across them) has no per-file text.
                    let several =
                        files.len() > 1 || files.iter().any(|f| f.contains(['*', '?', '[']));
                    if several && !matches!(kind, PrintKind::Whole) {
                        kind = PrintKind::Unknown;
                    }
                    if several && matches!(program, "head" | "tail") {
                        kind = PrintKind::Unknown;
                    }
                    for file in files {
                        let file = if base.is_empty() || Path::new(file).is_absolute() {
                            file.to_string()
                        } else {
                            format!("{base}/{file}")
                        };
                        let glob = file.contains(['*', '?', '[']);
                        prints.push(FilePrint {
                            file,
                            kind: if glob {
                                PrintKind::Unknown
                            } else {
                                kind.clone()
                            },
                        });
                        any_file = true;
                    }
                }
                _ => return None,
            }
        }
    }
    any_file.then_some(prints)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn judge(command: &str) -> Option<Redirect> {
        bash_interception(command, Some(Path::new("/work/proj")))
    }

    #[test]
    fn plain_reads_point_at_read() {
        for command in [
            "cat src/duration.js",
            "cat -n src/a.rs",
            "cat a.txt b.txt",
            "head src/a.rs",
            "head -n 20 src/a.rs",
            "head -20 src/a.rs",
            "tail -n 5 log.txt",
            "tail -n +10 log.txt",
            "  cat 'dir with space/a.txt' ",
            "cat /work/proj/src/a.rs",
            "cat src/a.rs 2>/dev/null",
        ] {
            assert_eq!(judge(command), Some(Redirect::Read), "{command}");
        }
    }

    #[test]
    fn reads_that_are_not_plain_pass() {
        for command in [
            "cat",
            "cat -",
            "cat /etc/hosts",
            "cat ../outside.txt",
            "cat *.js",
            "cat $HOME/x",
            "cat ~/x",
            "cat /dev/null",
            "tail -f server.log",
            "tail -F server.log",
            "head -c",
            "cat file | grep x",
            "cat file | wc -l",
            "cat a && cat b",
            "cd src && cat a.js",
            "cat a; cat b",
            "cat file > copy.txt",
            "cat < input.txt",
            "node --test test/duration.test.js | grep ok",
            "node --test test/duration.test.js",
            "echo $(cat a)",
            "FOO=1 cat a",
            "ls -la",
            "git diff",
            "cargo test 2>&1 | tail -20",
        ] {
            assert_eq!(judge(command), None, "{command}");
        }
    }

    #[test]
    fn in_place_edits_point_at_edit() {
        for command in [
            "sed -i 's/a/b/' src/a.js",
            "sed -i.bak 's/a/b/' src/a.js",
            "sed -i '' 's/a/b/' src/a.js",
            "sed -ri 's/a/b/' src/a.js",
            "sed -Ei 's/a/b/' src/a.js",
            "sed --in-place 's/a/b/' src/a.js",
            "sed -n -i '1d' src/a.js",
            "perl -pi -e 's/a/b/' src/a.js",
            "perl -i -pe 's/a/b/' src/a.js",
            "perl -i.bak -pe 's/a/b/' src/a.js",
        ] {
            assert_eq!(judge(command), Some(Redirect::Edit), "{command}");
        }
    }

    #[test]
    fn sed_and_perl_without_in_place_pass() {
        for command in [
            "sed -n '1,5p' src/a.js",
            "sed 's/a/b/' src/a.js",
            "sed -e 's/i/x/' src/a.js",
            "sed -E 's/a/b/' src/a.js",
            "perl -pe 's/a/b/' src/a.js",
            "perl -e 'print 1'",
            "cat a.js | sed -i 's/a/b/'",
            "grep -i foo src/a.js",
            "sed -i 's/a/b/' src/a.js && npm test",
        ] {
            assert_eq!(judge(command), None, "{command}");
        }
    }

    #[test]
    fn heredoc_and_redirect_writes_point_at_write() {
        for command in [
            "cat > src/duration.js <<'E'\nmodule.exports = 1;\nE",
            "cat > src/duration.js << 'EOF'\nx\nEOF",
            "cat >> notes.md <<EOF\nmore\nEOF",
            "cat <<'EOF' > src/a.js\nx\nEOF",
            "cat <<-EOF > src/a.js\n\tx\nEOF",
            "tee src/a.js <<'EOF'\nx\nEOF",
            "echo 'console.log(1)' > src/a.js",
            "echo \"hello\" > README.md",
            "printf 'a\\nb\\n' > data.txt",
            "cat > /work/proj/src/a.js <<EOF\nx\nEOF",
        ] {
            assert_eq!(judge(command), Some(Redirect::Write), "{command}");
        }
    }

    #[test]
    fn writes_that_are_not_workspace_files_pass() {
        for command in [
            "echo hi > /dev/null",
            "echo hi > /tmp/x.txt",
            "cat > /tmp/x.js <<EOF\nx\nEOF",
            "cat > ../outside.js <<EOF\nx\nEOF",
            "echo hi >> .gitignore",
            "echo hi > $OUT",
            "echo hi > ~/x",
            "echo hi > build/*.js",
            "node build.js > out.log 2>&1",
            "npm test > results.txt",
            "cargo build 2>&1 > build.log",
            "cat a b > c",
            "cat a > b",
            "ls > files.txt",
            "echo hi | tee out.txt",
            "echo hi && echo there > a.txt",
            "git log --oneline > log.txt",
            "python3 - <<'EOF'\nprint(1)\nEOF",
            "node <<'EOF'\nconsole.log(1)\nEOF",
            "bash -c 'echo hi > a.txt'",
            "cat <<EOF | sh\necho hi\nEOF",
        ] {
            assert_eq!(judge(command), None, "{command}");
        }
    }

    #[test]
    fn an_absolute_path_needs_a_working_dir_that_contains_it() {
        assert_eq!(
            bash_interception("cat /work/proj/a.js", Some(Path::new("/work/proj"))),
            Some(Redirect::Read)
        );
        assert_eq!(
            bash_interception("cat /work/proj/a.js", Some(Path::new("/other"))),
            None
        );
        assert_eq!(bash_interception("cat /work/proj/a.js", None), None);
        // Relative paths need no working dir.
        assert_eq!(bash_interception("cat a.js", None), Some(Redirect::Read));
    }

    #[test]
    fn unlexable_commands_pass() {
        for command in [
            "cat 'unterminated",
            "cat \"unterminated",
            "echo `date` > a.txt",
            "echo $(date) > a.txt",
            "(cat a.js)",
            "",
            "   ",
        ] {
            assert_eq!(judge(command), None, "{command:?}");
        }
    }

    #[test]
    fn read_requests_cover_cat_and_head_only() {
        let wd = Some(Path::new("/work/proj"));
        let req = |p: &str, limit| ReadRequest {
            path: p.into(),
            limit,
        };
        assert_eq!(
            read_requests("cat a.js b.js", wd),
            Some(vec![req("a.js", None), req("b.js", None)])
        );
        assert_eq!(
            read_requests("head -n 5 a.js 2>/dev/null", wd),
            Some(vec![req("a.js", Some(5))])
        );
        assert_eq!(
            read_requests("head -20 a.js", wd),
            Some(vec![req("a.js", Some(20))])
        );
        assert_eq!(read_requests("tail -n 5 a.js", wd), None);
        assert_eq!(read_requests("head -c 5 a.js", wd), None);
        assert_eq!(read_requests("cat a.js | wc", wd), None);
    }

    #[test]
    fn write_payload_serves_literal_writes_only() {
        let wd = Some(Path::new("/work/proj"));
        let write = |command: &str| {
            let w = write_payload(command, wd).expect(command);
            (w.path, w.content, w.rest)
        };
        let whole = |path: &str, content: &str| (path.into(), content.into(), String::new());
        assert_eq!(
            write("cat > src/a.js <<'E'\nx = 1;\ny = $2;\nE"),
            whole("src/a.js", "x = 1;\ny = $2;\n")
        );
        assert_eq!(write("tee a.txt <<'E'\nhi\nE"), whole("a.txt", "hi\n"));
        assert_eq!(
            write("cat <<-EOF > a.txt\n\thi\nEOF"),
            whole("a.txt", "hi\n")
        );
        assert_eq!(
            write("echo 'console.log(1)' > a.js"),
            whole("a.js", "console.log(1)\n")
        );
        assert_eq!(write("printf 'plain' > a.txt"), whole("a.txt", "plain"));
        // What comes after the heredoc is handed back untouched.
        assert_eq!(
            write("cat > a.txt <<'E'\nx\nE\n\ncat > b.txt <<'E'\ny\nE\nls | wc -l\n"),
            (
                "a.txt".into(),
                "x\n".into(),
                "cat > b.txt <<'E'\ny\nE\nls | wc -l".into()
            )
        );
        // Not literal, or not a whole-file write: refused as before.
        for command in [
            "cat >> a.txt <<EOF\nx\nEOF",
            "cat > a.txt <<EOF\nhome is $HOME\nEOF",
            "cat > a.txt <<'E'\nno end",
            "cat > a.txt <<EOF\nhome is $HOME\nEOF\nls",
            "echo -e 'a\\nb' > a.txt",
            "echo \"$HOME\" > a.txt",
            "printf 'a\\nb\\n' > a.txt",
            "printf '%s' > a.txt",
        ] {
            assert_eq!(write_payload(command, wd), None, "{command}");
        }
    }

    #[test]
    fn each_redirect_names_a_tool_and_a_message() {
        for (redirect, tool) in [
            (Redirect::Read, "read"),
            (Redirect::Edit, "edit"),
            (Redirect::Write, "write"),
        ] {
            assert_eq!(redirect.tool(), tool);
            assert!(redirect.message().contains(&format!("`{tool}`")));
            assert!(redirect.message().starts_with("refused: "));
        }
    }

    #[test]
    fn cat_segments_of_a_command_list_count_as_reads() {
        assert_eq!(
            shell_read_files("cat src/duration.js; cat test/duration.test.js", None),
            vec!["src/duration.js", "test/duration.test.js"]
        );
        assert_eq!(
            shell_read_files("cat -n a.js && ls && cat b.js c.js", None),
            vec!["a.js", "b.js", "c.js"]
        );
        assert_eq!(shell_read_files("cat a.js || true", None), vec!["a.js"]);
    }

    #[test]
    fn partial_or_redirected_output_is_not_a_read() {
        for command in [
            "cat a.js | head -5",
            "head -20 a.js",
            "tail a.js",
            "cat a.js > b.js",
            "cat a.js 2>&1",
            "cat a.js &",
            "cat $(ls)",
            "cat *.js",
            "cat ../outside.js",
            "cat /etc/hosts",
            "ls src",
            "",
        ] {
            assert!(shell_read_files(command, None).is_empty(), "{command}");
        }
        // A disqualified segment leaves its neighbours alone.
        assert_eq!(
            shell_read_files("cat a.js | wc -l; cat b.js", None),
            vec!["b.js"]
        );
    }

    #[test]
    fn a_multi_line_command_is_not_judged_for_reads() {
        assert!(shell_read_files("cat a.js\ncat b.js", None).is_empty());
    }

    fn fp(command: &str) -> Option<Vec<FilePrint>> {
        file_prints(command, Some(Path::new("/work/proj")))
    }

    #[test]
    fn file_printing_commands_are_recognised() {
        let names = |c: &str| -> Vec<String> {
            fp(c)
                .unwrap_or_default()
                .into_iter()
                .map(|p| p.file)
                .collect()
        };
        assert_eq!(names("cat a.ts b.ts c.ts"), ["a.ts", "b.ts", "c.ts"]);
        assert_eq!(
            names("cd src && cat a.ts; head -n 5 b.ts"),
            ["src/a.ts", "src/b.ts"]
        );
        assert_eq!(names("sed -n '28,60p' dates.ts"), ["dates.ts"]);
        assert_eq!(
            names("cat a.ts; echo ---; cat b.ts 2>&1"),
            ["a.ts", "", "b.ts"]
        );
        assert_eq!(names("nl -ba a.ts\ncat b.ts"), ["a.ts", "b.ts"]);
        assert_eq!(names("awk 'NR>=3 && NR<=9' a.ts"), ["a.ts"]);
        assert_eq!(names("cat src/*.ts"), ["src/*.ts"]);
        assert_eq!(
            fp("sed -n '5,$p' a.ts").unwrap()[0].kind,
            PrintKind::Lines {
                start: 5,
                end: None
            }
        );
        assert_eq!(fp("head -20 a.ts").unwrap()[0].kind, PrintKind::Head(20));
        assert_eq!(fp("tail -n 3 a.ts").unwrap()[0].kind, PrintKind::Tail(3));
        assert_eq!(fp("cat -n a.ts").unwrap()[0].kind, PrintKind::Unknown);
    }

    #[test]
    fn anything_that_is_not_a_file_print_is_not() {
        for command in [
            "cargo test",
            "cat a.ts | head",
            "cat a.ts > b.ts",
            "cat a.ts && cargo test",
            "less a.ts",
            "more a.ts",
            "cat ../secret",
            "cat /etc/passwd",
            "cat $HOME/x",
            "sed -i 's/a/b/' a.ts",
            "sed -n 's/a/b/p' a.ts",
            "awk '{x+=1}' a.ts",
            "echo hi",
            "cd src",
            "cat $(ls)",
            "grep foo a.ts",
            "",
        ] {
            assert_eq!(fp(command), None, "{command}");
        }
    }
}
