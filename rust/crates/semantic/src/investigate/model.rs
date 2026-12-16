use std::collections::BTreeMap;

/// Dense identifier for a definition inside a [`crate::investigate::FactIndex`].
pub type DefId = u32;

/// Kind of indexed code definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DefKind {
    Fn,
    Method,
    Struct,
    Enum,
    Union,
    Trait,
    Class,
    Interface,
    Record,
    Field,
    Property,
    Variant,
    Const,
    Static,
    Macro,
    TypeAlias,
}

/// Counts of direct early-exit expressions inside a callable definition (excluding nested closures/lambdas).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExitCounts {
    pub returns: u16,
    pub tries: u16,
    pub throws: u16,
}

impl ExitCounts {
    pub fn is_empty(self) -> bool {
        self.returns == 0 && self.tries == 0 && self.throws == 0
    }
}

/// An indexed code definition (type, function, method, field, variant, etc.).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Def {
    pub id: DefId,
    pub kind: DefKind,
    pub name: String,
    pub qualified: String,
    pub container: Option<String>,
    pub file: String,
    pub line: usize,
    pub end_line: usize,
    pub decl_type: Option<String>,
    pub value: Option<String>,
    pub attrs: Vec<String>,
    pub exits: ExitCounts,
    pub test: bool,
    pub is_pub: bool,
}

/// Kind of syntactic occurrence inside a definition body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OccKind {
    Call,
    FieldRead,
    FieldWrite,
    Construct,
    Pattern,
    TypeUse,
    Literal,
}

/// Local syntactic type hint inferred for a `FieldRead` or `FieldWrite` receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiverHint {
    /// Immediate receiver expression has known local type (e.g. `self`, `spec: &ProjectSpec`).
    Exact(String),
    /// Base expression has known type `base_type`, followed by dotted field accesses (`base.f1.f2`).
    Chain { base_type: String, fields: Vec<String> },
}

/// A syntactic reference/occurrence inside an enclosing definition body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occ {
    pub kind: OccKind,
    pub name: String,
    pub qualifier: Option<String>,
    pub receiver_hint: Option<Box<ReceiverHint>>,
    pub key_arg: bool,
    pub is_method_call: bool,
    pub construct_fields: Vec<String>,
    pub file: String,
    pub line: usize,
    pub enclosing_def: DefId,
    pub test: bool,
}

/// Kind of extracted config file token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConfigTokKind {
    Key,
    Value,
}

/// A key or identifier-like value token extracted from a config file (`.yaml/.yml/.json/.toml`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigTok {
    pub file: String,
    pub line: usize,
    pub key_path: String,
    pub token: String,
    pub kind: ConfigTokKind,
}

/// Recorded trait or base/interface implementation (`impl Trait for Type` in Rust, `: Base` in C#).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImplTrait {
    pub target_type: String,
    pub trait_name: String,
    pub file: String,
    pub line: usize,
    pub test: bool,
}

/// Summary statistics returned by [`crate::investigate::FactIndex::refresh`] and
/// [`crate::investigate::FactIndex::stats`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexStats {
    pub rust_files: usize,
    pub csharp_files: usize,
    pub ts_files: usize,
    pub config_files: usize,
    pub total_files: usize,
    pub defs: usize,
    pub occs: usize,
    pub config_tokens: usize,
    pub build_ms: u64,
    pub reparsed_files: usize,
    pub removed_files: usize,
    pub parse_errors: usize,
    pub skipped_by_language: BTreeMap<String, usize>,
}

/// Language classification for indexed files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FileLang {
    Rust,
    CSharp,
    Ts,
    Tsx,
    Json,
    Yaml,
    Toml,
}

/// File stamp for incremental mtime + size invalidation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileStamp {
    pub mtime_ns: u128,
    pub size: u64,
}

/// Per-file definition before global `DefId` assignment.
#[derive(Debug, Clone)]
pub(super) struct LocalDef {
    pub kind: DefKind,
    pub name: String,
    pub qualified: String,
    pub container: Option<String>,
    pub line: usize,
    pub end_line: usize,
    pub decl_type: Option<String>,
    pub value: Option<String>,
    pub attrs: Vec<String>,
    pub exits: ExitCounts,
    pub test: bool,
    pub is_pub: bool,
}

/// Per-file occurrence referencing a local definition index within the same file.
#[derive(Debug, Clone)]
pub(super) struct LocalOcc {
    pub kind: OccKind,
    pub name: String,
    pub qualifier: Option<String>,
    pub receiver_hint: Option<Box<ReceiverHint>>,
    pub key_arg: bool,
    pub is_method_call: bool,
    pub construct_fields: Vec<String>,
    pub line: usize,
    pub local_enclosing_def: usize,
    pub test: bool,
}

impl LocalOcc {
    pub(super) fn simple(
        kind: OccKind,
        name: String,
        qualifier: Option<String>,
        line: usize,
        local_enclosing_def: usize,
        test: bool,
    ) -> Self {
        Self {
            kind,
            name,
            qualifier,
            receiver_hint: None,
            key_arg: false,
            is_method_call: false,
            construct_fields: Vec::new(),
            line,
            local_enclosing_def,
            test,
        }
    }
}

/// Per-file trait/interface implementation before global file attachment.
#[derive(Debug, Clone)]
pub(super) struct LocalImplTrait {
    pub target_type: String,
    pub trait_name: String,
    pub line: usize,
    pub test: bool,
}

/// Cached per-file parse output stored inside `FactIndex` for incremental refreshes.
#[derive(Debug, Clone)]
pub(super) struct IndexedFile {
    pub stamp: FileStamp,
    pub lang: FileLang,
    pub had_error: bool,
    pub defs: Vec<LocalDef>,
    pub occs: Vec<LocalOcc>,
    pub impl_traits: Vec<LocalImplTrait>,
    pub config_toks: Vec<ConfigTok>,
}
