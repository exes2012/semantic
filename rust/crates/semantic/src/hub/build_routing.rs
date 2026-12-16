//! Multi-unit `build` routing heuristics, including Rust crate/argument detection
//! and `git status` changed-files auto-selection for multi-project containers.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;

use crate::routing::{route_unit, split_known_alias, RouteDecision};
use crate::types::WorkspaceUnit;

use super::WorkspaceContext;

/// Result of inferring the owning unit for a `build` request.
pub(super) struct InferredBuildUnit<'a> {
    pub unit: &'a WorkspaceUnit,
    /// Populated when the unit was auto-selected from uncommitted `git status` files.
    pub auto_selected_reason: Option<String>,
}

impl WorkspaceContext {
    /// Infers the intended workspace unit for `build` across multi-unit repos using:
    /// 1. Explicit `<alias>` / `<alias>::...` or target file extension (`.csproj`/`.sln`/`.toml`)
    /// 2. Rust `packages`/`crates` argument matching against discovered workspace crates
    /// 3. Ecosystem-specific build arguments (`packages`, `features`, `targetDir`, `noRun`, `lib`, `release`, `tests`, `jobs`, etc.)
    /// 4. Ecosystem-specific action names (`clippy`/`check` -> Rust, `restore`/`rebuild` -> .NET, `typecheck`/`ngc`/`lint` -> Frontend)
    /// 5. Bare target matching a Rust crate name or .NET project name
    /// 6. Uncommitted `git status` changed-files auto-selection (when no explicit unit/target/active alias)
    /// 7. Fallback for generic `build_test`/`test`/`build` in mixed repos
    pub(super) async fn infer_build_unit(
        &self,
        action: Option<&str>,
        target: Option<&str>,
        params: &Value,
    ) -> Option<InferredBuildUnit<'_>> {
        let rust_units: Vec<&WorkspaceUnit> =
            self.units.iter().filter(|u| u.kind.is_rust()).collect();
        let dotnet_units: Vec<&WorkspaceUnit> =
            self.units.iter().filter(|u| u.kind.is_dotnet()).collect();
        let fe_units: Vec<&WorkspaceUnit> =
            self.units.iter().filter(|u| u.kind.is_frontend()).collect();

        // 1. Explicit alias prefix or target path.
        if let Some(t) = target {
            if let Some((u, _)) = split_known_alias(&self.units, t) {
                return Some(InferredBuildUnit {
                    unit: u,
                    auto_selected_reason: None,
                });
            }
            if let Some(u) = self.units.iter().find(|u| u.alias.eq_ignore_ascii_case(t)) {
                return Some(InferredBuildUnit {
                    unit: u,
                    auto_selected_reason: None,
                });
            }
            let lower = t.to_ascii_lowercase();
            if lower.ends_with(".sln") || lower.ends_with(".slnx") || lower.ends_with(".csproj") {
                if let RouteDecision::Unit(u) =
                    route_unit(&self.units, &self.anchor.root, Some(t), None)
                {
                    return Some(InferredBuildUnit {
                        unit: u,
                        auto_selected_reason: None,
                    });
                }
                if dotnet_units.len() == 1 {
                    return Some(InferredBuildUnit {
                        unit: dotnet_units[0],
                        auto_selected_reason: None,
                    });
                }
            }
            if lower.ends_with("cargo.toml") || lower.ends_with(".rs") {
                if let RouteDecision::Unit(u) =
                    route_unit(&self.units, &self.anchor.root, Some(t), None)
                {
                    return Some(InferredBuildUnit {
                        unit: u,
                        auto_selected_reason: None,
                    });
                }
                if rust_units.len() == 1 {
                    return Some(InferredBuildUnit {
                        unit: rust_units[0],
                        auto_selected_reason: None,
                    });
                }
            }
        }

        // 2. Rust `packages`/`crates` argument matching across all Rust units.
        let rust_packages = rust_backend::parse_str_list(params, &["packages", "crates"]);
        if !rust_packages.is_empty() && !rust_units.is_empty() {
            let mut matched_rust: Vec<&WorkspaceUnit> = Vec::new();
            for &ru in &rust_units {
                let crates = rust_backend::cargo::discover_crates_fallback(&ru.root_dir);
                if rust_packages
                    .iter()
                    .any(|p| crates.iter().any(|c| c.name.eq_ignore_ascii_case(p)))
                {
                    matched_rust.push(ru);
                }
            }
            if matched_rust.len() == 1 {
                return Some(InferredBuildUnit {
                    unit: matched_rust[0],
                    auto_selected_reason: None,
                });
            }
            if rust_units.len() == 1 {
                return Some(InferredBuildUnit {
                    unit: rust_units[0],
                    auto_selected_reason: None,
                });
            }
        }

        // 3. Ecosystem-specific build arguments (checked before generic `build_test` so
        //    `build(action="build_test", arguments={packages:[...]})` routes to Rust in mixed repos).
        let has_arg = |k: &str| {
            params.get(k).is_some()
                || params.get("arguments").and_then(|a| a.get(k)).is_some()
        };
        let has_rust_arg = [
            "packages",
            "crates",
            "features",
            "allFeatures",
            "noDefaultFeatures",
            "targetDir",
            "target_dir",
            "noRun",
            "release",
            "tests",
            "workspaceMembers",
            "allMembers",
            "jobs",
            "lib",
            "testTarget",
            "integrationTest",
            "bin",
            "binTarget",
            "doc",
            "filters",
            "testArgs",
            "extraArgs",
            "targetTriple",
            "triple",
            "exclude",
            "excludes",
            "noFailFast",
            "allTargets",
            "denyWarnings",
            "lintProfile",
            "strict",
        ]
        .iter()
        .any(|k| has_arg(k));
        if has_rust_arg && rust_units.len() == 1 {
            return Some(InferredBuildUnit {
                unit: rust_units[0],
                auto_selected_reason: None,
            });
        }

        let has_dotnet_arg = ["noRestore", "noBuild"].iter().any(|k| has_arg(k));
        if has_dotnet_arg && dotnet_units.len() == 1 {
            return Some(InferredBuildUnit {
                unit: dotnet_units[0],
                auto_selected_reason: None,
            });
        }

        if has_arg("tsconfig") && fe_units.len() == 1 {
            return Some(InferredBuildUnit {
                unit: fe_units[0],
                auto_selected_reason: None,
            });
        }

        // 4. Ecosystem-specific action names.
        if matches!(
            action,
            Some("check" | "clippy" | "clippy_test" | "clippy+test" | "check_test" | "fmt" | "fmt_check")
        ) && rust_units.len() == 1
        {
            return Some(InferredBuildUnit {
                unit: rust_units[0],
                auto_selected_reason: None,
            });
        }
        if matches!(action, Some("restore" | "rebuild")) && dotnet_units.len() == 1 {
            return Some(InferredBuildUnit {
                unit: dotnet_units[0],
                auto_selected_reason: None,
            });
        }
        if matches!(action, Some("typecheck" | "ngc" | "tsc" | "lint")) && fe_units.len() == 1 {
            return Some(InferredBuildUnit {
                unit: fe_units[0],
                auto_selected_reason: None,
            });
        }

        // 5. Bare target matching a Rust crate name or .NET project name.
        if let Some(t) = target {
            if !t.contains('/') && !t.contains('\\') {
                for &ru in &rust_units {
                    let crates = rust_backend::cargo::discover_crates_fallback(&ru.root_dir);
                    if crates.iter().any(|c| c.name.eq_ignore_ascii_case(t)) {
                        return Some(InferredBuildUnit {
                            unit: ru,
                            auto_selected_reason: None,
                        });
                    }
                }
                for &du in &dotnet_units {
                    if du
                        .entry_point
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(|s| s.eq_ignore_ascii_case(t))
                        || du.referenced_project_dirs.iter().any(|dir| {
                            Path::new(dir)
                                .file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.eq_ignore_ascii_case(t))
                        })
                    {
                        return Some(InferredBuildUnit {
                            unit: du,
                            auto_selected_reason: None,
                        });
                    }
                }
            }
        }

        // 6. Auto-select unit from `git status` changed files when no explicit unit/active alias is set.
        if self.active_alias().is_none() && self.units.len() > 1 {
            if let Some(inferred) =
                infer_build_unit_from_git_status(&self.anchor.root, &self.units, action).await
            {
                return Some(inferred);
            }
        }

        // 7. Fallback for `build_test` / `test` / `build` in mixed repos.
        if matches!(action, Some("build_test" | "build+test")) {
            if dotnet_units.len() == 1 {
                return Some(InferredBuildUnit {
                    unit: dotnet_units[0],
                    auto_selected_reason: None,
                });
            }
            if rust_units.len() == 1 {
                return Some(InferredBuildUnit {
                    unit: rust_units[0],
                    auto_selected_reason: None,
                });
            }
        }

        if matches!(action, Some("test" | "build")) {
            let looks_frontend_target = target.is_some_and(|t| {
                let lower = t.to_ascii_lowercase();
                lower.ends_with(".ts")
                    || lower.ends_with(".tsx")
                    || lower.ends_with(".html")
                    || lower.ends_with(".json")
                    || lower.contains("package.json")
                    || lower.contains("angular.json")
                    || lower.contains("tsconfig")
            });
            if !looks_frontend_target {
                if rust_units.len() == 1 && dotnet_units.is_empty() {
                    return Some(InferredBuildUnit {
                        unit: rust_units[0],
                        auto_selected_reason: None,
                    });
                }
                if dotnet_units.len() == 1 && rust_units.is_empty() {
                    return Some(InferredBuildUnit {
                        unit: dotnet_units[0],
                        auto_selected_reason: None,
                    });
                }
            }
        }

        None
    }

    pub(super) fn unit_has_named_subtarget(unit: &WorkspaceUnit, name: &str) -> bool {
        if unit.kind.is_rust() {
            return rust_backend::cargo::discover_crates_fallback(&unit.root_dir)
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(name));
        }
        if unit.kind.is_dotnet() {
            return unit.referenced_project_dirs.iter().any(|dir| {
                Path::new(dir)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
            });
        }
        false
    }
}

/// Inspects `git status --porcelain -uall` under `anchor_root` (bounded <= 2 s).
/// If all changed source/manifest files belong to a single compatible semantic unit, returns it.
pub(super) async fn infer_build_unit_from_git_status<'a>(
    anchor_root: &Path,
    units: &'a [WorkspaceUnit],
    action: Option<&str>,
) -> Option<InferredBuildUnit<'a>> {
    let mut cmd = Command::new("git");
    cmd.current_dir(anchor_root)
        .args(["status", "--porcelain", "-uall"]);

    let output = match rust_backend::process_exec::run_bounded_command(
        cmd,
        Duration::from_secs(2),
        Duration::from_millis(150),
    )
    .await
    {
        Ok(out) if !out.timed_out && out.exit_code == 0 => out,
        Ok(out) => {
            if out.timed_out {
                eprintln!("[semantic] git status (build routing) timed out after 2s");
            }
            return None;
        }
        Err(e) => {
            eprintln!("[semantic] git status (build routing) failed: {e}");
            return None;
        }
    };

    let paths = parse_git_porcelain_paths(&output.stdout);
    select_unique_unit_from_paths(anchor_root, units, &paths, action)
}

fn parse_git_porcelain_paths(stdout: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        if line.len() < 4 {
            continue;
        }
        let raw = line[3..].trim();
        let path_part = raw.rsplit(" -> ").next().unwrap_or(raw).trim_matches('"');
        if !path_part.is_empty() {
            out.push(path_part.replace('\\', "/"));
        }
    }
    out
}

fn is_build_relevant_file(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    lower.ends_with(".rs")
        || lower.ends_with("cargo.toml")
        || lower.ends_with(".cs")
        || lower.ends_with(".csproj")
        || lower.ends_with(".sln")
        || lower.ends_with(".slnx")
        || lower.ends_with(".props")
        || lower.ends_with(".targets")
        || lower.ends_with(".ts")
        || lower.ends_with(".tsx")
        || lower.ends_with(".mts")
        || lower.ends_with(".cts")
        || lower.ends_with(".html")
        || lower.ends_with("package.json")
        || lower.ends_with("tsconfig.json")
}

fn unit_supports_action(unit: &WorkspaceUnit, action: Option<&str>) -> bool {
    match action {
        Some("check" | "clippy" | "clippy_test" | "clippy+test" | "fmt" | "fmt_check") => {
            unit.kind.is_rust()
        }
        Some("restore" | "rebuild") => unit.kind.is_dotnet(),
        Some("typecheck" | "ngc" | "tsc" | "lint") => unit.kind.is_frontend(),
        _ => unit.kind.is_semantic(),
    }
}

pub(super) fn select_unique_unit_from_paths<'a>(
    anchor_root: &Path,
    units: &'a [WorkspaceUnit],
    changed_paths: &[String],
    action: Option<&str>,
) -> Option<InferredBuildUnit<'a>> {
    let mut counts: HashMap<String, (&'a WorkspaceUnit, usize)> = HashMap::new();
    for rel in changed_paths {
        if !is_build_relevant_file(rel) {
            continue;
        }
        if let RouteDecision::Unit(u) = route_unit(units, anchor_root, Some(rel), None) {
            if !unit_supports_action(u, action) {
                continue;
            }
            let key = u.alias.to_ascii_lowercase();
            counts
                .entry(key)
                .and_modify(|e| e.1 += 1)
                .or_insert((u, 1));
        }
    }
    if counts.len() == 1 {
        let (_, (unit, file_count)) = counts.into_iter().next()?;
        return Some(InferredBuildUnit {
            unit,
            auto_selected_reason: Some(format!(
                "auto-selected unit '{}' from {} changed file(s)",
                unit.alias, file_count
            )),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::WorkspaceUnitKind;
    use std::path::PathBuf;

    fn mk_unit(alias: &str, kind: WorkspaceUnitKind, root: PathBuf, entry: PathBuf) -> WorkspaceUnit {
        WorkspaceUnit {
            alias: alias.to_string(),
            kind,
            root_dir: root,
            entry_point: entry,
            referenced_project_dirs: Vec::new(),
            configuration: None,
        }
    }

    #[test]
    fn select_unique_unit_from_changed_paths_picks_single_dirty_unit_and_rejects_mixed() {
        let anchor = PathBuf::from("C:/repo");
        let units = vec![
            mk_unit(
                "backend-cs",
                WorkspaceUnitKind::Solution,
                anchor.join("backend"),
                anchor.join("backend/App.sln"),
            ),
            mk_unit(
                "engine-rs",
                WorkspaceUnitKind::RustWorkspace,
                anchor.join("engine"),
                anchor.join("engine/Cargo.toml"),
            ),
        ];

        let only_rust = vec![
            "engine/src/lib.rs".to_string(),
            "README.md".to_string(),
        ];
        let picked = select_unique_unit_from_paths(&anchor, &units, &only_rust, Some("test"))
            .expect("should auto-select single dirty unit");
        assert_eq!(picked.unit.alias, "engine-rs");
        assert!(picked
            .auto_selected_reason
            .as_deref()
            .unwrap()
            .contains("engine-rs"));

        let both_dirty = vec![
            "engine/src/lib.rs".to_string(),
            "backend/Program.cs".to_string(),
        ];
        assert!(
            select_unique_unit_from_paths(&anchor, &units, &both_dirty, Some("test")).is_none(),
            "ambiguous changes across 2 units must NOT guess"
        );
    }

    #[tokio::test]
    async fn infer_build_unit_handles_comma_and_whitespace_package_lists() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("unit_a/src")).unwrap();
        std::fs::create_dir_all(root.join("unit_b/src")).unwrap();
        std::fs::write(
            root.join("unit_a/Cargo.toml"),
            "[package]\nname = \"alpha_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(root.join("unit_a/src/lib.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(
            root.join("unit_b/Cargo.toml"),
            "[package]\nname = \"beta_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(root.join("unit_b/src/lib.rs"), "pub fn b() {}\n").unwrap();

        let hub = crate::hub::Hub::discover(Some(root), None).expect("workspace");
        let ctx = hub.primary_context();

        let comma_dup = serde_json::json!({
            "action": "test",
            "arguments": { "crates": "beta_pkg, beta_pkg ," }
        });
        let inferred = ctx
            .infer_build_unit(Some("test"), None, &comma_dup)
            .await
            .expect("should match beta_pkg");
        assert!(inferred.unit.root_dir.ends_with("unit_b"));

        let top_wins = serde_json::json!({
            "action": "test",
            "packages": "alpha_pkg",
            "arguments": { "packages": "beta_pkg", "crates": "beta_pkg" }
        });
        let inferred_top = ctx
            .infer_build_unit(Some("test"), None, &top_wins)
            .await
            .expect("top-level packages should route to alpha_pkg");
        assert!(inferred_top.unit.root_dir.ends_with("unit_a"));
        hub.shutdown().await;
    }
}
