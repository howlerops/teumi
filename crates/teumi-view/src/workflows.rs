//! What the user sees of a workflow (`/workflow`, `/research`). It runs as a
//! background command, `teumi workflow --folder F -- research <question>`, and
//! nobody typed that: clients show what was typed.

/// The slash command behind a workflow's command line, or `None` for any
/// other command. Only a line that the server writes itself passes: `teumi`, a
/// workflow's folder and plain or quoted words. The end may be cut (`...`).
pub fn typed(command: &str) -> Option<String> {
    let mut words = words(command)?.into_iter();
    let program = words.next()?;
    let ours = program == "teumi" || program.ends_with("/teumi");
    let how = [words.next()?, words.next()?];
    let folder = words.next()?;
    let folder_name = folder.rsplit('/').next().unwrap_or_default();
    let is_one = ours
        && how == ["workflow", "--folder"]
        && folder_name.starts_with("teumi-workflow-")
        && words.next()? == "--";
    if !is_one {
        return None;
    }
    let mut said: Vec<String> = words.collect();
    if said.first()? != "research" {
        said.insert(0, "workflow".into());
    }
    Some(format!("/{}", said.join(" ")))
}

/// Whether a shell entry's command is one that [`typed`] gave: no `$` belongs
/// in front of it.
pub fn is_typed(command: &str) -> bool {
    command.starts_with("/research ") || command.starts_with("/workflow ")
}

/// The words of a line without anything for the shell to do. `None` when
/// there is.
fn words(line: &str) -> Option<Vec<String>> {
    let (mut all, mut word) = (Vec::new(), None::<String>);
    let mut chars = line.trim().chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' => all.extend(word.take()),
            '\'' => {
                let word = word.get_or_insert_default();
                // No closing quote: the line was cut there.
                word.extend(chars.by_ref().take_while(|c| *c != '\''));
            }
            '\\' => word.get_or_insert_default().push(match chars.next()? {
                '\'' => '\'',
                _ => return None,
            }),
            c if c.is_alphanumeric() || "-_./:=,@%+".contains(c) => {
                word.get_or_insert_default().push(c)
            }
            _ => return None,
        }
    }
    all.extend(word);
    Some(all)
}

/// The note under a finished background command, from the message that the
/// agent gets of it: `[background command bg1 finished, exit code: 0, after
/// 4s] ...` and the command in backticks.
pub(crate) fn ended(notice: &str) -> Option<String> {
    let rest = notice.strip_prefix(teumi_types::JOB_NOTICE_PREFIX)?;
    if rest.starts_with(" finished]") {
        return Some("goes on with what ended in the background".into());
    }
    let (head, rest) = rest.strip_prefix(" bg")?.split_once("] `")?;
    let (_, how) = head.split_once(' ')?;
    let command = rest.split_once("`\n").map_or(rest, |(command, _)| command);
    let how = match how.strip_prefix("finished, exit code: ") {
        Some(rest) => match rest.split_once(", ") {
            Some(("0", after)) => format!("finished {after}"),
            Some((code, after)) => format!("failed with exit code {code} {after}"),
            None => return None,
        },
        None => how.replace(',', ""),
    };
    let command = typed(command).unwrap_or_else(|| command.to_string());
    Some(format!("{}: {how}", crate::short(&command, 70)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUN: &str = "/opt/bin/teumi workflow --folder /tmp/teumi-workflow-1f-2 -- ";

    #[test]
    fn a_workflow_shows_as_it_was_typed() {
        let shown = |words: &str| typed(&format!("{RUN}{words}"));
        assert_eq!(
            shown(r"research 'what'\''s' new '(2026)?'").as_deref(),
            Some("/research what's new (2026)?")
        );
        assert_eq!(
            shown("nightly a b").as_deref(),
            Some("/workflow nightly a b")
        );
        assert_eq!(
            shown("research how do 'lim...").as_deref(),
            Some("/research how do lim...")
        );
        // Anything more on the line is shown as it is.
        for more in [
            "research a; rm -rf .",
            "research a && b",
            "research $HOME",
            "research `a`",
            "research a > b",
            "research a\nb",
        ] {
            assert_eq!(shown(more), None, "{more}");
        }
        for other in [
            "cargo test",
            "teumi workflow --folder /tmp/x -- research a",
            "evil workflow --folder /tmp/teumi-workflow-1 -- research a",
            "",
        ] {
            assert_eq!(typed(other), None, "{other}");
        }
    }

    #[test]
    fn a_finished_command_is_told_in_words() {
        let end = |how: &str, command: &str| {
            ended(&format!(
                "[background command bg1 {how}] `{command}`\nOutput:\nx"
            ))
            .unwrap()
        };
        assert_eq!(
            end("finished, exit code: 0, after 4s", "npm test"),
            "npm test: finished after 4s"
        );
        assert_eq!(
            end("finished, exit code: 2, after 4s", "npm test"),
            "npm test: failed with exit code 2 after 4s"
        );
        assert_eq!(
            end(
                "stopped by the user, after 9s",
                &format!("{RUN}research a b")
            ),
            "/research a b: stopped by the user after 9s"
        );
        assert_eq!(ended("[background commands still running]\n- bg1"), None);
        assert_eq!(ended("something else"), None);
    }
}
