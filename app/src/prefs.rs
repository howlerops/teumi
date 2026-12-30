//! The terminal's own settings: `key = "value"` lines in `app.toml`
//! ([`crate::theme::FileStore::default_path`]). Lines under other keys are
//! kept as they are.

use std::path::Path;

fn value_of(line: &str, key: &str) -> Option<String> {
    let (name, value) = line.split_once('=')?;
    let value = value.trim();
    // One pair of quotes: the value may end with quotes of its own.
    let bare = value.strip_prefix('"').and_then(|value| value.strip_suffix('"'));
    (name.trim() == key).then(|| bare.unwrap_or(value).to_string())
}

/// The value of `key`, when the file has one.
pub fn get(path: &Path, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines().find_map(|line| value_of(line, key))
}

/// Whether a setting that is on by default is on.
pub fn is_on(path: Option<&Path>, key: &str) -> bool {
    path.and_then(|path| get(path, key)).is_none_or(|value| value != "off")
}

/// Sets `key`, creating the file (and its folder) when needed.
pub fn set(path: &Path, key: &str, value: &str) -> Result<(), String> {
    let mut lines: Vec<String> = std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| value_of(line, key).is_none())
        .map(str::to_string)
        .collect();
    lines.push(format!("{key} = \"{value}\""));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(path, lines.join("\n") + "\n").map_err(|e| e.to_string())
}
