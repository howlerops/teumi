//! Wave planning for the tool calls of one model turn.
//!
//! Calls run in order, except that neighbours which cannot affect each other
//! share a wave and run concurrently: independent reads, and edits to
//! different files. Anything the planner cannot reason about (`bash`,
//! `verify`, a prompting call, a sweep across a directory) is a barrier and
//! runs alone, in place. Results are always reported in call order, so the
//! transcript is the same as the sequential one.

use std::collections::HashSet;
use std::path::PathBuf;

/// What one call touches, as far as the planner can tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallClass {
    /// Runs alone: ordering with every other call matters or is unknown.
    Barrier,
    /// Reads this file only.
    ReadFile(PathBuf),
    /// Reads something the planner cannot name (grep, glob, a delegate).
    ReadOpaque,
    /// Rewrites this file only.
    WriteFile(PathBuf),
}

/// Splits `classes` into consecutive `[start, end)` waves. Within a wave no
/// two calls conflict: a write conflicts with any read or write of the same
/// file and with every opaque read; reads never conflict with each other.
pub fn plan_waves(classes: &[CallClass]) -> Vec<(usize, usize)> {
    let mut waves = Vec::new();
    let mut start = 0usize;
    let mut writes: HashSet<&PathBuf> = HashSet::new();
    let mut reads: HashSet<&PathBuf> = HashSet::new();
    let mut opaque_read = false;
    for (i, class) in classes.iter().enumerate() {
        let conflict = match class {
            CallClass::Barrier => true,
            CallClass::ReadFile(path) => writes.contains(path),
            CallClass::ReadOpaque => !writes.is_empty(),
            CallClass::WriteFile(path) => {
                writes.contains(path) || reads.contains(path) || opaque_read
            }
        };
        if conflict && i > start {
            waves.push((start, i));
            start = i;
            writes.clear();
            reads.clear();
            opaque_read = false;
        }
        match class {
            CallClass::Barrier => {
                waves.push((i, i + 1));
                start = i + 1;
            }
            CallClass::ReadFile(path) => {
                reads.insert(path);
            }
            CallClass::ReadOpaque => opaque_read = true,
            CallClass::WriteFile(path) => {
                writes.insert(path);
            }
        }
    }
    if start < classes.len() {
        waves.push((start, classes.len()));
    }
    waves
}

#[cfg(test)]
mod tests {
    use super::*;
    use CallClass::*;

    fn p(name: &str) -> PathBuf {
        PathBuf::from(format!("/w/{name}"))
    }

    #[test]
    fn independent_reads_share_one_wave() {
        let classes = [
            ReadFile(p("a")),
            ReadFile(p("b")),
            ReadOpaque,
            ReadFile(p("a")),
        ];
        assert_eq!(plan_waves(&classes), vec![(0, 4)]);
    }

    #[test]
    fn edits_to_different_files_share_a_wave_and_same_file_edits_do_not() {
        let classes = [WriteFile(p("a")), WriteFile(p("b")), WriteFile(p("a"))];
        assert_eq!(plan_waves(&classes), vec![(0, 2), (2, 3)]);
    }

    #[test]
    fn a_read_after_an_edit_of_the_same_file_waits_for_it() {
        let classes = [WriteFile(p("a")), ReadFile(p("a")), ReadFile(p("b"))];
        assert_eq!(plan_waves(&classes), vec![(0, 1), (1, 3)]);
        // A different file is free to overlap.
        let classes = [WriteFile(p("a")), ReadFile(p("b"))];
        assert_eq!(plan_waves(&classes), vec![(0, 2)]);
    }

    #[test]
    fn an_edit_after_a_read_of_the_same_file_waits_too() {
        let classes = [ReadFile(p("a")), WriteFile(p("a"))];
        assert_eq!(plan_waves(&classes), vec![(0, 1), (1, 2)]);
    }

    #[test]
    fn opaque_reads_and_writes_never_overlap() {
        let classes = [WriteFile(p("a")), ReadOpaque, WriteFile(p("b"))];
        assert_eq!(plan_waves(&classes), vec![(0, 1), (1, 2), (2, 3)]);
        let classes = [ReadOpaque, WriteFile(p("b"))];
        assert_eq!(plan_waves(&classes), vec![(0, 1), (1, 2)]);
    }

    #[test]
    fn barriers_run_alone_in_place() {
        let classes = [
            WriteFile(p("a")),
            Barrier,
            WriteFile(p("b")),
            WriteFile(p("c")),
            Barrier,
            Barrier,
            ReadFile(p("a")),
        ];
        assert_eq!(
            plan_waves(&classes),
            vec![(0, 1), (1, 2), (2, 4), (4, 5), (5, 6), (6, 7)]
        );
    }

    #[test]
    fn waves_cover_every_call_exactly_once_in_order() {
        let classes = [
            ReadFile(p("a")),
            WriteFile(p("a")),
            Barrier,
            ReadOpaque,
            WriteFile(p("x")),
            WriteFile(p("y")),
        ];
        let waves = plan_waves(&classes);
        let mut next = 0;
        for (start, end) in &waves {
            assert_eq!(*start, next);
            assert!(end > start);
            next = *end;
        }
        assert_eq!(next, classes.len());
        assert!(plan_waves(&[]).is_empty());
    }
}
