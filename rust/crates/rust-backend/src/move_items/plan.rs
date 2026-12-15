//! Planning, module-path resolution, visibility checking, and dependency analysis for `move_items`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::extract_module::{parse_top_level_rust_items, TopItem};

/// Private helper remaining in the source module referenced by a moved item.
#[derive(Debug, Clone)]
pub(super) struct PrivateDependency {
    pub moved_item: String,
    pub helper_name: String,
    pub helper_kind: String,
    pub helper_line: usize,
}

impl PrivateDependency {
    pub(super) fn to_json(&self) -> Value {
        json!({
            "movedItem": self.moved_item,
            "helper": self.helper_name,
            "kind": self.helper_kind,
            "sourceLine": self.helper_line,
        })
    }
}

/// Checks whether moving `selected` into a non-child destination breaks access to private
/// (`visibility == ""`) items that remain in `src_path`.
pub(super) fn find_private_helper_dependencies(
    src_content: &str,
    selected: &[&TopItem],
    remaining_items: &[&TopItem],
) -> Vec<PrivateDependency> {
    let private_remaining: Vec<&TopItem> = remaining_items
        .iter()
        .copied()
        .filter(|it| {
            !it.is_cfg_test
                && it.visibility.is_empty()
                && !matches!(it.kind.as_str(), "use" | "impl")
                && !it.name.is_empty()
        })
        .collect();
    if private_remaining.is_empty() {
        return Vec::new();
    }

    let mut deps = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for sel in selected {
        if sel.is_cfg_test || sel.kind == "use" {
            continue;
        }
        let block = &src_content[sel.full_start_byte..sel.end_byte];
        for helper in &private_remaining {
            if helper.name == sel.name {
                continue;
            }
            if contains_whole_word_ident(block, &helper.name)
                && seen.insert((sel.name.clone(), helper.name.clone()))
            {
                deps.push(PrivateDependency {
                    moved_item: sel.name.clone(),
                    helper_name: helper.name.clone(),
                    helper_kind: helper.kind.clone(),
                    helper_line: helper.start_line,
                });
            }
        }
    }
    deps
}

/// Warns when moving an `impl Type` block out of the file where `struct/enum Type` remains
/// into a non-child module (loses access to private fields of `Type`).
pub(super) fn find_sibling_impl_warnings(
    selected: &[&TopItem],
    remaining_items: &[&TopItem],
    src_rel: &str,
    dst_rel: &str,
) -> Vec<String> {
    let remaining_types: HashSet<&str> = remaining_items
        .iter()
        .filter(|it| matches!(it.kind.as_str(), "struct" | "enum" | "union"))
        .map(|it| it.name.as_str())
        .collect();
    let mut warnings = Vec::new();
    for it in selected {
        if it.kind == "impl" {
            if let Some(ref ty) = it.impl_target_type {
                if remaining_types.contains(ty.as_str()) {
                    warnings.push(format!(
                        "Moving `impl {ty}` from '{src_rel}' into non-child module '{dst_rel}' loses access to private fields of `{ty}`."
                    ));
                }
            }
        }
    }
    warnings
}

/// Verifies whether `dst_mod_segs` inside `crate_root` is publicly reachable from outside the
/// crate (every `mod <seg>;` declaration from `src/lib.rs` down to `dst` must be `pub`).
///
/// Returns `Ok(())` if publicly reachable, or `Err((segment, declaring_file_rel))` naming the
/// first non-`pub` module declaration blocking external visibility.
pub(super) fn check_external_module_visibility(
    crate_root: &Path,
    workspace_root: &Path,
    dst_mod_segs: &[String],
    dst_exists: bool,
    register_mod: bool,
    new_mod_visibility: &str,
) -> Result<(), (String, String)> {
    if dst_mod_segs.is_empty() {
        return Ok(());
    }
    let src_dir = crate_root.join("src");
    let lib_rs = src_dir.join("lib.rs");
    if !lib_rs.is_file() {
        // Binary-only crate has no external library API.
        return Err((
            dst_mod_segs[0].clone(),
            rel_forward(workspace_root, &src_dir),
        ));
    }

    let mut cur_dir = src_dir.clone();
    let mut cur_mod_file = lib_rs;

    for (idx, seg) in dst_mod_segs.iter().enumerate() {
        let is_last = idx + 1 == dst_mod_segs.len();
        let text = match std::fs::read_to_string(&cur_mod_file) {
            Ok(s) => s,
            Err(_) => {
                return Err((seg.clone(), rel_forward(workspace_root, &cur_mod_file)));
            }
        };
        let items = parse_top_level_rust_items(&text);
        let found = items
            .iter()
            .find(|it| it.kind == "mod" && it.name == *seg && !it.is_cfg_test);

        match found {
            Some(m) => {
                if m.visibility != "pub" {
                    return Err((seg.clone(), rel_forward(workspace_root, &cur_mod_file)));
                }
            }
            None => {
                // Brand-new destination module being registered right now via `registerMod`:
                if is_last && !dst_exists && register_mod {
                    if new_mod_visibility != "pub" {
                        return Err((seg.clone(), rel_forward(workspace_root, &cur_mod_file)));
                    }
                } else {
                    return Err((seg.clone(), rel_forward(workspace_root, &cur_mod_file)));
                }
            }
        }

        if !is_last {
            let child_dir = cur_dir.join(seg);
            let mod_rs = child_dir.join("mod.rs");
            let file_rs = cur_dir.join(format!("{seg}.rs"));
            if mod_rs.is_file() {
                cur_mod_file = mod_rs;
                cur_dir = child_dir;
            } else if file_rs.is_file() {
                cur_mod_file = file_rs;
                cur_dir = child_dir;
            } else {
                return Err((seg.clone(), rel_forward(workspace_root, &child_dir)));
            }
        }
    }
    Ok(())
}

/// Infers whether a newly registered `mod <stem>;` in `parent_mod` should be `pub mod` or `mod`.
///
/// - Respects an explicit `arguments.visibility` when provided.
/// - Binary crate root (`main.rs`) always defaults to `mod` (matching idiomatic Rust binaries).
/// - Otherwise mirrors existing sibling `mod` declarations in `parent_orig` (`mod` if all existing
///   siblings are private, `pub mod` otherwise).
pub(super) fn infer_new_mod_is_pub(
    parent_mod: &Path,
    parent_orig: &str,
    explicit_visibility: Option<&str>,
) -> bool {
    if let Some(vis) = explicit_visibility {
        return vis == "pub";
    }
    if parent_mod
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("main.rs"))
    {
        return false;
    }
    let items = parse_top_level_rust_items(parent_orig);
    let mods: Vec<&TopItem> = items
        .iter()
        .filter(|it| it.kind == "mod" && !it.is_cfg_test)
        .collect();
    if !mods.is_empty() && mods.iter().all(|m| m.visibility.is_empty()) {
        return false;
    }
    true
}

/// Computes minimal cross-module visibility needed so `src_mod_segs` can call an item moved to
/// `dst_mod_segs` (`pub(super)` when sharing the exact same parent module, else `pub(crate)`).
pub(super) fn minimal_cross_module_visibility(
    src_mod_segs: Option<&[String]>,
    dst_mod_segs: Option<&[String]>,
) -> &'static str {
    if let (Some(sm), Some(dm)) = (src_mod_segs, dst_mod_segs) {
        if !sm.is_empty() && !dm.is_empty() && sm[..sm.len() - 1] == dm[..dm.len() - 1] {
            return "pub(super)";
        }
    }
    "pub(crate)"
}

/// Computes module path segments relative to `<crate_root>/src`:
/// - `src/lib.rs` / `src/main.rs` -> `Some([])` (represents `crate`)
/// - `src/alpha.rs` or `src/alpha/mod.rs` -> `Some(["alpha"])`
/// - `src/a/b.rs` -> `Some(["a", "b"])`
/// - `tests/foo.rs` or another crate -> `None`
pub(super) fn rust_module_segments(crate_root: &Path, file_path: &Path) -> Option<Vec<String>> {
    let src_dir = crate_root.join("src");
    let rel = strip_prefix_ci(&src_dir, file_path)?;
    let mut parts: Vec<String> = rel
        .components()
        .filter_map(|c| c.as_os_str().to_str().map(ToString::to_string))
        .collect();
    let last = parts.pop()?;
    let stem = last.strip_suffix(".rs").unwrap_or(&last);
    if matches!(stem, "lib" | "main") && parts.is_empty() {
        return Some(Vec::new());
    }
    if stem != "mod" {
        parts.push(stem.to_string());
    }
    Some(parts)
}

pub(super) fn format_mod_path(segs: &[String]) -> String {
    if segs.is_empty() {
        "crate".to_string()
    } else {
        format!("crate::{}", segs.join("::"))
    }
}

pub(super) fn find_nearest_cargo_dir(file_path: &Path, workspace_root: &Path) -> Option<PathBuf> {
    let mut cur = file_path.parent()?;
    loop {
        if cur.join("Cargo.toml").is_file() {
            return Some(cur.to_path_buf());
        }
        if same_path_ci(cur, workspace_root) {
            break;
        }
        cur = cur.parent()?;
    }
    None
}

pub(super) fn read_package_name_ident(crate_root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(crate_root.join("Cargo.toml")).ok()?;
    let mut in_pkg = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_pkg = t == "[package]";
            continue;
        }
        if in_pkg {
            if let Some((k, v)) = t.split_once('=') {
                if k.trim() == "name" {
                    let clean = v.trim().trim_matches('"').trim_matches('\'');
                    if !clean.is_empty() {
                        return Some(clean.replace('-', "_"));
                    }
                }
            }
        }
    }
    None
}

pub(super) fn contains_whole_word_ident(text: &str, word: &str) -> bool {
    let bytes = text.as_bytes();
    let wlen = word.len();
    let mut start = 0usize;
    while let Some(pos) = text[start..].find(word) {
        let abs = start + pos;
        let left_ok = abs == 0 || !is_ident_byte(bytes[abs - 1]);
        let right_ok = abs + wlen >= bytes.len() || !is_ident_byte(bytes[abs + wlen]);
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

pub(super) fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

pub(super) fn same_path_ci(a: &Path, b: &Path) -> bool {
    let sa = a.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    let sb = b.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    sa == sb
}

pub(super) fn strip_prefix_ci(prefix: &Path, path: &Path) -> Option<PathBuf> {
    let p_str = prefix.to_string_lossy().replace('\\', "/");
    let f_str = path.to_string_lossy().replace('\\', "/");
    let p_low = p_str.trim_end_matches('/').to_ascii_lowercase();
    let f_low = f_str.to_ascii_lowercase();
    if f_low.starts_with(&p_low) {
        let rest = &f_str[p_low.len()..];
        if rest.is_empty() {
            return Some(PathBuf::new());
        }
        if let Some(stripped) = rest.strip_prefix('/') {
            return Some(PathBuf::from(stripped));
        }
    }
    None
}

fn rel_forward(root: &Path, path: &Path) -> String {
    strip_prefix_ci(root, path)
        .unwrap_or_else(|| path.to_path_buf())
        .to_string_lossy()
        .replace('\\', "/")
}
