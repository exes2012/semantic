use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use rust_backend::AgentResult;

/// Extension helpers over `rust_backend::AgentResult` for hub error/status ergonomics.
pub trait AgentResultExt {
    fn error_with_next(summary: impl Into<String>, next: Vec<String>) -> AgentResult;
    fn error_with_data(summary: impl Into<String>, data: Value, next: Vec<String>) -> AgentResult;
    fn is_error(&self) -> bool;
}

impl AgentResultExt for AgentResult {
    fn error_with_next(summary: impl Into<String>, next: Vec<String>) -> AgentResult {
        AgentResult::error(summary).with_next(next)
    }

    fn error_with_data(summary: impl Into<String>, data: Value, next: Vec<String>) -> AgentResult {
        let mut r = AgentResult::error(summary).with_next(next);
        r.data = Some(data);
        r
    }

    fn is_error(&self) -> bool {
        self.status.eq_ignore_ascii_case("error")
    }
}

/// Kind of discovered workspace unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspaceUnitKind {
    Solution,
    Project,
    RustWorkspace,
    Frontend,
}

impl WorkspaceUnitKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Solution => "Solution",
            Self::Project => "Project",
            Self::RustWorkspace => "RustWorkspace",
            Self::Frontend => "Frontend",
        }
    }

    pub fn is_dotnet(&self) -> bool {
        matches!(self, Self::Solution | Self::Project)
    }

    pub fn is_rust(&self) -> bool {
        matches!(self, Self::RustWorkspace)
    }

    pub fn is_frontend(&self) -> bool {
        matches!(self, Self::Frontend)
    }

    pub fn is_semantic(&self) -> bool {
        self.is_dotnet() || self.is_rust() || self.is_frontend()
    }
}

/// A single buildable/analyzable unit within an anchor root.
#[derive(Debug, Clone)]
pub struct WorkspaceUnit {
    pub alias: String,
    pub kind: WorkspaceUnitKind,
    pub entry_point: PathBuf,
    pub root_dir: PathBuf,
    /// Optional build configuration from `semantic.workspace.json` (e.g. `"Debug.R27"`).
    pub configuration: Option<String>,
    /// Canonical lowercase backslash project directories referenced by a `.sln`/`.slnx` (for tie-breaking).
    pub referenced_project_dirs: Vec<String>,
}

/// Anchor root metadata discovered for a workspace context.
#[derive(Debug, Clone)]
pub struct AnchorInfo {
    pub root: PathBuf,
    pub source: String,
    pub is_worktree: bool,
    pub git_common_root: Option<PathBuf>,
}

/// Metadata for a single git worktree discovered under a repository.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeInfo {
    pub name: String,
    pub root: String,
    pub is_main: bool,
    pub is_current: bool,
}

/// UTF-8 safe ASCII case-insensitive prefix test (never panics on multi-byte Cyrillic/Unicode chars).
pub fn starts_with_ascii_ci(haystack: &str, prefix: &str) -> bool {
    let hb = haystack.as_bytes();
    let pb = prefix.as_bytes();
    hb.len() >= pb.len() && hb[..pb.len()].eq_ignore_ascii_case(pb)
}

/// UTF-8 safe ASCII case-insensitive prefix strip (returns `Some(rest)` only on a valid char boundary).
pub fn strip_prefix_ascii_ci<'a>(haystack: &'a str, prefix: &str) -> Option<&'a str> {
    if starts_with_ascii_ci(haystack, prefix) && haystack.is_char_boundary(prefix.len()) {
        Some(&haystack[prefix.len()..])
    } else {
        None
    }
}

/// Windows case-insensitive component-wise `strip_prefix` (handles `C:\Work\Demo` vs `c:\work\demo`).
pub fn strip_prefix_ci_path(base: &Path, path: &Path) -> Option<PathBuf> {
    let norm_base = lexical_normalize(base);
    let norm_path = lexical_normalize(path);
    let base_comps: Vec<Component<'_>> = norm_base.components().collect();
    let path_comps: Vec<Component<'_>> = norm_path.components().collect();
    if path_comps.len() < base_comps.len() {
        return None;
    }
    for (bc, pc) in base_comps.iter().zip(path_comps.iter()) {
        if !components_eq(bc, pc) {
            return None;
        }
    }
    let mut rel = PathBuf::new();
    for c in &path_comps[base_comps.len()..] {
        rel.push(c.as_os_str());
    }
    Some(rel)
}

fn components_eq(a: &Component<'_>, b: &Component<'_>) -> bool {
    match (a, b) {
        (Component::RootDir, Component::RootDir) => true,
        (Component::CurDir, Component::CurDir) => true,
        (Component::ParentDir, Component::ParentDir) => true,
        (Component::Prefix(pa), Component::Prefix(pb)) => pa
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&pb.as_os_str().to_string_lossy()),
        (Component::Normal(na), Component::Normal(nb)) => {
            #[cfg(windows)]
            {
                na.to_string_lossy()
                    .eq_ignore_ascii_case(&nb.to_string_lossy())
            }
            #[cfg(not(windows))]
            {
                na == nb
            }
        }
        _ => false,
    }
}

/// True when `candidate` lies inside (or equals) `root` using case-insensitive component comparison on Windows.
pub fn is_path_within(root: &Path, candidate: &Path) -> bool {
    strip_prefix_ci_path(root, candidate).is_some()
}

/// Normalizes a path to forward slashes relative to `base` (Windows case-insensitive!), falling back to full path.
pub fn relative_forward(base: &Path, path: &Path) -> String {
    if let Some(rel) = strip_prefix_ci_path(base, path) {
        return rel.to_string_lossy().replace('\\', "/");
    }
    let rel = path.strip_prefix(base).unwrap_or(path);
    rel.to_string_lossy().replace('\\', "/")
}

/// Strips Windows extended-length prefix (`\\?\`) if present.
pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// Lexically resolves `.` and `..` components without hitting the filesystem (like .NET `Path.GetFullPath`).
/// Clamps `..` at the root so `C:\a\..\..\b` resolves to `C:\b` cleanly.
pub fn lexical_normalize(path: &Path) -> PathBuf {
    let stripped = strip_verbatim_prefix(path);
    let abs = if stripped.is_absolute() {
        stripped
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(stripped)
    };
    let mut out = PathBuf::new();
    let mut root_depth = 0usize;
    let mut current_depth = 0usize;
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => {
                out.push(p.as_os_str());
                root_depth += 1;
                current_depth += 1;
            }
            Component::RootDir => {
                out.push(comp.as_os_str());
                root_depth += 1;
                current_depth += 1;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if current_depth > root_depth {
                    out.pop();
                    current_depth -= 1;
                }
            }
            Component::Normal(seg) => {
                out.push(seg);
                current_depth += 1;
            }
        }
    }
    out
}

/// Canonical lowercase backslash path string matching .NET:
/// `Path.GetFullPath(p).Replace('/', '\\').ToLowerInvariant()`
pub fn canonical_windows_key(path: &Path) -> String {
    let normalized = lexical_normalize(path);
    let mut s = normalized.to_string_lossy().replace('/', "\\");
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    s.to_lowercase()
}
