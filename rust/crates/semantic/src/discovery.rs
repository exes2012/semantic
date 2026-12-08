use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::Deserialize;

use crate::types::{
    canonical_windows_key, lexical_normalize, relative_forward, strip_prefix_ascii_ci, AnchorInfo,
    WorkspaceUnit, WorkspaceUnitKind, WorktreeInfo,
};

pub const MANIFEST_FILE_NAME: &str = "semantic.workspace.json";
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

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ManifestFrontend {
    Path(String),
    Obj { path: String },
}

impl ManifestFrontend {
    fn path_str(&self) -> &str {
        match self {
            Self::Path(p) => p.as_str(),
            Self::Obj { path } => path.as_str(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceManifest {
    #[serde(default)]
    solutions: Vec<String>,
    #[serde(default)]
    aliases: HashMap<String, String>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    configurations: HashMap<String, String>,
    #[serde(default)]
    frontends: Vec<ManifestFrontend>,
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

/// Detects the workspace anchor root by walking upward ONE level at a time from `start_dir`.
/// Stops at the NEAREST `.git` (file or directory) OR `semantic.workspace.json` so a parent
/// manifest NEVER hijacks a closer git worktree, NEVER climbs past `%TEMP%`/`%USERPROFILE%`,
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
        let has_manifest = dir.join(MANIFEST_FILE_NAME).is_file();
        if has_manifest {
            let (is_worktree, git_common_root) = inspect_git_marker(dir);
            return AnchorInfo {
                root: dir.clone(),
                source: "manifest".to_string(),
                is_worktree,
                git_common_root,
            };
        }
        if !is_walk_ceiling_dir(dir) && has_git_marker(dir) {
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

/// Inspects `dir/.git` to determine whether `dir` is a git worktree and resolves its main repo root.
pub fn inspect_git_marker(dir: &Path) -> (bool, Option<PathBuf>) {
    let marker = dir.join(".git");
    if marker.is_dir() {
        return (false, Some(lexical_normalize(dir)));
    }
    if !marker.is_file() {
        return (false, None);
    }
    let Ok(text) = fs::read_to_string(&marker) else {
        return (true, None);
    };
    let Some(gitdir_raw) = text.lines().find_map(|line| {
        let t = line.trim();
        strip_prefix_ascii_ci(t, "gitdir:").map(str::trim)
    }) else {
        return (true, None);
    };
    if gitdir_raw.is_empty() {
        return (true, None);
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
        .map(lexical_normalize);
    (true, common)
}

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
    let manifest = read_manifest(&anchor.root.join(MANIFEST_FILE_NAME), &mut warnings);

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

struct CargoWorkspaceInfo {
    root_key: String,
    root_dir: PathBuf,
    members: Vec<String>,
    exclude: Vec<String>,
}

fn collect_rust_workspaces(cargo_manifests: &[PathBuf], units: &mut Vec<WorkspaceUnit>) {
    if cargo_manifests.is_empty() {
        return;
    }
    let mut ordered: Vec<(&PathBuf, String, Option<CargoWorkspaceInfo>)> = cargo_manifests
        .iter()
        .map(|p| {
            let parent = p.parent().unwrap_or(Path::new("."));
            let dir = canonical_windows_key(parent);
            let ws_info = parse_cargo_workspace_info(p, &dir, parent);
            (p, dir, ws_info)
        })
        .collect();
    ordered.sort_by_key(|(_, dir, _)| dir.len());

    let mut workspaces: Vec<CargoWorkspaceInfo> = Vec::new();
    for (path, dir, ws_info) in ordered {
        let is_own_workspace = ws_info.is_some();
        let parent_dir = path.parent().unwrap_or(Path::new("."));

        // Per Cargo spec: a nested manifest that declares its OWN `[workspace]` is an independent workspace.
        // Otherwise, collapse into an owning ancestor `[workspace]` UNLESS excluded by `exclude` (or outside
        // explicit `members` when `members` is non-empty).
        let owned_by_ancestor = if is_own_workspace {
            false
        } else {
            workspaces.iter().rev().any(|ws| {
                if !dir.starts_with(&format!("{}\\", ws.root_key)) {
                    return false;
                }
                let rel = relative_forward(&ws.root_dir, parent_dir);
                if ws.exclude.iter().any(|pat| glob_matches(pat, &rel)) {
                    return false;
                }
                if !ws.members.is_empty() {
                    return ws.members.iter().any(|pat| glob_matches(pat, &rel));
                }
                true
            })
        };

        if owned_by_ancestor {
            continue;
        }
        if let Some(info) = ws_info {
            workspaces.push(info);
        }
        units.push(WorkspaceUnit {
            alias: String::new(),
            kind: WorkspaceUnitKind::RustWorkspace,
            root_dir: parent_dir.to_path_buf(),
            entry_point: path.clone(),
            configuration: None,
            referenced_project_dirs: Vec::new(),
        });
    }
}

fn parse_cargo_workspace_info(
    path: &Path,
    dir_key: &str,
    dir_path: &Path,
) -> Option<CargoWorkspaceInfo> {
    let text = fs::read_to_string(path).ok()?;
    let mut in_workspace = false;
    let mut found_workspace = false;
    let mut members = Vec::new();
    let mut exclude = Vec::new();

    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = strip_toml_comment(lines[i]).trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let section = trimmed.to_ascii_lowercase();
            if section == "[workspace]" {
                in_workspace = true;
                found_workspace = true;
            } else if section.starts_with("[workspace.") {
                in_workspace = false;
                found_workspace = true;
            } else {
                in_workspace = false;
            }
            i += 1;
            continue;
        }
        if in_workspace {
            if let Some((key, rest)) = trimmed.split_once('=') {
                let k = key.trim();
                if k == "members" || k == "exclude" {
                    let mut buf = rest.trim().to_string();
                    while !buf.contains(']') && i + 1 < lines.len() {
                        i += 1;
                        buf.push(' ');
                        buf.push_str(strip_toml_comment(lines[i]).trim());
                    }
                    let vals = extract_toml_string_array(&buf);
                    if k == "members" {
                        members.extend(vals);
                    } else {
                        exclude.extend(vals);
                    }
                }
            }
        }
        i += 1;
    }

    if found_workspace {
        Some(CargoWorkspaceInfo {
            root_key: dir_key.to_string(),
            root_dir: dir_path.to_path_buf(),
            members,
            exclude,
        })
    } else {
        None
    }
}

fn read_cargo_package_name(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let mut in_package = false;
    for line in text.lines() {
        let t = strip_toml_comment(line).trim();
        if t.starts_with('[') && t.ends_with(']') {
            in_package = t.eq_ignore_ascii_case("[package]");
            continue;
        }
        if in_package {
            if let Some((k, v)) = t.split_once('=') {
                if k.trim() == "name" {
                    let cleaned = v.trim().trim_matches('"').trim_matches('\'');
                    if !cleaned.is_empty() {
                        return Some(cleaned.to_string());
                    }
                }
            }
        }
    }
    None
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in line.char_indices() {
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == '#' && !in_quotes {
            return &line[..idx];
        }
    }
    line
}

fn extract_toml_string_array(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = raw;
    while let Some(start) = rest.find('"') {
        rest = &rest[start + 1..];
        if let Some(end) = rest.find('"') {
            let item = rest[..end].trim();
            if !item.is_empty() {
                out.push(item.replace('\\', "/"));
            }
            rest = &rest[end + 1..];
        } else {
            break;
        }
    }
    out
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

fn read_solution_projects(sln_path: &Path) -> HashSet<String> {
    let mut set = HashSet::new();
    let Ok(text) = fs::read_to_string(sln_path) else {
        return set;
    };
    let sln_dir = sln_path.parent().unwrap_or(Path::new("."));
    let is_slnx = sln_path
        .extension()
        .map(|e| e.eq_ignore_ascii_case("slnx"))
        .unwrap_or(false);

    if is_slnx {
        // Case-insensitive & multi-project-per-line XML attribute match: Path="..." / path='...'
        if let Ok(re) = Regex::new(r#"(?i)\bpath\s*=\s*["']([^"']+\.csproj)["']"#) {
            for cap in re.captures_iter(&text) {
                if let Some(m) = cap.get(1) {
                    let rel = m.as_str().replace('\\', "/");
                    set.insert(canonical_windows_key(&sln_dir.join(rel)));
                }
            }
        }
    } else {
        for line in text.lines() {
            if !line.starts_with("Project(") {
                continue;
            }
            let parts: Vec<&str> = line.split('"').collect();
            if parts.len() >= 6 && parts[5].to_ascii_lowercase().ends_with(".csproj") {
                let rel = parts[5].replace('\\', "/");
                set.insert(canonical_windows_key(&sln_dir.join(rel)));
            }
        }
    }
    set
}

fn read_solution_project_dirs(sln_path: &Path) -> Vec<String> {
    let mut dirs: Vec<String> = read_solution_projects(sln_path)
        .into_iter()
        .filter_map(|csproj_key| {
            Path::new(&csproj_key)
                .parent()
                .map(canonical_windows_key)
        })
        .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

fn read_manifest(path: &Path, warnings: &mut Vec<String>) -> WorkspaceManifest {
    if !path.is_file() {
        return WorkspaceManifest::default();
    }
    match fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<WorkspaceManifest>(&text) {
            Ok(m) => m,
            Err(e) => {
                warnings.push(format!("Invalid {}: {e}", path.display()));
                WorkspaceManifest::default()
            }
        },
        Err(e) => {
            warnings.push(format!("Could not read {}: {e}", path.display()));
            WorkspaceManifest::default()
        }
    }
}

fn assign_aliases(units: &mut [WorkspaceUnit], anchor_root: &Path, manifest: &WorkspaceManifest) {
    let container_prefix = anchor_root
        .file_name()
        .map(|s| format!("{}-", s.to_string_lossy()))
        .unwrap_or_default();

    let mut forced: HashMap<usize, String> = HashMap::new();
    if !manifest.aliases.is_empty() {
        let mut by_entry = HashMap::new();
        let mut by_root = HashMap::new();
        for (i, u) in units.iter().enumerate() {
            by_entry.insert(canonical_windows_key(&u.entry_point), i);
            by_root.insert(canonical_windows_key(&u.root_dir), i);
        }
        for (alias, rel_target) in &manifest.aliases {
            let key = canonical_windows_key(&anchor_root.join(rel_target.replace('\\', "/")));
            if let Some(&idx) = by_entry.get(&key).or_else(|| by_root.get(&key)) {
                forced.insert(idx, alias.clone());
            }
        }
    }

    // Count how many units share each root_dir so co-located units get descriptive names (not `-2`/`-3`).
    let mut root_counts: HashMap<String, usize> = HashMap::new();
    for u in units.iter() {
        *root_counts
            .entry(canonical_windows_key(&u.root_dir))
            .or_insert(0) += 1;
    }

    let mut taken: HashSet<String> = HashSet::new();
    for (i, unit) in units.iter_mut().enumerate() {
        let root_key = canonical_windows_key(&unit.root_dir);
        let shared_root = root_counts.get(&root_key).copied().unwrap_or(0) > 1;
        let base = if let Some(f) = forced.get(&i) {
            f.clone()
        } else if shared_root {
            descriptive_shared_root_alias(unit, &container_prefix)
        } else {
            let dir_name = unit
                .root_dir
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "root".to_string());
            strip_prefix_ci(&dir_name, &container_prefix)
        };
        let mut alias = base.clone();
        let mut suffix = 2usize;
        while !taken.insert(alias.to_ascii_lowercase()) {
            alias = format!("{base}-{suffix}");
            suffix += 1;
        }
        unit.alias = alias;
    }
}

fn descriptive_shared_root_alias(unit: &WorkspaceUnit, container_prefix: &str) -> String {
    let dir_name = unit
        .root_dir
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "root".to_string());
    let dir_clean = strip_prefix_ci(&dir_name, container_prefix);

    match unit.kind {
        WorkspaceUnitKind::Solution | WorkspaceUnitKind::Project => unit
            .entry_point
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or(dir_clean),
        WorkspaceUnitKind::RustWorkspace => read_cargo_package_name(&unit.entry_point)
            .unwrap_or_else(|| format!("{dir_clean}-rs")),
        WorkspaceUnitKind::Frontend => format!("{dir_clean}-ui"),
    }
}

fn apply_manifest_configurations(
    units: &mut [WorkspaceUnit],
    anchor_root: &Path,
    manifest: &WorkspaceManifest,
) {
    if manifest.configurations.is_empty() {
        return;
    }
    for unit in units.iter_mut() {
        if let Some(cfg) = manifest
            .configurations
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&unit.alias))
            .map(|(_, v)| v.clone())
        {
            unit.configuration = Some(cfg);
            continue;
        }
        let rel_entry = relative_forward(anchor_root, &unit.entry_point);
        if let Some(cfg) = manifest
            .configurations
            .iter()
            .find(|(k, _)| k.replace('\\', "/").eq_ignore_ascii_case(&rel_entry))
            .map(|(_, v)| v.clone())
        {
            unit.configuration = Some(cfg);
        }
    }
}

fn strip_prefix_ci(name: &str, prefix: &str) -> String {
    if !prefix.is_empty() && name.len() > prefix.len() {
        if let Some(rest) = strip_prefix_ascii_ci(name, prefix) {
            return rest.to_string();
        }
    }
    name.to_string()
}

/// Glob matching supporting `*`, `**`, and `?` over forward-slash paths.
/// When a wildcard pattern has no `/` (e.g. `"*.rs"`), matches either the full path OR the basename!
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    let pat = pattern.trim().replace('\\', "/");
    let pat = pat.strip_prefix("./").unwrap_or(&pat).trim_end_matches('/');
    let path = path.replace('\\', "/");
    let path = path.strip_prefix("./").unwrap_or(&path);

    if !pat.contains('*') && !pat.contains('?') {
        return path.eq_ignore_ascii_case(pat)
            || path
                .to_ascii_lowercase()
                .starts_with(&format!("{}/", pat.to_ascii_lowercase()));
    }

    let re_str = glob_to_regex(pat);
    let Ok(re) = Regex::new(&re_str) else {
        return false;
    };
    if re.is_match(path) {
        return true;
    }
    // Basename match for slash-free patterns like `*.rs` or `*Service*.cs`.
    if !pat.contains('/') {
        if let Some(basename) = path.rsplit('/').next() {
            return re.is_match(basename);
        }
    }
    false
}

fn glob_to_regex(pat: &str) -> String {
    let mut re = String::from("(?i)^");
    let chars: Vec<char> = pat.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '*' {
            if i + 2 < chars.len() && chars[i + 2] == '/' {
                re.push_str("(?:.*/)?");
                i += 3;
            } else {
                re.push_str(".*");
                i += 2;
            }
        } else if chars[i] == '*' {
            re.push_str("[^/]*");
            i += 1;
        } else if chars[i] == '?' {
            re.push_str("[^/]");
            i += 1;
        } else {
            re.push_str(&regex::escape(&chars[i].to_string()));
            i += 1;
        }
    }
    re.push('$');
    re
}
