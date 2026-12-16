use std::fs;
use std::path::{Path, PathBuf};

use crate::types::{canonical_windows_key, relative_forward, WorkspaceUnit, WorkspaceUnitKind};

use super::manifest::glob_matches;

struct CargoWorkspaceInfo {
    root_key: String,
    root_dir: PathBuf,
    members: Vec<String>,
    exclude: Vec<String>,
}

pub(super) fn collect_rust_workspaces(
    cargo_manifests: &[PathBuf],
    units: &mut Vec<WorkspaceUnit>,
) {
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

pub(super) fn read_cargo_package_name(path: &Path) -> Option<String> {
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
