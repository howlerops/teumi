//! Short model names. `opus` or `sol` means the newest model of that family
//! among the ones at hand, so a new release takes the short name over by
//! being listed.

use std::cmp::Ordering;

/// A model id taken apart: the words that name the family and the numbers
/// that name the version. `claude-opus-5-6` is `["claude", "opus"]` and
/// `[5, 6]`; `gpt-6.2-sol` is `["gpt", "sol"]` and `[6, 2]`.
struct Parts<'a> {
    words: Vec<&'a str>,
    version: Vec<u32>,
}

fn parts(id: &str) -> Parts<'_> {
    let (mut words, mut version) = (Vec::new(), Vec::new());
    for token in id.split('-') {
        // A snapshot date (`20251001`) is no part of the version.
        if token.len() >= 8 && token.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let numbers: Option<Vec<u32>> = token.split('.').map(|n| n.parse().ok()).collect();
        match numbers {
            Some(numbers) => version.extend(numbers),
            None => words.push(token),
        }
    }
    Parts { words, version }
}

/// The version numbers in a model id: `[5, 6]` for `claude-opus-5-6`,
/// `[6, 2]` for `gpt-6.2-sol`. A trailing snapshot date is left out.
pub fn version(id: &str) -> Vec<u32> {
    parts(id).version
}

/// The words that name a model's family: `["claude", "opus"]`. Two ids with
/// the same words are versions of one model.
pub fn family(id: &str) -> Vec<&str> {
    parts(id).words
}

/// Orders two ids by their version, `5.10` after `5.9`.
pub fn by_version(a: &str, b: &str) -> Ordering {
    version(a).cmp(&version(b))
}

/// The model `short` stands for among `ids`: the newest one of the family
/// it names. `None` when `short` is not one whole word of an id (`opu`, a
/// full id, `5`), or when it is a word of more than one family (`claude`).
pub fn newest_of_family<'a>(
    ids: impl IntoIterator<Item = &'a str>,
    short: &str,
) -> Option<&'a str> {
    let short = short.trim().to_ascii_lowercase();
    if short.is_empty() || short.contains(['-', '/', '.']) {
        return None;
    }
    let mut newest: Option<(&str, Parts)> = None;
    for id in ids {
        let found = parts(id);
        if !found.words.contains(&short.as_str()) {
            continue;
        }
        match &newest {
            Some((_, best)) if best.words != found.words => return None,
            Some((_, best)) if best.version >= found.version => {}
            _ => newest = Some((id, found)),
        }
    }
    newest.map(|(id, _)| id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDS: [&str; 9] = [
        "claude-opus-5",
        "claude-opus-5-9",
        "claude-opus-5-10",
        "claude-sonnet-5-6",
        "claude-haiku-4-5-20251001",
        "claude-haiku-5-5",
        "gpt-6.1-sol",
        "gpt-6.2-sol",
        "gpt-6-luna",
    ];

    #[test]
    fn a_family_word_means_its_newest_model() {
        let newest = |word: &str| newest_of_family(IDS, word);
        assert_eq!(newest("opus"), Some("claude-opus-5-10"), "10 is after 9");
        assert_eq!(newest(" Sonnet "), Some("claude-sonnet-5-6"));
        assert_eq!(
            newest("haiku"),
            Some("claude-haiku-5-5"),
            "a date is no version"
        );
        assert_eq!(newest("sol"), Some("gpt-6.2-sol"));
    }

    #[test]
    fn anything_else_is_left_alone() {
        for word in [
            "claude",
            "gpt",
            "opu",
            "claude-opus-5",
            "gpt-6.2",
            "5",
            "",
            "gemini",
        ] {
            assert_eq!(newest_of_family(IDS, word), None, "{word}");
        }
    }

    #[test]
    fn versions_compare_as_numbers() {
        assert_eq!(version("claude-haiku-4-5-20251001"), [4, 5]);
        assert_eq!(version("gpt-6.3-astra"), [6, 3]);
        assert_eq!(
            by_version("claude-opus-5-10", "claude-opus-5-9"),
            Ordering::Greater
        );
    }
}
