pub mod artifact;
mod body_summary;
mod body_summary_sets;
mod body_summary_views;
mod compare;
mod compare_csharp;
mod compare_render;
mod compare_rust;
mod compare_ts;
mod config_keys;
mod config_keys_json;
mod connect;
mod connect_summary;
mod connect_verify;
mod extract_csharp;
mod extract_csharp_body;
mod extract_rust;
mod extract_rust_body;
mod extract_ts;
mod extract_ts_body;
mod graph;
mod graph_edges;
pub mod model;
mod normalize;
mod resolve;
mod resolve_ast;
mod shape;
mod shape_consts;
mod shape_render;
mod steiner;
mod timeline;
mod timeline_csharp;
mod timeline_csharp_calls;
mod timeline_rust;
mod timeline_rust_calls;
mod timeline_ts;
pub mod views;
mod walker;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::Instant;

pub use model::{
    ConfigTok, ConfigTokKind, Def, DefId, DefKind, ExitCounts, ImplTrait, IndexStats, Occ, OccKind,
    ReceiverHint,
};
pub use normalize::normalize_ident;

use model::{FileLang, IndexedFile, LocalDef, LocalImplTrait, LocalOcc};
use walker::WalkedFile;

/// Degree threshold above which hub nodes are skipped during `connect` graph traversal unless terminal.
pub const HIGH_DEGREE_CUTOFF: usize = 60;

/// Ubiquitous method/trait names excluded from graph expansion unless explicitly named as terminals.
pub const STOP_NAMES: &[&str] = &[
    // Rust common methods / trait ops / Result-Option / collections
    "new",
    "clone",
    "unwrap",
    "unwrap_or",
    "unwrap_or_default",
    "expect",
    "to_string",
    "to_owned",
    "into",
    "from",
    "try_from",
    "try_into",
    "fmt",
    "iter",
    "into_iter",
    "iter_mut",
    "map",
    "and_then",
    "or_else",
    "filter",
    "collect",
    "len",
    "is_empty",
    "push",
    "pop",
    "get",
    "get_mut",
    "insert",
    "remove",
    "contains",
    "contains_key",
    "as_str",
    "as_ref",
    "as_mut",
    "deref",
    "default",
    "ok",
    "err",
    "some",
    "none",
    "is_some",
    "is_none",
    "is_ok",
    "is_err",
    "drop",
    "eq",
    "ne",
    "cmp",
    "partial_cmp",
    "hash",
    "display",
    "debug",
    "serialize",
    "deserialize",
    // C# common Object / LINQ / collection methods
    "ToString",
    "Equals",
    "GetHashCode",
    "GetType",
    "Dispose",
    "DisposeAsync",
    "Add",
    "Remove",
    "Contains",
    "Count",
    "Clear",
    "FirstOrDefault",
    "ToList",
    "ToArray",
    "Select",
    "Where",
    "Any",
    "TryGetValue",
    "ContainsKey",
    "ConfigureAwait",
];

/// Returns `true` if `name` is in [`STOP_NAMES`].
pub fn is_stop_name(name: &str) -> bool {
    STOP_NAMES.contains(&name)
}

/// Tree-sitter and config-token fact index for one workspace root.
///
/// Built lazily and refreshed incrementally per file using `(mtime_ns, size)`.
#[derive(Debug, Default)]
pub struct FactIndex {
    files: BTreeMap<String, IndexedFile>,
    defs: Vec<Def>,
    occs_by_def: Vec<Vec<Occ>>,
    defs_by_name_map: HashMap<String, Vec<DefId>>,
    defs_by_qualified_map: HashMap<String, Vec<DefId>>,
    occs_by_name_map: HashMap<String, Vec<(DefId, u32)>>,
    impl_traits_by_type: HashMap<String, Vec<ImplTrait>>,
    config_toks: Vec<ConfigTok>,
    config_by_norm: HashMap<String, Vec<usize>>,
    last_stats: IndexStats,
    generation: u64,
}

impl FactIndex {
    /// Creates an empty [`FactIndex`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Incrementally refreshes the fact index for `root`, returning an explicit error when
    /// `root` does not exist, is not a directory, or directory walking fails without indexing files.
    pub fn refresh_checked(&mut self, root: &Path) -> Result<IndexStats, String> {
        if !root.exists() {
            return Err(format!(
                "Cannot build investigation index: workspace root '{}' does not exist.",
                root.display()
            ));
        }
        if !root.is_dir() {
            return Err(format!(
                "Cannot build investigation index: workspace root '{}' is not a directory.",
                root.display()
            ));
        }
        let stats = self.refresh(root);
        if stats.total_files == 0 && stats.parse_errors > 0 {
            return Err(format!(
                "Failed to build investigation index for '{}': {} walk/parse error(s).",
                root.display(),
                stats.parse_errors
            ));
        }
        Ok(stats)
    }

    /// Incrementally refreshes the fact index for `root` (re-parsing only files whose mtime or
    /// size changed, and dropping removed files).
    pub fn refresh(&mut self, root: &Path) -> IndexStats {
        let started = Instant::now();
        let walk = walker::walk_workspace(root);

        let present: HashSet<&str> = walk.files.iter().map(|f| f.rel_path.as_str()).collect();
        let before_len = self.files.len();
        self.files.retain(|rel, _| present.contains(rel.as_str()));
        let removed_files = before_len.saturating_sub(self.files.len());

        let dirty: Vec<&WalkedFile> = walk
            .files
            .iter()
            .filter(|wf| {
                self.files
                    .get(&wf.rel_path)
                    .is_none_or(|existing| existing.stamp != wf.stamp || existing.lang != wf.lang)
            })
            .collect();
        let reparsed_files = dirty.len();

        if !dirty.is_empty() {
            let parsed = parse_dirty_files(&dirty);
            for (rel_path, indexed) in parsed {
                self.files.insert(rel_path, indexed);
            }
        }

        if reparsed_files > 0 || removed_files > 0 || (self.defs.is_empty() && !self.files.is_empty())
        {
            self.rebuild_tables();
        }

        let mut rust_files = 0usize;
        let mut csharp_files = 0usize;
        let mut ts_files = 0usize;
        let mut config_files = 0usize;
        let mut parse_errors = walk.walk_errors;

        for indexed in self.files.values() {
            match indexed.lang {
                FileLang::Rust => rust_files += 1,
                FileLang::CSharp => csharp_files += 1,
                FileLang::Ts | FileLang::Tsx => ts_files += 1,
                FileLang::Json | FileLang::Yaml | FileLang::Toml => config_files += 1,
            }
            if indexed.had_error {
                parse_errors += 1;
            }
        }

        let occs_count: usize = self.occs_by_def.iter().map(Vec::len).sum();
        let stats = IndexStats {
            rust_files,
            csharp_files,
            ts_files,
            config_files,
            total_files: rust_files + csharp_files + ts_files + config_files,
            defs: self.defs.len(),
            occs: occs_count,
            config_tokens: self.config_toks.len(),
            build_ms: started.elapsed().as_millis() as u64,
            reparsed_files,
            removed_files,
            parse_errors,
            skipped_by_language: walk.skipped_by_language,
        };
        self.last_stats = stats.clone();
        stats
    }

    /// Looks up definitions by exact bare name (`handle_eval`) or qualified `Type::method` name.
    pub fn defs_by_name(&self, name: &str) -> Vec<&Def> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        if trimmed.contains("::") {
            if let Some(ids) = self.defs_by_qualified_map.get(trimmed) {
                return ids.iter().filter_map(|&id| self.def(id)).collect();
            }
            if let Some((_, tail)) = trimmed.rsplit_once("::") {
                let prefix_before = &trimmed[..trimmed.len() - tail.len() - 2];
                if let Some((_, ty)) = prefix_before.rsplit_once("::") {
                    let short_q = format!("{ty}::{tail}");
                    if let Some(ids) = self.defs_by_qualified_map.get(&short_q) {
                        return ids.iter().filter_map(|&id| self.def(id)).collect();
                    }
                }
            }
            return Vec::new();
        }
        if let Some(ids) = self.defs_by_name_map.get(trimmed) {
            return ids.iter().filter_map(|&id| self.def(id)).collect();
        }
        if let Some((lhs, rhs)) = trimmed.rsplit_once('.') {
            let q = format!("{lhs}::{rhs}");
            if let Some(ids) = self.defs_by_qualified_map.get(&q) {
                return ids.iter().filter_map(|&id| self.def(id)).collect();
            }
        }
        Vec::new()
    }

    /// Returns `(file, start_line, end_line)` for `id`.
    pub fn def_span(&self, id: DefId) -> Option<(&str, usize, usize)> {
        self.def(id).map(|d| (d.file.as_str(), d.line, d.end_line))
    }

    /// Returns captured constant/static/discriminant expression text for `id`, if any.
    pub fn const_value(&self, id: DefId) -> Option<&str> {
        self.def(id).and_then(|d| d.value.as_deref())
    }

    /// Looks up all `Const` / `Static` definitions matching `name` across files.
    pub fn const_defs_by_name(&self, name: &str, exclude_tests: bool) -> Vec<&Def> {
        self.defs_by_name(name)
            .into_iter()
            .filter(|d| {
                matches!(d.kind, DefKind::Const | DefKind::Static)
                    && (!exclude_tests || !d.test)
            })
            .collect()
    }

    /// Looks up a definition by its [`DefId`].
    pub fn def(&self, id: DefId) -> Option<&Def> {
        self.defs.get(id as usize)
    }

    /// Returns all syntactic occurrences inside the body of `def_id`.
    pub fn occurrences_in(&self, def_id: DefId) -> &[Occ] {
        self.occs_by_def
            .get(def_id as usize)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Reverse lookup of occurrences matching `name` (and filtered by `kinds` when non-empty).
    pub fn occurrences_of_name(&self, name: &str, kinds: &[OccKind]) -> Vec<&Occ> {
        let Some(coords) = self.occs_by_name_map.get(name) else {
            return Vec::new();
        };
        coords
            .iter()
            .filter_map(|&(def_id, idx)| {
                let occ = self.occs_by_def.get(def_id as usize)?.get(idx as usize)?;
                if kinds.is_empty() || kinds.contains(&occ.kind) {
                    Some(occ)
                } else {
                    None
                }
            })
            .collect()
    }

    /// Looks up config tokens whose normalized identifier matches `normalized` (via [`normalize_ident`]).
    pub fn config_tokens(&self, normalized: &str) -> Vec<&ConfigTok> {
        let key = normalize_ident(normalized);
        if key.is_empty() {
            return Vec::new();
        }
        let Some(indices) = self.config_by_norm.get(&key) else {
            return Vec::new();
        };
        indices
            .iter()
            .filter_map(|&i| self.config_toks.get(i))
            .collect()
    }

    /// Returns statistics from the most recent [`FactIndex::refresh`].
    pub fn stats(&self) -> &IndexStats {
        &self.last_stats
    }

    /// Monotonically increasing table generation counter bumped whenever indexed files change.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns all indexed definitions in stable ID order.
    pub fn defs(&self) -> &[Def] {
        &self.defs
    }

    /// Returns all indexed config keys and scalar value tokens.
    pub fn config_toks(&self) -> &[ConfigTok] {
        &self.config_toks
    }

    /// Returns all occurrences grouped by enclosing [`DefId`].
    pub(crate) fn occs_by_def(&self) -> &[Vec<Occ>] {
        &self.occs_by_def
    }

    /// Returns indexed `impl Trait for Type` (or C# base/interface) records for `type_name`.
    pub fn impl_traits_for(&self, type_name: &str, exclude_tests: bool) -> Vec<&ImplTrait> {
        let Some(list) = self.impl_traits_by_type.get(type_name) else {
            return Vec::new();
        };
        list.iter()
            .filter(|t| !exclude_tests || !t.test)
            .collect()
    }

    fn rebuild_tables(&mut self) {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.defs.clear();
        self.occs_by_def.clear();
        self.defs_by_name_map.clear();
        self.defs_by_qualified_map.clear();
        self.occs_by_name_map.clear();
        self.impl_traits_by_type.clear();
        self.config_toks.clear();
        self.config_by_norm.clear();

        for (rel_path, indexed) in &self.files {
            let def_offset = self.defs.len() as DefId;
            for ld in &indexed.defs {
                let id = self.defs.len() as DefId;
                self.defs.push(Def {
                    id,
                    kind: ld.kind,
                    name: ld.name.clone(),
                    qualified: ld.qualified.clone(),
                    container: ld.container.clone(),
                    file: rel_path.clone(),
                    line: ld.line,
                    end_line: ld.end_line,
                    decl_type: ld.decl_type.clone(),
                    value: ld.value.clone(),
                    attrs: ld.attrs.clone(),
                    exits: ld.exits,
                    test: ld.test,
                    is_pub: ld.is_pub,
                });
                self.occs_by_def.push(Vec::new());

                self.defs_by_name_map
                    .entry(ld.name.clone())
                    .or_default()
                    .push(id);
                self.defs_by_qualified_map
                    .entry(ld.qualified.clone())
                    .or_default()
                    .push(id);
                if let Some(ref c) = ld.container {
                    let short_q = format!("{c}::{}", ld.name);
                    if short_q != ld.qualified {
                        self.defs_by_qualified_map
                            .entry(short_q)
                            .or_default()
                            .push(id);
                    }
                }
            }

            for lo in &indexed.occs {
                let enclosing_def = def_offset + lo.local_enclosing_def as DefId;
                let Some(bucket) = self.occs_by_def.get_mut(enclosing_def as usize) else {
                    continue;
                };
                let idx = bucket.len() as u32;
                bucket.push(Occ {
                    kind: lo.kind,
                    name: lo.name.clone(),
                    qualifier: lo.qualifier.clone(),
                    receiver_hint: lo.receiver_hint.clone(),
                    key_arg: lo.key_arg,
                    is_method_call: lo.is_method_call,
                    construct_fields: lo.construct_fields.clone(),
                    file: rel_path.clone(),
                    line: lo.line,
                    enclosing_def,
                    test: lo.test,
                });
                self.occs_by_name_map
                    .entry(lo.name.clone())
                    .or_default()
                    .push((enclosing_def, idx));
            }

            for lit_trait in &indexed.impl_traits {
                self.impl_traits_by_type
                    .entry(lit_trait.target_type.clone())
                    .or_default()
                    .push(ImplTrait {
                        target_type: lit_trait.target_type.clone(),
                        trait_name: lit_trait.trait_name.clone(),
                        file: rel_path.clone(),
                        line: lit_trait.line,
                        test: lit_trait.test,
                    });
            }

            for ct in &indexed.config_toks {
                let idx = self.config_toks.len();
                self.config_toks.push(ct.clone());
                let norm = normalize_ident(&ct.token);
                if !norm.is_empty() {
                    self.config_by_norm.entry(norm).or_default().push(idx);
                }
            }
        }
    }
}

fn parse_dirty_files(dirty: &[&WalkedFile]) -> Vec<(String, IndexedFile)> {
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 8))
        .unwrap_or(4);

    if dirty.len() <= 4 || threads <= 1 {
        return dirty
            .iter()
            .map(|wf| (wf.rel_path.clone(), parse_single_file(wf)))
            .collect();
    }

    let chunk_size = dirty.len().div_ceil(threads);
    let mut results = Vec::with_capacity(dirty.len());
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for chunk in dirty.chunks(chunk_size) {
            handles.push(scope.spawn(move || {
                let mut local = Vec::with_capacity(chunk.len());
                for &wf in chunk {
                    local.push((wf.rel_path.clone(), parse_single_file(wf)));
                }
                local
            }));
        }
        for h in handles {
            match h.join() {
                Ok(mut part) => results.append(&mut part),
                Err(_) => {
                    eprintln!("[investigate] worker thread panicked during file parse");
                }
            }
        }
    });
    results
}

fn parse_single_file(wf: &WalkedFile) -> IndexedFile {
    let source = match fs::read_to_string(&wf.abs_path) {
        Ok(s) => s,
        Err(err) => {
            eprintln!(
                "[investigate] failed to read '{}': {err}",
                wf.abs_path.display()
            );
            return IndexedFile {
                stamp: wf.stamp,
                lang: wf.lang,
                had_error: true,
                defs: Vec::new(),
                occs: Vec::new(),
                impl_traits: Vec::new(),
                config_toks: Vec::new(),
            };
        }
    };

    let mut defs: Vec<LocalDef> = Vec::new();
    let mut occs: Vec<LocalOcc> = Vec::new();
    let mut impl_traits: Vec<LocalImplTrait> = Vec::new();
    let mut config_toks: Vec<ConfigTok> = Vec::new();
    let had_error: bool;

    match wf.lang {
        FileLang::Rust => {
            let (d, o, t, err) = extract_rust::extract_rust_file_full(&wf.rel_path, &source);
            defs = d;
            occs = o;
            impl_traits = t;
            had_error = err;
        }
        FileLang::CSharp => {
            let (d, o, t, err) = extract_csharp::extract_csharp_file_full(&wf.rel_path, &source);
            defs = d;
            occs = o;
            impl_traits = t;
            had_error = err;
        }
        FileLang::Ts | FileLang::Tsx => {
            let is_tsx = wf.lang == FileLang::Tsx;
            let (d, o, t, err) =
                extract_ts::extract_ts_file_full(&wf.rel_path, &source, is_tsx);
            defs = d;
            occs = o;
            impl_traits = t;
            had_error = err;
        }
        FileLang::Json | FileLang::Yaml | FileLang::Toml => {
            let (t, err) = config_keys::extract_config_tokens(&wf.rel_path, wf.lang, &source);
            config_toks = t;
            had_error = err;
        }
    }

    IndexedFile {
        stamp: wf.stamp,
        lang: wf.lang,
        had_error,
        defs,
        occs,
        impl_traits,
        config_toks,
    }
}
