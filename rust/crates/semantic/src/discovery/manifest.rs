use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::Deserialize;

use crate::types::{
    canonical_windows_key, relative_forward, strip_prefix_ascii_ci, AnchorInfo, WorkspaceUnit,
    WorkspaceUnitKind,
};

use super::cargo::read_cargo_package_name;
use super::{ALT_MANIFEST_FILE_NAME, MANIFEST_FILE_NAME};

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum ManifestFrontend {
    Path(String),
    Obj { path: String },
}

impl ManifestFrontend {
    pub(super) fn path_str(&self) -> &str {
        match self {
            Self::Path(p) => p.as_str(),
            Self::Obj { path } => path.as_str(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WorkspaceManifest {
    #[serde(default)]
    pub(super) solutions: Vec<String>,
    #[serde(default)]
    pub(super) aliases: HashMap<String, String>,
    #[serde(default)]
    pub(super) exclude: Vec<String>,
    #[serde(default)]
    pub(super) configurations: HashMap<String, String>,
    #[serde(default)]
    pub(super) frontends: Vec<ManifestFrontend>,
}

pub(super) fn find_manifest_in_dir(dir: &Path) -> Option<PathBuf> {
    let primary = dir.join(MANIFEST_FILE_NAME);
    if primary.is_file() {
        return Some(primary);
    }
    let alt = dir.join(ALT_MANIFEST_FILE_NAME);
    if alt.is_file() {
        return Some(alt);
    }
    None
}

/// Loads the workspace manifest for `anchor.root`, inheriting an untracked manifest from
/// `anchor.git_common_root` when a git worktree does not define its own manifest file.
pub(super) fn load_effective_manifest(
    anchor: &AnchorInfo,
    warnings: &mut Vec<String>,
) -> WorkspaceManifest {
    if let Some(local_path) = find_manifest_in_dir(&anchor.root) {
        return read_manifest(&local_path, warnings);
    }
    if anchor.is_worktree {
        if let Some(ref common_root) = anchor.git_common_root {
            if canonical_windows_key(common_root) != canonical_windows_key(&anchor.root) {
                if let Some(common_manifest) = find_manifest_in_dir(common_root) {
                    return read_manifest(&common_manifest, warnings);
                }
            }
        }
    }
    WorkspaceManifest::default()
}

pub(super) fn read_solution_projects(sln_path: &Path) -> HashSet<String> {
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

pub(super) fn read_solution_project_dirs(sln_path: &Path) -> Vec<String> {
    let mut dirs: Vec<String> = read_solution_projects(sln_path)
        .into_iter()
        .filter_map(|csproj_key| Path::new(&csproj_key).parent().map(canonical_windows_key))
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

pub(super) fn assign_aliases(
    units: &mut [WorkspaceUnit],
    anchor_root: &Path,
    manifest: &WorkspaceManifest,
) {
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

pub(super) fn apply_manifest_configurations(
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
