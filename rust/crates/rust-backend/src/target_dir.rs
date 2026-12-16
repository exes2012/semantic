use std::path::{Path, PathBuf};

use crate::uri::normalize_path;

/// Resolved effective Cargo target directory and the precedence source that selected it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveTargetDir {
    pub path: String,
    pub source: &'static str,
}

impl EffectiveTargetDir {
    /// Formats the trailing summary tag appended to Rust build and test summaries.
    pub fn summary_tag(&self) -> String {
        format!(" [target-dir: {} (from {})]", self.path, self.source)
    }
}

/// Resolves the effective Cargo target directory across CLI arg, `CARGO_TARGET_DIR` env var,
/// workspace `.cargo/config.toml` / `.cargo/config`, and default `<ws>/target`.
pub fn resolve_effective_target_dir(
    workspace_root: &Path,
    explicit_arg: Option<&str>,
    env_vars: &[(String, String)],
) -> EffectiveTargetDir {
    let process_env = std::env::var("CARGO_TARGET_DIR").ok();
    resolve_effective_target_dir_with(
        workspace_root,
        explicit_arg,
        env_vars,
        process_env.as_deref(),
    )
}

pub(crate) fn resolve_effective_target_dir_with(
    workspace_root: &Path,
    explicit_arg: Option<&str>,
    env_vars: &[(String, String)],
    process_env_target_dir: Option<&str>,
) -> EffectiveTargetDir {
    if let Some(arg) = explicit_arg.map(str::trim).filter(|s| !s.is_empty()) {
        return EffectiveTargetDir {
            path: format_target_dir_path(workspace_root, arg),
            source: "targetDir",
        };
    }

    let env_override = env_vars
        .iter()
        .rfind(|(k, _)| {
            let trimmed = k.trim();
            trimmed == "CARGO_TARGET_DIR"
                || (cfg!(windows) && trimmed.eq_ignore_ascii_case("CARGO_TARGET_DIR"))
        })
        .map(|(_, v)| v.trim())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            process_env_target_dir
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    if let Some(env_val) = env_override {
        return EffectiveTargetDir {
            path: format_target_dir_path(workspace_root, env_val),
            source: "CARGO_TARGET_DIR",
        };
    }

    if let Some(cfg_val) = read_cargo_config_target_dir(workspace_root) {
        return EffectiveTargetDir {
            path: format_target_dir_path(workspace_root, &cfg_val),
            source: ".cargo/config",
        };
    }

    EffectiveTargetDir {
        path: normalize_path(&workspace_root.join("target"))
            .to_string_lossy()
            .replace('\\', "/"),
        source: "default",
    }
}

/// Strips a trailing ` [target-dir: ...]` tag so composite summaries append it once at the end.
pub fn strip_target_dir_tag(summary: &str) -> &str {
    if let Some(idx) = summary.rfind(" [target-dir: ") {
        if summary[idx..].ends_with(']') {
            return &summary[..idx];
        }
    }
    summary
}

fn format_target_dir_path(workspace_root: &Path, raw: &str) -> String {
    let candidate = Path::new(raw);
    let joined: PathBuf = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        workspace_root.join(candidate)
    };
    normalize_path(&joined)
        .to_string_lossy()
        .replace('\\', "/")
}

fn read_cargo_config_target_dir(workspace_root: &Path) -> Option<String> {
    let candidates = [
        workspace_root.join(".cargo").join("config.toml"),
        workspace_root.join(".cargo").join("config"),
    ];
    for path in candidates {
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Some(val) = parse_cargo_config_target_dir(&content) {
            return Some(val);
        }
    }
    None
}

fn parse_cargo_config_target_dir(content: &str) -> Option<String> {
    let mut in_build = false;
    let mut seen_section = false;
    for raw_line in content.lines() {
        let no_comment = strip_toml_line_comment(raw_line);
        let trimmed = no_comment.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let section = trimmed[1..trimmed.len() - 1].trim();
            in_build = section == "build";
            seen_section = true;
            continue;
        }
        let Some((lhs, rhs)) = trimmed.split_once('=') else {
            continue;
        };
        let key = lhs.trim();
        let is_target_dir_key = (in_build && matches!(key, "target-dir" | "\"target-dir\""))
            || (!seen_section && key == "build.target-dir");
        if !is_target_dir_key {
            continue;
        }
        if let Some(parsed) = unquote_toml_string(rhs.trim()) {
            if !parsed.is_empty() {
                return Some(parsed);
            }
        }
    }
    None
}

fn strip_toml_line_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            match ch {
                '\\' => escaped = true,
                '"' => in_double = false,
                _ => {}
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '#' => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn unquote_toml_string(raw: &str) -> Option<String> {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        return Some(inner.replace("\\\\", "\\").trim().to_string());
    }
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        return Some(raw[1..raw.len() - 1].trim().to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_target_dir_precedence_and_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = normalize_path(tmp.path());
        std::fs::create_dir_all(ws.join(".cargo")).unwrap();
        std::fs::write(
            ws.join(".cargo/config.toml"),
            "[build]\ntarget-dir = \"cfg-target\" # comment\n",
        )
        .unwrap();

        let from_arg = resolve_effective_target_dir_with(
            &ws,
            Some("arg-target"),
            &[("CARGO_TARGET_DIR".to_string(), "env-target".to_string())],
            Some("proc-target"),
        );
        assert_eq!(from_arg.source, "targetDir");
        assert!(from_arg.path.ends_with("/arg-target"), "got: {}", from_arg.path);

        let from_env_map = resolve_effective_target_dir_with(
            &ws,
            None,
            &[("CARGO_TARGET_DIR".to_string(), "env-target".to_string())],
            Some("proc-target"),
        );
        assert_eq!(from_env_map.source, "CARGO_TARGET_DIR");
        assert!(from_env_map.path.ends_with("/env-target"));

        let from_proc_env =
            resolve_effective_target_dir_with(&ws, None, &[], Some("proc-target"));
        assert_eq!(from_proc_env.source, "CARGO_TARGET_DIR");
        assert!(from_proc_env.path.ends_with("/proc-target"));

        let from_cfg = resolve_effective_target_dir_with(&ws, None, &[], None);
        assert_eq!(from_cfg.source, ".cargo/config");
        assert!(from_cfg.path.ends_with("/cfg-target"));

        std::fs::remove_file(ws.join(".cargo/config.toml")).unwrap();
        std::fs::write(ws.join(".cargo/config"), "[build]\ntarget-dir = 'legacy-cfg'\n").unwrap();
        let from_legacy_cfg = resolve_effective_target_dir_with(&ws, None, &[], None);
        assert_eq!(from_legacy_cfg.source, ".cargo/config");
        assert!(from_legacy_cfg.path.ends_with("/legacy-cfg"));

        std::fs::remove_file(ws.join(".cargo/config")).unwrap();
        let from_default = resolve_effective_target_dir_with(&ws, None, &[], None);
        assert_eq!(from_default.source, "default");
        assert!(from_default.path.ends_with("/target"));
        assert_eq!(
            from_default.summary_tag(),
            format!(" [target-dir: {} (from default)]", from_default.path)
        );
    }

    #[test]
    fn strip_target_dir_tag_strips_trailing_tag_only() {
        let s = "cargo clippy finished in 0.1s [target-dir: C:/ws/target (from default)]";
        assert_eq!(strip_target_dir_tag(s), "cargo clippy finished in 0.1s");
        assert_eq!(strip_target_dir_tag("plain summary"), "plain summary");
    }
}
