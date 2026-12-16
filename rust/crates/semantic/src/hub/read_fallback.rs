//! Auto-resolution of Rust 2018 <-> Rust 2015 sibling module files (`foo/mod.rs` <-> `foo.rs`)
//! strictly for `read` operations, keeping workspace boundary enforcement intact.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::types::{is_path_within, relative_forward, AgentResult};

/// Outcome when a missing Rust module path auto-resolves to its sibling form.
#[derive(Debug, Clone)]
pub(super) struct RustModuleFallback {
    pub path: PathBuf,
    pub requested: String,
    pub resolved_rel: String,
}

/// Attempts to auto-resolve a missing Rust module file path for `read`:
/// - `.../foo/mod.rs` -> `.../foo.rs`
/// - `.../foo.rs` (excluding `mod.rs`, `lib.rs`, `main.rs`, `build.rs`) -> `.../foo/mod.rs`
///
/// Strictly enforces `is_path_within(anchor_root, &candidate)` so fallback can never escape
/// the workspace boundary.
pub(super) fn resolve_rust_module_fallback(
    missing_path: &Path,
    anchor_root: &Path,
    raw_target: &str,
) -> Option<RustModuleFallback> {
    if missing_path.is_file() || !is_path_within(anchor_root, missing_path) {
        return None;
    }

    let file_name = missing_path.file_name()?.to_str()?;
    let candidate = if file_name.eq_ignore_ascii_case("mod.rs") {
        let parent = missing_path.parent()?;
        let dir_name = parent.file_name()?.to_str()?;
        let grand_parent = parent.parent()?;
        grand_parent.join(format!("{dir_name}.rs"))
    } else if file_name.to_ascii_lowercase().ends_with(".rs") {
        let lower = file_name.to_ascii_lowercase();
        if matches!(lower.as_str(), "lib.rs" | "main.rs" | "build.rs") {
            return None;
        }
        let stem = missing_path.file_stem()?.to_str()?;
        let parent = missing_path.parent()?;
        parent.join(stem).join("mod.rs")
    } else {
        return None;
    };

    if !candidate.is_file() || !is_path_within(anchor_root, &candidate) {
        return None;
    }

    let resolved_rel = relative_forward(anchor_root, &candidate);
    Some(RustModuleFallback {
        path: candidate,
        requested: raw_target.to_string(),
        resolved_rel,
    })
}

/// Annotates a `read` `AgentResult` with transparent provenance showing that the requested
/// missing module path was auto-resolved to its sibling Rust module file.
pub(super) fn annotate_resolved_fallback(res: &mut AgentResult, fb: &RustModuleFallback) {
    if res.status.eq_ignore_ascii_case("error") {
        return;
    }
    res.summary.push_str(&format!(
        " [resolved from '{}' -> '{}']",
        fb.requested, fb.resolved_rel
    ));
    match res.data {
        Some(Value::Object(ref mut map)) => {
            map.insert("resolvedFrom".to_string(), json!(fb.requested));
            map.insert("resolvedTo".to_string(), json!(fb.resolved_rel));
        }
        None => {
            res.data = Some(json!({
                "resolvedFrom": fb.requested,
                "resolvedTo": fb.resolved_rel,
            }));
        }
        Some(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_mod_rs_to_sibling_rs_and_vice_versa_within_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        std::fs::write(root.join("src/graph.rs"), "pub fn g() {}\n").unwrap();
        std::fs::write(root.join("src/nested/mod.rs"), "pub fn n() {}\n").unwrap();

        // 1. src/graph/mod.rs -> src/graph.rs
        let fb1 = resolve_rust_module_fallback(
            &root.join("src/graph/mod.rs"),
            root,
            "src/graph/mod.rs",
        )
        .expect("should resolve graph/mod.rs -> graph.rs");
        assert_eq!(fb1.resolved_rel, "src/graph.rs");

        // 2. src/nested.rs -> src/nested/mod.rs
        let fb2 = resolve_rust_module_fallback(
            &root.join("src/nested.rs"),
            root,
            "src/nested.rs",
        )
        .expect("should resolve nested.rs -> nested/mod.rs");
        assert_eq!(fb2.resolved_rel, "src/nested/mod.rs");

        // 3. Special entrypoints like lib.rs/main.rs must NOT remap
        assert!(resolve_rust_module_fallback(&root.join("src/lib.rs"), root, "src/lib.rs").is_none());

        // 4. Outside workspace boundary is strictly rejected
        let parent_dir = tempfile::tempdir().unwrap();
        std::fs::write(parent_dir.path().join("outside.rs"), "pub fn x() {}\n").unwrap();
        assert!(resolve_rust_module_fallback(
            &parent_dir.path().join("outside/mod.rs"),
            root,
            "../outside/mod.rs",
        )
        .is_none());
    }
}
