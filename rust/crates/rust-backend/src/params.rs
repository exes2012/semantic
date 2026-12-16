use std::collections::HashSet;

use serde_json::Value;

/// Parses a list of string parameters from JSON `params` across alias `keys`.
///
/// Semantics:
/// - Accepted JSON shapes: a JSON array of strings (`Value::Array`) or a single string
///   (`Value::String`). Non-string array elements and unsupported JSON types are ignored.
/// - A single string value splits on both commas (`,`) and Unicode whitespace.
/// - Every item (from an array or a split string) is trimmed, empty items are dropped,
///   and duplicates are removed while preserving first-occurrence order.
/// - For each key in `keys`, a top-level `params[key]` that yields a non-empty list wins
///   over `params["arguments"][key]`.
/// - Keys are tried in the provided `keys` alias order; the first key yielding a
///   non-empty list wins. Returns an empty `Vec` if no key yields any non-empty items.
pub fn parse_str_list(params: &Value, keys: &[&str]) -> Vec<String> {
    for &key in keys {
        for raw in [
            params.get(key),
            params.get("arguments").and_then(|a| a.get(key)),
        ]
        .into_iter()
        .flatten()
        {
            let parsed = parse_value_str_list(raw);
            if !parsed.is_empty() {
                return parsed;
            }
        }
    }
    Vec::new()
}

fn parse_value_str_list(raw: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push_item = |s: &str| {
        let trimmed = s.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    };

    match raw {
        Value::Array(arr) => {
            for v in arr {
                if let Some(s) = v.as_str() {
                    push_item(s);
                }
            }
        }
        Value::String(s) => {
            for part in s.split(|c: char| c == ',' || c.is_whitespace()) {
                push_item(part);
            }
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::parse_str_list;

    #[test]
    fn parse_str_list_accepts_json_array() {
        let params = json!({ "packages": [" alpha ", "beta", "", "  ", 42] });
        assert_eq!(parse_str_list(&params, &["packages"]), vec!["alpha", "beta"]);
    }

    #[test]
    fn parse_str_list_splits_whitespace_and_commas() {
        assert_eq!(
            parse_str_list(&json!({ "packages": "a b" }), &["packages"]),
            vec!["a", "b"]
        );
        assert_eq!(
            parse_str_list(&json!({ "packages": "a,b" }), &["packages"]),
            vec!["a", "b"]
        );
        assert_eq!(
            parse_str_list(&json!({ "packages": "a, b ," }), &["packages"]),
            vec!["a", "b"]
        );
        assert_eq!(
            parse_str_list(&json!({ "packages": "  a,\tb\n c , " }), &["packages"]),
            vec!["a", "b", "c"]
        );
    }

    #[test]
    fn parse_str_list_empty_inputs_return_empty() {
        assert!(parse_str_list(&json!({ "packages": "" }), &["packages"]).is_empty());
        assert!(parse_str_list(&json!({ "packages": " , \t " }), &["packages"]).is_empty());
        assert!(parse_str_list(&json!({ "packages": [] }), &["packages"]).is_empty());
        assert!(parse_str_list(&json!({ "packages": ["", "   "] }), &["packages"]).is_empty());
        assert!(parse_str_list(&json!({}), &["packages", "crates"]).is_empty());
    }

    #[test]
    fn parse_str_list_top_level_wins_over_arguments() {
        let params = json!({
            "packages": ["top_crate"],
            "arguments": { "packages": ["arg_crate"] }
        });
        assert_eq!(
            parse_str_list(&params, &["packages", "crates"]),
            vec!["top_crate"]
        );

        let fallback = json!({
            "packages": null,
            "arguments": { "packages": "arg_a, arg_b" }
        });
        assert_eq!(
            parse_str_list(&fallback, &["packages", "crates"]),
            vec!["arg_a", "arg_b"]
        );
    }

    #[test]
    fn parse_str_list_respects_alias_order_packages_vs_crates() {
        let both = json!({
            "crates": ["from_crates"],
            "packages": ["from_packages"]
        });
        assert_eq!(
            parse_str_list(&both, &["packages", "crates"]),
            vec!["from_packages"]
        );

        let arg_primary_vs_top_alias = json!({
            "crates": ["from_crates"],
            "arguments": { "packages": ["from_arg_packages"] }
        });
        assert_eq!(
            parse_str_list(&arg_primary_vs_top_alias, &["packages", "crates"]),
            vec!["from_arg_packages"]
        );

        let empty_primary_falls_back_to_alias = json!({
            "packages": [],
            "arguments": { "crates": "crate_one, crate_two" }
        });
        assert_eq!(
            parse_str_list(&empty_primary_falls_back_to_alias, &["packages", "crates"]),
            vec!["crate_one", "crate_two"]
        );
    }

    #[test]
    fn parse_str_list_deduplicates_preserving_first_occurrence_order() {
        let from_str = json!({ "features": "simd, serde, simd, tokio, serde" });
        assert_eq!(
            parse_str_list(&from_str, &["features"]),
            vec!["simd", "serde", "tokio"]
        );

        let from_arr = json!({ "features": ["b", " a ", "b", "c", "a"] });
        assert_eq!(
            parse_str_list(&from_arr, &["features"]),
            vec!["b", "a", "c"]
        );
    }
}
