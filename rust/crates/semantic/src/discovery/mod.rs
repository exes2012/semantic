mod cargo;
mod manifest;
mod worktrees;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::types::{
    canonical_windows_key, lexical_normalize, relative_forward, strip_prefix_ascii_ci, AnchorInfo,
    WorkspaceUnit, WorkspaceUnitKind,
};

use cargo::{collect_rust_workspaces, read_cargo_package_name};
use manifest::{
    apply_manifest_configurations, assign_aliases, find_manifest_in_dir, load_effective_manifest,
    read_solution_project_dirs, read_solution_projects,
};

pub use manifest::glob_matches;
pub use worktrees::list_git_worktrees;

pub const MANIFEST_FILE_NAME: &str = "semantic.workspace.json";
pub const ALT_MANIFEST_FILE_NAME: &str = "mcp-roslyn.workspace.json";
const MAX_UPWARD_LEVELS: usize = 12;
const MAX_DISCOVERY_DEPTH: usize = 3;

/// Extra directories skipped during unit discovery (never hold buildable solutions/workspaces).
fn is_non_unit_dir(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        ".artifacts"
            | "artifacts"
            | ".cargo"
            | ".github"
            | ".agents"
            | ".claude"
            | ".gemini"
            | "graphify-out"
            | "docs"
            | "assets"
            | "logs"
            | "tmp"
            | "fixtures"
            | "testdata"
    )
}

/// Directories always skipped during discovery, fast search, and tree rendering.
pub fn is_ignored_dir(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        ".git"
            | ".worktrees"
            | "target"
            | "bin"
            | "obj"
            | "node_modules"
            | ".semantic"
            | ".vs"
            | ".idea"
            | ".vscode"
            | "dist"
            | ".angular"
            | "coverage"
            | ".nx"
            | "__pycache__"
            | ".venv"
            | "venv"
            | ".artifacts"
            | ".pytest_cache"
            | ".mypy_cache"
    )
}

/// Discovery output.
#[derive(Debug, Clone)]
pub struct DiscoveryResult {
    pub anchor: AnchorInfo,
    pub units: Vec<WorkspaceUnit>,
    pub warnings: Vec<String>,
}

/// Resolves anchor and discovers workspace units with strict precedence:
/// `--sln` > `--dir` > `SEMANTIC_SLN` > `SEMANTIC_DIR` > CWD.
/// Fails loudly when an explicit `--sln` or `--dir` does not exist!
pub fn discover_workspace(
    explicit_dir: Option<&Path>,
    explicit_sln: Option<&Path>,
) -> Result<DiscoveryResult, String> {
    // 1. Explicit CLI `--sln` wins unconditionally and fails loudly if missing.
    if let Some(sln_path) = explicit_sln {
        return discover_explicit_entry(sln_path, "--sln");
    }

    // 2. Explicit CLI `--dir` outranks env vars (`SEMANTIC_SLN` / `SEMANTIC_DIR`) and fails loudly if missing.
    if let Some(dir) = explicit_dir {
        let abs = lexical_normalize(dir);
        if !abs.is_dir() {
            return Err(format!(
                "Explicit --dir directory does not exist: '{}'.",
                abs.display()
            ));
        }
        let (is_worktree, git_common_root) = inspect_git_marker(&abs);
        return Ok(discover_from_anchor(AnchorInfo {
            root: abs,
            source: "arg".to_string(),
            is_worktree,
            git_common_root,
        }));
    }

    // 3. Environment `SEMANTIC_SLN` fails loudly if set to a non-existent file.
    if let Some(env_sln) = std::env::var_os("SEMANTIC_SLN").filter(|v| !v.is_empty()) {
        return discover_explicit_entry(Path::new(&env_sln), "SEMANTIC_SLN");
    }

    // 4. Environment `SEMANTIC_DIR` fails loudly if set to a non-existent directory.
    if let Some(env_dir) = std::env::var_os("SEMANTIC_DIR").filter(|v| !v.is_empty()) {
        let abs = lexical_normalize(Path::new(&env_dir));
        if !abs.is_dir() {
            return Err(format!(
                "SEMANTIC_DIR directory does not exist: '{}'.",
                abs.display()
            ));
        }
        let (is_worktree, git_common_root) = inspect_git_marker(&abs);
        return Ok(discover_from_anchor(AnchorInfo {
            root: abs,
            source: "env".to_string(),
            is_worktree,
            git_common_root,
        }));
    }

    // 5. CWD level-by-level anchor detection.
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let anchor = detect_anchor(&cwd);
    Ok(discover_from_anchor(anchor))
}

fn discover_explicit_entry(entry_path: &Path, source_flag: &str) -> Result<DiscoveryResult, String> {
    let abs = lexical_normalize(entry_path);
    if !abs.is_file() {
        return Err(format!(
            "Explicit {source_flag} file does not exist: '{}'.",
            abs.display()
        ));
    }
    let root = abs
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let kind = classify_explicit_entry(&abs);
    let alias = if kind.is_rust() {
        read_cargo_package_name(&abs)
            .or_else(|| root.file_name().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_else(|| "rust".to_string())
    } else {
        abs.file_stem()
            .or_else(|| root.file_name())
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "workspace".to_string())
    };
    let (is_worktree, git_common_root) = inspect_git_marker(&root);
    let ref_dirs = if kind == WorkspaceUnitKind::Solution {
        read_solution_project_dirs(&abs)
    } else {
        Vec::new()
    };

    Ok(DiscoveryResult {
        anchor: AnchorInfo {
            root: root.clone(),
            source: "explicit-sln".to_string(),
            is_worktree,
            git_common_root,
        },
        units: vec![WorkspaceUnit {
            alias,
            kind,
            entry_point: abs,
            root_dir: root,
            configuration: None,
            referenced_project_dirs: ref_dirs,
        }],
        warnings: Vec::new(),
    })
}

fn classify_explicit_entry(path: &Path) -> WorkspaceUnitKind {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if name == "cargo.toml" {
        WorkspaceUnitKind::RustWorkspace
    } else if name.ends_with(".csproj") {
        WorkspaceUnitKind::Project
    } else if name == "package.json" {
        WorkspaceUnitKind::Frontend
    } else {
        WorkspaceUnitKind::Solution
    }
}

/// Directories that upward anchor discovery MUST NEVER climb into (e.g. `%TEMP%`, `%USERPROFILE%`,
/// `%LOCALAPPDATA%`, `C:\Windows`, filesystem root). Prevents non-git projects in `%TEMP%` or under
/// `source/repos` from being hijacked by a dotfiles `%USERPROFILE%\.git` repo, and prevents OS/home
/// files from passing `is_valid_code_root`!
fn is_walk_ceiling_dir(dir: &Path) -> bool {
    if dir.parent().is_none() || dir.parent() == Some(dir) {
        return true;
    }
    let key = canonical_windows_key(dir);
    let temp_key = canonical_windows_key(&std::env::temp_dir());
    if key == temp_key {
        return true;
    }
    for var in [
        "USERPROFILE",
        "HOME",
        "LOCALAPPDATA",
        "APPDATA",
        "SystemRoot",
        "WINDIR",
        "ProgramFiles",
        "ProgramFiles(x86)",
    ] {
        if let Some(val) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            let p = PathBuf::from(val);
            if key == canonical_windows_key(&p) {
                return true;
            }
            // Also treat the parent of USERPROFILE/HOME (e.g. `C:\Users`, `/home`) as a ceiling.
            if matches!(var, "USERPROFILE" | "HOME") {
                if let Some(users_dir) = p.parent() {
                    if key == canonical_windows_key(users_dir) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// True when `dir` is an immediate child of a `.worktrees` directory (`<repo>/.worktrees/<name>`).
pub(crate) fn is_worktrees_slot(dir: &Path) -> bool {
    dir.is_dir()
        && dir
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(".worktrees"))
}

/// Detects the workspace anchor root by walking upward ONE level at a time from `start_dir`.
/// Stops at the NEAREST `.git` (file or directory), `.worktrees/<name>` slot, OR workspace manifest
/// so a parent manifest NEVER hijacks a closer git worktree, NEVER climbs past `%TEMP%`/`%USERPROFILE%`,
/// and NEVER promotes an unrelated parent folder (e.g. `source/repos`) to a container.
pub fn detect_anchor(start_dir: &Path) -> AnchorInfo {
    let start = lexical_normalize(start_dir);
    let mut chain = vec![start.clone()];
    let mut cur = start.clone();
    for _ in 0..MAX_UPWARD_LEVELS {
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent == cur || is_walk_ceiling_dir(parent) {
            break;
        }
        cur = parent.to_path_buf();
        chain.push(cur.clone());
    }

    // Level-by-level walk: nearest boundary wins!
    for dir in &chain {
        if find_manifest_in_dir(dir).is_some() {
            let (is_worktree, git_common_root) = inspect_git_marker(dir);
            return AnchorInfo {
                root: dir.clone(),
                source: "manifest".to_string(),
                is_worktree,
                git_common_root,
            };
        }
        if !is_walk_ceiling_dir(dir) && (has_git_marker(dir) || is_worktrees_slot(dir)) {
            let (is_worktree, git_common_root) = inspect_git_marker(dir);
            return AnchorInfo {
                root: dir.clone(),
                source: if is_worktree { "git-worktree" } else { "git" }.to_string(),
                is_worktree,
                git_common_root,
            };
        }
    }

    // No ancestor had `.git` or manifest: ONLY treat `start` ITSELF as a container if it directly
    // holds >= 2 git repos AND has no buildable entry point of its own.
    if !is_walk_ceiling_dir(&start)
        && !has_direct_code_entry(&start)
        && count_child_git_markers(&start) >= 2
    {
        return AnchorInfo {
            root: start,
            source: "container".to_string(),
            is_worktree: false,
            git_common_root: None,
        };
    }

    // Also check if an ancestor holds a buildable entry point (for non-git project subdirs like wpf-ui-library/src).
    for dir in &chain {
        if !is_walk_ceiling_dir(dir) && has_direct_code_entry(dir) {
            return AnchorInfo {
                root: dir.clone(),
                source: "project".to_string(),
                is_worktree: false,
                git_common_root: None,
            };
        }
    }

    AnchorInfo {
        root: start,
        source: "cwd".to_string(),
        is_worktree: false,
        git_common_root: None,
    }
}

/// True when `dir` directly contains a project/solution/Cargo/package marker file.
pub fn has_direct_code_entry(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        if !entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
            continue;
        }
        let lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if lower == "cargo.toml"
            || lower == "package.json"
            || lower == MANIFEST_FILE_NAME
            || lower == ALT_MANIFEST_FILE_NAME
            || lower.ends_with(".csproj")
            || ((lower.ends_with(".sln") || lower.ends_with(".slnx"))
                && !is_transient_solution(&lower))
        {
            return true;
        }
    }
    false
}

/// True when `dir` is a valid code root (git repo/worktree, manifest, container, or has direct code entries)
/// and NOT an OS/home ceiling directory.
pub fn is_valid_code_root(anchor: &AnchorInfo) -> bool {
    if is_walk_ceiling_dir(&anchor.root) {
        return false;
    }
    anchor.source != "cwd" || has_direct_code_entry(&anchor.root)
}

/// True when `dir` contains a `.git` directory or `.git` file (worktree/submodule).
pub fn has_git_marker(dir: &Path) -> bool {
    let marker = dir.join(".git");
    marker.is_dir() || marker.is_file()
}

/// Inspects `dir/.git` (or `.worktrees/<name>` slot) to determine whether `dir` is a git worktree
/// and resolves its main repo root.
pub fn inspect_git_marker(dir: &Path) -> (bool, Option<PathBuf>) {
    let marker = dir.join(".git");
    if marker.is_dir() {
        return (false, Some(lexical_normalize(dir)));
    }
    if marker.is_file() {
        let Ok(text) = fs::read_to_string(&marker) else {
            return (true, common_root_from_worktrees_slot(dir));
        };
        let Some(gitdir_raw) = text.lines().find_map(|line| {
            let t = line.trim();
            strip_prefix_ascii_ci(t, "gitdir:").map(str::trim)
        }) else {
            return (true, common_root_from_worktrees_slot(dir));
        };
        if gitdir_raw.is_empty() {
            return (true, common_root_from_worktrees_slot(dir));
        }
        let gitdir_path = Path::new(gitdir_raw);
        let abs_gitdir = if gitdir_path.is_absolute() {
            lexical_normalize(gitdir_path)
        } else {
            lexical_normalize(&dir.join(gitdir_path))
        };
        // Standard layout: `<main-repo>/.git/worktrees/<name>`
        let common = abs_gitdir
            .parent()
            .filter(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().eq_ignore_ascii_case("worktrees"))
                    .unwrap_or(false)
            })
            .and_then(Path::parent)
            .filter(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().eq_ignore_ascii_case(".git"))
                    .unwrap_or(false)
            })
            .and_then(Path::parent)
            .map(lexical_normalize)
            .or_else(|| common_root_from_worktrees_slot(dir));
        return (true, common);
    }

    if let Some(common) = common_root_from_worktrees_slot(dir) {
        return (true, Some(common));
    }
    (false, None)
}

fn common_root_from_worktrees_slot(dir: &Path) -> Option<PathBuf> {
    if !is_worktrees_slot(dir) {
        return None;
    }
    dir.parent()
        .and_then(Path::parent)
        .filter(|p| !is_walk_ceiling_dir(p))
        .map(lexical_normalize)
}

fn count_child_git_markers(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| {
            e.file_type()
                .map(|ft| ft.is_dir() && !ft.is_symlink())
                .unwrap_or(false)
        })
        .filter(|e| has_git_marker(&e.path()))
        .count()
}

/// Scans strictly downward from `anchor.root` to discover Rust, .NET, and TS frontend units.
pub fn discover_from_anchor(anchor: AnchorInfo) -> DiscoveryResult {
    let mut warnings = Vec::new();
    let manifest = load_effective_manifest(&anchor, &mut warnings);

    let mut solutions: Vec<PathBuf> = Vec::new();
    let mut projects: Vec<PathBuf> = Vec::new();
    let mut cargo_manifests: Vec<PathBuf> = Vec::new();
    let mut frontends: Vec<PathBuf> = Vec::new();

    walk_discover(
        &anchor.root,
        0,
        &mut solutions,
        &mut projects,
        &mut cargo_manifests,
        &mut frontends,
        &mut warnings,
    );

    // Add manifest-pinned solutions.
    for pin in &manifest.solutions {
        let p = lexical_normalize(&anchor.root.join(pin.replace('\\', "/")));
        if !p.is_file() {
            warnings.push(format!(
                "Pinned solution in {MANIFEST_FILE_NAME} not found: {}",
                p.display()
            ));
            continue;
        }
        let key = canonical_windows_key(&p);
        if !solutions.iter().any(|s| canonical_windows_key(s) == key) {
            solutions.push(p);
        }
    }

    // Add manifest-pinned frontends (even if nested deeper than MAX_DISCOVERY_DEPTH!).
    for fe in &manifest.frontends {
        let mut p = lexical_normalize(&anchor.root.join(fe.path_str().replace('\\', "/")));
        if p.is_dir() && p.join("package.json").is_file() {
            p = p.join("package.json");
        }
        if !p.is_file() {
            warnings.push(format!(
                "Pinned frontend in {MANIFEST_FILE_NAME} not found: {}",
                p.display()
            ));
            continue;
        }
        let key = canonical_windows_key(&p);
        if !frontends.iter().any(|f| canonical_windows_key(f) == key) {
            frontends.push(p);
        }
    }

    // Deterministic ordering.
    solutions.sort();
    projects.sort();
    cargo_manifests.sort();
    frontends.sort();

    let mut units: Vec<WorkspaceUnit> = Vec::new();

    // 1. Solutions: collapse nested solutions whose projects are subsets of an outer solution.
    let sln_projects: HashMap<String, HashSet<String>> = solutions
        .iter()
        .map(|s| (canonical_windows_key(s), read_solution_projects(s)))
        .collect();

    let mut canonical_solutions: Vec<PathBuf> = Vec::new();
    let mut referenced_projects: HashSet<String> = HashSet::new();

    for sln in &solutions {
        let sln_key = canonical_windows_key(sln);
        let sln_dir = canonical_windows_key(sln.parent().unwrap_or(Path::new(".")));
        let sln_projs = &sln_projects[&sln_key];

        let subsumed = solutions.iter().any(|other| {
            let other_key = canonical_windows_key(other);
            if other_key == sln_key {
                return false;
            }
            let other_dir = canonical_windows_key(other.parent().unwrap_or(Path::new(".")));
            let is_nested = sln_dir.starts_with(&format!("{other_dir}\\"));
            if !is_nested {
                return false;
            }
            let other_projs = &sln_projects[&other_key];
            sln_projs.is_empty() || sln_projs.is_subset(other_projs)
        });

        if !subsumed {
            canonical_solutions.push(sln.clone());
            referenced_projects.extend(sln_projs.iter().cloned());
        }
    }

    for sln in &canonical_solutions {
        let ref_dirs = read_solution_project_dirs(sln);
        units.push(WorkspaceUnit {
            alias: String::new(),
            kind: WorkspaceUnitKind::Solution,
            entry_point: sln.clone(),
            root_dir: sln.parent().unwrap_or(&anchor.root).to_path_buf(),
            configuration: None,
            referenced_project_dirs: ref_dirs,
        });
    }

    // 2. Standalone `.csproj`: drop ONLY `.csproj` explicitly referenced by a discovered `.sln`/`.slnx`!
    // Keeps genuinely standalone `.csproj` projects (e.g. `tools/Standalone/Standalone.csproj`).
    for csproj in projects {
        let key = canonical_windows_key(&csproj);
        if referenced_projects.contains(&key) {
            continue;
        }
        units.push(WorkspaceUnit {
            alias: String::new(),
            kind: WorkspaceUnitKind::Project,
            root_dir: csproj.parent().unwrap_or(&anchor.root).to_path_buf(),
            entry_point: csproj,
            configuration: None,
            referenced_project_dirs: Vec::new(),
        });
    }

    // 3. Cargo.toml: collapse workspace members into root, but preserve `exclude`d & nested `[workspace]` roots!
    collect_rust_workspaces(&cargo_manifests, &mut units);

    // 4. Frontends.
    for pkg in frontends {
        units.push(WorkspaceUnit {
            alias: String::new(),
            kind: WorkspaceUnitKind::Frontend,
            root_dir: pkg.parent().unwrap_or(&anchor.root).to_path_buf(),
            entry_point: pkg,
            configuration: None,
            referenced_project_dirs: Vec::new(),
        });
    }

    // Apply manifest excludes.
    if !manifest.exclude.is_empty() {
        units.retain(|u| {
            let rel_entry = relative_forward(&anchor.root, &u.entry_point);
            let rel_root = relative_forward(&anchor.root, &u.root_dir);
            !manifest
                .exclude
                .iter()
                .any(|pat| glob_matches(pat, &rel_entry) || glob_matches(pat, &rel_root))
        });
    }

    assign_aliases(&mut units, &anchor.root, &manifest);
    apply_manifest_configurations(&mut units, &anchor.root, &manifest);

    DiscoveryResult {
        anchor,
        units,
        warnings,
    }
}

fn walk_discover(
    dir: &Path,
    depth: usize,
    solutions: &mut Vec<PathBuf>,
    projects: &mut Vec<PathBuf>,
    cargo_manifests: &mut Vec<PathBuf>,
    frontends: &mut Vec<PathBuf>,
    warnings: &mut Vec<String>,
) {
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => {
            warnings.push(format!("{}: {e}", dir.display()));
            return;
        }
    };

    let mut subdirs = Vec::new();
    let mut dir_has_cargo = false;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();

        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            if !is_ignored_dir(&name) && !is_non_unit_dir(&name) && depth < MAX_DISCOVERY_DEPTH {
                subdirs.push((name, path));
            }
            continue;
        }
        if !ft.is_file() {
            continue;
        }

        let lower = name.to_ascii_lowercase();
        if lower == "cargo.toml" {
            dir_has_cargo = true;
            cargo_manifests.push(path);
        } else if lower.ends_with(".sln") || lower.ends_with(".slnx") {
            if !is_transient_solution(&lower) {
                solutions.push(path);
            }
        } else if lower.ends_with(".csproj") {
            projects.push(path);
        } else if lower == "package.json" && is_ts_frontend(&path) {
            frontends.push(path);
        }
    }

    subdirs.sort_by(|a, b| a.1.cmp(&b.1));
    for (name, child) in subdirs {
        // Inside a Cargo package/workspace root, skip Rust source/test subfolders,
        // but keep walking `crates/`, `examples/`, `tools/`, etc. so `[workspace] exclude`
        // and nested independent Cargo workspaces are discovered accurately!
        if dir_has_cargo
            && matches!(
                name.to_ascii_lowercase().as_str(),
                "src" | "tests" | "benches"
            )
        {
            continue;
        }
        walk_discover(
            &child,
            depth + 1,
            solutions,
            projects,
            cargo_manifests,
            frontends,
            warnings,
        );
    }
}

pub fn is_transient_solution(lower_name: &str) -> bool {
    lower_name.contains(".semantic.")
        || lower_name.contains(".semantic-load-")
        || lower_name.starts_with(".semantic-")
        || lower_name.ends_with(".tmp.sln")
}

fn is_ts_frontend(package_json: &Path) -> bool {
    let Ok(text) = fs::read_to_string(package_json) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    for key in ["dependencies", "devDependencies"] {
        if let Some(obj) = val.get(key).and_then(|v| v.as_object()) {
            if obj.contains_key("typescript") || obj.contains_key("@angular/core") {
                return true;
            }
        }
    }
    false
}
