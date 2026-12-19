//! Package installs: npm / pnpm / yarn / bun and pip, with download and
//! progress lines dropped and repeated notices counted.

use super::{keep_unless, tidy_blanks};

/// Names listed when a run of similar notices is folded into one line.
const NAMES_SHOWN: usize = 5;

pub(super) fn node(lines: &[String]) -> Vec<String> {
    let mut deprecated: Vec<String> = Vec::new();
    let mut rest: Vec<String> = Vec::new();
    for line in lines {
        let lower = line.to_ascii_lowercase();
        if let Some(what) = lower
            .strip_prefix("npm warn deprecated ")
            .or_else(|| lower.strip_prefix(" warn deprecated "))
        {
            let name = what.split(':').next().unwrap_or(what).trim();
            deprecated.push(name.to_string());
            continue;
        }
        rest.push(line.clone());
    }
    let mut out = keep_unless(&rest, |line| {
        let t = line.trim();
        t.starts_with("Progress: resolved")
            || t.contains("packages are looking for funding")
            || t.contains("package is looking for funding")
            || t == "run `npm fund` for details"
            || (t.len() >= 10 && t.chars().all(|c| c == '+' || c == '-'))
            || t.starts_with("info ")
            || is_yarn_step(t)
    });
    if !deprecated.is_empty() {
        out.insert(0, folded("npm warn deprecated", &deprecated));
    }
    tidy_blanks(out)
}

/// `[1/4] Resolving packages...`
fn is_yarn_step(line: &str) -> bool {
    line.starts_with('[')
        && line.split_once(']').is_some_and(|(step, _)| {
            step[1..].contains('/') && step[1..].chars().all(|c| c.is_ascii_digit() || c == '/')
        })
}

pub(super) fn pip(lines: &[String]) -> Vec<String> {
    let mut satisfied: Vec<String> = Vec::new();
    let mut rest: Vec<String> = Vec::new();
    for line in lines {
        if let Some(what) = line.strip_prefix("Requirement already satisfied: ") {
            let name = what.split_whitespace().next().unwrap_or(what);
            satisfied.push(name.to_string());
            continue;
        }
        rest.push(line.clone());
    }
    let mut out = keep_unless(&rest, |line| {
        let t = line.trim();
        t.starts_with("Collecting ")
            || t.starts_with("Downloading ")
            || t.starts_with("Using cached ")
            || t.starts_with("Obtaining ")
            || t.starts_with("Stored in directory:")
            || t.starts_with("Created wheel for ")
            || t.ends_with("... done")
    });
    if !satisfied.is_empty() {
        out.insert(0, folded("Requirement already satisfied", &satisfied));
    }
    tidy_blanks(out)
}

/// `label: N packages (a, b, c, d, e, ...)`.
fn folded(label: &str, names: &[String]) -> String {
    let shown: Vec<&str> = names.iter().take(NAMES_SHOWN).map(String::as_str).collect();
    let more = if names.len() > NAMES_SHOWN {
        ", ..."
    } else {
        ""
    };
    format!(
        "{label}: {} package{} ({}{more})",
        names.len(),
        if names.len() == 1 { "" } else { "s" },
        shown.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::super::compress;

    #[test]
    fn npm_install_folds_deprecations_and_funding() {
        let mut raw = String::new();
        for i in 0..12 {
            raw.push_str(&format!(
                "npm warn deprecated pkg-{i}@1.0.{i}: This module is not supported, and leaks memory. Do not use it.\n"
            ));
        }
        raw.push_str(
            "\nadded 312 packages, and audited 313 packages in 9s\n\n\
             52 packages are looking for funding\n\
             \x20 run `npm fund` for details\n\n\
             found 0 vulnerabilities\n",
        );
        let c = compress("npm install", &raw, Some(0)).expect("trimmed");
        assert_eq!(
            c.text,
            "npm warn deprecated: 12 packages (pkg-0@1.0.0, pkg-1@1.0.1, pkg-2@1.0.2, pkg-3@1.0.3, pkg-4@1.0.4, ...)\n\n\
             added 312 packages, and audited 313 packages in 9s\n\n\
             found 0 vulnerabilities"
        );
    }

    #[test]
    fn pnpm_install_drops_progress() {
        let mut raw = String::new();
        for i in 0..40 {
            raw.push_str(&format!(
                "Progress: resolved {i}, reused {i}, downloaded 0, added 0\n"
            ));
        }
        raw.push_str("Packages: +312\n++++++++++++++++++++++++++++++++++++++++\n\ndependencies:\n+ react 18.2.0\n\nDone in 3.2s\n");
        let c = compress("pnpm install", &raw, Some(0)).expect("trimmed");
        assert_eq!(
            c.text,
            "Packages: +312\n\ndependencies:\n+ react 18.2.0\n\nDone in 3.2s"
        );
    }

    #[test]
    fn pip_install_keeps_result_and_errors() {
        let mut raw = String::new();
        for i in 0..10 {
            raw.push_str(&format!(
                "Requirement already satisfied: dep{i}>=1.0 in ./venv/lib/python3.12/site-packages (from app) (1.{i})\n"
            ));
        }
        raw.push_str(
            "Collecting requests\n\
             \x20 Downloading requests-2.31.0-py3-none-any.whl (62 kB)\n\
             \x20    ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━ 62.6/62.6 kB 3.1 MB/s eta 0:00:00\n\
             Installing collected packages: requests\n\
             ERROR: pip's dependency resolver does not currently take into account all the packages\n\
             Successfully installed requests-2.31.0\n",
        );
        let c = compress("pip install requests", &raw, Some(0)).expect("trimmed");
        assert_eq!(
            c.text,
            "Requirement already satisfied: 10 packages (dep0>=1.0, dep1>=1.0, dep2>=1.0, dep3>=1.0, dep4>=1.0, ...)\n\
             Installing collected packages: requests\n\
             ERROR: pip's dependency resolver does not currently take into account all the packages\n\
             Successfully installed requests-2.31.0"
        );
    }
}
