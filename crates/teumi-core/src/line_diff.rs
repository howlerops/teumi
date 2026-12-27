//! What changed between two texts, line by line.

/// The line-diff table limit (old lines x new lines, after trimming the
/// common start and end); above it the change is shown as all-removed
/// then all-added.
const MAX_DIFF_CELLS: usize = 1_000_000;

/// One run of changed lines: removed old lines, then added new lines,
/// starting at `line` (1-based, in the new file).
#[derive(Debug, PartialEq, Eq)]
pub struct Hunk {
    pub line: usize,
    pub removed: Vec<String>,
    pub added: Vec<String>,
}

/// The changed runs between two texts, line by line.
pub fn diff_lines(old: &str, new: &str) -> Vec<Hunk> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let start = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let end = a[start..]
        .iter()
        .rev()
        .zip(b[start..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (a_mid, b_mid) = (&a[start..a.len() - end], &b[start..b.len() - end]);
    if a_mid.is_empty() && b_mid.is_empty() {
        return Vec::new();
    }
    // Edit script over the middle: true = kept, then which side moved.
    #[derive(Clone, Copy, PartialEq)]
    enum Op {
        Keep,
        Del,
        Add,
    }
    let mut ops: Vec<Op> = Vec::new();
    if a_mid.len().saturating_mul(b_mid.len()) <= MAX_DIFF_CELLS {
        let (n, m) = (a_mid.len(), b_mid.len());
        // lcs[i][j] = LCS length of a_mid[i..] and b_mid[j..].
        let mut lcs = vec![0u32; (n + 1) * (m + 1)];
        let at = |i: usize, j: usize| i * (m + 1) + j;
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                lcs[at(i, j)] = if a_mid[i] == b_mid[j] {
                    lcs[at(i + 1, j + 1)] + 1
                } else {
                    lcs[at(i + 1, j)].max(lcs[at(i, j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n || j < m {
            if i < n && j < m && a_mid[i] == b_mid[j] {
                ops.push(Op::Keep);
                i += 1;
                j += 1;
            } else if j < m && (i == n || lcs[at(i, j + 1)] >= lcs[at(i + 1, j)]) {
                ops.push(Op::Add);
                j += 1;
            } else {
                ops.push(Op::Del);
                i += 1;
            }
        }
    } else {
        ops.extend(std::iter::repeat_n(Op::Del, a_mid.len()));
        ops.extend(std::iter::repeat_n(Op::Add, b_mid.len()));
    }
    let mut hunks: Vec<Hunk> = Vec::new();
    let (mut i, mut j) = (0, 0);
    let mut open = false;
    for op in ops {
        match op {
            Op::Keep => {
                open = false;
                i += 1;
                j += 1;
            }
            Op::Del | Op::Add => {
                if !open {
                    hunks.push(Hunk {
                        line: start + j + 1,
                        removed: Vec::new(),
                        added: Vec::new(),
                    });
                    open = true;
                }
                let hunk = hunks.last_mut().expect("opened above");
                if op == Op::Del {
                    hunk.removed.push(a_mid[i].replace('\t', "    "));
                    i += 1;
                } else {
                    hunk.added.push(b_mid[j].replace('\t', "    "));
                    j += 1;
                }
            }
        }
    }
    hunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_lines_finds_separate_hunks() {
        let hunks = diff_lines("a\nb\nc\nd\ne\n", "a\nB\nc\nd\nE\nf\n");
        assert_eq!(
            hunks,
            vec![
                Hunk {
                    line: 2,
                    removed: vec!["b".into()],
                    added: vec!["B".into()]
                },
                Hunk {
                    line: 5,
                    removed: vec!["e".into()],
                    added: vec!["E".into(), "f".into()]
                },
            ]
        );
    }
}
