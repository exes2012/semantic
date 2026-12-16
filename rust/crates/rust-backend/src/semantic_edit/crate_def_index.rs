//! Same-crate syntax index of `pub` / `pub(crate)` top-level Rust definitions.
//!
//! Maps `.rs` file paths under `<crate_root>/src/` to module paths (`lib.rs` / `main.rs` root,
//! `mod.rs`, and 2018 `foo.rs` + `foo/` layouts; nested inline `mod` blocks are skipped).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use crate::extract_module::parse_top_level_rust_items;
use crate::move_items::plan::{
    find_nearest_cargo_dir, read_package_name_ident, rust_module_segments,
};
use crate::move_items::use_ast::FlatUseEntry;
use crate::uri::path_key;

/// One importable `pub` or `pub(crate)` definition inside the owning Cargo crate.
#[derive(Debug, Clone)]
pub(super) struct CrateDefCandidate {
    pub(super) mod_segs: Vec<String>,
    pub(super) use_path: String,
}

/// Crate-local index of exported top-level items keyed by exact identifier name and module path.
pub(super) struct CrateDefIndex {
    defs_by_name: HashMap<String, Vec<CrateDefCandidate>>,
    defs_by_module: HashMap<Vec<String>, Vec<String>>,
    pkg_ident: Option<String>,
}

impl CrateDefIndex {
    /// Builds a fresh syntax index for the crate owning `edited_file`, merging any in-memory
    /// `file_overrides` (used during preview or same-batch file creation).
    pub(super) fn build(
        crate_root: &Path,
        file_overrides: Option<&HashMap<String, String>>,
    ) -> Self {
        let mut index = Self {
            defs_by_name: HashMap::new(),
            defs_by_module: HashMap::new(),
            pkg_ident: read_package_name_ident(crate_root),
        };
        let src_dir = crate_root.join("src");
        if !src_dir.is_dir() && file_overrides.is_none() {
            return index;
        }

        let mut visited_keys: HashSet<String> = HashSet::new();
        if src_dir.is_dir() {
            let walker = WalkDir::new(&src_dir).into_iter().filter_entry(|entry| {
                let p = entry.path();
                if entry.depth() > 0 && p.is_dir() {
                    let name = entry.file_name().to_string_lossy();
                    if matches!(name.as_ref(), "target" | ".git" | ".worktrees") {
                        return false;
                    }
                    if entry.depth() == 1 && name.eq_ignore_ascii_case("bin") {
                        return false;
                    }
                    if p.join("Cargo.toml").is_file() {
                        return false;
                    }
                }
                true
            });

            for entry in walker.flatten() {
                let path = entry.path();
                if !path.is_file()
                    || !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("rs"))
                {
                    continue;
                }
                let key = path_key(path);
                if !visited_keys.insert(key.clone()) {
                    continue;
                }
                if let Some(content) = read_with_overrides(path, &key, file_overrides) {
                    index.index_file(crate_root, path, &content);
                }
            }
        }

        if let Some(overrides) = file_overrides {
            for (key, content) in overrides {
                if !visited_keys.insert(key.clone()) {
                    continue;
                }
                let p = Path::new(key);
                if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("rs")) {
                    index.index_file(crate_root, p, content);
                }
            }
        }

        for list in index.defs_by_name.values_mut() {
            list.sort_by(|a, b| a.use_path.cmp(&b.use_path));
            list.dedup_by(|a, b| a.use_path == b.use_path);
        }
        index
    }

    fn index_file(&mut self, crate_root: &Path, file_path: &Path, content: &str) {
        let Some(mod_segs) = crate_module_segments_for_file(crate_root, file_path) else {
            return;
        };
        for item in parse_top_level_rust_items(content) {
            if item.is_cfg_test
                || !matches!(
                    item.kind.as_str(),
                    "struct" | "enum" | "trait" | "type" | "fn" | "const" | "static"
                )
                || !is_crate_public(&item.visibility)
            {
                continue;
            }
            let use_path = if mod_segs.is_empty() {
                format!("crate::{}", item.name)
            } else {
                format!("crate::{}::{}", mod_segs.join("::"), item.name)
            };
            self.defs_by_name
                .entry(item.name.clone())
                .or_default()
                .push(CrateDefCandidate {
                    mod_segs: mod_segs.clone(),
                    use_path,
                });
            self.defs_by_module
                .entry(mod_segs.clone())
                .or_default()
                .push(item.name);
        }
    }

    /// Returns deduplicated `pub`/`pub(crate)` candidates matching `name` outside `current_mod`.
    pub(super) fn candidates_for(
        &self,
        name: &str,
        current_mod: &[String],
    ) -> Vec<&CrateDefCandidate> {
        self.defs_by_name
            .get(name)
            .map(|list| {
                list.iter()
                    .filter(|c| c.mod_segs.as_slice() != current_mod)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Resolves a glob `use ...::*;` entry to a same-crate module path when possible.
    pub(super) fn resolve_glob_module_segs(
        &self,
        entry: &FlatUseEntry,
        current_mod: &[String],
    ) -> Option<Vec<String>> {
        let first = entry.path_segs.first()?.as_str();
        if first == "crate" {
            return Some(entry.path_segs[1..].to_vec());
        }
        if first == "self" {
            let mut segs = current_mod.to_vec();
            segs.extend_from_slice(&entry.path_segs[1..]);
            return Some(segs);
        }
        if first == "super" {
            let supers = entry.path_segs.iter().take_while(|s| *s == "super").count();
            if supers > current_mod.len() {
                return None;
            }
            let mut segs = current_mod[..current_mod.len() - supers].to_vec();
            segs.extend_from_slice(&entry.path_segs[supers..]);
            return Some(segs);
        }
        if self.pkg_ident.as_deref() == Some(first) {
            return Some(entry.path_segs[1..].to_vec());
        }
        let mut rel = current_mod.to_vec();
        rel.extend_from_slice(&entry.path_segs);
        if self.defs_by_module.contains_key(&rel) {
            return Some(rel);
        }
        if self.defs_by_module.contains_key(&entry.path_segs) {
            return Some(entry.path_segs.clone());
        }
        None
    }

    pub(super) fn module_defs(&self, mod_segs: &[String]) -> &[String] {
        self.defs_by_module
            .get(mod_segs)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

/// Resolves the owning Cargo crate root for `file_path`.
pub(super) fn find_crate_root(file_path: &Path, workspace_root: &Path) -> Option<PathBuf> {
    if let Some(dir) = find_nearest_cargo_dir(file_path, workspace_root) {
        return Some(dir);
    }
    workspace_root
        .join("Cargo.toml")
        .is_file()
        .then(|| workspace_root.to_path_buf())
}

/// Computes module path segments relative to `<crate_root>/src`, excluding `src/bin/`
/// and excluding `src/main.rs` when a sibling `src/lib.rs` defines the library crate root.
pub(super) fn crate_module_segments_for_file(
    crate_root: &Path,
    file_path: &Path,
) -> Option<Vec<String>> {
    let segs = rust_module_segments(crate_root, file_path)?;
    if segs.first().is_some_and(|s| s == "bin") {
        return None;
    }
    let is_main = segs.is_empty()
        && file_path
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("main.rs"));
    if is_main && crate_root.join("src/lib.rs").is_file() {
        return None;
    }
    Some(segs)
}

fn is_crate_public(vis: &str) -> bool {
    let compact: String = vis.chars().filter(|c| !c.is_whitespace()).collect();
    compact == "pub" || compact == "pub(crate)"
}

fn read_with_overrides(
    path: &Path,
    key: &str,
    overrides: Option<&HashMap<String, String>>,
) -> Option<String> {
    if let Some(map) = overrides {
        if let Some(txt) = map.get(key) {
            return Some(txt.clone());
        }
    }
    std::fs::read_to_string(path).ok()
}
