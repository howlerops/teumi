//! What a session secret may be called (`/secret NAME`). Shared by the
//! server, which decides, and the app, which says so before it asks for the
//! value.

/// Variables whose meaning belongs to the shell or the loader: one of them
/// set to a secret breaks every command.
const RESERVED: &[&str] = &[
    "PATH", "HOME", "SHELL", "USER", "PWD", "OLDPWD", "TERM", "TMPDIR", "LANG", "IFS", "ENV",
    "BASH_ENV",
];
const RESERVED_PREFIXES: &[&str] = &["LD_", "DYLD_", "TEUMI_"];

/// Why `name` cannot name a secret, if it cannot.
pub fn name_problem(name: &str) -> Option<String> {
    let shaped = name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_');
    if !shaped || name.len() > 64 {
        return Some(
            "a secret's name is a variable name: letters, digits and _, such as DEPLOY_TOKEN"
                .into(),
        );
    }
    let upper = name.to_ascii_uppercase();
    (RESERVED.contains(&upper.as_str()) || RESERVED_PREFIXES.iter().any(|p| upper.starts_with(p)))
        .then(|| format!("{name} already means something to the shell; pick another name"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_a_variable_the_shell_does_not_need() {
        for ok in ["DEPLOY_TOKEN", "_x", "OPENAI_API_KEY", "pathway"] {
            assert_eq!(name_problem(ok), None, "{ok}");
        }
        for bad in [
            "",
            "1A",
            "A-B",
            "A B",
            "A=b",
            "é",
            "path",
            "LD_PRELOAD",
            "Teumi_X",
        ] {
            assert!(name_problem(bad).is_some(), "{bad}");
        }
    }
}
