use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

use crate::types::{canonical_windows_key, lexical_normalize, AnchorInfo, WorktreeInfo};

use super::has_git_marker;

/// Lists all git worktrees belonging to the same git repository as `anchor` (fast pure-FS read, <1ms).
pub fn list_git_worktrees(anchor: &AnchorInfo) -> Vec<WorktreeInfo> {
    let common_root = match &anchor.git_common_root {
        Some(r) => r.clone(),
        None if has_git_marker(&anchor.root) => anchor.root.clone(),
        None => return Vec::new(),
    };
    let current_key = canonical_windows_key(&anchor.root);
    let mut results = Vec::new();
    let mut seen = HashSet::new();

    // 1. Main repository worktree.
    let main_key = canonical_windows_key(&common_root);
    if common_root.is_dir() && seen.insert(main_key.clone()) {
        let main_name = common_root
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "main".to_string());
        results.push(WorktreeInfo {
            name: main_name,
            root: common_root.to_string_lossy().to_string(),
            is_main: true,
            is_current: main_key == current_key,
        });
    }

    // 2. Registered git worktrees under `<common>/.git/worktrees/*/gitdir` (finds BOTH `.worktrees/*` AND sibling worktrees!).
    let wt_admin_dir = common_root.join(".git").join("worktrees");
    if let Ok(entries) = fs::read_dir(&wt_admin_dir) {
        let mut wt_entries: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        wt_entries.sort();
        for entry in wt_entries {
            if !entry.is_dir() {
                continue;
            }
            let gitdir_file = entry.join("gitdir");
            let Ok(raw) = fs::read_to_string(&gitdir_file) else {
                continue;
            };
            let target_git_file = PathBuf::from(raw.trim());
            let wt_root = match target_git_file.parent() {
                Some(p) => lexical_normalize(p),
                None => continue,
            };
            if !wt_root.is_dir() {
                continue;
            }
            let key = canonical_windows_key(&wt_root);
            if !seen.insert(key.clone()) {
                continue;
            }
            let name = wt_root
                .file_name()
                .or_else(|| entry.file_name())
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "worktree".to_string());
            results.push(WorktreeInfo {
                name,
                root: wt_root.to_string_lossy().to_string(),
                is_main: false,
                is_current: key == current_key,
            });
        }
    }

    // 3. Any additional `.worktrees/<name>` dirs with `.git` file not yet listed.
    let dot_worktrees = common_root.join(".worktrees");
    if let Ok(entries) = fs::read_dir(&dot_worktrees) {
        let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        dirs.sort();
        for d in dirs {
            if !d.is_dir() || !has_git_marker(&d) {
                continue;
            }
            let norm = lexical_normalize(&d);
            let key = canonical_windows_key(&norm);
            if !seen.insert(key.clone()) {
                continue;
            }
            let name = norm
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "worktree".to_string());
            results.push(WorktreeInfo {
                name,
                root: norm.to_string_lossy().to_string(),
                is_main: false,
                is_current: key == current_key,
            });
        }
    }

    results
}
