use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::types::{
    canonical_windows_key, lexical_normalize, starts_with_ascii_ci, strip_prefix_ascii_ci,
    WorkspaceUnit, WorkspaceUnitKind,
};

const ID_BEARING_KEYS: &[&str] = &[
    "id",
    "symbolId",
    "typeId",
    "targetId",
    "memberId",
    "handle",
    "containingHandle",
    "transactionId",
    "undoId",
];

#[derive(Debug, Clone)]
pub enum RouteDecision<'a> {
    Unit(&'a WorkspaceUnit),
    OutsideWorkspace(String),
    Ambiguous(String),
}

/// Splits `<alias>::<rest>` ONLY when `<alias>` matches a discovered unit alias (so Rust paths like
/// `crate::foo::Bar` or `Type::method` are never misread as unit aliases).
pub fn split_known_alias<'a, 'b>(
    units: &'a [WorkspaceUnit],
    text: &'b str,
) -> Option<(&'a WorkspaceUnit, &'b str)> {
    let idx = text.find("::")?;
    if idx == 0 {
        return None;
    }
    let prefix = &text[..idx];
    let unit = units
        .iter()
        .find(|u| u.alias.eq_ignore_ascii_case(prefix))?;
    Some((unit, &text[idx + 2..]))
}

/// Result of inspecting a `:start` or `:start-end` suffix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineSpecParse {
    None,
    Valid(usize, Option<usize>),
    Invalid(String),
}

/// Strips trailing `:line` or `:start-end` suffix from a path-like target without stripping Windows drive colons (`C:`).
/// Rejects malformed numeric ranges such as `:0-5` or `:50-10` with `LineSpecParse::Invalid`.
pub fn parse_target_line_spec(target: &str) -> (&str, LineSpecParse) {
    let trimmed = target.trim();
    if let Some(colon) = trimmed.rfind(':') {
        if colon > 1 {
            let suffix = &trimmed[colon + 1..];
            match parse_line_range_checked(suffix) {
                LineSpecParse::Valid(s, e) => return (&trimmed[..colon], LineSpecParse::Valid(s, e)),
                LineSpecParse::Invalid(msg) => return (&trimmed[..colon], LineSpecParse::Invalid(msg)),
                LineSpecParse::None => {}
            }
        }
    }
    (trimmed, LineSpecParse::None)
}

/// Convenience helper returning `(path_part, Option<(start, end)>)` (ignoring invalid ranges).
pub fn strip_line_spec(target: &str) -> (&str, Option<(usize, Option<usize>)>) {
    match parse_target_line_spec(target) {
        (p, LineSpecParse::Valid(s, e)) => (p, Some((s, e))),
        (p, _) => (p, None),
    }
}

/// Parses `"40-80"` or `"40"` strictly, distinguishing non-range text (`None`) from invalid numeric ranges (`Invalid`).
pub fn parse_line_range_checked(spec: &str) -> LineSpecParse {
    let s = spec.trim();
    if s.is_empty() {
        return LineSpecParse::None;
    }
    if let Some((a, b)) = s.split_once('-') {
        let a = a.trim();
        let b = b.trim();
        if !a.is_empty()
            && !b.is_empty()
            && a.chars().all(|c| c.is_ascii_digit())
            && b.chars().all(|c| c.is_ascii_digit())
        {
            let Ok(start) = a.parse::<usize>() else {
                return LineSpecParse::Invalid(format!("Invalid line range '{s}'."));
            };
            let Ok(end) = b.parse::<usize>() else {
                return LineSpecParse::Invalid(format!("Invalid line range '{s}'."));
            };
            if start == 0 || end == 0 {
                return LineSpecParse::Invalid(format!(
                    "Invalid line range '{s}': line numbers are 1-based (>= 1)."
                ));
            }
            if end < start {
                return LineSpecParse::Invalid(format!(
                    "Invalid line range '{s}': end line ({end}) must be >= start line ({start})."
                ));
            }
            return LineSpecParse::Valid(start, Some(end));
        }
        return LineSpecParse::None;
    }
    if s.chars().all(|c| c.is_ascii_digit()) {
        let Ok(line) = s.parse::<usize>() else {
            return LineSpecParse::Invalid(format!("Invalid line number '{s}'."));
        };
        if line == 0 {
            return LineSpecParse::Invalid(
                "Invalid line number '0': line numbers are 1-based (>= 1).".to_string(),
            );
        }
        return LineSpecParse::Valid(line, None);
    }
    LineSpecParse::None
}

/// Parses `"40-80"` or `"40"` into `Option<(start, end)>`.
pub fn parse_line_range(spec: &str) -> Option<(usize, Option<usize>)> {
    match parse_line_range_checked(spec) {
        LineSpecParse::Valid(s, e) => Some((s, e)),
        _ => None,
    }
}

/// Longest-prefix path match across discovered units (with `.csproj` tie-breaking for sibling `.sln`s).
pub fn longest_prefix_unit<'a>(
    units: &'a [WorkspaceUnit],
    anchor_root: &Path,
    path_str: &str,
) -> Option<&'a WorkspaceUnit> {
    let (clean_path, _) = strip_line_spec(path_str);
    if clean_path.is_empty() {
        return None;
    }

    let candidate = Path::new(clean_path);
    let abs = if candidate.is_absolute() {
        lexical_normalize(candidate)
    } else {
        lexical_normalize(&anchor_root.join(clean_path.replace('\\', "/")))
    };
    let abs_key = canonical_windows_key(&abs);

    if let Some(best) = pick_best_unit_for_key(units, &abs_key, |_| true) {
        return Some(best);
    }

    // UTF-8 safe `<alias>/<subpath>` prefix check.
    let slash_norm = clean_path.replace('\\', "/");
    for u in units {
        if slash_norm.eq_ignore_ascii_case(&u.alias) {
            return Some(u);
        }
        if let Some(rest) = strip_prefix_ascii_ci(&slash_norm, &u.alias) {
            if rest.starts_with('/') {
                return Some(u);
            }
        }
    }

    None
}

/// Picks the best unit owning `abs_key`: longest `root_dir`, breaking ties by `.csproj` membership,
/// then preferring matching language extension (`.rs` -> Rust, `.cs` -> .NET).
fn pick_best_unit_for_key<'a>(
    units: &'a [WorkspaceUnit],
    abs_key: &str,
    filter: impl Fn(&WorkspaceUnit) -> bool,
) -> Option<&'a WorkspaceUnit> {
    let mut best_len = 0usize;
    let mut tied: Vec<&'a WorkspaceUnit> = Vec::new();
    for u in units.iter().filter(|u| filter(u)) {
        let rk = canonical_windows_key(&u.root_dir);
        if abs_key == rk || abs_key.starts_with(&format!("{rk}\\")) {
            if rk.len() > best_len {
                best_len = rk.len();
                tied.clear();
                tied.push(u);
            } else if rk.len() == best_len {
                tied.push(u);
            }
        }
    }
    if tied.is_empty() {
        return None;
    }
    if tied.len() == 1 {
        return Some(tied[0]);
    }

    // Tie-break 1: extension affinity when Rust / .NET / Frontend share the exact same root_dir.
    if abs_key.ends_with(".rs") || abs_key.ends_with("\\cargo.toml") {
        if let Some(&rs) = tied.iter().find(|u| u.kind.is_rust()) {
            return Some(rs);
        }
    } else if is_frontend_path_key(abs_key) {
        if let Some(&fe) = tied.iter().find(|u| u.kind.is_frontend()) {
            return Some(fe);
        }
    } else if abs_key.ends_with(".cs") || abs_key.ends_with(".csproj") || abs_key.ends_with(".sln") || abs_key.ends_with(".slnx") {
        // Tie-break 2: among sibling `.sln` files in the same root dir, pick one that references the containing `.csproj`!
        let dotnet_matches: Vec<&WorkspaceUnit> = tied
            .iter()
            .copied()
            .filter(|u| u.kind.is_dotnet())
            .collect();
        if let Some(&owning) = dotnet_matches.iter().find(|u| {
            u.referenced_project_dirs
                .iter()
                .any(|pdir| abs_key == *pdir || abs_key.starts_with(&format!("{pdir}\\")))
        }) {
            return Some(owning);
        }
        if let Some(&first_dn) = dotnet_matches.first() {
            return Some(first_dn);
        }
    }

    Some(tied[0])
}

/// Parses a `rust-backend` symbol handle: `rs:<rel_path>:<line>:<col>:<name>`.
/// Returns `(rel_path, tail)` where `tail` is `:<line>:<col>:<name>`.
pub fn parse_rust_symbol_handle(target: &str) -> Option<(&str, &str)> {
    parse_prefixed_symbol_handle(target, "rs:")
}

/// Parses a `ts-backend` symbol handle: `ts:<rel_path>:<line>:<col>:<name>`.
pub fn parse_ts_symbol_handle(target: &str) -> Option<(&str, &str)> {
    parse_prefixed_symbol_handle(target, "ts:")
}

fn parse_prefixed_symbol_handle<'a>(target: &'a str, prefix: &str) -> Option<(&'a str, &'a str)> {
    let trimmed = target.trim();
    let rest = trimmed.strip_prefix(prefix)?;
    let last_colon = rest.rfind(':')?;
    let name = &rest[last_colon + 1..];
    if name.is_empty() {
        return None;
    }
    let before_name = &rest[..last_colon];
    let col_colon = before_name.rfind(':')?;
    let _col: u32 = before_name[col_colon + 1..].parse().ok()?;
    let before_col = &before_name[..col_colon];
    let line_colon = before_col.rfind(':')?;
    let _line: usize = before_col[line_colon + 1..].parse().ok()?;
    let rel_path = &before_col[..line_colon];
    if rel_path.is_empty() {
        return None;
    }
    let tail = &rest[line_colon..];
    Some((rel_path, tail))
}

fn is_frontend_path_key(abs_key: &str) -> bool {
    abs_key.ends_with(".ts")
        || abs_key.ends_with(".tsx")
        || abs_key.ends_with(".mts")
        || abs_key.ends_with(".cts")
        || abs_key.ends_with(".js")
        || abs_key.ends_with(".jsx")
        || abs_key.ends_with(".mjs")
        || abs_key.ends_with(".cjs")
        || abs_key.ends_with(".html")
        || abs_key.ends_with(".scss")
        || abs_key.ends_with(".css")
        || abs_key.ends_with(".less")
        || abs_key.ends_with("\\package.json")
        || abs_key.ends_with("\\angular.json")
        || abs_key.ends_with("\\nx.json")
        || (abs_key.contains("\\tsconfig") && abs_key.ends_with(".json"))
}

/// True when `target` is a C# Roslyn handle (`sym:<hex>`) or DocId (`T:...`, `M:...`, `P:...`, `F:...`, `E:...`, `N:...`).
pub fn is_dotnet_symbol_handle(target: &str) -> bool {
    let t = target.trim();
    if t.starts_with("sym:") {
        return true;
    }
    let bytes = t.as_bytes();
    bytes.len() > 2
        && matches!(bytes[0], b'T' | b'M' | b'P' | b'F' | b'E' | b'N')
        && bytes[1] == b':'
        && bytes[2] != b'\\'
        && bytes[2] != b'/'
}

/// Splits `<file_path>::<symbol>` (after any `<alias>::` has already been stripped).
/// Returns `None` for non-file qualified symbols such as `Type::method` or `crate::foo::Bar`.
pub fn split_file_symbol(target: &str) -> Option<(&str, &str)> {
    let trimmed = target.trim();
    if parse_rust_symbol_handle(trimmed).is_some()
        || parse_ts_symbol_handle(trimmed).is_some()
        || is_dotnet_symbol_handle(trimmed)
    {
        return None;
    }
    let (lhs, rhs) = trimmed.split_once("::")?;
    if lhs.is_empty() || rhs.is_empty() {
        return None;
    }
    if looks_like_file_path(lhs) {
        Some((lhs, rhs))
    } else {
        None
    }
}

/// True when `target` is a symbol handle (`rs:...`, `ts:...`, `sym:...`, DocId) or `<file>::<symbol>` rather than a plain file path.
pub fn is_symbol_target(target: &str) -> bool {
    let t = target.trim();
    parse_rust_symbol_handle(t).is_some()
        || parse_ts_symbol_handle(t).is_some()
        || is_dotnet_symbol_handle(t)
        || split_file_symbol(t).is_some()
}

/// Extracts the underlying file path from plain paths, `path:line`, `path::symbol`, `rs:...`, or `ts:...`.
/// Used by `HubRegistry` to detect cross-worktree and cross-repo targets BEFORE routing.
pub fn extract_path_hint<'a>(units: &[WorkspaceUnit], raw_target: &'a str) -> Option<&'a str> {
    let trimmed = raw_target.trim();
    if trimmed.is_empty() {
        return None;
    }
    let unaliased = match split_known_alias(units, trimmed) {
        Some((_, rest)) => rest,
        None => trimmed,
    };
    if let Some((rel, _)) = parse_rust_symbol_handle(unaliased) {
        return Some(rel);
    }
    if let Some((rel, _)) = parse_ts_symbol_handle(unaliased) {
        return Some(rel);
    }
    if is_dotnet_symbol_handle(unaliased) {
        return None;
    }
    if let Some((file_part, _)) = split_file_symbol(unaliased) {
        return Some(file_part);
    }
    let (path_part, _) = strip_line_spec(unaliased);
    if looks_like_file_path(path_part) {
        Some(path_part)
    } else {
        None
    }
}

/// Resolves the absolute filesystem path for a target string (stripping `<alias>::` and `:line` specs).
/// Returns `None` for symbol handles (`rs:...`, `sym:...`, `T:...`) and `<file>::<symbol>` targets.
pub fn resolve_target_path(
    units: &[WorkspaceUnit],
    anchor_root: &Path,
    raw_target: &str,
) -> Option<PathBuf> {
    let (unaliased, explicit_unit) = match split_known_alias(units, raw_target.trim()) {
        Some((u, rest)) => (rest, Some(u)),
        None => (raw_target.trim(), None),
    };
    if is_symbol_target(unaliased) {
        return None;
    }
    let (path_part, _) = strip_line_spec(unaliased);
    if path_part.is_empty() {
        return None;
    }
    let normalized_slashes = path_part.replace('\\', "/");
    let p = Path::new(&normalized_slashes);

    if p.is_absolute() {
        return Some(lexical_normalize(p));
    }

    if let Some(u) = explicit_unit {
        let candidate = lexical_normalize(&u.root_dir.join(p));
        if candidate.exists() {
            return Some(candidate);
        }
    }

    // Check relative to anchor_root first.
    let under_anchor = lexical_normalize(&anchor_root.join(p));
    if under_anchor.exists() {
        return Some(under_anchor);
    }

    // UTF-8 safe `<alias>/<rest>` check (never slices mid-codepoint!).
    for u in units {
        if let Some(after_alias) = strip_prefix_ascii_ci(&normalized_slashes, &u.alias) {
            if let Some(rest) = after_alias.strip_prefix('/') {
                if !rest.is_empty() {
                    let candidate = lexical_normalize(&u.root_dir.join(rest));
                    if candidate.exists() {
                        return Some(candidate);
                    }
                }
            }
        }
    }

    // Check relative to any unit root.
    for u in units {
        let candidate = lexical_normalize(&u.root_dir.join(p));
        if candidate.exists() {
            return Some(candidate);
        }
    }

    // Even if it doesn't exist yet (e.g. missing foo.rs -> foo/ hint), return the candidate
    // if it looks like a file path.
    if looks_like_file_path(path_part) {
        if let Some(u) = explicit_unit {
            return Some(lexical_normalize(&u.root_dir.join(p)));
        }
        return Some(under_anchor);
    }

    None
}

/// Heuristic: does this target look like a plain file path rather than a symbol handle or symbol name?
pub fn looks_like_file_path(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty()
        || trimmed.contains("::")
        || parse_rust_symbol_handle(trimmed).is_some()
        || is_dotnet_symbol_handle(trimmed)
    {
        return false;
    }
    let (clean, _) = strip_line_spec(trimmed);
    if clean.is_empty() {
        return false;
    }
    if clean.contains('/') || clean.contains('\\') {
        return true;
    }
    let lower = clean.to_ascii_lowercase();
    for ext in [
        ".rs", ".cs", ".toml", ".csproj", ".sln", ".slnx", ".json", ".ts", ".tsx", ".js", ".jsx",
        ".md", ".yaml", ".yml", ".xml", ".xaml", ".ps1", ".txt", ".html", ".css", ".sql",
    ] {
        if lower.ends_with(ext) {
            return true;
        }
    }
    false
}

/// True when the target is a bare symbol name (not a path, not `<alias>::`, not a typed handle, not `<file>::<symbol>`).
pub fn looks_like_bare_symbol(units: &[WorkspaceUnit], target: &str) -> bool {
    let t = target.trim();
    if t.is_empty() {
        return false;
    }
    if split_known_alias(units, t).is_some() || is_symbol_target(t) {
        return false;
    }
    !looks_like_file_path(t) && !t.contains(' ')
}

/// Routes a tool request to a single workspace unit when possible.
/// Enforces Zero Silent Misrouting: an explicit path outside all unit roots NEVER falls through to `units[0]`.
pub fn route_unit<'a>(
    units: &'a [WorkspaceUnit],
    anchor_root: &Path,
    target: Option<&str>,
    active_alias: Option<&str>,
) -> RouteDecision<'a> {
    if units.is_empty() {
        return RouteDecision::Ambiguous(
            "No workspace units discovered. Pass --dir or --sln pointing to a Cargo.toml or .sln.".to_string(),
        );
    }

    if let Some(raw) = target.map(str::trim).filter(|s| !s.is_empty()) {
        // 1. Explicit `<alias>::<rest>`.
        if let Some((u, _)) = split_known_alias(units, raw) {
            return RouteDecision::Unit(u);
        }

        // 2. Exact unit alias.
        if let Some(u) = units.iter().find(|u| u.alias.eq_ignore_ascii_case(raw)) {
            return RouteDecision::Unit(u);
        }

        // 3a. Rust symbol handle: `rs:<rel_path>:<line>:<col>:<name>` -> route to owning Rust unit.
        if let Some((rel_path, _)) = parse_rust_symbol_handle(raw) {
            if let Some(u) = route_by_file_path(units, anchor_root, rel_path, UnitKindFilter::Rust) {
                return RouteDecision::Unit(u);
            }
            let rust_units: Vec<&WorkspaceUnit> =
                units.iter().filter(|u| u.kind.is_rust()).collect();
            if rust_units.len() == 1 && !Path::new(rel_path).is_absolute() {
                return RouteDecision::Unit(rust_units[0]);
            }
            return RouteDecision::OutsideWorkspace(format!(
                "Rust handle '{raw}' does not match any Rust unit in '{}'.",
                anchor_root.display()
            ));
        }

        // 3a-ts. TypeScript/Angular symbol handle or transaction ID -> route to owning Frontend unit.
        if raw.starts_with("ts-tx:") || raw.starts_with("ts-undo:") {
            let fe_units: Vec<&WorkspaceUnit> =
                units.iter().filter(|u| u.kind.is_frontend()).collect();
            if fe_units.len() == 1 {
                return RouteDecision::Unit(fe_units[0]);
            }
        }
        if let Some((rel_path, _)) = parse_ts_symbol_handle(raw) {
            if let Some(u) =
                route_by_file_path(units, anchor_root, rel_path, UnitKindFilter::Frontend)
            {
                return RouteDecision::Unit(u);
            }
            let fe_units: Vec<&WorkspaceUnit> =
                units.iter().filter(|u| u.kind.is_frontend()).collect();
            if fe_units.len() == 1 && !Path::new(rel_path).is_absolute() {
                return RouteDecision::Unit(fe_units[0]);
            }
            return RouteDecision::OutsideWorkspace(format!(
                "TypeScript handle '{raw}' does not match any Frontend unit in '{}'.",
                anchor_root.display()
            ));
        }

        // 3b. C# symbol handle (`sym:...`, `T:...`, `M:...`) -> route to unique .NET unit (preferring .sln over standalone .csproj).
        if is_dotnet_symbol_handle(raw) {
            let dotnet_units: Vec<&WorkspaceUnit> =
                units.iter().filter(|u| u.kind.is_dotnet()).collect();
            if dotnet_units.len() == 1 {
                return RouteDecision::Unit(dotnet_units[0]);
            }
            let sln_units: Vec<&WorkspaceUnit> = dotnet_units
                .iter()
                .copied()
                .filter(|u| u.kind == WorkspaceUnitKind::Solution)
                .collect();
            if sln_units.len() == 1 {
                return RouteDecision::Unit(sln_units[0]);
            }
        }

        // 3c. File-qualified symbol: `<file_path>::<symbol>` -> route using the file path prefix.
        if let Some((file_part, _)) = split_file_symbol(raw) {
            if let Some(u) = route_by_file_path(units, anchor_root, file_part, UnitKindFilter::Any) {
                return RouteDecision::Unit(u);
            }
            return RouteDecision::OutsideWorkspace(format!(
                "File target '{file_part}' does not belong to any unit under '{}'.",
                anchor_root.display()
            ));
        }

        // 3d. Plain file path (with optional `:line` or `:start-end`).
        let (path_part, _) = strip_line_spec(raw);
        if looks_like_file_path(path_part) {
            if let Some(u) = route_by_file_path(units, anchor_root, path_part, UnitKindFilter::Any) {
                return RouteDecision::Unit(u);
            }
            // Zero Silent Misrouting Invariant: NEVER fall through to `units[0]` for an unmatched file path!
            return RouteDecision::OutsideWorkspace(format!(
                "Path '{path_part}' is outside all discovered units under '{}'.",
                anchor_root.display()
            ));
        }
    }

    // 4. Single unit shortcut (or unique primary Solution/RustWorkspace when target is unspecified).
    if units.len() == 1 {
        return RouteDecision::Unit(&units[0]);
    }
    let semantic_units: Vec<&WorkspaceUnit> =
        units.iter().filter(|u| u.kind.is_semantic()).collect();
    if semantic_units.len() == 1 {
        return RouteDecision::Unit(semantic_units[0]);
    }
    let has_primary = semantic_units
        .iter()
        .any(|u| matches!(u.kind, WorkspaceUnitKind::Solution | WorkspaceUnitKind::RustWorkspace));
    if has_primary {
        let primary_units: Vec<&WorkspaceUnit> = semantic_units
            .iter()
            .copied()
            .filter(|u| {
                if target.is_none() {
                    matches!(u.kind, WorkspaceUnitKind::Solution | WorkspaceUnitKind::RustWorkspace)
                } else {
                    u.kind != WorkspaceUnitKind::Project
                }
            })
            .collect();
        if primary_units.len() == 1 {
            return RouteDecision::Unit(primary_units[0]);
        }
    }

    // 5. Active selected alias.
    if let Some(active) = active_alias {
        if let Some(u) = units.iter().find(|u| u.alias.eq_ignore_ascii_case(active)) {
            return RouteDecision::Unit(u);
        }
    }

    let aliases: Vec<&str> = units.iter().map(|u| u.alias.as_str()).collect();
    RouteDecision::Ambiguous(format!(
        "Target spans multiple workspace units ({}). Pass a file path, prefix with '<alias>::', or call workspace(action=\"select\").",
        aliases.join(", ")
    ))
}

#[derive(Debug, Clone, Copy)]
enum UnitKindFilter {
    Any,
    Rust,
    Frontend,
}

fn route_by_file_path<'a>(
    units: &'a [WorkspaceUnit],
    anchor_root: &Path,
    path_part: &str,
    kind_filter: UnitKindFilter,
) -> Option<&'a WorkspaceUnit> {
    let matches_filter = |u: &WorkspaceUnit| match kind_filter {
        UnitKindFilter::Rust => u.kind.is_rust(),
        UnitKindFilter::Frontend => u.kind.is_frontend(),
        UnitKindFilter::Any => true,
    };

    let is_abs = Path::new(&path_part.replace('\\', "/")).is_absolute();

    if let Some(resolved) = resolve_target_path(units, anchor_root, path_part) {
        let key = canonical_windows_key(&resolved);
        if let Some(u) = pick_best_unit_for_key(units, &key, matches_filter) {
            if !resolved.exists() && !is_abs {
                if let Some(by_ext) = unique_unit_by_extension(units, path_part) {
                    if matches_filter(by_ext) {
                        return Some(by_ext);
                    }
                }
            }
            return Some(u);
        }
        // Absolute path that did NOT match any unit root must NEVER fall back by extension!
        if is_abs {
            return None;
        }
    }
    if let Some(u) = longest_prefix_unit(units, anchor_root, path_part) {
        if matches_filter(u) {
            return Some(u);
        }
    }
    if !is_abs {
        if let Some(by_ext) = unique_unit_by_extension(units, path_part) {
            if matches_filter(by_ext) {
                return Some(by_ext);
            }
        }
    }
    None
}

fn unique_unit_by_extension<'a>(
    units: &'a [WorkspaceUnit],
    path_part: &str,
) -> Option<&'a WorkspaceUnit> {
    let lower = path_part.to_ascii_lowercase();
    if lower.ends_with(".rs") || lower.ends_with("cargo.toml") {
        let rust_units: Vec<_> = units.iter().filter(|u| u.kind.is_rust()).collect();
        if rust_units.len() == 1 {
            return Some(rust_units[0]);
        }
    } else if lower.ends_with(".cs")
        || lower.ends_with(".csproj")
        || lower.ends_with(".sln")
        || lower.ends_with(".slnx")
    {
        let dotnet_units: Vec<_> = units.iter().filter(|u| u.kind.is_dotnet()).collect();
        if dotnet_units.len() == 1 {
            return Some(dotnet_units[0]);
        }
    } else if lower.ends_with(".ts")
        || lower.ends_with(".tsx")
        || lower.ends_with(".mts")
        || lower.ends_with(".cts")
        || lower.ends_with(".html")
        || lower.ends_with(".scss")
        || lower.ends_with(".css")
    {
        let fe_units: Vec<_> = units.iter().filter(|u| u.kind.is_frontend()).collect();
        if fe_units.len() == 1 {
            return Some(fe_units[0]);
        }
    }
    None
}

/// Single-pass in-place JSON alias prefixing for multi-unit responses (UTF-8 safe!).
pub fn prefix_value_ids_in_place(value: &mut Value, alias: &str) {
    let prefix = format!("{alias}::");
    prefix_recursive(value, alias, &prefix);
}

fn prefix_recursive(value: &mut Value, alias: &str, prefix: &str) {
    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if ID_BEARING_KEYS.iter().any(|key| key.eq_ignore_ascii_case(k)) {
                    if let Value::String(s) = v {
                        let already_prefixed = starts_with_ascii_ci(s, prefix);
                        if !s.is_empty() && !already_prefixed {
                            *s = format!("{alias}::{s}");
                        }
                        continue;
                    }
                }
                prefix_recursive(v, alias, prefix);
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                prefix_recursive(item, alias, prefix);
            }
        }
        _ => {}
    }
}

/// Strips `<alias>::` from id-bearing string fields in request params in-place (UTF-8 safe!).
pub fn strip_alias_in_params(params: &mut Value, alias: &str) {
    let prefix = format!("{alias}::");
    if let Value::Object(map) = params {
        let mut remove_keys: Vec<String> = Vec::new();
        for (k, v) in map.iter_mut() {
            let is_id_key = k.eq_ignore_ascii_case("target")
                || k.eq_ignore_ascii_case("scope")
                || ID_BEARING_KEYS.iter().any(|key| key.eq_ignore_ascii_case(k));
            if !is_id_key {
                continue;
            }
            if let Value::String(s) = v {
                if let Some(rest) = strip_prefix_ascii_ci(s, &prefix) {
                    if rest.trim().is_empty() {
                        if k.eq_ignore_ascii_case("target") {
                            remove_keys.push(k.clone());
                        } else {
                            *v = Value::Null;
                        }
                    } else {
                        *s = rest.to_string();
                    }
                } else if k.eq_ignore_ascii_case("scope") && s.eq_ignore_ascii_case(alias) {
                    *v = Value::Null;
                }
            }
        }
        for k in remove_keys {
            map.remove(&k);
        }
    }
}
