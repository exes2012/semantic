use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;

use crate::cargo::{cargo_binary, CargoRunOptions, STRICT_CLIPPY_LINTS};
use crate::process_exec::{resolve_pipe_grace, run_bounded_command};
use crate::uri::{is_inside_workspace, normalize_path, path_key, relative_path};
pub use super::git_changes::{
    collect_git_changed_files, collect_git_changed_files_excluding, is_lockfile_name,
    is_untracked_lockfile, GitChangedFile, GitChangedFilesResult,
};
pub(crate) use super::affected_run::handle_rust_build_changed;

const CARGO_METADATA_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepKind {
    Normal,
    Build,
    Dev,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberTarget {
    pub name: String,
    pub kinds: Vec<String>,
    pub src_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceDepEdge {
    pub target_pkg_id: String,
    pub kind: DepKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceMemberPkg {
    pub id: String,
    pub name: String,
    pub manifest_path: PathBuf,
    pub manifest_dir: PathBuf,
    pub targets: Vec<MemberTarget>,
    pub deps: Vec<WorkspaceDepEdge>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceGraph {
    pub workspace_root: PathBuf,
    pub packages: Vec<WorkspaceMemberPkg>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustAffectedPlan {
    pub changed_files: Vec<String>,
    pub full_packages: Vec<String>,
    pub test_targets: Vec<(String, String)>,
    pub escalated: bool,
    pub reason: Option<String>,
    pub no_changes: bool,
    pub total_packages: usize,
}

/// Runs `cargo metadata --format-version 1` (with dependencies) and extracts workspace members.
pub async fn load_workspace_graph(workspace_root: &Path) -> Result<WorkspaceGraph, String> {
    let mut cmd = Command::new(cargo_binary());
    cmd.current_dir(workspace_root)
        .args(["metadata", "--format-version", "1"]);
    let output = run_bounded_command(cmd, CARGO_METADATA_TIMEOUT, resolve_pipe_grace())
        .await
        .map_err(|e| format!("Failed to launch cargo metadata: {e}"))?;
    if output.timed_out {
        return Err("cargo metadata timed out after 30s".to_string());
    }
    if output.exit_code != 0 {
        return Err(output.stderr.trim().to_string());
    }
    parse_cargo_metadata_graph(&output.stdout, workspace_root)
}

/// Parses `cargo metadata --format-version 1` JSON into a workspace-only dependency graph.
pub fn parse_cargo_metadata_graph(
    json_str: &str,
    fallback_root: &Path,
) -> Result<WorkspaceGraph, String> {
    let root: Value =
        serde_json::from_str(json_str).map_err(|e| format!("Invalid cargo metadata JSON: {e}"))?;

    let ws_root = root
        .get("workspace_root")
        .and_then(Value::as_str)
        .map(|s| normalize_path(Path::new(s)))
        .unwrap_or_else(|| normalize_path(fallback_root));

    let member_ids: HashSet<String> = root
        .get("workspace_members")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();

    let raw_packages = root
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| "cargo metadata missing 'packages' array".to_string())?;

    let mut resolve_edges: HashMap<String, Vec<WorkspaceDepEdge>> = HashMap::new();
    if let Some(nodes) = root
        .get("resolve")
        .and_then(|r| r.get("nodes"))
        .and_then(Value::as_array)
    {
        for node in nodes {
            let Some(id) = node.get("id").and_then(Value::as_str) else {
                continue;
            };
            if !member_ids.is_empty() && !member_ids.contains(id) {
                continue;
            }
            let Some(deps) = node.get("deps").and_then(Value::as_array) else {
                continue;
            };
            let mut edges = Vec::new();
            for dep in deps {
                let Some(target_id) = dep.get("pkg").and_then(Value::as_str) else {
                    continue;
                };
                if target_id == id || (!member_ids.is_empty() && !member_ids.contains(target_id)) {
                    continue;
                }
                let kinds = dep.get("dep_kinds").and_then(Value::as_array);
                if let Some(dk_arr) = kinds {
                    if dk_arr.is_empty() {
                        edges.push(WorkspaceDepEdge {
                            target_pkg_id: target_id.to_string(),
                            kind: DepKind::Normal,
                        });
                    } else {
                        for dk in dk_arr {
                            edges.push(WorkspaceDepEdge {
                                target_pkg_id: target_id.to_string(),
                                kind: parse_dep_kind(dk.get("kind").and_then(Value::as_str)),
                            });
                        }
                    }
                } else {
                    edges.push(WorkspaceDepEdge {
                        target_pkg_id: target_id.to_string(),
                        kind: DepKind::Normal,
                    });
                }
            }
            resolve_edges.insert(id.to_string(), edges);
        }
    }

    let mut member_raw: Vec<&Value> = Vec::new();
    let mut name_to_id: HashMap<String, String> = HashMap::new();
    let mut dir_to_id: HashMap<String, String> = HashMap::new();

    for pkg in raw_packages {
        let Some(id) = pkg.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !member_ids.is_empty() && !member_ids.contains(id) {
            continue;
        }
        let Some(name) = pkg.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(manifest_str) = pkg.get("manifest_path").and_then(Value::as_str) else {
            continue;
        };
        let manifest_path = normalize_path(Path::new(manifest_str));
        let manifest_dir = manifest_path
            .parent()
            .map(normalize_path)
            .unwrap_or_else(|| ws_root.clone());
        name_to_id.insert(name.to_string(), id.to_string());
        dir_to_id.insert(path_key(&manifest_dir), id.to_string());
        member_raw.push(pkg);
    }

    let mut packages = Vec::with_capacity(member_raw.len());
    for pkg in member_raw {
        let id = pkg.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let name = pkg.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        let manifest_path = normalize_path(Path::new(
            pkg.get("manifest_path").and_then(Value::as_str).unwrap_or(""),
        ));
        let manifest_dir = manifest_path
            .parent()
            .map(normalize_path)
            .unwrap_or_else(|| ws_root.clone());

        let targets = pkg
            .get("targets")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| {
                        let tname = t.get("name")?.as_str()?.to_string();
                        let src_path = normalize_path(Path::new(t.get("src_path")?.as_str()?));
                        let kinds = t
                            .get("kind")
                            .and_then(Value::as_array)
                            .map(|ks| {
                                ks.iter()
                                    .filter_map(Value::as_str)
                                    .map(ToString::to_string)
                                    .collect()
                            })
                            .unwrap_or_default();
                        Some(MemberTarget {
                            name: tname,
                            kinds,
                            src_path,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let deps = if let Some(edges) = resolve_edges.remove(&id) {
            edges
        } else {
            pkg.get("dependencies")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|d| {
                            let target_id = d
                                .get("path")
                                .and_then(Value::as_str)
                                .and_then(|p| dir_to_id.get(&path_key(&normalize_path(Path::new(p)))))
                                .or_else(|| {
                                    d.get("name")
                                        .and_then(Value::as_str)
                                        .and_then(|n| name_to_id.get(n))
                                })?;
                            if target_id == &id {
                                return None;
                            }
                            Some(WorkspaceDepEdge {
                                target_pkg_id: target_id.clone(),
                                kind: parse_dep_kind(d.get("kind").and_then(Value::as_str)),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default()
        };

        packages.push(WorkspaceMemberPkg {
            id,
            name,
            manifest_path,
            manifest_dir,
            targets,
            deps,
        });
    }

    packages.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(WorkspaceGraph {
        workspace_root: ws_root,
        packages,
    })
}

fn parse_dep_kind(raw: Option<&str>) -> DepKind {
    match raw {
        Some("dev") => DepKind::Dev,
        Some("build") => DepKind::Build,
        _ => DepKind::Normal,
    }
}

/// Computes which Rust packages or integration `--test` targets must run for `changed_files`.
pub fn compute_rust_affected_plan(
    graph: &WorkspaceGraph,
    changed_files: &[GitChangedFile],
) -> RustAffectedPlan {
    let total_packages = graph.packages.len();
    let active_files: Vec<GitChangedFile> = changed_files
        .iter()
        .filter(|f| !is_untracked_lockfile(f))
        .cloned()
        .collect();
    if active_files.is_empty() {
        return RustAffectedPlan {
            changed_files: Vec::new(),
            full_packages: Vec::new(),
            test_targets: Vec::new(),
            escalated: false,
            reason: Some("no changes".to_string()),
            no_changes: true,
            total_packages,
        };
    }

    let root_toml = path_key(&normalize_path(&graph.workspace_root.join("Cargo.toml")));
    let root_lock = path_key(&normalize_path(&graph.workspace_root.join("Cargo.lock")));
    let cargo_cfg_toml = path_key(&normalize_path(&graph.workspace_root.join(".cargo/config.toml")));
    let cargo_cfg = path_key(&normalize_path(&graph.workspace_root.join(".cargo/config")));
    let tc_plain = path_key(&normalize_path(&graph.workspace_root.join("rust-toolchain")));
    let tc_toml = path_key(&normalize_path(&graph.workspace_root.join("rust-toolchain.toml")));

    let mut relevant_files: Vec<String> = Vec::new();
    let mut core_seeds: BTreeSet<String> = BTreeSet::new();
    let mut pkg_tests_only: BTreeSet<String> = BTreeSet::new();
    let mut test_targets: BTreeSet<(String, String)> = BTreeSet::new();

    for f in &active_files {
        let abs_key = path_key(&f.abs_path);
        if abs_key == root_toml {
            if f.tracked {
                return escalated_plan(
                    &active_files,
                    "workspace root Cargo.toml changed",
                    total_packages,
                );
            }
            continue;
        }
        if abs_key == root_lock {
            if f.tracked {
                return escalated_plan(
                    &active_files,
                    "workspace root Cargo.lock changed",
                    total_packages,
                );
            }
            continue;
        }
        if abs_key == cargo_cfg_toml
            || abs_key == cargo_cfg
            || abs_key == tc_plain
            || abs_key == tc_toml
        {
            return escalated_plan(
                &active_files,
                "workspace Cargo/toolchain configuration changed",
                total_packages,
            );
        }

        let owner = graph
            .packages
            .iter()
            .filter(|p| is_inside_workspace(&p.manifest_dir, &f.abs_path))
            .max_by_key(|p| path_key(&p.manifest_dir).len());

        let Some(pkg) = owner else {
            let lower = f.rel_path.to_ascii_lowercase();
            if lower.ends_with(".rs")
                || lower.ends_with("cargo.toml")
                || (lower.ends_with("cargo.lock") && f.tracked)
            {
                return escalated_plan(
                    &active_files,
                    &format!("Rust/Cargo file '{}' outside workspace member packages changed", f.rel_path),
                    total_packages,
                );
            }
            continue;
        };

        let rel_in_pkg = relative_path(&pkg.manifest_dir, &f.abs_path);
        let rel_lower = rel_in_pkg.to_ascii_lowercase();
        let is_custom_build = pkg.targets.iter().any(|t| {
            t.kinds.iter().any(|k| k == "custom-build") && path_key(&t.src_path) == abs_key
        });

        if rel_lower == "cargo.toml"
            || rel_lower == "build.rs"
            || is_custom_build
            || rel_lower.starts_with("src/")
        {
            relevant_files.push(f.rel_path.clone());
            core_seeds.insert(pkg.id.clone());
            continue;
        }

        if rel_lower.starts_with("tests/") {
            relevant_files.push(f.rel_path.clone());
            if let Some(target_name) = match_integration_test_target(pkg, f, &rel_lower) {
                test_targets.insert((pkg.name.clone(), target_name));
            } else {
                pkg_tests_only.insert(pkg.id.clone());
            }
            continue;
        }

        if rel_lower.ends_with(".rs") {
            relevant_files.push(f.rel_path.clone());
            if rel_lower.starts_with("examples/") || rel_lower.starts_with("benches/") {
                pkg_tests_only.insert(pkg.id.clone());
            } else {
                core_seeds.insert(pkg.id.clone());
            }
        }
    }

    if relevant_files.is_empty() {
        return RustAffectedPlan {
            changed_files: Vec::new(),
            full_packages: Vec::new(),
            test_targets: Vec::new(),
            escalated: false,
            reason: Some("no Rust or Cargo manifest changes".to_string()),
            no_changes: true,
            total_packages,
        };
    }

    let id_to_pkg: HashMap<&str, &WorkspaceMemberPkg> =
        graph.packages.iter().map(|p| (p.id.as_str(), p)).collect();
    let mut rev_normal_build: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut rev_dev: HashMap<&str, Vec<&str>> = HashMap::new();
    for pkg in &graph.packages {
        for dep in &pkg.deps {
            match dep.kind {
                DepKind::Normal | DepKind::Build => {
                    rev_normal_build
                        .entry(dep.target_pkg_id.as_str())
                        .or_default()
                        .push(pkg.id.as_str());
                }
                DepKind::Dev => {
                    rev_dev
                        .entry(dep.target_pkg_id.as_str())
                        .or_default()
                        .push(pkg.id.as_str());
                }
            }
        }
    }

    let mut normal_closure: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = core_seeds.iter().cloned().collect();
    while let Some(cur) = queue.pop_front() {
        if !normal_closure.insert(cur.clone()) {
            continue;
        }
        if let Some(deps) = rev_normal_build.get(cur.as_str()) {
            for &dep_id in deps {
                if !normal_closure.contains(dep_id) {
                    queue.push_back(dep_id.to_string());
                }
            }
        }
    }

    let mut full_pkg_ids: BTreeSet<String> = normal_closure.clone();
    for pkg_id in &normal_closure {
        if let Some(devs) = rev_dev.get(pkg_id.as_str()) {
            for &dev_id in devs {
                full_pkg_ids.insert(dev_id.to_string());
            }
        }
    }
    full_pkg_ids.extend(pkg_tests_only);

    let full_packages: Vec<String> = full_pkg_ids
        .iter()
        .filter_map(|id| id_to_pkg.get(id.as_str()).map(|p| p.name.clone()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let full_pkg_names: HashSet<&str> = full_packages.iter().map(String::as_str).collect();

    let pruned_tests: Vec<(String, String)> = test_targets
        .into_iter()
        .filter(|(pkg_name, _)| !full_pkg_names.contains(pkg_name.as_str()))
        .collect();

    RustAffectedPlan {
        changed_files: relevant_files,
        full_packages,
        test_targets: pruned_tests,
        escalated: false,
        reason: None,
        no_changes: false,
        total_packages,
    }
}

pub(crate) fn escalated_plan(
    changed_files: &[GitChangedFile],
    reason: &str,
    total_packages: usize,
) -> RustAffectedPlan {
    RustAffectedPlan {
        changed_files: changed_files.iter().map(|f| f.rel_path.clone()).collect(),
        full_packages: Vec::new(),
        test_targets: Vec::new(),
        escalated: true,
        reason: Some(reason.to_string()),
        no_changes: false,
        total_packages,
    }
}

fn match_integration_test_target(
    pkg: &WorkspaceMemberPkg,
    file: &GitChangedFile,
    rel_in_pkg_lower: &str,
) -> Option<String> {
    if !file.exists {
        // If a test entry file itself was deleted, metadata won't contain it; check submodule deletions too.
        // Only target `--test <name>` if the test target still exists in `pkg.targets`.
    }
    let abs_key = path_key(&file.abs_path);
    let tests_dir_key = path_key(&normalize_path(&pkg.manifest_dir.join("tests")));
    let mut matched: BTreeSet<String> = BTreeSet::new();

    for t in &pkg.targets {
        if !t.kinds.iter().any(|k| k == "test") {
            continue;
        }
        let t_src_key = path_key(&t.src_path);
        if abs_key == t_src_key {
            matched.insert(t.name.clone());
            continue;
        }
        if let Some(t_parent) = t.src_path.parent() {
            let parent_norm = normalize_path(t_parent);
            if path_key(&parent_norm) != tests_dir_key
                && is_inside_workspace(&parent_norm, &file.abs_path)
            {
                matched.insert(t.name.clone());
                continue;
            }
            if path_key(&parent_norm) == tests_dir_key {
                if let Some(stem) = t.src_path.file_stem().and_then(|s| s.to_str()) {
                    let sub_prefix = format!("tests/{}/", stem.to_ascii_lowercase());
                    if rel_in_pkg_lower.starts_with(&sub_prefix) {
                        matched.insert(t.name.clone());
                    }
                }
            }
        }
    }

    if matched.len() == 1 {
        matched.into_iter().next()
    } else {
        None
    }
}

/// Builds `cargo` CLI arguments for affected packages or specific `--test` targets, preserving user flags.
pub fn build_affected_cargo_args(
    action: &str,
    packages: &[String],
    test_targets: &[String],
    lib_bins_tests: bool,
    opts: &CargoRunOptions<'_>,
) -> Vec<String> {
    let mut args = vec![action.to_string()];
    for pkg in packages {
        let p = pkg.trim();
        if !p.is_empty() {
            args.push("-p".to_string());
            args.push(p.to_string());
        }
    }
    if opts.release {
        args.push("--release".to_string());
    }
    if let Some(j) = opts.jobs.filter(|&j| j >= 1) {
        args.push("-j".to_string());
        args.push(j.to_string());
    }
    if opts.all_features {
        args.push("--all-features".to_string());
    }
    if opts.no_default_features {
        args.push("--no-default-features".to_string());
    }
    let clean_features: Vec<&str> = opts
        .features
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !clean_features.is_empty() {
        args.push("--features".to_string());
        args.push(clean_features.join(","));
    }
    if let Some(tdir) = opts.target_dir.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--target-dir".to_string());
        args.push(tdir.to_string());
    }
    if let Some(triple) = opts.target_triple.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--target".to_string());
        args.push(triple.to_string());
    }

    if action == "test" {
        if opts.no_run {
            args.push("--no-run".to_string());
        }
        if opts.no_fail_fast {
            args.push("--no-fail-fast".to_string());
        }
        if opts.doc_tests {
            args.push("--doc".to_string());
        }
        for t in test_targets {
            args.push("--test".to_string());
            args.push(t.clone());
        }
        if test_targets.is_empty() && lib_bins_tests {
            args.push("--lib".to_string());
            args.push("--bins".to_string());
            args.push("--tests".to_string());
        }

        let mut filters: Vec<String> = Vec::new();
        if let Some(f) = opts.test_filter.map(str::trim).filter(|s| !s.is_empty()) {
            for part in f.split_whitespace() {
                if !part.is_empty() {
                    filters.push(part.to_string());
                }
            }
        }
        for f in opts.extra_filters {
            let trimmed = f.trim();
            if !trimmed.is_empty() {
                filters.push(trimmed.to_string());
            }
        }
        let extra_test_args: Vec<String> = opts
            .test_args
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if filters.len() == 1 && extra_test_args.is_empty() {
            args.push(filters.remove(0));
        } else if !filters.is_empty() || !extra_test_args.is_empty() {
            args.push("--".to_string());
            args.extend(filters);
            args.extend(extra_test_args);
        }
    } else if matches!(action, "check" | "build" | "clippy") {
        for t in test_targets {
            args.push("--test".to_string());
            args.push(t.clone());
        }
        if test_targets.is_empty() && lib_bins_tests {
            args.push("--lib".to_string());
            args.push("--bins".to_string());
            if !(opts.strict_lints && action == "clippy") {
                args.push("--tests".to_string());
            }
        }
        args.push("--message-format=json".to_string());
        if action == "clippy" && (opts.deny_warnings || opts.strict_lints) {
            args.push("--".to_string());
            args.push("-D".to_string());
            args.push("warnings".to_string());
            if opts.strict_lints {
                for lint in STRICT_CLIPPY_LINTS {
                    args.push("-D".to_string());
                    args.push((*lint).to_string());
                }
            }
        }
    }

    args
}

#[cfg(test)]
#[path = "affected_tests.rs"]
mod tests;
