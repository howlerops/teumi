//! What an ACP client sends in `session/prompt`: words, pictures, or both.

use serde_json::Value;
use teumi_core::bitmap_compact::vision_capable;
use teumi_core::{b64, Attachment};

/// The kinds of picture that the providers take, and what each has where.
const KINDS: [(&str, usize, &[u8]); 4] = [
    ("image/png", 0, &[0x89, b'P', b'N', b'G']),
    ("image/jpeg", 0, &[0xFF, 0xD8, 0xFF]),
    ("image/gif", 0, b"GIF8"),
    ("image/webp", 8, b"WEBP"),
];
/// The most that a picture may be as base64, all of a prompt together, and how
/// many those may be: what the strictest provider takes.
const PICTURE_MAX: usize = 5 * 1024 * 1024;
const ALL_MAX: usize = 16 * 1024 * 1024;
const PICTURES_MAX: usize = 20;

/// The words and the pictures of a prompt, or what is wrong with it. A prompt
/// of pictures alone gets a line that points to them, since a task has words.
pub fn read(params: &Value) -> Result<(String, Vec<Attachment>), String> {
    let blocks = params.get("prompt").and_then(Value::as_array);
    let (mut words, mut pictures) = (Vec::new(), Vec::new());
    for block in blocks.into_iter().flatten() {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => words.push(block.get("text").and_then(Value::as_str).unwrap_or("")),
            Some("image") => pictures.push(picture(block)?),
            _ => {}
        }
    }
    if pictures.len() > PICTURES_MAX {
        return Err(format!("too many pictures, at most {PICTURES_MAX}"));
    }
    let size = |picture: &Attachment| match picture {
        Attachment::Image { data, .. } => data.len(),
        Attachment::Document { .. } => 0,
    };
    if pictures.iter().map(size).sum::<usize>() > ALL_MAX {
        return Err("the pictures are too large together, at most 16 MB as base64".into());
    }
    let words = words.join("\n");
    match (words.trim().is_empty(), pictures.len()) {
        (false, _) => Ok((words, pictures)),
        (true, 0) => Err("empty prompt".into()),
        (true, 1) => Ok(("See the attached picture.".into(), pictures)),
        (true, _) => Ok(("See the attached pictures.".into(), pictures)),
    }
}

fn picture(block: &Value) -> Result<Attachment, String> {
    let text = |key: &str| block.get(key).and_then(Value::as_str).unwrap_or("");
    let named = text("mimeType").to_ascii_lowercase();
    let named = if named == "image/jpg" {
        "image/jpeg"
    } else {
        &named
    };
    let Some((media_type, at, mark)) = KINDS.iter().find(|(kind, ..)| *kind == named) else {
        return Err("a picture has to be a png, jpeg, gif or webp".into());
    };
    let data = text("data");
    if data.len() > PICTURE_MAX {
        return Err("a picture is too large, at most 5 MB as base64".into());
    }
    let bytes = b64::decode(data).map_err(|_| "a picture is not valid base64".to_string())?;
    if !bytes.get(*at..).is_some_and(|b| b.starts_with(mark)) {
        return Err(format!("a picture is no {media_type}"));
    }
    Ok(Attachment::Image {
        media_type: media_type.to_string(),
        data: b64::encode(&bytes),
    })
}

/// The line behind an answer to pictures when Teumi does not know a model that
/// worked on it to read any. One that cannot see them does not say so.
pub fn unseen(pictures: usize, models: &[String]) -> Option<String> {
    let what = match pictures {
        0 => return None,
        1 => "the picture you sent",
        _ => "the pictures you sent",
    };
    // `anthropic/claude-...` is the model behind the slash.
    let sees = |model: &String| vision_capable(model.rsplit('/').next().unwrap_or(model));
    match models.first() {
        Some(_) if models.iter().any(sees) => None,
        Some(model) => Some(format!(
            "\n\nNote: Teumi does not know whether {model} can read pictures. This answer may \
             leave out {what}. Claude, GPT-6 and GLM-5.4 can."
        )),
        // Team mode hands on the words alone.
        None => Some(format!("\n\nNote: {what} did not go along with this task.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn png() -> Value {
        let data = b64::encode(&[0x89, b'P', b'N', b'G', 1, 2]);
        json!({"type": "image", "mimeType": "image/png", "data": data})
    }

    #[test]
    fn a_prompt_has_words_pictures_or_both() {
        let prompt = |blocks: Value| read(&json!({"prompt": blocks}));
        let word = |text: &str| json!({"type": "text", "text": text});
        let (words, pictures) = prompt(json!([word("fix the"), png(), word("bug")])).unwrap();
        assert_eq!((words.as_str(), pictures.len()), ("fix the\nbug", 1));
        let (words, pictures) = prompt(json!([png()])).unwrap();
        assert_eq!(words, "See the attached picture.");
        assert!(
            matches!(&pictures[0], Attachment::Image { media_type, .. } if media_type == "image/png")
        );
        assert!(prompt(json!([png(), word(" "), png()]))
            .unwrap()
            .0
            .contains("pictures"));
        assert_eq!(prompt(json!([])).unwrap_err(), "empty prompt");
        assert!(read(&json!({})).is_err());
    }

    #[test]
    fn what_is_no_picture_is_refused() {
        let with = |key: &str, value: &str| {
            let mut block = png();
            block[key] = json!(value);
            read(&json!({"prompt": [block]})).unwrap_err()
        };
        assert!(with("mimeType", "image/svg+xml").contains("png, jpeg, gif or webp"));
        assert!(with("mimeType", "image/jpg").contains("no image/jpeg"));
        assert!(with("data", "%%%").contains("base64"));
        assert!(with("data", "").contains("no image/png"));
        assert!(with("data", &"A".repeat(PICTURE_MAX + 4)).contains("5 MB"));
        let mut webp = png();
        webp["mimeType"] = json!("image/webp");
        webp["data"] = json!(b64::encode(b"RIFF\0\0\0\0WAVE"));
        assert!(read(&json!({"prompt": [webp]})).is_err());
        let mut long = vec![0x89, b'P', b'N', b'G'];
        long.resize(3 * 1024 * 1024, 0);
        let mut large = png();
        large["data"] = json!(b64::encode(&long));
        let four = json!({"prompt": [large, large, large, large, large]});
        assert!(read(&four).unwrap_err().contains("together"));
        let many: Vec<Value> = (0..=PICTURES_MAX).map(|_| png()).collect();
        assert!(read(&json!({"prompt": many}))
            .unwrap_err()
            .contains("too many"));
    }

    #[test]
    fn a_model_that_may_see_nothing_is_told_of() {
        let models = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let said = unseen(1, &models(&["glm-5.3"])).unwrap();
        assert!(said.contains("whether glm-5.3 can read pictures"), "{said}");
        assert!(unseen(1, &models(&["anthropic/claude-opus-5-6"])).is_none());
        assert!(unseen(2, &[])
            .unwrap()
            .contains("the pictures you sent did not"));
        assert!(unseen(1, &models(&["glm-5.3", "claude-opus-5-6"])).is_none());
        assert!(unseen(0, &models(&["glm-5.3"])).is_none());
    }
}
