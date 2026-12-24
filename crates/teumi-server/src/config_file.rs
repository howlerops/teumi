//! Changes to the user's config.toml. It is the user's own file: what a
//! change does not touch stays as written, comments and order included.

use anyhow::{anyhow, Context, Result};
use std::path::Path;
use toml::value::Table;
use toml_edit::{DocumentMut, Item, TableLike};

/// `existing` with what `edit` changes in its table. Text that does not
/// parse is an error.
pub fn edit_text(existing: &str, edit: impl FnOnce(&mut Table) -> Result<()>) -> Result<String> {
    let before: Table = toml::from_str(existing)?;
    let mut after = before.clone();
    edit(&mut after)?;
    let mut doc: DocumentMut = existing.parse()?;
    apply(doc.as_table_mut(), &before, &after)?;
    Ok(doc.to_string())
}

/// Brings `doc`, which says what `before` says, to what `after` says.
fn apply(doc: &mut dyn TableLike, before: &Table, after: &Table) -> Result<()> {
    for key in before.keys().filter(|key| !after.contains_key(*key)) {
        doc.remove(key);
    }
    for (key, value) in after {
        let old = before.get(key);
        if old == Some(value) {
            continue;
        }
        if let toml::Value::Table(new) = value {
            let old = old.and_then(toml::Value::as_table);
            if old.is_none() {
                doc.insert(key, Item::Table(toml_edit::Table::new()));
            }
            let inner = doc.get_mut(key).and_then(Item::as_table_like_mut);
            let inner = inner.ok_or_else(|| anyhow!("`{key}` is not a table"))?;
            apply(inner, old.unwrap_or(&Table::new()), new)?;
            continue;
        }
        let mut item = rendered(key, value)?;
        // In place, so that the comments above and behind it stay.
        if let Some(there) = doc.get_mut(key) {
            if let (Some(old), Some(new)) = (there.as_value(), item.as_value_mut()) {
                *new.decor_mut() = old.decor().clone();
            }
            *there = item;
        } else {
            doc.insert(key, item);
        }
    }
    Ok(())
}

fn rendered(key: &str, value: &toml::Value) -> Result<Item> {
    let one = Table::from_iter([(key.to_string(), value.clone())]);
    let mut doc: DocumentMut = toml::to_string(&one)?.parse()?;
    doc.remove(key)
        .ok_or_else(|| anyhow!("cannot write `{key}`"))
}

/// [`edit_text`] for the file at `path`, which need not exist yet. The result
/// is written beside it and renamed over it, so a crash never leaves half a
/// file. A file that does not parse is an error: it is never overwritten.
pub fn edit_file(path: &Path, edit: impl FnOnce(&mut Table) -> Result<()>) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // A link (settings kept in a repository of their own) stays a link.
    let path = &path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let existing = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err.into()),
    };
    let text = edit_text(&existing, edit).with_context(|| {
        format!(
            "{} could not be changed; if it is not valid TOML, fix or move it",
            path.display()
        )
    })?;
    let name = path
        .file_name()
        .ok_or_else(|| anyhow!("config path has no file name"))?
        .to_string_lossy();
    // Windows run side by side: each writes a file of its own.
    let tmp = path.with_file_name(format!("{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let written = write_like(&tmp, path, &text).and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(written?)
}

/// Writes `text` to the new file `tmp`, readable by those who may read `like`:
/// a config can hold keys.
fn write_like(tmp: &Path, like: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    let permissions = std::fs::metadata(like).ok().map(|meta| meta.permissions());
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        options.mode(permissions.as_ref().map_or(0o600, |p| p.mode() & 0o777));
    }
    let mut file = options.open(tmp)?;
    if let Some(permissions) = permissions {
        // The umask may have taken some away.
        file.set_permissions(permissions)?;
    }
    file.write_all(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use toml::Value;

    const WRITTEN: &str = "\
# My settings. Do not lose these notes.
default_model = \"old\" # the cheap one

[router] # by hand
strong_model = \"s\"

# Keep it off at work.
[pair]
enabled = false

[mcp.servers.docs]
command = \"docs\" # needs node
args = [
    \"--one\", # first
    \"--two\",
]
";

    #[test]
    fn a_change_leaves_the_rest_as_written() {
        let text = edit_text(WRITTEN, |table| {
            table.insert("default_model".into(), Value::String("new".into()));
            table.insert("default_provider".into(), Value::String("p".into()));
            let router = table["router"].as_table_mut().unwrap();
            router.insert("cheap_model".into(), Value::String("c".into()));
            let hidden = Value::Array(vec![Value::String("x".into())]);
            let skills = Table::from_iter([("hidden".to_string(), hidden)]);
            table.insert("skills".into(), Value::Table(skills));
            Ok(())
        })
        .unwrap();
        let want = WRITTEN
            .replace(
                "\"old\" # the cheap one\n",
                "\"new\" # the cheap one\ndefault_provider = \"p\"\n",
            )
            .replace(
                "strong_model = \"s\"\n",
                "strong_model = \"s\"\ncheap_model = \"c\"\n",
            )
            + "\n[skills]\nhidden = [\"x\"]\n";
        assert_eq!(text, want);
        assert_eq!(edit_text(WRITTEN, |_| Ok(())).unwrap(), WRITTEN);
    }

    #[test]
    fn keys_and_tables_can_go_and_inline_tables_work() {
        let text = edit_text("a = 1\npair = { lead = \"x\" }\n[b]\nc = 2\n", |table| {
            table.remove("a");
            table.remove("b");
            let pair = table["pair"].as_table_mut().unwrap();
            pair.insert("enabled".into(), Value::Boolean(false));
            Ok(())
        })
        .unwrap();
        assert_eq!(text.replace(' ', ""), "pair={lead=\"x\",enabled=false}\n");
        assert!(edit_text("a = ", |_| Ok(())).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_stays_a_link_and_a_private_file_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("dotfiles.toml"), dir.path().join("c.toml"));
        std::fs::write(&real, WRITTEN).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        edit_file(&link, |table| {
            table.insert("default_model".into(), Value::String("new".into()));
            Ok(())
        })
        .unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert!(std::fs::read_to_string(&real).unwrap().contains("\"new\""));
        let mode = std::fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "it can hold keys");
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            2,
            "no leftovers"
        );
    }
}
