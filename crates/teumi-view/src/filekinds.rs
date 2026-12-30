//! What a change comes to, file by file: the few files worth reading, and
//! those that only got what all the others got, only moved, or were written by
//! a tool. Plain text comparison, no model. Laelaps sorts by the same rules in
//! TypeScript, and both pass `tests/steps-examples.json`.

use std::collections::{BTreeMap, HashMap, HashSet};

/// What a changed file is to a person who looks through the change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FileKind {
    /// Worth reading.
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
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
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
/// names, then folder by folder with the biggest change (`size`) first.
pub fn reading_order<'a>(
    files: &[FileIn<'a>],
    sorted: &Sorted,
    size: impl Fn(usize) -> u32,
) -> (Vec<usize>, Vec<(&'a str, Vec<usize>)>) {
    let read = (0..files.len()).filter(|at| sorted.kinds[*at] == FileKind::Read);
    let (mut first, rest): (Vec<usize>, Vec<usize>) = read.partition(|at| sorted.first[*at]);
    first.sort_by_key(|at| files[*at].path);
    let mut folders: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for at in rest {
        folders
            .entry(folder_of(files[at].path))
            .or_default()
            .push(at);
    }
    for list in folders.values_mut() {
        list.sort_by_key(|at| (std::cmp::Reverse(size(*at)), files[*at].path));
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
pub fn folded_line(sorted: &Sorted) -> String {
    [
        (FileKind::Same, "same change"),
        (FileKind::Moved, "moved"),
        (FileKind::Generated, "generated"),
    ]
    .into_iter()
    .map(|(kind, what)| (sorted.count(kind), what))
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
    fn files_to_read_stand_by_folder_the_biggest_change_first() {
        let file = |path| FileIn {
            path,
            ..FileIn::default()
        };
        let files = ["b/x/1.rs", "b/x/2.rs", "a.md", "Cargo.toml", "a/c.rs"].map(file);
        let sorted = sort_files(&files);
        let sizes = [1, 5, 1, 1, 1];
        let (first, folders) = reading_order(&files, &sorted, |at| sizes[at]);
        assert_eq!(first, [3]);
        assert_eq!(
            folders,
            [("", vec![2]), ("a", vec![4]), ("b/x", vec![1, 0])]
        );
    }
}
