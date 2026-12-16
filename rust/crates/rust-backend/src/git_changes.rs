use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;
use crate::process_exec::{resolve_pipe_grace, run_bounded_command};
use crate::uri::{is_inside_workspace, normalize_path, path_key, relative_path};

const GIT_CHANGED_TIMEOUT: Duration = Duration::from_secs(3);

/// One git-changed file normalized relative to a requested scope root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitChangedFile {
    pub abs_path: PathBuf,
    pub rel_path: String,
    pub exists: bool,
    pub tracked: bool,
}

/// Outcome of querying `git status --porcelain` and `git diff --name-only HEAD`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitChangedFilesResult {
    NotGitRepo(String),
    Files {
        git_root: PathBuf,
        files: Vec<GitChangedFile>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PorcelainEntry {
    rel_path: String,
    tracked: bool,
    is_dir: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManifestCheckOutcome {
    Untracked,
    TrackedChanged,
    CleanVsHead,
}

/// Returns true if `path` names a Rust or JS/TS lockfile.
pub fn is_lockfile_name(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    matches!(
        name,
        "cargo.lock" | "package-lock.json" | "yarn.lock" | "pnpm-lock.yaml"
    )
}

/// Returns true if `f` is an untracked lockfile (`Cargo.lock` / `package-lock.json` / `yarn.lock` / `pnpm-lock.yaml`).
pub fn is_untracked_lockfile(f: &GitChangedFile) -> bool {
    !f.tracked && is_lockfile_name(&f.rel_path)
}

fn is_cargo_manifest_name(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.rsplit('/').next().unwrap_or(&lower) == "cargo.toml"
}

/// Collects uncommitted/untracked/deleted/renamed git changes under `scope_root`.
pub async fn collect_git_changed_files(scope_root: &Path) -> GitChangedFilesResult {
    collect_git_changed_files_excluding(scope_root, &[]).await
}

/// Collects git changes under `scope_root`, ignoring build output directories including `extra_ignored_dirs`.
pub async fn collect_git_changed_files_excluding(
    scope_root: &Path,
    extra_ignored_dirs: &[PathBuf],
) -> GitChangedFilesResult {
    let norm_scope = normalize_path(scope_root);
    if !norm_scope.exists() {
        return GitChangedFilesResult::NotGitRepo("workspace directory does not exist".to_string());
    }
    let extra_norm: Vec<PathBuf> = extra_ignored_dirs
        .iter()
        .map(|p| {
            if p.is_relative() {
                normalize_path(&norm_scope.join(p))
            } else {
                normalize_path(p)
            }
        })
        .collect();

    let git_root = match resolve_git_root(&norm_scope).await {
        Ok(root) => root,
        Err(reason) => return GitChangedFilesResult::NotGitRepo(reason),
    };

    let status_out = match run_git_status(&git_root, &["--porcelain", "--untracked-files=normal"]).await {
        Ok(out) => out,
        Err(reason) => return GitChangedFilesResult::NotGitRepo(reason),
    };

    let mut candidate_map: HashMap<String, (String, PathBuf, bool)> = HashMap::new();
    let mut dirs_to_expand: Vec<String> = Vec::new();
    for entry in parse_porcelain_entries(&status_out) {
        let abs = normalize_path(&git_root.join(entry.rel_path.replace('/', std::path::MAIN_SEPARATOR_STR)));
        if entry.is_dir {
            if should_expand_untracked_dir(&norm_scope, &abs, &extra_norm) {
                dirs_to_expand.push(entry.rel_path);
            }
            continue;
        }
        if is_inside_workspace(&norm_scope, &abs)
            && !is_ignored_build_output_path(&norm_scope, &abs, false, &extra_norm)
        {
            upsert_candidate(&mut candidate_map, &abs, entry.rel_path, entry.tracked);
        }
    }

    expand_untracked_dirs(
        &git_root,
        &norm_scope,
        &extra_norm,
        &dirs_to_expand,
        &mut candidate_map,
    )
    .await;

    let head_exists = merge_head_diff_candidates(&git_root, &norm_scope, &extra_norm, &mut candidate_map).await;

    let mut files: Vec<GitChangedFile> = Vec::with_capacity(candidate_map.len());
    for (_, (git_rel, abs, mut tracked)) in candidate_map {
        if is_lockfile_name(&git_rel) || is_cargo_manifest_name(&git_rel) {
            match verify_lock_or_manifest_tracked_diff(&git_root, &git_rel, tracked, head_exists).await {
                ManifestCheckOutcome::Untracked => tracked = false,
                ManifestCheckOutcome::TrackedChanged => tracked = true,
                ManifestCheckOutcome::CleanVsHead => continue,
            }
        }
        let rel_to_scope = relative_path(&norm_scope, &abs);
        let exists = abs.exists();
        files.push(GitChangedFile {
            abs_path: abs,
            rel_path: rel_to_scope,
            exists,
            tracked,
        });
    }
    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    GitChangedFilesResult::Files { git_root, files }
}

async fn resolve_git_root(norm_scope: &Path) -> Result<PathBuf, String> {
    let mut top_cmd = Command::new("git");
    top_cmd
        .current_dir(norm_scope)
        .args(["rev-parse", "--show-toplevel"]);
    let top_out = run_bounded_command(top_cmd, GIT_CHANGED_TIMEOUT, resolve_pipe_grace())
        .await
        .map_err(|e| format!("git unavailable: {e}"))?;
    if top_out.timed_out || top_out.exit_code != 0 {
        let detail = top_out.stderr.trim();
        return Err(if detail.is_empty() {
            "not a git repository".to_string()
        } else {
            detail.to_string()
        });
    }
    let top_raw = top_out.stdout.trim();
    if top_raw.is_empty() {
        return Err("not a git repository".to_string());
    }
    Ok(normalize_path(Path::new(top_raw)))
}

async fn run_git_status(git_root: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(git_root)
        .args(["-c", "core.quotepath=false", "status"])
        .args(args);
    let out = run_bounded_command(cmd, GIT_CHANGED_TIMEOUT, resolve_pipe_grace())
        .await
        .map_err(|e| format!("git status failed: {e}"))?;
    if out.timed_out || out.exit_code != 0 {
        let detail = out.stderr.trim();
        return Err(if detail.is_empty() {
            format!("git status exited {}", out.exit_code)
        } else {
            detail.to_string()
        });
    }
    Ok(out.stdout)
}

async fn expand_untracked_dirs(
    git_root: &Path,
    norm_scope: &Path,
    extra_norm: &[PathBuf],
    dirs_to_expand: &[String],
    candidate_map: &mut HashMap<String, (String, PathBuf, bool)>,
) {
    if dirs_to_expand.is_empty() {
        return;
    }
    let mut exclude_specs: Vec<String> = vec![
        ":(exclude,glob)**/.git/**".to_string(),
        ":(exclude,glob)**/.worktrees/**".to_string(),
        ":(exclude,glob)**/target/**".to_string(),
        ":(exclude,glob)**/obj/**".to_string(),
        ":(exclude,glob)**/node_modules/**".to_string(),
        ":(exclude,glob)**/dist/**".to_string(),
        ":(exclude).git".to_string(),
        ":(exclude).worktrees".to_string(),
        ":(exclude)target".to_string(),
        ":(exclude)obj".to_string(),
        ":(exclude)node_modules".to_string(),
        ":(exclude)dist".to_string(),
    ];
    for ex in extra_norm {
        if is_inside_workspace(git_root, ex) && path_key(ex) != path_key(git_root) {
            let rel = relative_path(git_root, ex);
            if !rel.is_empty() && !rel.starts_with("..") {
                exclude_specs.push(format!(":(exclude){rel}"));
            }
        }
    }

    for chunk in dirs_to_expand.chunks(48) {
        let mut args: Vec<&str> = vec!["--porcelain", "-uall", "--"];
        args.extend(chunk.iter().map(String::as_str));
        args.extend(exclude_specs.iter().map(String::as_str));
        let Ok(out) = run_git_status(git_root, &args).await else {
            continue;
        };
        for entry in parse_porcelain_entries(&out) {
            if entry.is_dir {
                continue;
            }
            let abs = normalize_path(&git_root.join(entry.rel_path.replace('/', std::path::MAIN_SEPARATOR_STR)));
            if is_inside_workspace(norm_scope, &abs)
                && !is_ignored_build_output_path(norm_scope, &abs, false, extra_norm)
            {
                upsert_candidate(candidate_map, &abs, entry.rel_path, entry.tracked);
            }
        }
    }
}

async fn merge_head_diff_candidates(
    git_root: &Path,
    norm_scope: &Path,
    extra_norm: &[PathBuf],
    candidate_map: &mut HashMap<String, (String, PathBuf, bool)>,
) -> bool {
    let mut diff_cmd = Command::new("git");
    diff_cmd
        .current_dir(git_root)
        .args(["-c", "core.quotepath=false", "diff", "--name-only", "HEAD"]);
    if let Ok(diff_out) =
        run_bounded_command(diff_cmd, GIT_CHANGED_TIMEOUT, resolve_pipe_grace()).await
    {
        if !diff_out.timed_out && diff_out.exit_code == 0 {
            for line in diff_out.stdout.lines() {
                let cleaned = unquote_git_path(line.trim());
                if cleaned.is_empty() {
                    continue;
                }
                let abs = normalize_path(&git_root.join(cleaned.replace('/', std::path::MAIN_SEPARATOR_STR)));
                if is_inside_workspace(norm_scope, &abs)
                    && !is_ignored_build_output_path(norm_scope, &abs, false, extra_norm)
                {
                    upsert_candidate(candidate_map, &abs, cleaned, true);
                }
            }
            return true;
        }
    }

    let mut head_cmd = Command::new("git");
    head_cmd.current_dir(git_root).args(["rev-parse", "--verify", "-q", "HEAD"]);
    matches!(
        run_bounded_command(head_cmd, GIT_CHANGED_TIMEOUT, resolve_pipe_grace()).await,
        Ok(out) if !out.timed_out && out.exit_code == 0
    )
}

fn upsert_candidate(
    map: &mut HashMap<String, (String, PathBuf, bool)>,
    abs: &Path,
    git_rel: String,
    tracked: bool,
) {
    let key = path_key(abs);
    map.entry(key)
        .and_modify(|e| {
            if tracked {
                e.2 = true;
            }
        })
        .or_insert_with(|| (git_rel, abs.to_path_buf(), tracked));
}

async fn verify_lock_or_manifest_tracked_diff(
    git_root: &Path,
    git_rel: &str,
    candidate_tracked: bool,
    head_exists: bool,
) -> ManifestCheckOutcome {
    let mut ls_cmd = Command::new("git");
    ls_cmd
        .current_dir(git_root)
        .args(["ls-files", "--error-unmatch", "--", git_rel]);
    let in_index = matches!(
        run_bounded_command(ls_cmd, GIT_CHANGED_TIMEOUT, resolve_pipe_grace()).await,
        Ok(out) if !out.timed_out && out.exit_code == 0
    );

    if !head_exists {
        return if in_index {
            ManifestCheckOutcome::TrackedChanged
        } else {
            ManifestCheckOutcome::Untracked
        };
    }

    let in_head = if in_index {
        true
    } else {
        let spec = format!("HEAD:{git_rel}");
        let mut cat_cmd = Command::new("git");
        cat_cmd.current_dir(git_root).args(["cat-file", "-e", &spec]);
        matches!(
            run_bounded_command(cat_cmd, GIT_CHANGED_TIMEOUT, resolve_pipe_grace()).await,
            Ok(out) if !out.timed_out && out.exit_code == 0
        )
    };

    if !in_index && !in_head {
        return ManifestCheckOutcome::Untracked;
    }

    let mut dq_cmd = Command::new("git");
    dq_cmd
        .current_dir(git_root)
        .args(["diff", "--quiet", "HEAD", "--", git_rel]);
    match run_bounded_command(dq_cmd, GIT_CHANGED_TIMEOUT, resolve_pipe_grace()).await {
        Ok(out) if !out.timed_out && out.exit_code == 0 => ManifestCheckOutcome::CleanVsHead,
        Ok(out) if !out.timed_out && out.exit_code == 1 => ManifestCheckOutcome::TrackedChanged,
        _ => {
            if candidate_tracked {
                ManifestCheckOutcome::TrackedChanged
            } else {
                ManifestCheckOutcome::Untracked
            }
        }
    }
}

fn should_expand_untracked_dir(
    norm_scope: &Path,
    abs_dir: &Path,
    extra_norm: &[PathBuf],
) -> bool {
    let touches_scope = is_inside_workspace(norm_scope, abs_dir) || is_inside_workspace(abs_dir, norm_scope);
    if !touches_scope {
        return false;
    }
    if is_inside_workspace(norm_scope, abs_dir)
        && is_ignored_build_output_path(norm_scope, abs_dir, true, extra_norm)
    {
        return false;
    }
    true
}

fn is_ignored_build_output_path(
    scope_root: &Path,
    abs: &Path,
    is_dir: bool,
    extra_ignored: &[PathBuf],
) -> bool {
    if extra_ignored.iter().any(|dir| is_inside_workspace(dir, abs)) {
        return true;
    }
    let rel = relative_path(scope_root, abs);
    if rel.is_empty() || rel.starts_with("..") {
        return false;
    }
    let segs: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
    let dir_count = if is_dir {
        segs.len()
    } else {
        segs.len().saturating_sub(1)
    };
    let file_name = if is_dir { None } else { segs.last().copied() };

    for i in 0..dir_count {
        let seg = segs[i];
        if seg.eq_ignore_ascii_case(".git")
            || seg.eq_ignore_ascii_case(".worktrees")
            || seg.eq_ignore_ascii_case("target")
            || seg.eq_ignore_ascii_case("obj")
            || seg.eq_ignore_ascii_case("node_modules")
            || seg.eq_ignore_ascii_case("dist")
            || seg.eq_ignore_ascii_case(".vs")
            || seg.eq_ignore_ascii_case(".semantic")
        {
            return true;
        }
        if seg.eq_ignore_ascii_case("bin") {
            let under_src_bin = i >= 1 && segs[i - 1].eq_ignore_ascii_case("src");
            let is_rust_src = is_dir
                || file_name.is_some_and(|n| n.to_ascii_lowercase().ends_with(".rs"));
            if !(under_src_bin && is_rust_src) {
                return true;
            }
        }
    }
    false
}

fn parse_porcelain_entries(stdout: &str) -> Vec<PorcelainEntry> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        if line.len() < 4 {
            continue;
        }
        let xy = &line[..2];
        if xy == "!!" {
            continue;
        }
        let untracked = xy == "??";
        let raw = line[3..].trim();
        if let Some((lhs, rhs)) = raw.split_once(" -> ") {
            let new_path = unquote_git_path(rhs.trim());
            if !new_path.is_empty() {
                out.push(PorcelainEntry {
                    rel_path: new_path,
                    tracked: !untracked,
                    is_dir: false,
                });
            }
            if xy.contains('R') {
                let old_path = unquote_git_path(lhs.trim());
                if !old_path.is_empty() {
                    out.push(PorcelainEntry {
                        rel_path: old_path,
                        tracked: true,
                        is_dir: false,
                    });
                }
            }
        } else {
            let clean = unquote_git_path(raw);
            let is_dir = untracked && clean.ends_with('/');
            let trimmed = clean.trim_end_matches('/').to_string();
            if !trimmed.is_empty() {
                out.push(PorcelainEntry {
                    rel_path: trimmed,
                    tracked: !untracked,
                    is_dir,
                });
            }
        }
    }
    out
}

#[cfg(test)]
pub(crate) fn parse_porcelain_with_renames(stdout: &str) -> Vec<String> {
    parse_porcelain_entries(stdout)
        .into_iter()
        .map(|e| e.rel_path)
        .collect()
}

fn unquote_git_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let unquoted = if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    unquoted.replace('\\', "/")
}
