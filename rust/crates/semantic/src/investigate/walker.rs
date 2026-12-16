use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use ignore::WalkBuilder;

use crate::discovery::is_ignored_dir;
use crate::types::relative_forward;

use super::model::{FileLang, FileStamp};

pub(super) const MAX_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone)]
pub(super) struct WalkedFile {
    pub rel_path: String,
    pub abs_path: PathBuf,
    pub lang: FileLang,
    pub stamp: FileStamp,
}

#[derive(Debug, Default)]
pub(super) struct WalkSummary {
    pub files: Vec<WalkedFile>,
    pub skipped_by_language: BTreeMap<String, usize>,
    pub walk_errors: usize,
}

#[derive(Default)]
struct WorkerAcc {
    files: Vec<WalkedFile>,
    walk_errors: usize,
}

fn is_investigate_ignored_dir(name: &str) -> bool {
    is_ignored_dir(name) || matches!(name.to_ascii_lowercase().as_str(), "build" | "out")
}

/// Walks `root` using the gitignore-aware `ignore::WalkBuilder` (matching `fast_search`),
/// skipping `target/`, `node_modules/`, `.git/`, `.worktrees/`, `bin/`, `obj/`, `dist/`,
/// `build/`, `out/`, `.angular/`, `coverage/`, lock files, `*.min.js`, `*.d.ts`, and files > 1 MB.
pub(super) fn walk_workspace(root: &Path) -> WalkSummary {
    if !root.exists() {
        return WalkSummary::default();
    }

    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 8))
        .unwrap_or(4);

    let mut wb = WalkBuilder::new(root);
    wb.hidden(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .max_filesize(Some(MAX_FILE_BYTES))
        .threads(threads)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                let name = entry.file_name().to_string_lossy();
                return !is_investigate_ignored_dir(&name);
            }
            true
        });

    let root_arc = Arc::new(root.to_path_buf());
    let shared: Arc<Mutex<WorkerAcc>> = Arc::new(Mutex::new(WorkerAcc::default()));

    struct Guard {
        local: WorkerAcc,
        shared: Arc<Mutex<WorkerAcc>>,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            if self.local.files.is_empty() && self.local.walk_errors == 0 {
                return;
            }
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            g.files.append(&mut self.local.files);
            g.walk_errors += self.local.walk_errors;
        }
    }

    wb.build_parallel().run(|| {
        let root_ref = Arc::clone(&root_arc);
        let mut acc = Guard {
            local: WorkerAcc::default(),
            shared: Arc::clone(&shared),
        };
        Box::new(move |entry_res| {
            let entry = match entry_res {
                Ok(e) => e,
                Err(e) => {
                    eprintln!("[investigate] walk error: {e}");
                    acc.local.walk_errors += 1;
                    return ignore::WalkState::Continue;
                }
            };
            if !entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
                return ignore::WalkState::Continue;
            }
            let path = entry.path();
            if is_lock_file(path) || is_skipped_ts_file(path) {
                return ignore::WalkState::Continue;
            }
            let ext = path
                .extension()
                .map(|e| e.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();

            let lang = match ext.as_str() {
                "rs" => FileLang::Rust,
                "cs" => FileLang::CSharp,
                "ts" | "mts" | "cts" => FileLang::Ts,
                "tsx" | "js" | "jsx" | "mjs" | "cjs" => FileLang::Tsx,
                "json" => FileLang::Json,
                "yaml" | "yml" => FileLang::Yaml,
                "toml" => FileLang::Toml,
                _ => return ignore::WalkState::Continue,
            };

            let meta = match entry.metadata().or_else(|_| fs::metadata(path)) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("[investigate] metadata failed for '{}': {e}", path.display());
                    acc.local.walk_errors += 1;
                    return ignore::WalkState::Continue;
                }
            };
            let size = meta.len();
            if size > MAX_FILE_BYTES {
                return ignore::WalkState::Continue;
            }
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);

            let rel_path = relative_forward(&root_ref, path);
            acc.local.files.push(WalkedFile {
                rel_path,
                abs_path: path.to_path_buf(),
                lang,
                stamp: FileStamp { mtime_ns, size },
            });
            ignore::WalkState::Continue
        })
    });

    let mut acc = match Arc::try_unwrap(shared) {
        Ok(m) => m.into_inner().unwrap_or_default(),
        Err(arc) => {
            let mut g = arc.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *g)
        }
    };
    acc.files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    WalkSummary {
        files: acc.files,
        skipped_by_language: BTreeMap::new(),
        walk_errors: acc.walk_errors,
    }
}

fn is_skipped_ts_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".min.js")
        || lower.ends_with(".min.mjs")
        || lower.ends_with(".min.cjs")
        || lower.ends_with(".d.ts")
        || lower.ends_with(".d.mts")
        || lower.ends_with(".d.cts")
}

pub(super) fn is_lock_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    matches!(
        name.to_ascii_lowercase().as_str(),
        "cargo.lock" | "package-lock.json" | "yarn.lock" | "pnpm-lock.yaml"
    )
}
