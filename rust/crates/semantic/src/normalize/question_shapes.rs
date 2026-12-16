use serde_json::{Map, Value};

use super::normalize_single_colon_file_symbol;

/// Normalizes `read(questions=[...])` shapes:
/// - hoists `arguments.questions` -> `questions` when top-level `questions` is absent/null
/// - unwraps JSON-encoded `questions` array string (and JSON object strings inside `questions`)
/// - promotes `kind` -> `view` when `view` is missing/empty
/// - wraps `target` -> `targets: [target]` for multi-target views (`connect`, `shape`, `compare`)
/// - unwraps 1-item `targets` -> `target` for `timeline`
/// - rewrites single-colon `path/file.ext:symbol` -> `path/file.ext::symbol`
pub(super) fn normalize_read_questions(
    map: &mut Map<String, Value>,
    strict: bool,
) -> Result<(), String> {
    if map.get("questions").is_none_or(Value::is_null) {
        let hoisted = map
            .get_mut("arguments")
            .and_then(Value::as_object_mut)
            .and_then(|args| {
                let val = args.get("questions")?;
                if val.is_null() {
                    None
                } else {
                    args.remove("questions")
                }
            });
        if let Some(q) = hoisted {
            map.insert("questions".to_string(), q);
        }
    }

    if let Some(Value::String(raw)) = map.get("questions").cloned() {
        let trimmed = raw.trim();
        if trimmed == "null" {
            map.insert("questions".to_string(), Value::Null);
        } else {
            match serde_json::from_str::<Value>(trimmed) {
                Ok(v @ Value::Array(_)) => {
                    map.insert("questions".to_string(), v);
                }
                Ok(Value::Null) => {
                    map.insert("questions".to_string(), Value::Null);
                }
                Ok(_) if strict => {
                    return Err(
                        "questions must be an array (received a JSON-encoded string).".to_string(),
                    );
                }
                Err(e) if strict => {
                    return Err(format!(
                        "questions must be an array (received a string that failed to parse as JSON: {e})."
                    ));
                }
                _ => {}
            }
        }
    }

    let Some(Value::Array(arr)) = map.get_mut("questions") else {
        return Ok(());
    };

    for item in arr.iter_mut() {
        if let Value::String(raw_item) = item {
            if let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(raw_item.trim()) {
                *item = v;
            }
        }
        if let Value::Object(q) = item {
            normalize_question_object(q);
        }
    }

    Ok(())
}

fn normalize_question_object(q: &mut Map<String, Value>) {
    let view_empty = match q.get("view") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.trim().is_empty(),
        _ => false,
    };
    if view_empty {
        if let Some(kind) = q
            .get("kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
        {
            q.remove("kind");
            q.insert("view".to_string(), Value::String(kind));
        }
    }

    let view_lower = if let Some(Value::String(v)) = q.get("view").cloned() {
        let lower = v.trim().to_ascii_lowercase();
        q.insert("view".to_string(), Value::String(lower.clone()));
        lower
    } else {
        String::new()
    };

    if let Some(Value::String(raw_targets)) = q.get("targets").cloned() {
        let trimmed = raw_targets.trim();
        if let Ok(v @ Value::Array(_)) = serde_json::from_str::<Value>(trimmed) {
            q.insert("targets".to_string(), v);
        } else if !trimmed.is_empty() && matches!(view_lower.as_str(), "connect" | "shape" | "compare") {
            q.insert(
                "targets".to_string(),
                Value::Array(vec![Value::String(trimmed.to_string())]),
            );
        }
    }

    if let Some(Value::String(raw_events)) = q.get("events").cloned() {
        let trimmed = raw_events.trim();
        if trimmed.starts_with('[') {
            if let Ok(v @ Value::Array(_)) = serde_json::from_str::<Value>(trimmed) {
                q.insert("events".to_string(), v);
            }
        }
    }

    if matches!(view_lower.as_str(), "connect" | "shape" | "compare") {
        if q.get("targets").is_none_or(Value::is_null) {
            match q.get("target").cloned() {
                Some(Value::String(s)) if !s.trim().is_empty() => {
                    q.remove("target");
                    q.insert(
                        "targets".to_string(),
                        Value::Array(vec![Value::String(s.trim().to_string())]),
                    );
                }
                Some(Value::Array(arr)) => {
                    q.remove("target");
                    q.insert("targets".to_string(), Value::Array(arr));
                }
                _ => {}
            }
        }
    } else if view_lower == "timeline" {
        let target_empty = match q.get("target") {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => s.trim().is_empty(),
            _ => false,
        };
        if target_empty {
            match q.get("targets").cloned() {
                Some(Value::Array(arr)) if arr.len() == 1 => {
                    if let Some(s) = arr[0].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        q.remove("targets");
                        q.insert("target".to_string(), Value::String(s.to_string()));
                    }
                }
                Some(Value::String(s)) if !s.trim().is_empty() => {
                    q.remove("targets");
                    q.insert("target".to_string(), Value::String(s.trim().to_string()));
                }
                _ => {}
            }
        }
    }

    if let Some(Value::String(t)) = q.get("target") {
        if let Some(fixed) = normalize_single_colon_file_symbol(t) {
            q.insert("target".to_string(), Value::String(fixed));
        }
    }
    if let Some(Value::Array(arr)) = q.get_mut("targets") {
        for item in arr.iter_mut() {
            if let Value::String(s) = item {
                if let Some(fixed) = normalize_single_colon_file_symbol(s) {
                    *s = fixed;
                }
            }
        }
    }
}
