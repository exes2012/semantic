use std::path::{Component, Path, PathBuf};
use url::Url;

const IGNORED_SEGMENTS: &[&str] = &[
    ".git",
    ".worktrees",
    "target",
    "bin",
    "obj",
    "node_modules",
    ".vs",
    ".semantic",
];

/// Actionable hint when a requested Rust source file does not exist,
/// but a corresponding module directory (`foo/mod.rs` or `foo/*.rs`) exists.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MissingFileHint {
    pub requested: String,
    pub directory: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mod_file: Option<String>,
    pub submodules: Vec<String>,
}

/// Strips Windows verbatim prefixes (`\\?\` and `\\?\UNC\`) produced by `std::fs::canonicalize`.
pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(stripped);
    }
    path.to_path_buf()
}

/// Lexically resolves `.` and `..` without requiring the path to exist on disk.
pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Normalizes an existing or non-existing path consistently against the filesystem
/// (resolving existing ancestors via `canonicalize` and stripping Windows `\\?\`).
pub fn normalize_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let lex = lexical_normalize(&abs);

    if let Ok(canon) = std::fs::canonicalize(&lex) {
        return strip_verbatim_prefix(&canon);
    }

    // Walk up to the deepest existing ancestor so symlinks / drive casing match workspace_root.
    let mut suffix = Vec::new();
    let mut cur = lex.as_path();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            suffix.push(name.to_os_string());
        }
        if parent.exists() {
            if let Ok(canon_parent) = std::fs::canonicalize(parent) {
                let mut rebuilt = strip_verbatim_prefix(&canon_parent);
                for part in suffix.into_iter().rev() {
                    rebuilt.push(part);
                }
                return rebuilt;
            }
            break;
        }
        cur = parent;
    }

    strip_verbatim_prefix(&lex)
}

/// Converts a filesystem path to an LSP `file://` URI.
///
/// CRITICAL Windows fix: rust-analyzer canonicalizes Windows VFS URIs with a LOWERCASE
/// drive letter (`file:///c:/foo/bar.rs`). Uppercase drive letters (`file:///C:/...`)
/// cause rust-analyzer to silently return 0 diagnostics!
pub fn path_to_uri(path: &Path) -> String {
    let norm = normalize_path(path);
    let raw = match Url::from_file_path(&norm) {
        Ok(u) => u.to_string(),
        Err(()) => {
            let s = norm.to_string_lossy().replace('\\', "/");
            if s.starts_with('/') {
                format!("file://{s}")
            } else {
                format!("file:///{s}")
            }
        }
    };
    canonicalize_windows_uri_drive(&raw)
}

/// Ensures any Windows `file:///C:/...` or `file:///C%3A/...` URI uses lowercase drive `file:///c:/...`.
pub fn canonicalize_windows_uri_drive(uri: &str) -> String {
    let bytes = uri.as_bytes();
    if bytes.len() >= 10
        && bytes[..8].eq_ignore_ascii_case(b"file:///")
        && bytes[8].is_ascii_alphabetic()
    {
        let drive = (bytes[8] as char).to_ascii_lowercase();
        if bytes[9] == b':' {
            if let Some(rest) = uri.get(10..) {
                return format!("file:///{drive}:{rest}");
            }
        }
        if bytes.len() >= 12 && bytes[9..12].eq_ignore_ascii_case(b"%3a") {
            if let Some(rest) = uri.get(12..) {
                return format!("file:///{drive}:{rest}");
            }
        }
    }
    uri.to_string()
}

/// Converts an LSP `file://` URI back into a normalized local filesystem path.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let parsed = Url::parse(uri).ok()?;
    let path = parsed.to_file_path().ok()?;
    Some(strip_verbatim_prefix(&path))
}

/// Case-normalized map key for paths (case-insensitive with `/` separators on Windows).
pub fn path_key(path: &Path) -> String {
    let norm = strip_verbatim_prefix(path);
    let mut s = norm.to_string_lossy().replace('\\', "/");
    while s.len() > 1 && s.ends_with('/') {
        // Keep root `/` or drive root `c:/`? Strip trailing `/` consistently.
        s.pop();
    }
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s
    }
}

/// Returns true if `path` is equal to or nested inside `workspace_root`.
pub fn is_inside_workspace(workspace_root: &Path, path: &Path) -> bool {
    let root_key = path_key(workspace_root);
    let path_key = path_key(path);
    if path_key == root_key {
        return true;
    }
    path_key
        .strip_prefix(&root_key)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Returns true if any path segment *below* `workspace_root` is an ignored build/VCS directory.
pub fn is_under_ignored_segment(workspace_root: &Path, path: &Path) -> bool {
    let rel = relative_path(workspace_root, path);
    for seg in rel.split('/') {
        if IGNORED_SEGMENTS
            .iter()
            .any(|ignored| seg.eq_ignore_ascii_case(ignored))
        {
            return true;
        }
    }
    false
}

/// Computes a forward-slash path relative to `workspace_root`.
pub fn relative_path(workspace_root: &Path, path: &Path) -> String {
    let norm_root = strip_verbatim_prefix(workspace_root);
    let norm_path = strip_verbatim_prefix(path);

    if let Ok(rel) = norm_path.strip_prefix(&norm_root) {
        return rel.to_string_lossy().replace('\\', "/");
    }

    // Handle Windows drive/casing differences cleanly.
    let root_str = norm_root.to_string_lossy().replace('\\', "/");
    let root_trimmed = root_str.trim_end_matches('/');
    let path_str = norm_path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        let root_lower = root_trimmed.to_ascii_lowercase();
        let path_lower = path_str.to_ascii_lowercase();
        if path_lower == root_lower {
            return String::new();
        }
        if path_lower.starts_with(&format!("{root_lower}/")) {
            return path_str[root_trimmed.len() + 1..].to_string();
        }
    }

    path_str
}

/// Resolves a user-supplied file path relative to `workspace_root` (must stay inside workspace).
pub fn resolve_candidate_path(workspace_root: &Path, raw: &str) -> Option<PathBuf> {
    let cleaned = raw.trim().trim_matches('"').trim_matches('\'');
    if cleaned.is_empty() {
        return None;
    }
    let p = Path::new(cleaned);
    let candidate = if p.is_absolute() {
        normalize_path(p)
    } else {
        normalize_path(&workspace_root.join(cleaned))
    };
    if is_inside_workspace(workspace_root, &candidate) {
        Some(candidate)
    } else {
        None
    }
}

/// Resolves a user-supplied path that must exist as a regular file inside `workspace_root`.
pub fn resolve_existing_file(workspace_root: &Path, raw: &str) -> Option<PathBuf> {
    let candidate = resolve_candidate_path(workspace_root, raw)?;
    candidate.is_file().then_some(candidate)
}

/// Checks if a missing file request (e.g. `src/foo.rs` or `src/foo`) corresponds to an existing
/// module directory (`src/foo/mod.rs` or `src/foo/*.rs`) and returns an actionable hint.
pub fn find_missing_file_hint(workspace_root: &Path, raw: &str) -> Option<MissingFileHint> {
    let cleaned = raw.trim().trim_matches('"').trim_matches('\'');
    // Strip optional `:line`, `:start-end`, or `::symbol` suffix if present.
    let base_raw = strip_target_suffix(cleaned);
    let candidate = resolve_candidate_path(workspace_root, base_raw)?;
    if candidate.is_file() {
        return None;
    }

    let dir_candidate = if candidate
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("rs"))
    {
        candidate.with_extension("")
    } else {
        candidate.clone()
    };

    if !dir_candidate.is_dir() || !is_inside_workspace(workspace_root, &dir_candidate) {
        return None;
    }

    let mod_path = dir_candidate.join("mod.rs");
    let mod_file = mod_path
        .is_file()
        .then(|| relative_path(workspace_root, &mod_path));

    let mut submodules = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir_candidate) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("rs")) {
                submodules.push(relative_path(workspace_root, &p));
            } else if p.is_dir() {
                let nested_mod = p.join("mod.rs");
                if nested_mod.is_file() {
                    submodules.push(relative_path(workspace_root, &nested_mod));
                }
            }
        }
    }
    submodules.sort();

    if mod_file.is_none() && submodules.is_empty() {
        return None;
    }

    Some(MissingFileHint {
        requested: base_raw.replace('\\', "/"),
        directory: relative_path(workspace_root, &dir_candidate),
        mod_file,
        submodules,
    })
}

fn strip_target_suffix(raw: &str) -> &str {
    // Strip `::symbol` first
    let s = match raw.find("::") {
        Some(idx) => &raw[..idx],
        None => raw,
    };
    // Strip trailing `:10-20` or `:10` (avoiding Windows drive `C:`)
    if let Some(colon) = s.rfind(':') {
        if colon > 1 {
            let tail = &s[colon + 1..];
            if !tail.is_empty()
                && tail
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b == b'-')
            {
                return &s[..colon];
            }
        }
    }
    s
}

/// Checks if a file name/path has `.rs` extension.
pub fn is_rust_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
}

/// Enumerates workspace files matching any of `extensions` (e.g. `&["rs"]`), skipping ignored dirs.
pub fn enumerate_workspace_files(root: &Path, workspace_root: &Path, extensions: &[&str]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let walker = walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_dir() {
                let name = entry.file_name().to_string_lossy();
                if IGNORED_SEGMENTS
                    .iter()
                    .any(|ig| name.eq_ignore_ascii_case(ig))
                {
                    return false;
                }
            }
            true
        });

    for entry in walker.flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if is_under_ignored_segment(workspace_root, path) {
            continue;
        }
        if extensions.is_empty()
            || path.extension().is_some_and(|ext| {
                extensions
                    .iter()
                    .any(|wanted| ext.eq_ignore_ascii_case(wanted))
            })
        {
            files.push(strip_verbatim_prefix(path));
        }
    }
    files.sort();
    files
}
