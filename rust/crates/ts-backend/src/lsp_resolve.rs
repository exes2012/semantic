//! Command-line and `tsserver.js` path resolution for `typescript-language-server`.

#[cfg(any(windows, test))]
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::lsp::TsLspError;

/// Locates project-local `node_modules/typescript/lib/tsserver.js` (checking workspace root + up to 2 parents).
pub fn find_local_tsserver_path(workspace_root: &Path) -> Option<PathBuf> {
    let mut cur = Some(workspace_root);
    for _ in 0..3 {
        let Some(dir) = cur else { break };
        let candidate = dir
            .join("node_modules")
            .join("typescript")
            .join("lib")
            .join("tsserver.js");
        if candidate.is_file() {
            return Some(candidate);
        }
        cur = dir.parent();
    }
    None
}

pub(crate) fn node_binary() -> &'static str {
    if cfg!(windows) {
        "node.exe"
    } else {
        "node"
    }
}

/// Resolves `typescript-language-server` CLI JS entrypoint (so we spawn `node.exe` directly with clean kill).
pub(crate) fn resolve_tsls_command(
    workspace_root: &Path,
) -> Result<(String, Vec<String>), TsLspError> {
    #[cfg(windows)]
    {
        let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
        let path_env = std::env::var_os("PATH");
        resolve_tsls_command_in(workspace_root, appdata.as_deref(), path_env.as_deref(), true)
    }
    #[cfg(not(windows))]
    {
        if let Some(cmd) = find_local_tsls_entry(workspace_root) {
            return Ok(cmd);
        }
        Ok((
            "typescript-language-server".to_string(),
            vec!["--stdio".to_string()],
        ))
    }
}

fn find_local_tsls_entry(workspace_root: &Path) -> Option<(String, Vec<String>)> {
    let mut cur = Some(workspace_root);
    for _ in 0..3 {
        let Some(dir) = cur else { break };
        for rel in [
            "node_modules/typescript-language-server/lib/cli.mjs",
            "node_modules/typescript-language-server/lib/cli.js",
        ] {
            let p = dir.join(rel);
            if p.is_file() {
                return Some((
                    node_binary().to_string(),
                    vec![p.to_string_lossy().into_owned(), "--stdio".to_string()],
                ));
            }
        }
        cur = dir.parent();
    }
    None
}

#[cfg(any(windows, test))]
pub(crate) fn resolve_tsls_command_in(
    workspace_root: &Path,
    appdata: Option<&Path>,
    path_env: Option<&OsStr>,
    windows_fallback: bool,
) -> Result<(String, Vec<String>), TsLspError> {
    // 1. Project-local node_modules
    if let Some(cmd) = find_local_tsls_entry(workspace_root) {
        return Ok(cmd);
    }

    // 2. Global npm installation on Windows (`%APPDATA%\npm\node_modules\typescript-language-server\lib\cli.mjs`)
    if let Some(appdata_dir) = appdata {
        for rel in [
            "npm/node_modules/typescript-language-server/lib/cli.mjs",
            "npm/node_modules/typescript-language-server/lib/cli.js",
        ] {
            let p = appdata_dir.join(rel);
            if p.is_file() {
                return Ok((
                    node_binary().to_string(),
                    vec![p.to_string_lossy().into_owned(), "--stdio".to_string()],
                ));
            }
        }
    }

    // 3. Resolve `.cmd` shim on PATH directly to its JS entry so we spawn `node.exe` without `cmd.exe`.
    let shim_path = path_env.and_then(|p| find_in_path(p, "typescript-language-server.cmd"));
    if let Some(ref shim) = shim_path {
        if let Some((node_prog, entry)) = resolve_cmd_shim_js_entry(shim) {
            return Ok((
                node_prog,
                vec![
                    entry.to_string_lossy().into_owned(),
                    "--stdio".to_string(),
                ],
            ));
        }
        eprintln!(
            "[ts-backend] warning: could not resolve JS entry from '{}'; falling back to cmd.exe /C",
            shim.display()
        );
    } else if windows_fallback {
        eprintln!(
            "[ts-backend] warning: typescript-language-server JS entry not found locally or in PATH; falling back to cmd.exe /C typescript-language-server.cmd"
        );
    }

    if windows_fallback {
        let cmd_target = shim_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "typescript-language-server.cmd".to_string());
        Ok((
            "cmd.exe".to_string(),
            vec!["/C".to_string(), cmd_target, "--stdio".to_string()],
        ))
    } else {
        Ok((
            "typescript-language-server".to_string(),
            vec!["--stdio".to_string()],
        ))
    }
}

#[cfg(any(windows, test))]
fn find_in_path(path_env: &OsStr, file_name: &str) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_env) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(file_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(any(windows, test))]
pub(crate) fn resolve_cmd_shim_js_entry(cmd_path: &Path) -> Option<(String, PathBuf)> {
    let shim_dir = cmd_path.parent()?;
    let node_prog = {
        let sibling_node = shim_dir.join(node_binary());
        if sibling_node.is_file() {
            sibling_node.to_string_lossy().into_owned()
        } else {
            node_binary().to_string()
        }
    };

    if let Ok(text) = std::fs::read_to_string(cmd_path) {
        if let Some(entry) = extract_js_entry_from_cmd(&text, shim_dir) {
            return Some((node_prog, entry));
        }
    }

    // Fallback check for common npm / .bin layouts relative to the shim directory.
    for rel in [
        "node_modules/typescript-language-server/lib/cli.mjs",
        "node_modules/typescript-language-server/lib/cli.js",
        "../typescript-language-server/lib/cli.mjs",
        "../typescript-language-server/lib/cli.js",
    ] {
        let p = shim_dir.join(rel);
        if p.is_file() {
            return Some((node_prog, p));
        }
    }

    None
}

#[cfg(any(windows, test))]
pub(crate) fn extract_js_entry_from_cmd(cmd_text: &str, shim_dir: &Path) -> Option<PathBuf> {
    for raw_line in cmd_text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with("::") {
            continue;
        }
        let lower_line = trimmed.to_ascii_lowercase();
        if lower_line.starts_with("rem ") || lower_line == "rem" {
            continue;
        }

        // Scan double-quoted segments first, then whitespace tokens.
        let mut candidates = Vec::new();
        let mut rest = trimmed;
        while let Some(start) = rest.find('"') {
            let after_start = &rest[start + 1..];
            let Some(end) = after_start.find('"') else {
                break;
            };
            candidates.push(&after_start[..end]);
            rest = &after_start[end + 1..];
        }
        for tok in trimmed.split_whitespace() {
            let clean = tok.trim_matches('"');
            if !clean.is_empty() {
                candidates.push(clean);
            }
        }

        for token in candidates {
            if let Some(path) = resolve_cmd_token_to_js_file(token, shim_dir) {
                return Some(path);
            }
        }
    }
    None
}

#[cfg(any(windows, test))]
fn resolve_cmd_token_to_js_file(token: &str, shim_dir: &Path) -> Option<PathBuf> {
    let clean = token.trim();
    if clean.is_empty() || clean.contains(';') || clean.contains('*') {
        return None;
    }
    let lower = clean.to_ascii_lowercase();
    if !(lower.ends_with(".mjs") || lower.ends_with(".js") || lower.ends_with(".cjs")) {
        return None;
    }

    let candidate = if let Some(rel) = strip_dp0_prefix(clean) {
        if rel.contains('%') {
            return None;
        }
        let rel_norm = if cfg!(windows) {
            rel.to_string()
        } else {
            rel.replace('\\', "/")
        };
        shim_dir.join(rel_norm)
    } else if !clean.contains('%') {
        let norm = if cfg!(windows) {
            clean.to_string()
        } else {
            clean.replace('\\', "/")
        };
        let p = PathBuf::from(norm);
        if p.is_absolute() {
            p
        } else {
            shim_dir.join(p)
        }
    } else {
        return None;
    };

    candidate.is_file().then_some(candidate)
}

#[cfg(any(windows, test))]
fn strip_dp0_prefix(token: &str) -> Option<&str> {
    let lower = token.to_ascii_lowercase();
    if lower.starts_with("%dp0%") {
        Some(token["%dp0%".len()..].trim_start_matches(['\\', '/']))
    } else if lower.starts_with("%~dp0") {
        Some(token["%~dp0".len()..].trim_start_matches(['\\', '/']))
    } else {
        None
    }
}

/// Discovers up to 3 representative entry `.ts` files to seed `tsserver` so all `tsconfig` projects
/// (e.g. `tsconfig.app.json`, `apps/web/tsconfig.app.json`, `apps/web-kit/tsconfig.app.json`) load immediately.
pub(crate) fn find_seed_ts_files(workspace_root: &Path) -> Vec<PathBuf> {
    let mut seeds = Vec::new();
    let candidates = [
        "src/main.ts",
        "src/index.ts",
        "src/app/app.component.ts",
        "src/app/app.ts",
        "apps/web/src/main.ts",
        "apps/web-kit/src/main.ts",
    ];
    for rel in candidates {
        let p = workspace_root.join(rel);
        if p.is_file() {
            seeds.push(p);
            if seeds.len() >= 3 {
                return seeds;
            }
        }
    }
    if !seeds.is_empty() {
        return seeds;
    }
    // Generic fallback: first 2 non-spec `.ts` files under `src/` or `apps/` or `libs/` or root.
    for dir_name in ["src", "apps", "libs", "."] {
        let base = if dir_name == "." {
            workspace_root.to_path_buf()
        } else {
            workspace_root.join(dir_name)
        };
        if !base.is_dir() {
            continue;
        }
        let walker = ignore::WalkBuilder::new(&base)
            .max_depth(Some(4))
            .hidden(true)
            .git_ignore(true)
            .build();
        for entry in walker.flatten() {
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            let p = entry.path();
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                let lower = name.to_ascii_lowercase();
                if (lower.ends_with(".ts") || lower.ends_with(".tsx"))
                    && !lower.ends_with(".d.ts")
                    && !lower.ends_with(".spec.ts")
                    && !lower.ends_with(".test.ts")
                {
                    seeds.push(p.to_path_buf());
                    if seeds.len() >= 2 {
                        return seeds;
                    }
                }
            }
        }
    }
    seeds
}
