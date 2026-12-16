//! Shared preimage verification and two-phase all-or-nothing file write/delete primitives.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;

use crate::uri::path_key;
use crate::AgentResult;

/// Error returned when disk state diverged from a pending transaction's captured preimages.
#[derive(Debug, Clone)]
pub struct StalePreviewError {
    pub changed_files: Vec<PathBuf>,
}

/// Verifies that `originals` still match disk byte-for-byte, `created_files` still do not exist,
/// and `files_to_delete` still exist as regular files.
pub async fn verify_preimages(
    originals: &[(PathBuf, String)],
    created_files: &[PathBuf],
    files_to_delete: &[PathBuf],
) -> Result<(), StalePreviewError> {
    let mut changed = Vec::new();
    let mut seen_changed = HashSet::new();
    let mut checked_originals = HashSet::new();

    for (path, expected) in originals {
        let key = path_key(path);
        checked_originals.insert(key.clone());
        match tokio::fs::read(path).await {
            Ok(bytes) => {
                if bytes.as_slice() != expected.as_bytes() && seen_changed.insert(key) {
                    changed.push(path.clone());
                }
            }
            Err(err) => {
                if err.kind() != ErrorKind::NotFound {
                    eprintln!(
                        "[semantic] preimage check failed reading '{}': {err}",
                        path.display()
                    );
                }
                if seen_changed.insert(key) {
                    changed.push(path.clone());
                }
            }
        }
    }

    for created in created_files {
        let key = path_key(created);
        match tokio::fs::symlink_metadata(created).await {
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Ok(_) => {
                if seen_changed.insert(key) {
                    changed.push(created.clone());
                }
            }
            Err(err) => {
                eprintln!(
                    "[semantic] preimage check failed inspecting created file '{}': {err}",
                    created.display()
                );
                if seen_changed.insert(key) {
                    changed.push(created.clone());
                }
            }
        }
    }

    for del in files_to_delete {
        let key = path_key(del);
        if checked_originals.contains(&key) {
            continue;
        }
        match tokio::fs::symlink_metadata(del).await {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => {
                if seen_changed.insert(key) {
                    changed.push(del.clone());
                }
            }
            Err(err) => {
                if err.kind() != ErrorKind::NotFound {
                    eprintln!(
                        "[semantic] preimage check failed inspecting delete target '{}': {err}",
                        del.display()
                    );
                }
                if seen_changed.insert(key) {
                    changed.push(del.clone());
                }
            }
        }
    }

    if changed.is_empty() {
        Ok(())
    } else {
        Err(StalePreviewError {
            changed_files: changed,
        })
    }
}

/// Builds a distinct `stale_preview` error result listing changed files and noting the tx was dropped.
pub fn stale_preview_result(tx_id: &str, changed_rel: &[String]) -> AgentResult {
    let preview_list = if changed_rel.len() <= 10 {
        changed_rel.join(", ")
    } else {
        format!(
            "{} (+{} more)",
            changed_rel[..10].join(", "),
            changed_rel.len() - 10
        )
    };
    let mut res = AgentResult::error(format!(
        "Stale preview (stale_preview): target file(s) changed on disk since preview; transaction '{tx_id}' was dropped and no files were written. Changed: {preview_list}. Re-run preview before committing."
    ))
    .with_next(vec![
        "Re-run the refactor operation in mode=\"preview\" (or mode=\"apply\") to create a fresh transaction."
            .to_string(),
    ]);
    res.data = Some(json!({
        "reason": "stale_preview",
        "transaction": tx_id,
        "dropped": true,
        "changedFiles": changed_rel,
    }));
    res
}

/// Snapshots current UTF-8 disk contents for existing files in `paths`.
/// Missing files are omitted so rollback treats them as newly recreated if needed.
pub async fn snapshot_disk_originals(paths: &[PathBuf]) -> Result<Vec<(PathBuf, String)>, String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for path in paths {
        let key = path_key(path);
        if !seen.insert(key) {
            continue;
        }
        match tokio::fs::read_to_string(path).await {
            Ok(content) => out.push((path.clone(), content)),
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                return Err(format!(
                    "Failed to snapshot existing file '{}' before transaction: {err}",
                    path.display()
                ));
            }
        }
    }
    Ok(out)
}

/// Filesystem replace/delete hook trait allowing deterministic Phase 2/3 failure injection in tests.
pub trait BatchFsOps: Send {
    fn replace_file<'a>(
        &'a mut self,
        tmp_path: &'a Path,
        full_path: &'a Path,
        content: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

    fn delete_file<'a>(
        &'a mut self,
        path: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;
}

/// Default production filesystem operations (atomic rename + Windows antivirus fallback; `remove_file`).
pub struct DefaultBatchFsOps;

impl BatchFsOps for DefaultBatchFsOps {
    fn replace_file<'a>(
        &'a mut self,
        tmp_path: &'a Path,
        full_path: &'a Path,
        content: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(default_replace_target_file(tmp_path, full_path, content))
    }

    fn delete_file<'a>(
        &'a mut self,
        path: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(default_delete_target_file(path))
    }
}

/// Executes a two-phase atomic multi-file write + post-write delete batch with full rollback.
pub async fn apply_atomic_batch(
    files: &[(PathBuf, String)],
    originals: &[(PathBuf, String)],
    files_to_delete: &[PathBuf],
    tx_counter: &AtomicU64,
    rel_fn: &(dyn Fn(&Path) -> String + Sync),
) -> Result<(), String> {
    let mut ops = DefaultBatchFsOps;
    apply_atomic_batch_with(
        files,
        originals,
        files_to_delete,
        tx_counter,
        rel_fn,
        &mut ops,
    )
    .await
}

/// Testable core of `apply_atomic_batch` allowing deterministic injection of replace/delete failures.
pub async fn apply_atomic_batch_with(
    files: &[(PathBuf, String)],
    originals: &[(PathBuf, String)],
    files_to_delete: &[PathBuf],
    tx_counter: &AtomicU64,
    rel_fn: &(dyn Fn(&Path) -> String + Sync),
    ops: &mut dyn BatchFsOps,
) -> Result<(), String> {
    let (orig_map, preexisting_targets) =
        build_rollback_baseline(files, originals, files_to_delete, rel_fn).await?;

    let mut created_dirs: Vec<PathBuf> = Vec::new();
    let mut seen_dirs: HashSet<String> = HashSet::new();
    let staged = stage_all_temp_files(
        files,
        tx_counter,
        rel_fn,
        &mut created_dirs,
        &mut seen_dirs,
    )
    .await?;

    let mut replaced: Vec<PathBuf> = Vec::with_capacity(files.len());
    for (idx, (tmp_path, full_path)) in staged.iter().enumerate() {
        if let Err(err) = ops
            .replace_file(tmp_path, full_path, files[idx].1.as_bytes())
            .await
        {
            for (rem_tmp, _) in &staged[idx..] {
                remove_temp_logged(rem_tmp, "after Phase 2 replace failure").await;
            }
            let rollback_note = rollback_changes(
                &replaced,
                &[],
                Some(full_path),
                &orig_map,
                &preexisting_targets,
                &created_dirs,
                tx_counter,
                rel_fn,
            )
            .await;
            return Err(format!(
                "Failed to write '{}': {err}; {rollback_note}",
                rel_fn(full_path)
            ));
        }
        replaced.push(full_path.clone());
    }

    let mut deleted: Vec<PathBuf> = Vec::with_capacity(files_to_delete.len());
    for del in files_to_delete {
        if let Err(err) = ops.delete_file(del).await {
            let rollback_note = rollback_changes(
                &replaced,
                &deleted,
                None,
                &orig_map,
                &preexisting_targets,
                &created_dirs,
                tx_counter,
                rel_fn,
            )
            .await;
            return Err(format!(
                "Failed to delete '{}': {err}; {rollback_note}",
                rel_fn(del)
            ));
        }
        deleted.push(del.clone());
    }

    Ok(())
}

/// Default production file replacement: atomic rename with Windows antivirus write fallback.
pub async fn default_replace_target_file(
    tmp_path: &Path,
    full_path: &Path,
    content: &[u8],
) -> Result<(), String> {
    if let Err(rename_err) = tokio::fs::rename(tmp_path, full_path).await {
        // Fallback if Windows antivirus holds a momentary rename lock: direct write + remove temp.
        let write_res = tokio::fs::write(full_path, content).await;
        remove_temp_logged(tmp_path, "after rename fallback").await;
        if let Err(w_err) = write_res {
            return Err(format!(
                "atomic rename failed ({rename_err}); fallback write failed ({w_err})"
            ));
        }
    }
    Ok(())
}

/// Default production file deletion, treating an already-missing target as clean.
pub async fn default_delete_target_file(path: &Path) -> Result<(), String> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.to_string()),
    }
}

async fn build_rollback_baseline(
    files: &[(PathBuf, String)],
    originals: &[(PathBuf, String)],
    files_to_delete: &[PathBuf],
    rel_fn: &(dyn Fn(&Path) -> String + Sync),
) -> Result<(HashMap<String, Vec<u8>>, HashSet<String>), String> {
    let mut orig_map: HashMap<String, Vec<u8>> = originals
        .iter()
        .map(|(p, c)| (path_key(p), c.as_bytes().to_vec()))
        .collect();

    for del in files_to_delete {
        let key = path_key(del);
        if orig_map.contains_key(&key) {
            continue;
        }
        match tokio::fs::read(del).await {
            Ok(bytes) => {
                orig_map.insert(key, bytes);
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                return Err(format!(
                    "Failed to read '{}' before delete: {err} (no target files were modified)",
                    rel_fn(del)
                ));
            }
        }
    }

    let mut preexisting_targets = HashSet::new();
    for (path, _) in files {
        match tokio::fs::symlink_metadata(path).await {
            Ok(_) => {
                preexisting_targets.insert(path_key(path));
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                eprintln!(
                    "[semantic] failed to stat target '{}' before staging: {err}",
                    path.display()
                );
                preexisting_targets.insert(path_key(path));
            }
        }
    }

    Ok((orig_map, preexisting_targets))
}

async fn stage_all_temp_files(
    files: &[(PathBuf, String)],
    tx_counter: &AtomicU64,
    rel_fn: &(dyn Fn(&Path) -> String + Sync),
    created_dirs: &mut Vec<PathBuf>,
    seen_dirs: &mut HashSet<String>,
) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let pid = std::process::id();
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(files.len());

    for (full_path, content) in files {
        let Some(parent) = full_path.parent() else {
            let dir_note = cleanup_phase1(&staged, created_dirs).await;
            return Err(format!(
                "Invalid target path '{}' (no target files were modified){dir_note}",
                full_path.display()
            ));
        };
        if let Err(err) = ensure_parent_dirs_tracked(parent, created_dirs, seen_dirs).await {
            let dir_note = cleanup_phase1(&staged, created_dirs).await;
            return Err(format!(
                "Failed to prepare directory for '{}': {err} (no target files were modified){dir_note}",
                rel_fn(full_path)
            ));
        }
        let seq = tx_counter.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".semantic-tmp-{pid}-{seq}"));
        if let Err(err) = tokio::fs::write(&tmp_path, content.as_bytes()).await {
            remove_temp_logged(&tmp_path, "after failed temp write").await;
            let dir_note = cleanup_phase1(&staged, created_dirs).await;
            return Err(format!(
                "Failed to stage temp file for '{}': {err} (no target files were modified){dir_note}",
                rel_fn(full_path)
            ));
        }
        staged.push((tmp_path, full_path.clone()));
    }

    Ok(staged)
}

async fn ensure_parent_dirs_tracked(
    parent: &Path,
    created_dirs: &mut Vec<PathBuf>,
    seen_dirs: &mut HashSet<String>,
) -> Result<(), String> {
    let mut missing = Vec::new();
    let mut cur = Some(parent);
    while let Some(dir) = cur {
        if dir.as_os_str().is_empty() {
            break;
        }
        match tokio::fs::symlink_metadata(dir).await {
            Ok(_) => break,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                missing.push(dir.to_path_buf());
                cur = dir.parent();
            }
            Err(err) => {
                return Err(format!(
                    "failed to inspect parent directory '{}': {err}",
                    dir.display()
                ));
            }
        }
    }
    missing.reverse();
    if let Err(err) = tokio::fs::create_dir_all(parent).await {
        let partial_errs = remove_created_dirs_logged(&missing).await;
        if !partial_errs.is_empty() {
            eprintln!(
                "[semantic] partial directory cleanup failed: {}",
                partial_errs.join("; ")
            );
        }
        return Err(format!(
            "create_dir_all failed for '{}': {err}",
            parent.display()
        ));
    }
    for dir in missing {
        if seen_dirs.insert(path_key(&dir)) {
            created_dirs.push(dir);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn rollback_changes(
    replaced: &[PathBuf],
    deleted: &[PathBuf],
    failed_write_target: Option<&Path>,
    orig_map: &HashMap<String, Vec<u8>>,
    preexisting_targets: &HashSet<String>,
    created_dirs: &[PathBuf],
    tx_counter: &AtomicU64,
    rel_fn: &(dyn Fn(&Path) -> String + Sync),
) -> String {
    let mut restored_count = 0usize;
    let mut removed_created_count = 0usize;
    let mut rollback_errors: Vec<String> = Vec::new();
    let mut handled_keys: HashSet<String> = HashSet::new();

    for path in deleted.iter().rev().chain(replaced.iter().rev()) {
        let key = path_key(path);
        if !handled_keys.insert(key.clone()) {
            continue;
        }
        if let Some(orig_bytes) = orig_map.get(&key) {
            match restore_single_file(path, orig_bytes, tx_counter).await {
                Ok(()) => restored_count += 1,
                Err(err) => rollback_errors.push(format!("{}: {err}", rel_fn(path))),
            }
        } else if !preexisting_targets.contains(&key) {
            match remove_created_file_logged(path).await {
                Ok(true) => removed_created_count += 1,
                Ok(false) => {}
                Err(err) => rollback_errors.push(format!("{}: {err}", rel_fn(path))),
            }
        }
    }

    if let Some(failed) = failed_write_target {
        let key = path_key(failed);
        if !handled_keys.contains(&key) {
            if let Ok(meta) = tokio::fs::symlink_metadata(failed).await {
                if meta.is_file() {
                    if let Some(orig_bytes) = orig_map.get(&key) {
                        if tokio::fs::read(failed).await.ok().as_deref()
                            != Some(orig_bytes.as_slice())
                        {
                            match restore_single_file(failed, orig_bytes, tx_counter).await {
                                Ok(()) => restored_count += 1,
                                Err(err) => {
                                    rollback_errors.push(format!("{}: {err}", rel_fn(failed)));
                                }
                            }
                        }
                    } else if !preexisting_targets.contains(&key) {
                        match remove_created_file_logged(failed).await {
                            Ok(true) => removed_created_count += 1,
                            Ok(false) => {}
                            Err(err) => {
                                rollback_errors.push(format!("{}: {err}", rel_fn(failed)));
                            }
                        }
                    }
                }
            }
        }
    }

    rollback_errors.extend(remove_created_dirs_logged(created_dirs).await);

    if rollback_errors.is_empty() {
        if restored_count == 0 && removed_created_count == 0 {
            "rolled back (no target files modified)".to_string()
        } else {
            format!(
                "rolled back (restored {restored_count} file(s), deleted {removed_created_count} created file(s))"
            )
        }
    } else {
        eprintln!("[semantic] rollback errors: {}", rollback_errors.join("; "));
        format!(
            "rollback PARTIAL (restored {restored_count} file(s), deleted {removed_created_count} created file(s); errors: {})",
            rollback_errors.join("; ")
        )
    }
}

async fn restore_single_file(
    target: &Path,
    orig_bytes: &[u8],
    tx_counter: &AtomicU64,
) -> Result<(), String> {
    if tokio::fs::read(target).await.ok().as_deref() == Some(orig_bytes) {
        return Ok(());
    }
    let parent = target
        .parent()
        .ok_or_else(|| format!("invalid target path '{}'", target.display()))?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|e| format!("create_dir_all failed: {e}"))?;
    let pid = std::process::id();
    let seq = tx_counter.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".semantic-tmp-{pid}-{seq}"));
    if let Err(err) = tokio::fs::write(&tmp, orig_bytes).await {
        remove_temp_logged(&tmp, "after rollback temp write failure").await;
        return Err(format!("rollback temp write failed: {err}"));
    }
    default_replace_target_file(&tmp, target, orig_bytes).await
}

async fn remove_created_file_logged(path: &Path) -> Result<bool, String> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => {
            eprintln!(
                "[semantic] failed to remove created file '{}' during rollback: {err}",
                path.display()
            );
            Err(err.to_string())
        }
    }
}

async fn cleanup_phase1(staged: &[(PathBuf, PathBuf)], created_dirs: &[PathBuf]) -> String {
    for (tmp_path, _) in staged {
        remove_temp_logged(tmp_path, "during Phase 1 cleanup").await;
    }
    let dir_errs = remove_created_dirs_logged(created_dirs).await;
    if dir_errs.is_empty() {
        String::new()
    } else {
        format!("; dir cleanup errors: {}", dir_errs.join("; "))
    }
}

async fn remove_temp_logged(tmp_path: &Path, context: &str) {
    if let Err(err) = tokio::fs::remove_file(tmp_path).await {
        if err.kind() != ErrorKind::NotFound {
            eprintln!(
                "[semantic] failed to remove temp file '{}' {context}: {err}",
                tmp_path.display()
            );
        }
    }
}

async fn remove_created_dirs_logged(created_dirs: &[PathBuf]) -> Vec<String> {
    let mut errors = Vec::new();
    for dir in created_dirs.iter().rev() {
        if let Err(err) = tokio::fs::remove_dir(dir).await {
            if !matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
            ) {
                eprintln!(
                    "[semantic] failed to remove created directory '{}': {err}",
                    dir.display()
                );
                errors.push(format!("{}: {err}", dir.display()));
            }
        }
    }
    errors
}
