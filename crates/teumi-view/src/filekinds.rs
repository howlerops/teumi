//! What a change comes to, file by file: the few files worth reading, and
//! those that only got what all the others got, only moved, or were written by
//! a tool. Plain text comparison, no model. Laelaps sorts by the same rules in
//! TypeScript, and both pass `tests/steps-examples.json`.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

/// What a changed file is to a person who looks through the change.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    /// Worth reading.
    #[default]
    Read,
    /// It got what many files got, and nothing else.
    Same,
    /// A new path, and not a line changed.
    Moved,
    /// Written by a tool, by its name.
    Generated,
}

/// Lines that were taken out, and what came in their place.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hunk<'a> {
    pub old: Vec<&'a str>,
    pub new: Vec<&'a str>,
}

/// A changed file, as the sorting takes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileIn<'a> {
    pub path: &'a str,
    pub hunks: Vec<Hunk<'a>>,
    /// Its path before, when that was another.
    pub from: Option<&'a str>,
    pub deleted: bool,
}

/// A change that many files share: these words became those.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Swap {
    pub old: String,
    pub new: String,
}

/// Every file's kind, in the order the files came.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sorted {
    pub kinds: Vec<FileKind>,
    /// Whether to look at it before the rest. Only files to read are.
    pub first: Vec<bool>,
    /// The shared swaps, the most common first.
    pub swaps: Vec<Swap>,
}

impl Sorted {
    pub fn count(&self, kind: FileKind) -> usize {
        self.kinds.iter().filter(|k| **k == kind).count()
    }
}

/// At least this many files, and one in [`SHARED_PART`] hundredths of all,
/// make a swap a shared one.
const SHARED_FILES: usize = 8;
const SHARED_PART: usize = 15;
/// A line of more words than this is not compared word by word.
const MAX_WORDS: usize = 400;
/// Above this many pairs of lines, a text is compared in parts, cut at lines
/// that it has once and had once.
const MAX_CELLS: usize = 250_000;

const LOCK_FILES: [&str; 13] = [
    "Cargo.lock",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "uv.lock",
    "poetry.lock",
    "Gemfile.lock",
    "composer.lock",
    "go.sum",
    "nsh.lock",
];

/// The folders of `path`, and its name.
fn parts(path: &str) -> (Vec<&str>, &str) {
    let mut folders: Vec<&str> = path.split('/').collect();
    let name = folders.pop().unwrap_or_default();
    (folders, name)
}

/// Whether a tool writes files of this name.
pub fn is_generated(path: &str) -> bool {
    let (folders, name) = parts(path);
    LOCK_FILES.contains(&name)
        || [".snap", ".min.js", ".min.css"]
            .iter()
            .any(|end| path.ends_with(end))
        || folders
            .iter()
            .any(|f| matches!(*f, "dist" | "vendor" | "generated" | "node_modules"))
}

/// Whether a file of this name can do harm out of proportion to its size: CI,
/// packages, containers, migrations, install scripts.
pub fn looks_first(path: &str) -> bool {
    let (folders, name) = parts(path);
    matches!(
        name,
        "Cargo.toml"
            | "package.json"
            | "pyproject.toml"
            | "go.mod"
            | "Gemfile"
            | "wrangler.toml"
            | "wrangler.json"
            | "wrangler.jsonc"
            | "install.sh"
            | ".gitlab-ci.yml"
    ) || ["Dockerfile", "docker-compose", ".env"]
        .iter()
        .any(|start| name.starts_with(start))
        || (name.starts_with("requirements") && name.ends_with(".txt"))
        || folders
            .iter()
            .any(|f| matches!(*f, ".github" | "migration" | "migrations"))
}

/// A line's words: a run of letters, of digits or of blanks, or one other
/// sign.
fn words(line: &str) -> Vec<&str> {
    let class = |c: char| match c {
        c if c.is_ascii_alphabetic() => 1,
        c if c.is_ascii_digit() => 2,
        c if c.is_whitespace() => 3,
        _ => 0,
    };
    let mut out = Vec::new();
    let mut from = 0;
    let mut last = 0;
    for (at, c) in line.char_indices() {
        let now = class(c);
        if at > from && (now == 0 || now != last) {
            out.push(&line[from..at]);
            from = at;
        }
        last = now;
    }
    if from < line.len() {
        out.push(&line[from..]);
    }
    out
}

/// A line without what a formatter moves: blanks, commas and the backslash
/// that joins lines.
fn squash_into(out: &mut String, line: &str) {
    out.extend(
        line.chars()
            .filter(|c| !c.is_whitespace() && *c != ',' && *c != '\\'),
    );
}

fn squash(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    squash_into(&mut out, line);
    out
}

/// How many ends of `a` and `b` are the same: at the start, then at the end.
fn same_ends<T: PartialEq>(a: &[T], b: &[T]) -> (usize, usize) {
    let head = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let ends = a[head..].iter().rev().zip(b[head..].iter().rev());
    (head, ends.take_while(|(x, y)| x == y).count())
}

/// What to do next on the way from one list to the other.
enum Edit {
    Keep,
    Drop,
    Add,
}

/// Walks from `a` to `b` by the longest run that both have, in order.
fn walk<T: PartialEq>(a: &[T], b: &[T], mut step: impl FnMut(Edit, usize, usize)) {
    let wide = b.len() + 1;
    let mut lcs = vec![0u32; (a.len() + 1) * wide];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i * wide + j] = if a[i] == b[j] {
                lcs[(i + 1) * wide + j + 1] + 1
            } else {
                lcs[(i + 1) * wide + j].max(lcs[i * wide + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            step(Edit::Keep, i, j);
            i += 1;
            j += 1;
        } else if i < a.len() && (j >= b.len() || lcs[(i + 1) * wide + j] >= lcs[i * wide + j + 1])
        {
            step(Edit::Drop, i, j);
            i += 1;
        } else {
            step(Edit::Add, i, j);
            j += 1;
        }
    }
}

/// The runs of words that differ between two lines; none when a line is too
/// long to compare.
fn swaps_of(before: &str, after: &str) -> Vec<Swap> {
    if before == after {
        return Vec::new();
    }
    let (a, b) = (words(before), words(after));
    if a.len() > MAX_WORDS || b.len() > MAX_WORDS {
        return Vec::new();
    }
    let (head, end) = same_ends(&a, &b);
    let (a, b) = (&a[head..a.len() - end], &b[head..b.len() - end]);
    let mut out = Vec::new();
    let mut swap = Swap {
        old: String::new(),
        new: String::new(),
    };
    walk(a, b, |edit, i, j| match edit {
        Edit::Drop => swap.old.push_str(a[i]),
        Edit::Add => swap.new.push_str(b[j]),
        Edit::Keep => {
            if !(swap.old.is_empty() && swap.new.is_empty()) {
                out.push(Swap {
                    old: std::mem::take(&mut swap.old),
                    new: std::mem::take(&mut swap.new),
                });
            }
        }
    });
    out.push(swap);
    // Both sides need a letter or a digit.
    let told = |text: &str| text.contains(|c: char| c.is_alphanumeric());
    out.retain(|swap| told(&swap.old) && told(&swap.new));
    out
}

/// The swaps that enough files share, the most common first.
pub fn shared_swaps(files: &[FileIn]) -> Vec<Swap> {
    let enough = SHARED_FILES.max((files.len() * SHARED_PART).div_ceil(100));
    // Fewer files than it takes share nothing, whatever they hold.
    if files.len() < enough {
        return Vec::new();
    }
    // One change to many files is the same pair of lines again and again.
    let mut known: HashMap<(&str, &str), Vec<Swap>> = HashMap::new();
    let mut count: HashMap<Swap, usize> = HashMap::new();
    for file in files {
        let mut mine: HashSet<&Swap> = HashSet::new();
        let pairs = || {
            let even = file.hunks.iter().filter(|h| h.old.len() == h.new.len());
            even.flat_map(|h| h.old.iter().copied().zip(h.new.iter().copied()))
        };
        for (old, new) in pairs() {
            known
                .entry((old, new))
                .or_insert_with(|| swaps_of(old, new));
        }
        for pair in pairs() {
            mine.extend(&known[&pair]);
        }
        for swap in mine {
            match count.get_mut(swap) {
                Some(n) => *n += 1,
                None => {
                    count.insert(swap.clone(), 1);
                }
            }
        }
    }
    let mut out: Vec<(Swap, usize)> = count.into_iter().filter(|(_, n)| *n >= enough).collect();
    out.sort_by(|(a, m), (b, n)| n.cmp(m).then_with(|| a.cmp(b)));
    out.into_iter().map(|(swap, _)| swap).collect()
}

/// The shared swaps as they are made in a line: the longest first.
pub struct Shared<'a>(Vec<&'a Swap>);

impl<'a> Shared<'a> {
    pub fn new(swaps: &'a [Swap]) -> Self {
        let mut by: Vec<&Swap> = swaps.iter().collect();
        by.sort_by_key(|swap| std::cmp::Reverse(swap.old.len()));
        Self(by)
    }

    fn swapped(&self, line: &str) -> String {
        let mut text = line.to_string();
        for swap in &self.0 {
            if text.contains(&swap.old) {
                text = text.replace(&swap.old, &swap.new);
            }
        }
        text
    }

    /// Whether the swaps are all of a hunk, give or take its line breaks.
    fn all_of(&self, hunk: &Hunk) -> bool {
        let mut new = String::new();
        hunk.new.iter().for_each(|line| squash_into(&mut new, line));
        squash(&self.swapped(&hunk.old.concat())) == new
    }

    /// Whether they are all a file got, give or take line breaks and the order
    /// of its lines.
    fn all_of_file(&self, file: &FileIn) -> bool {
        let mut left: HashMap<String, i64> = HashMap::new();
        for hunk in file.hunks.iter().filter(|hunk| !self.all_of(hunk)) {
            for line in &hunk.old {
                *left.entry(squash(&self.swapped(line))).or_default() += 1;
            }
            for line in &hunk.new {
                *left.entry(squash(line)).or_default() -= 1;
            }
        }
        left.values().all(|n| *n == 0)
    }

    /// What is left of a hunk once the swaps are out; `None` when they were
    /// all of it.
    pub fn without<'t>(&self, hunk: &Hunk<'t>) -> Option<Hunk<'t>> {
        if self.0.is_empty() {
            return Some(hunk.clone());
        }
        if self.all_of(hunk) {
            return None;
        }
        let mut came: HashMap<String, usize> = HashMap::new();
        for line in &hunk.new {
            *came.entry(squash(line)).or_default() += 1;
        }
        let mut take = |key: &str| match came.get_mut(key) {
            Some(n) if *n > 0 => {
                *n -= 1;
                true
            }
            _ => false,
        };
        let stays = |line: &&&str| !take(&squash(&self.swapped(line)));
        let old: Vec<&str> = hunk.old.iter().filter(stays).copied().collect();
        // What no old line became is new; of lines that are alike, the last.
        let new = hunk.new.iter().rev().filter(|line| take(&squash(line)));
        let mut new: Vec<&str> = new.copied().collect();
        new.reverse();
        (old.len() + new.len() > 0).then_some(Hunk { old, new })
    }
}

/// Sorts a change. The first that fits: deleted (to read), generated, moved,
/// same change, to read.
pub fn sort_files(files: &[FileIn]) -> Sorted {
    let swaps = shared_swaps(files);
    let shared = Shared::new(&swaps);
    let kind = |file: &FileIn| {
        if file.deleted {
            FileKind::Read
        } else if is_generated(file.path) {
            FileKind::Generated
        } else if file.hunks.is_empty() && file.from.is_some() {
            FileKind::Moved
        } else if !swaps.is_empty() && !file.hunks.is_empty() && shared.all_of_file(file) {
            FileKind::Same
        } else {
            FileKind::Read
        }
    };
    let kinds: Vec<FileKind> = files.iter().map(kind).collect();
    let first = files
        .iter()
        .zip(&kinds)
        .map(|(file, kind)| *kind == FileKind::Read && (file.deleted || looks_first(file.path)))
        .collect();
    Sorted {
        kinds,
        first,
        swaps,
    }
}

/// More pairs of a gone and a new file than this are not all compared: then
/// only files of one name are.
const MAX_PAIRS: usize = 40_000;

/// A file of fewer lines than this looks like many others.
const MOVED_LINES: usize = 5;

/// Which new file is which gone one, moved: the two share at least half of the
/// longer one's text. The likest pair goes first; of equals the one of the
/// same name, then the one with more folders in common, from the file up.
/// `gone` and `came` are paths with their texts; a pair is an index in each.
pub fn moved_pairs<'a>(
    gone: &[(&'a str, &'a str)],
    came: &[(&'a str, &'a str)],
) -> Vec<(usize, usize)> {
    /// The lines of a text without the blanks around them, by a number that
    /// each has in all texts, and how often they are there.
    struct Lines {
        each: Vec<(usize, usize)>,
        count: usize,
        chars: usize,
    }
    let mut known: HashMap<&str, usize> = HashMap::new();
    let mut length: Vec<usize> = Vec::new();
    let mut lines_of = |files: &[(&'a str, &'a str)]| -> Vec<Lines> {
        let mut out = Vec::new();
        for (_, text) in files {
            let mut each: Vec<usize> = Vec::new();
            for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
                each.push(*known.entry(line).or_insert_with(|| {
                    length.push(line.chars().count());
                    length.len() - 1
                }));
            }
            each.sort_unstable();
            out.push(Lines {
                count: each.len(),
                chars: each.iter().map(|line| length[*line]).sum(),
                each: each
                    .chunk_by(|a, b| a == b)
                    .map(|same| (same[0], same.len()))
                    .collect(),
            });
        }
        out
    };
    let (gone_lines, came_lines) = (lines_of(gone), lines_of(came));
    let shared = |old: &Lines, new: &Lines| -> usize {
        let (mut sum, mut at) = (0, 0);
        for (line, n) in &old.each {
            while new.each.get(at).is_some_and(|(other, _)| other < line) {
                at += 1;
            }
            if let Some((_, m)) = new.each.get(at).filter(|(other, _)| other == line) {
                sum += length[*line] * n.min(m);
            }
        }
        sum
    };
    let few = gone.len().saturating_mul(came.len()) <= MAX_PAIRS;
    let mut alike: Vec<(usize, bool, usize, usize, usize)> = Vec::new();
    for (i, file) in gone.iter().enumerate() {
        let old = &gone_lines[i];
        let (folders, name) = parts(file.0);
        for (j, new) in came_lines.iter().enumerate() {
            let (new_folders, new_name) = parts(came[j].0);
            let same_name = name == new_name;
            let longer = old.chars.max(new.chars);
            let common = if file.1 == came[j].1 {
                old.chars
            } else if old.count.min(new.count) < MOVED_LINES
                || !(few || same_name)
                || 2 * old.chars.min(new.chars) < longer
            {
                continue;
            } else {
                shared(old, new)
            };
            let short = old.count < MOVED_LINES;
            if longer == 0 || 2 * common < longer || (short && !same_name) {
                continue;
            }
            let ups = folders.iter().rev().zip(new_folders.iter().rev());
            let near = ups.take_while(|(a, b)| a == b).count();
            alike.push((common * 1_000_000 / longer, same_name, near, i, j));
        }
    }
    alike.sort_by(|a, b| {
        let key = |p: &(usize, bool, usize, usize, usize)| (p.0, p.1, p.2);
        key(b).cmp(&key(a)).then((a.3, a.4).cmp(&(b.3, b.4)))
    });
    let (mut old, mut new) = (HashSet::new(), HashSet::new());
    let mut out = Vec::new();
    for (.., i, j) in alike {
        if !old.contains(&i) && !new.contains(&j) {
            old.insert(i);
            new.insert(j);
            out.push((i, j));
        }
    }
    out
}

/// A changed file as a list shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkFile {
    pub path: String,
    #[serde(default)]
    pub kind: FileKind,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub added: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub removed: u32,
    /// It stands above the rest of those to read.
    #[serde(default, skip_serializing_if = "is_false")]
    pub first: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub deleted: bool,
    /// Its path before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Its lines are not known: no text, or too much of it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unknown: bool,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn is_false(b: &bool) -> bool {
    !b
}

impl WorkFile {
    /// `file` as it was sorted.
    pub fn of(file: &FileIn, kind: FileKind, first: bool) -> Self {
        let count = |lines: usize| u32::try_from(lines).unwrap_or(u32::MAX);
        Self {
            path: file.path.to_string(),
            kind,
            added: count(file.hunks.iter().map(|hunk| hunk.new.len()).sum()),
            removed: count(file.hunks.iter().map(|hunk| hunk.old.len()).sum()),
            first,
            deleted: file.deleted,
            from: file.from.map(str::to_string),
            unknown: false,
        }
    }
}

/// What one file went through: its text before and after each part of the
/// change, `None` where there was no such file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileParts<'a> {
    pub path: &'a str,
    pub parts: Vec<(Option<&'a str>, Option<&'a str>)>,
    /// It changed, and its lines are not known.
    pub unknown: bool,
}

/// The files of a change and what many of them share, the most common first.
/// A file that ended as it began is left out, and one that moved is told once,
/// where it is now.
pub fn sort_change<'a>(change: &[FileParts<'a>]) -> (Vec<FileIn<'a>>, Sorted) {
    let known = |file: &&FileParts<'a>| !file.unknown && !file.parts.is_empty();
    let ends = |file: &FileParts<'a>| -> (Option<&'a str>, Option<&'a str>) {
        let first = file.parts.first().and_then(|part| part.0);
        (first, file.parts.last().and_then(|part| part.1))
    };
    let (mut gone, mut came, mut files) = (Vec::new(), Vec::new(), Vec::new());
    for file in change.iter().filter(known) {
        match ends(file) {
            (None, None) => {}
            (Some(text), None) => gone.push((file.path, text)),
            (None, Some(text)) => came.push((file.path, text)),
            (Some(_), Some(_)) => {
                let hunks: Vec<Hunk> = file
                    .parts
                    .iter()
                    .flat_map(|(old, new)| hunks_of(old.unwrap_or(""), new.unwrap_or("")))
                    .collect();
                if !hunks.is_empty() {
                    files.push(FileIn {
                        path: file.path,
                        hunks,
                        ..FileIn::default()
                    });
                }
            }
        }
    }
    let pairs = moved_pairs(&gone, &came);
    for (nth, (path, text)) in came.iter().enumerate() {
        let from = pairs.iter().find(|(_, new)| *new == nth);
        let from = from.map(|(old, _)| gone[*old]);
        files.push(FileIn {
            path,
            hunks: hunks_of(from.map_or("", |(_, old)| old), text),
            from: from.map(|(path, _)| path),
            deleted: false,
        });
    }
    for (nth, (path, text)) in gone.iter().enumerate() {
        if pairs.iter().all(|(old, _)| *old != nth) {
            files.push(FileIn {
                path,
                hunks: hunks_of(text, ""),
                from: None,
                deleted: true,
            });
        }
    }
    files.sort_by_key(|file| file.path);
    let sorted = sort_files(&files);
    (files, sorted)
}

/// [`sort_change`] as a list shows it, those to read first. At the end, those
/// whose lines are not known.
pub fn list_change(change: &[FileParts]) -> (Vec<WorkFile>, Vec<Swap>) {
    let (files, sorted) = sort_change(change);
    let mut out: Vec<WorkFile> = files
        .iter()
        .enumerate()
        .map(|(at, file)| WorkFile::of(file, sorted.kinds[at], sorted.first[at]))
        .collect();
    out.extend(change.iter().filter(|file| file.unknown).map(|file| {
        let generated = is_generated(file.path);
        WorkFile {
            path: file.path.to_string(),
            kind: match generated {
                true => FileKind::Generated,
                false => FileKind::Read,
            },
            first: !generated && looks_first(file.path),
            unknown: true,
            ..WorkFile::default()
        }
    }));
    out.sort_by_key(|file| file.kind);
    (out, sorted.swaps)
}

/// What one turn's steps changed, and the whole session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Work {
    /// Every file that the session changed, once.
    pub all: FileList,
    /// What many of them got, the most common first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub swaps: Vec<Swap>,
    /// The turn's own part.
    pub turn: Totals,
    /// The steps of the turn that changed files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<StepFiles>,
    /// Files that git shows as changed and no call accounts for.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub outside: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileList {
    /// Those to read first.
    pub files: Vec<WorkFile>,
    /// How many are left out at the end.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub more: u32,
}

/// The files of one step, each with that step's part of it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepFiles {
    /// [`crate::worksteps::Step::id`].
    pub id: String,
    pub list: FileList,
}

/// A list of files in four numbers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Totals {
    pub files: u32,
    pub read: u32,
    pub added: u32,
    pub removed: u32,
}

impl FileList {
    /// `files`, at most `most` of them.
    pub fn new(mut files: Vec<WorkFile>, most: usize) -> Self {
        let more = files.len().saturating_sub(most);
        files.truncate(most);
        Self {
            files,
            more: u32::try_from(more).unwrap_or(u32::MAX),
        }
    }
}

impl Totals {
    pub fn of<'a>(files: impl IntoIterator<Item = &'a WorkFile>) -> Self {
        let mut sum = Self::default();
        for file in files {
            sum.files += 1;
            sum.read += u32::from(file.kind == FileKind::Read);
            sum.added = sum.added.saturating_add(file.added);
            sum.removed = sum.removed.saturating_add(file.removed);
        }
        sum
    }
}

/// A changed line of one file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkLine {
    /// It came; else it went.
    pub add: bool,
    /// Where it stands in the new file, or stood in the old one.
    pub n: u32,
    pub text: String,
    /// It only got what many files got.
    #[serde(default, skip_serializing_if = "is_false")]
    pub shared: bool,
}

/// The changed lines between two texts, in order.
pub fn changed_lines(old: &str, new: &str, shared: &Shared) -> Vec<WorkLine> {
    // A line of a hunk is a piece of its text: where it starts tells which.
    let numbers = |text: &str| -> HashMap<usize, u32> {
        let starts = text.split('\n').map(|line| line.as_ptr() as usize);
        starts.zip(1..).collect()
    };
    let (olds, news) = (numbers(old), numbers(new));
    let place = |line: &str| line.as_ptr() as usize;
    let mut out = Vec::new();
    for hunk in hunks_of(old, new) {
        let left = shared.without(&hunk).unwrap_or_default();
        let own: HashSet<usize> = left.old.iter().chain(&left.new).map(|l| place(l)).collect();
        for (add, lines, at) in [(false, &hunk.old, &olds), (true, &hunk.new, &news)] {
            out.extend(lines.iter().map(|line| WorkLine {
                add,
                n: at.get(&place(line)).copied().unwrap_or_default(),
                text: line.to_string(),
                shared: !own.contains(&place(line)),
            }));
        }
    }
    out
}

/// The folder a file is listed under: its first two, its only one, or none.
pub fn folder_of(path: &str) -> &str {
    let mut cuts = path.match_indices('/').map(|(at, _)| at);
    match (cuts.next(), cuts.next()) {
        (Some(_), Some(two)) => &path[..two],
        (Some(one), None) => &path[..one],
        _ => "",
    }
}

/// The files to read, by index: those to look at first in the order of their
/// names, then folder by folder with the biggest change first.
pub fn reading_order(files: &[WorkFile]) -> (Vec<usize>, Vec<(&str, Vec<usize>)>) {
    let read = (0..files.len()).filter(|at| files[*at].kind == FileKind::Read);
    let (mut first, rest): (Vec<usize>, Vec<usize>) = read.partition(|at| files[*at].first);
    first.sort_by_key(|at| &files[*at].path);
    let mut folders: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for at in rest {
        folders
            .entry(folder_of(&files[at].path))
            .or_default()
            .push(at);
    }
    for list in folders.values_mut() {
        list.sort_by_key(|at| {
            let file = &files[*at];
            (std::cmp::Reverse(file.added + file.removed), &file.path)
        });
    }
    (first, folders.into_iter().collect())
}

/// The hunks between two texts: only lines that changed, none around them.
pub fn hunks_of<'a>(old: &'a str, new: &'a str) -> Vec<Hunk<'a>> {
    let cut = |text: &'a str| -> Vec<&'a str> {
        match text {
            "" => Vec::new(),
            text => text
                .strip_suffix('\n')
                .unwrap_or(text)
                .split('\n')
                .collect(),
        }
    };
    let mut out = Vec::new();
    add_hunks(&mut out, &cut(old), &cut(new));
    out
}

fn add_hunks<'a>(out: &mut Vec<Hunk<'a>>, a: &[&'a str], b: &[&'a str]) {
    let (head, end) = same_ends(a, b);
    let (a, b) = (&a[head..a.len() - end], &b[head..b.len() - end]);
    if a.is_empty() && b.is_empty() {
        return;
    }
    if !a.is_empty() && !b.is_empty() && a.len().saturating_mul(b.len()) > MAX_CELLS {
        let stays = anchors(a, b);
        if !stays.is_empty() {
            let (mut i, mut j) = (0, 0);
            for (at_a, at_b) in stays.into_iter().chain([(a.len(), b.len())]) {
                add_hunks(out, &a[i..at_a], &b[j..at_b]);
                (i, j) = (at_a + 1, at_b + 1);
            }
            return;
        }
        // Nothing to cut it at: all of it changed.
        out.push(Hunk {
            old: a.to_vec(),
            new: b.to_vec(),
        });
        return;
    }
    let mut hunk = Hunk::default();
    let mut close = |hunk: &mut Hunk<'a>| {
        if *hunk != Hunk::default() {
            out.push(std::mem::take(hunk));
        }
    };
    walk(a, b, |edit, i, j| match edit {
        Edit::Drop => hunk.old.push(a[i]),
        Edit::Add => hunk.new.push(b[j]),
        Edit::Keep => close(&mut hunk),
    });
    close(&mut hunk);
}

/// Lines that both sides have exactly once, as many as stand in the same
/// order on both: where they are in `a` and in `b`.
fn anchors(a: &[&str], b: &[&str]) -> Vec<(usize, usize)> {
    // How often a line is on each side, and where it was last.
    let mut lines: HashMap<&str, [(usize, usize); 2]> = HashMap::new();
    for (side, text) in [a, b].into_iter().enumerate() {
        for (at, line) in text.iter().enumerate() {
            let seen = &mut lines.entry(line).or_default()[side];
            *seen = (seen.0 + 1, at);
        }
    }
    let mut pairs: Vec<(usize, usize)> = lines
        .into_values()
        .filter(|[a, b]| a.0 == 1 && b.0 == 1)
        .map(|[a, b]| (a.1, b.1))
        .collect();
    pairs.sort_unstable();
    // The longest rising run of places in `b`: for each length, the pair that
    // ends such a run lowest, and before each pair the one it goes on from.
    let mut ends: Vec<usize> = Vec::new();
    let mut before: Vec<Option<usize>> = Vec::with_capacity(pairs.len());
    for (at, pair) in pairs.iter().enumerate() {
        let len = ends.partition_point(|end| pairs[*end].1 < pair.1);
        before.push(len.checked_sub(1).map(|n| ends[n]));
        match ends.get_mut(len) {
            Some(end) => *end = at,
            None => ends.push(at),
        }
    }
    let mut out = Vec::new();
    let mut at = ends.last().copied();
    while let Some(pair) = at {
        out.push(pairs[pair]);
        at = before[pair];
    }
    out.reverse();
    out
}

/// `183 same change, 35 moved, 3 generated`: what is not listed file by file.
pub fn folded_line(files: &[WorkFile]) -> String {
    [
        (FileKind::Same, "same change"),
        (FileKind::Moved, "moved"),
        (FileKind::Generated, "generated"),
    ]
    .into_iter()
    .map(|(kind, what)| (files.iter().filter(|f| f.kind == kind).count(), what))
    .filter(|(n, _)| *n > 0)
    .map(|(n, what)| format!("{n} {what}"))
    .collect::<Vec<_>>()
    .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_file_is_compared_line_by_line_too() {
        let line = |n: usize, name: &str| match n % 7 {
            0 => format!("use {name}::part_{n};\n"),
            1 => "}\n".to_string(),
            _ => format!("line {n}\n"),
        };
        let text = |name: &str| (0..4000).map(|n| line(n, name)).collect::<String>();
        let (old, new) = (text("modron"), text("teumi") + "one more\n");
        let hunks = hunks_of(&old, &new);
        assert_eq!(hunks.len(), 4000 / 7 + 2);
        assert_eq!(hunks[1].old, ["use modron::part_7;"]);
        assert_eq!(hunks[1].new, ["use teumi::part_7;"]);
        assert_eq!(hunks.last().unwrap().new, ["one more"]);
        // Two texts with nothing in common are one hunk, and it is quick.
        let (old, new) = ("a\n".repeat(900), "b\n".repeat(901));
        let hunks = hunks_of(&old, &new);
        assert_eq!((hunks.len(), hunks[0].new.len()), (1, 901));
    }

    #[test]
    fn names_say_what_a_tool_writes_and_what_to_look_at_first() {
        for path in [
            "Cargo.lock",
            "a/go.sum",
            "ui/dist/a.js",
            "x.min.css",
            "a/b.snap",
        ] {
            assert!(is_generated(path), "{path}");
        }
        for path in ["src/dist.rs", "vendor.rs", "lock.rs"] {
            assert!(!is_generated(path), "{path}");
        }
        for path in [
            ".github/workflows/ci.yml",
            "a/Cargo.toml",
            "Dockerfile.dev",
            "db/migrations/1.sql",
            "requirements-dev.txt",
            "scripts/install.sh",
        ] {
            assert!(looks_first(path), "{path}");
        }
        for path in ["src/migrations.rs", "docs/install.sh.md", "Cargo.lock"] {
            assert!(!looks_first(path), "{path}");
        }
    }

    #[test]
    fn a_gone_and_a_new_file_of_half_the_same_text_are_one_that_moved() {
        let text = |own: &str| {
            let same: String = (0..5).map(|n| format!("fn part_{n}() {{}}\n")).collect();
            format!("{same}\n  use {own};\n")
        };
        let (one, two) = (text("modron"), text("teumi"));
        let gone = [
            ("old/a/lib.rs", one.as_str()),
            ("old/mod.rs", "mod a;\n"),
            ("old/empty.rs", ""),
        ];
        // The likest, whatever its name; of equals the one of its name, then
        // the one that keeps more of its folders.
        let main = ("new/main.rs", one.as_str());
        let lib = ("new/lib.rs", two.as_str());
        assert_eq!(moved_pairs(&gone, &[lib, main]), [(0, 1)]);
        assert_eq!(moved_pairs(&gone, &[lib]), [(0, 0)]);
        let equals = [main, ("new/b/lib.rs", &one), ("new/a/lib.rs", &one)];
        assert_eq!(moved_pairs(&gone, &equals), [(0, 2)]);
        // A short one only as it was, under its name.
        let short = [("new/mod.rs", "mod b;\n"), ("new/x.rs", "mod a;\n")];
        assert_eq!(moved_pairs(&gone, &short), []);
        assert_eq!(moved_pairs(&gone, &[("new/mod.rs", "mod a;\n")]), [(1, 0)]);
    }

    #[test]
    fn a_change_lists_each_file_once_as_it_ended() {
        let part = |path, parts: &[(Option<&'static str>, Option<&'static str>)]| FileParts {
            path,
            parts: parts.to_vec(),
            unknown: false,
        };
        let change = [
            part("z/moved.rs", &[(None, Some("a\nb\n"))]),
            part("a/moved.rs", &[(Some("a\nb\n"), None)]),
            part("back.rs", &[(Some("x\n"), Some("x\n"))]),
            part(
                "came_and_went.rs",
                &[(None, Some("x\n")), (Some("x\n"), None)],
            ),
            part(
                "twice.rs",
                &[
                    (Some("1\n2\n"), Some("1\n3\n")),
                    (Some("1\n3\n"), Some("4\n3\n")),
                ],
            ),
            part("gone.rs", &[(Some("x\n"), None)]),
            FileParts {
                path: "logo.png",
                unknown: true,
                ..FileParts::default()
            },
        ];
        let (files, swaps) = list_change(&change);
        let told: Vec<_> = files
            .iter()
            .map(|f| (f.path.as_str(), f.kind, f.added, f.removed, f.first))
            .collect();
        assert_eq!(
            told,
            [
                ("gone.rs", FileKind::Read, 0, 1, true),
                ("twice.rs", FileKind::Read, 2, 2, false),
                ("logo.png", FileKind::Read, 0, 0, false),
                ("z/moved.rs", FileKind::Moved, 0, 0, false),
            ]
        );
        assert_eq!(files[3].from.as_deref(), Some("a/moved.rs"));
        assert!(files[2].unknown && swaps.is_empty());
    }

    #[test]
    fn a_changed_line_has_its_number_and_says_when_all_files_got_it() {
        let swaps = [Swap {
            old: "modron".into(),
            new: "teumi".into(),
        }];
        let old = "use modron;\n\nkeep\nlet a = modron();\n";
        let new = "use teumi;\n\nkeep\nlet a = teumi(1);\nmore\n";
        let lines = changed_lines(old, new, &Shared::new(&swaps));
        let told: Vec<_> = lines
            .iter()
            .map(|l| (l.add, l.n, l.text.as_str(), l.shared))
            .collect();
        assert_eq!(
            told,
            [
                (false, 1, "use modron;", true),
                (true, 1, "use teumi;", true),
                (false, 4, "let a = modron();", false),
                (true, 4, "let a = teumi(1);", false),
                (true, 5, "more", false),
            ]
        );
    }

    #[test]
    fn files_to_read_stand_by_folder_the_biggest_change_first() {
        let file = |(path, added): (&str, u32)| WorkFile {
            path: path.into(),
            first: looks_first(path),
            added,
            ..WorkFile::default()
        };
        let files = [
            ("b/x/1.rs", 1),
            ("b/x/2.rs", 5),
            ("a.md", 1),
            ("Cargo.toml", 1),
            ("a/c.rs", 1),
        ]
        .map(file);
        let (first, folders) = reading_order(&files);
        assert_eq!(first, [3]);
        assert_eq!(
            folders,
            [("", vec![2]), ("a", vec![4]), ("b/x", vec![1, 0])]
        );
    }

    /// Only a file that is not there any more was deleted: an edit that takes
    /// a passage out, even the last one, leaves nothing in its place as well.
    #[test]
    fn a_passage_taken_out_deletes_no_file() {
        let file = |path, new| FileParts {
            path,
            parts: vec![(Some("one\ntwo\n"), new)],
            ..FileParts::default()
        };
        let change = [
            file("cut.rs", Some("one\n")),
            file("empty.rs", Some("")),
            file("gone.rs", None),
        ];
        let (files, _) = list_change(&change);
        let told: Vec<_> = files.iter().map(|f| (f.path.as_str(), f.deleted)).collect();
        assert_eq!(
            told,
            [("cut.rs", false), ("empty.rs", false), ("gone.rs", true)]
        );
    }
}
