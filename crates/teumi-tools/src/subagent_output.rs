//! Typed subagent results: a `delegate` call can pass `output_schema` (a
//! JSON Schema), and the child's final answer must then end with one JSON
//! value that matches it. This module holds the prompt text, the JSON
//! extraction and a small schema checker. The checker covers the keywords a
//! result schema needs (`type`, `properties`, `required`,
//! `additionalProperties: false`, `items`, `enum`); any other keyword is
//! not enforced.

use serde_json::Value;

/// Largest schema a call may pass, serialized.
pub(crate) const MAX_SCHEMA_BYTES: usize = 8 * 1024;
/// How deep the checker walks a value before it stops checking.
const MAX_DEPTH: usize = 32;

/// Checks a call's `output_schema` before any child starts.
pub(crate) fn check_schema(schema: &Value) -> Result<(), String> {
    if !schema.is_object() {
        return Err("`output_schema` must be a JSON Schema object".to_string());
    }
    let size = serde_json::to_string(schema).map(|s| s.len()).unwrap_or(0);
    if size > MAX_SCHEMA_BYTES {
        return Err(format!(
            "`output_schema` is {size} bytes; at most {MAX_SCHEMA_BYTES}"
        ));
    }
    Ok(())
}

/// What the child is told, after its task, when the call wants a typed
/// result.
pub(crate) fn schema_prompt(schema: &Value) -> String {
    format!(
        "\n\n## Result format\nWhen you are done, end your final answer with one JSON value \
         that matches this JSON Schema, in a ```json fenced block. Put nothing after the \
         block.\n```json\n{}\n```",
        serde_json::to_string_pretty(schema).unwrap_or_default()
    )
}

/// The task for the one repair run that rewrites a result which did not
/// match.
pub(crate) fn repair_task(schema: &Value, answer: &str, problem: &str) -> String {
    format!(
        "Rewrite the result below as one JSON value that matches the schema. Keep its \
         facts; invent nothing. Reply with only the JSON, in a ```json fenced block.\n\n\
         Problem with the result: {problem}\n\nSchema:\n```json\n{}\n```\n\nResult:\n{answer}",
        serde_json::to_string_pretty(schema).unwrap_or_default()
    )
}

/// Finds the result's JSON: the last ```json (or bare ```) fenced block that
/// parses, else the whole answer when it is JSON.
pub(crate) fn extract_json(answer: &str) -> Option<Value> {
    let mut found = None;
    let mut rest = answer;
    while let Some(start) = rest.find("```") {
        let after = &rest[start + 3..];
        let body_start = after.find('\n').map(|i| i + 1).unwrap_or(after.len());
        let info = after[..body_start].trim();
        let body = &after[body_start..];
        let Some(end) = body.find("```") else {
            break;
        };
        if info.is_empty() || info.eq_ignore_ascii_case("json") {
            if let Ok(value) = serde_json::from_str::<Value>(body[..end].trim()) {
                found = Some(value);
            }
        }
        rest = &body[end + 3..];
    }
    found.or_else(|| serde_json::from_str::<Value>(answer.trim()).ok())
}

/// Reads the child's answer as a typed result: its JSON, checked against
/// the schema. The error says what is wrong, for the repair run and the
/// parent.
pub(crate) fn typed_result(schema: &Value, answer: &str) -> Result<Value, String> {
    let value = extract_json(answer).ok_or_else(|| "the answer has no JSON value".to_string())?;
    validate_value(schema, &value, "$", 0)?;
    Ok(value)
}

/// Checks `value` against `schema`; the error names the path (`$.items[2]`).
pub(crate) fn validate_value(
    schema: &Value,
    value: &Value,
    path: &str,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Ok(());
    }
    let Some(schema) = schema.as_object() else {
        return Ok(());
    };
    if let Some(expected) = schema.get("type") {
        let types: Vec<&str> = match expected {
            Value::String(t) => vec![t.as_str()],
            Value::Array(items) => items.iter().filter_map(|t| t.as_str()).collect(),
            _ => Vec::new(),
        };
        if !types.is_empty() && !types.iter().any(|t| type_matches(t, value)) {
            return Err(format!(
                "{path} must be {}, got {}",
                types.join(" or "),
                type_name(value)
            ));
        }
    }
    if let Some(Value::Array(options)) = schema.get("enum") {
        if !options.contains(value) {
            return Err(format!(
                "{path} must be one of {}",
                Value::Array(options.clone())
            ));
        }
    }
    if let Value::Object(object) = value {
        if let Some(Value::Array(required)) = schema.get("required") {
            for key in required.iter().filter_map(|k| k.as_str()) {
                if !object.contains_key(key) {
                    return Err(format!("{path} is missing `{key}`"));
                }
            }
        }
        let properties = schema.get("properties").and_then(|p| p.as_object());
        if let Some(properties) = properties {
            for (key, sub) in properties {
                if let Some(item) = object.get(key) {
                    validate_value(sub, item, &format!("{path}.{key}"), depth + 1)?;
                }
            }
        }
        if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
            for key in object.keys() {
                if !properties.is_some_and(|p| p.contains_key(key)) {
                    return Err(format!("{path} has an unexpected key `{key}`"));
                }
            }
        }
    }
    if let (Value::Array(items), Some(item_schema)) = (value, schema.get("items")) {
        for (index, item) in items.iter().enumerate() {
            validate_value(item_schema, item, &format!("{path}[{index}]"), depth + 1)?;
        }
    }
    Ok(())
}

fn type_matches(expected: &str, value: &Value) -> bool {
    match expected {
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => match value {
            Value::Number(n) => {
                n.is_i64() || n.is_u64() || n.as_f64().is_some_and(|f| f.fract() == 0.0)
            }
            _ => false,
        },
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => true,
    }
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn findings_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "callers": {"type": "array", "items": {"type": "string"}},
                "risk": {"enum": ["low", "high"]}
            },
            "required": ["callers", "risk"],
            "additionalProperties": false
        })
    }

    #[test]
    fn takes_the_last_json_block() {
        let answer = "Plan:\n```json\n{\"draft\": true}\n```\nDone.\n```json\n{\"callers\": [\"a.rs\"], \"risk\": \"low\"}\n```";
        let value = typed_result(&findings_schema(), answer).unwrap();
        assert_eq!(value, json!({"callers": ["a.rs"], "risk": "low"}));
        assert_eq!(extract_json(" [1, 2] "), Some(json!([1, 2])));
        assert_eq!(extract_json("no json here"), None);
    }

    #[test]
    fn names_the_path_of_the_first_problem() {
        let schema = findings_schema();
        let cases = [
            ("{\"callers\": [\"a\"]}", "$ is missing `risk`"),
            (
                "{\"callers\": [1], \"risk\": \"low\"}",
                "$.callers[0] must be string, got number",
            ),
            (
                "{\"callers\": [], \"risk\": \"mid\"}",
                "$.risk must be one of",
            ),
            (
                "{\"callers\": [], \"risk\": \"low\", \"x\": 1}",
                "unexpected key `x`",
            ),
            ("[]", "$ must be object, got array"),
            ("nothing", "no JSON value"),
        ];
        for (answer, expect) in cases {
            let err = typed_result(&schema, answer).unwrap_err();
            assert!(err.contains(expect), "{answer}: {err}");
        }
    }

    #[test]
    fn checks_the_schema_itself() {
        assert!(check_schema(&json!({"type": "object"})).is_ok());
        assert!(check_schema(&json!("object")).is_err());
        let huge = json!({"description": "x".repeat(MAX_SCHEMA_BYTES)});
        assert!(check_schema(&huge).unwrap_err().contains("at most"));
    }
}
