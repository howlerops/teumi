//! Build and image tools: `docker build` / `pull` / `push` (and compose),
//! `make`, the Go toolchain outside `go test`, and `uv` syncs.

use super::{is_signal, keep_unless, tidy_blanks};

/// Layer-progress verbs of the classic `docker pull` / `push` output
/// (`a1b2c3d4: Pull complete`).
const LAYER_VERBS: [&str; 13] = [
    "Pulling fs layer",
    "Waiting",
    "Downloading",
    "Verifying Checksum",
    "Download complete",
    "Extracting",
    "Pull complete",
    "Already exists",
    "Preparing",
    "Pushing",
    "Pushed",
    "Layer already exists",
    "Mounted from",
];

/// `docker build` (BuildKit plain progress), `docker pull` / `push`, and the
/// compose equivalents. Each BuildKit step becomes its header line with how
/// it ended (`#5 [2/6] RUN npm ci (12.3s)`); a step that failed keeps every
/// line. Layer progress lines go; everything else stays.
pub(super) fn docker(lines: &[String]) -> Vec<String> {
    let mut out: Vec<Option<String>> = Vec::new();
    // Per BuildKit step: index of its slot in `out`, its lines, whether it
    // failed, and how it ended.
    let mut steps: Vec<Step> = Vec::new();
    for line in lines {
        if is_layer_progress(line) {
            continue;
        }
        let Some((id, rest)) = buildkit_line(line) else {
            out.push(Some(line.clone()));
            continue;
        };
        let step = match steps.iter_mut().position(|s| s.id == id) {
            Some(i) => &mut steps[i],
            None => {
                out.push(None);
                steps.push(Step {
                    id: id.to_string(),
                    slot: out.len() - 1,
                    lines: Vec::new(),
                    header: None,
                    ending: None,
                    failed: false,
                });
                steps.last_mut().expect("just pushed")
            }
        };
        if rest.starts_with('[') && step.header.is_none() {
            step.header = Some(line.clone());
        } else if let Some(time) = rest.strip_prefix("DONE ") {
            step.ending = Some(time.trim().to_string());
        } else if rest == "CACHED" {
            step.ending = Some("cached".to_string());
        } else if rest.starts_with("ERROR") || rest.starts_with("CANCELED") {
            step.failed = true;
        }
        step.lines.push(line.clone());
    }
    for step in steps {
        let text = if step.failed {
            step.lines.join("\n")
        } else {
            let mut kept: Vec<String> = step
                .lines
                .iter()
                .skip(1)
                .filter(|l| is_signal(l))
                .cloned()
                .collect();
            let head = step.header.unwrap_or_else(|| step.lines[0].clone());
            let head = match step.ending {
                Some(ending) => format!("{head} ({ending})"),
                None => head,
            };
            kept.insert(0, head);
            kept.join("\n")
        };
        out[step.slot] = Some(text);
    }
    tidy_blanks(out.into_iter().flatten().collect())
}

struct Step {
    id: String,
    slot: usize,
    lines: Vec<String>,
    header: Option<String>,
    ending: Option<String>,
    failed: bool,
}

/// `#12 rest` -> `("12", "rest")`.
fn buildkit_line(line: &str) -> Option<(&str, &str)> {
    let body = line.strip_prefix('#')?;
    let (id, rest) = body.split_once(' ')?;
    (!id.is_empty() && id.chars().all(|c| c.is_ascii_digit())).then_some((id, rest.trim()))
}

/// `a1b2c3d4e5f6: Pull complete` and friends.
fn is_layer_progress(line: &str) -> bool {
    let Some((layer, verb)) = line.trim().split_once(": ") else {
        return false;
    };
    layer.len() >= 8
        && layer.chars().all(|c| c.is_ascii_hexdigit())
        && LAYER_VERBS.iter().any(|v| verb.starts_with(v))
}

/// `make`: directory bookkeeping goes, the recipe echo and its output stay.
pub(super) fn make(lines: &[String]) -> Vec<String> {
    let out = keep_unless(lines, |line| {
        let Some(rest) = line.strip_prefix("make") else {
            return false;
        };
        let rest = rest.trim_start_matches(|c: char| c == '[' || c == ']' || c.is_ascii_digit());
        rest.starts_with(": Entering directory") || rest.starts_with(": Leaving directory")
    });
    tidy_blanks(out)
}

/// `go build` / `install` / `mod` / `get` / `vet` / `generate`: module
/// downloads go.
pub(super) fn go_build(lines: &[String]) -> Vec<String> {
    let out = keep_unless(lines, |line| {
        line.starts_with("go: downloading ") || line.starts_with("go: finding ")
    });
    tidy_blanks(out)
}

/// `uv sync` / `add` / `lock` / `remove`: the `+ pkg==1.0` lines become one
/// count line per sign; the resolve and install summaries stay.
pub(super) fn uv(lines: &[String]) -> Vec<String> {
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut changed = 0usize;
    let mut out = Vec::new();
    let mut summary_at: Option<usize> = None;
    for line in lines {
        let t = line.trim_start();
        let package = |prefix: &str| t.strip_prefix(prefix).is_some_and(|p| p.contains("=="));
        if package("+ ") {
            added += 1;
        } else if package("- ") {
            removed += 1;
        } else if package("~ ") {
            changed += 1;
        } else {
            out.push(line.clone());
            continue;
        }
        summary_at.get_or_insert(out.len());
    }
    if let Some(at) = summary_at {
        let parts: Vec<String> = [(added, "added"), (removed, "removed"), (changed, "changed")]
            .into_iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, what)| format!("{n} {what}"))
            .collect();
        out.insert(at, format!(" packages: {}", parts.join(", ")));
    }
    tidy_blanks(out)
}

#[cfg(test)]
mod tests {
    use super::super::compress;

    #[test]
    fn docker_build_keeps_step_headers_and_the_failed_step() {
        let mut raw = String::from(
            "#0 building with \"default\" instance using docker driver\n\n\
             #1 [internal] load build definition from Dockerfile\n\
             #1 transferring dockerfile: 512B done\n\
             #1 DONE 0.0s\n\n\
             #2 [1/3] FROM docker.io/library/node:20@sha256:abc\n\
             #2 resolve docker.io/library/node:20@sha256:abc 0.0s done\n\
             #2 CACHED\n\n\
             #3 [2/3] RUN npm ci\n",
        );
        for i in 0..40 {
            raw.push_str(&format!(
                "#3 {}.{i} npm http fetch GET 200 https://registry/pkg-{i}\n",
                i / 10
            ));
        }
        raw.push_str("#3 DONE 14.2s\n\n#4 [3/3] RUN npm run build\n#4 0.4 > build\n#4 2.1 src/app.ts(3,7): error TS2322: Type 'string' is not assignable\n#4 ERROR: process \"/bin/sh -c npm run build\" did not complete successfully: exit code: 2\n------\n > [3/3] RUN npm run build:\n------\nERROR: failed to solve: exit code: 2\n");
        let c = compress("docker build -t app .", &raw, Some(1)).expect("trimmed");
        assert_eq!(
            c.text,
            "#0 building with \"default\" instance using docker driver\n\n\
             #1 [internal] load build definition from Dockerfile (0.0s)\n\n\
             #2 [1/3] FROM docker.io/library/node:20@sha256:abc (cached)\n\n\
             #3 [2/3] RUN npm ci (14.2s)\n\n\
             #4 [3/3] RUN npm run build\n\
             #4 0.4 > build\n\
             #4 2.1 src/app.ts(3,7): error TS2322: Type 'string' is not assignable\n\
             #4 ERROR: process \"/bin/sh -c npm run build\" did not complete successfully: exit code: 2\n\
             ------\n > [3/3] RUN npm run build:\n------\n\
             ERROR: failed to solve: exit code: 2"
        );
    }

    #[test]
    fn docker_pull_drops_layer_progress() {
        let mut raw = String::from("20: Pulling from library/node\n");
        for layer in ["a1b2c3d4e5f6", "0f9e8d7c6b5a", "1234abcd5678"] {
            for verb in [
                "Pulling fs layer",
                "Waiting",
                "Verifying Checksum",
                "Download complete",
                "Pull complete",
            ] {
                raw.push_str(&format!("{layer}: {verb}\n"));
            }
        }
        raw.push_str("Digest: sha256:0123\nStatus: Downloaded newer image for node:20\ndocker.io/library/node:20\n");
        let c = compress("docker pull node:20", &raw, Some(0)).expect("trimmed");
        assert_eq!(
            c.text,
            "20: Pulling from library/node\nDigest: sha256:0123\nStatus: Downloaded newer image for node:20\ndocker.io/library/node:20"
        );
    }

    #[test]
    fn make_drops_directory_bookkeeping() {
        let mut raw = String::new();
        for i in 0..20 {
            raw.push_str(&format!(
                "make[1]: Entering directory '/repo/lib{i}'\ncc -c lib{i}.c\nmake[1]: Leaving directory '/repo/lib{i}'\n"
            ));
        }
        raw.push_str("lib3.c:9:2: warning: unused variable 'x'\n");
        let c = compress("make -j8", &raw, Some(0)).expect("trimmed");
        assert!(!c.text.contains("Entering directory"), "{}", c.text);
        assert!(c.text.contains("cc -c lib19.c"));
        assert!(c.text.ends_with("lib3.c:9:2: warning: unused variable 'x'"));
    }

    #[test]
    fn go_build_drops_downloads() {
        let mut raw = String::new();
        for i in 0..30 {
            raw.push_str(&format!("go: downloading example.com/mod{i} v1.{i}.0\n"));
        }
        raw.push_str("# example.com/app\n./main.go:12:2: undefined: foo\n");
        let c = compress("go build ./...", &raw, Some(1)).expect("trimmed");
        assert_eq!(c.text, "# example.com/app\n./main.go:12:2: undefined: foo");
    }

    #[test]
    fn uv_sync_counts_package_lines() {
        let mut raw = String::from("Resolved 64 packages in 12ms\nPrepared 60 packages in 1.2s\nInstalled 60 packages in 80ms\n");
        for i in 0..60 {
            raw.push_str(&format!(" + package-number-{i}==1.{i}.0\n"));
        }
        let c = compress("uv sync", &raw, Some(0)).expect("trimmed");
        assert_eq!(
            c.text,
            "Resolved 64 packages in 12ms\nPrepared 60 packages in 1.2s\nInstalled 60 packages in 80ms\n packages: 60 added"
        );
    }
}
