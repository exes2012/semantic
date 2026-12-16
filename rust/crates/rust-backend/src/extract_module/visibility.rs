//! Visibility policy, caller-level minimal visibility calculation, and AST-based
//! item visibility promotion shared by `extract_module` and `move_items`.

use std::collections::HashSet;

use serde_json::Value;

use crate::backend::get_arg_str;

use super::parse::{contains_code_ident, strip_comments_and_non_attr_strings};
use super::struct_fields::{
    collect_struct_field_edits, detect_accessed_struct_fields, StructFieldAccess,
};
use super::TopItem;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TargetVisibility {
    Private,
    PubSuper,
    PubCrate,
    Pub,
}

impl TargetVisibility {
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
        match compact.as_str() {
            "private" => Ok(Self::Private),
            "pub(super)" | "pub(insuper)" => Ok(Self::PubSuper),
            "pub(crate)" | "pub(incrate)" => Ok(Self::PubCrate),
            "pub" => Ok(Self::Pub),
            _ => Err(format!(
                "Invalid visibility '{trimmed}'. Expected one of: 'private', 'pub(super)', 'pub(crate)', 'pub'."
            )),
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Private => "",
            Self::PubSuper => "pub(super)",
            Self::PubCrate => "pub(crate)",
            Self::Pub => "pub",
        }
    }

    pub(crate) fn display_name(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::PubSuper => "pub(super)",
            Self::PubCrate => "pub(crate)",
            Self::Pub => "pub",
        }
    }
}

pub(crate) fn parse_visibility_arg(params: &Value) -> Result<Option<TargetVisibility>, String> {
    let Some(raw) = get_arg_str(params, "visibility")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    TargetVisibility::parse(raw).map(Some)
}

pub(crate) fn classify_existing_visibility(vis: &str) -> Option<TargetVisibility> {
    let compact: String = vis.trim().chars().filter(|c| !c.is_whitespace()).collect();
    match compact.as_str() {
        "" | "pub(self)" | "pub(inself)" => Some(TargetVisibility::Private),
        "pub(super)" | "pub(insuper)" => Some(TargetVisibility::PubSuper),
        "pub(crate)" | "pub(incrate)" => Some(TargetVisibility::PubCrate),
        "pub" => Some(TargetVisibility::Pub),
        _ => None,
    }
}

/// Computes the minimal Rust visibility required for an item in `dst_mod_segs` so that
/// `caller_mod_segs` (or an external crate when `is_external_crate == true`) can access it.
pub(crate) fn min_visibility_for_caller(
    dst_mod_segs: Option<&[String]>,
    caller_mod_segs: Option<&[String]>,
    is_external_crate: bool,
    is_direct_child_of_src: bool,
) -> TargetVisibility {
    if is_external_crate {
        return TargetVisibility::Pub;
    }
    if let (Some(dm), Some(cm)) = (dst_mod_segs, caller_mod_segs) {
        if cm == dm || (cm.len() > dm.len() && cm[..dm.len()] == *dm) {
            return TargetVisibility::Private;
        }
        if !dm.is_empty() {
            let dst_parent = &dm[..dm.len() - 1];
            if cm.len() >= dst_parent.len() && cm[..dst_parent.len()] == *dst_parent {
                return TargetVisibility::PubSuper;
            }
            return TargetVisibility::PubCrate;
        }
        return TargetVisibility::Private;
    }
    if is_direct_child_of_src {
        TargetVisibility::PubSuper
    } else {
        TargetVisibility::PubCrate
    }
}

/// Resolves the target visibility for a moved item (or struct field), never lowering existing
/// visibility and never raising unreferenced items unless `explicit` is provided.
pub(crate) fn resolve_target_visibility(
    existing_raw: &str,
    min_needed: TargetVisibility,
    explicit: Option<TargetVisibility>,
    item_label: &str,
) -> (Option<TargetVisibility>, Option<String>) {
    let Some(existing) = classify_existing_visibility(existing_raw) else {
        // Custom `pub(in crate::...)` path: only widen to `pub` if explicitly/externally required.
        if explicit == Some(TargetVisibility::Pub) || min_needed == TargetVisibility::Pub {
            return (Some(TargetVisibility::Pub), None);
        }
        return (None, None);
    };

    match explicit {
        None => {
            if min_needed > existing {
                (Some(min_needed), None)
            } else {
                (None, None)
            }
        }
        Some(TargetVisibility::Private) => {
            let warn = (min_needed > existing).then(|| {
                format!(
                    "Moved '{item_label}' is referenced outside its new module (needs {}), but visibility='private' was explicitly requested.",
                    min_needed.display_name()
                )
            });
            (None, warn)
        }
        Some(req) => {
            let target = req.max(min_needed);
            let warn = (min_needed > req && min_needed > existing).then(|| {
                format!(
                    "Moved '{item_label}' requires '{}' visibility for callers outside its new module (widened from requested '{}').",
                    min_needed.display_name(),
                    req.display_name()
                )
            });
            if target > existing {
                (Some(target), warn)
            } else {
                (None, warn)
            }
        }
    }
}

/// Extracts the public-interface signature text of a moved item (everything before a function
/// body `{ ... }`, or the full declaration for structs/enums/traits/type aliases/consts/statics)
/// so moved types exposed in a promoted item's signature also receive sufficient visibility.
pub(crate) fn item_signature_slice<'a>(block: &'a str, kind: &str) -> &'a str {
    if kind == "fn" {
        let mut parser = tree_sitter::Parser::new();
        if parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .is_ok()
        {
            if let Some(tree) = parser.parse(block, None) {
                let root = tree.root_node();
                let mut cursor = root.walk();
                for ch in root.children(&mut cursor) {
                    if ch.kind() == "function_item" {
                        if let Some(body) = ch.child_by_field_name("body") {
                            return &block[..body.start_byte().min(block.len())];
                        }
                    }
                }
            }
        }
    }
    block
}

pub(crate) struct PromotionResult {
    pub block: String,
    pub item_new_visibility: String,
    pub promoted_entries: Vec<(String, String)>,
    pub skipped_fields: Vec<String>,
    pub warnings: Vec<String>,
}

/// Applies visibility promotion to one moved top-level item block (preserving doc comments,
/// attributes, and `async`/`unsafe`/`const` modifiers) and, for structs referenced outside,
/// promotes accessed private fields (reporting skipped fields if `visibility='private'`).
pub(crate) fn promote_item_and_struct_fields(
    block: &str,
    item: &TopItem,
    min_needed: TargetVisibility,
    explicit: Option<TargetVisibility>,
    accessed_fields: Option<&StructFieldAccess>,
    field_min_needed: TargetVisibility,
) -> PromotionResult {
    let promotable = matches!(
        item.kind.as_str(),
        "fn" | "struct" | "enum" | "trait" | "type" | "const" | "static" | "mod"
    );
    if item.is_cfg_test || !promotable {
        return PromotionResult {
            block: block.to_string(),
            item_new_visibility: item.visibility.clone(),
            promoted_entries: Vec::new(),
            skipped_fields: Vec::new(),
            warnings: Vec::new(),
        };
    }

    let mut parser = tree_sitter::Parser::new();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_err()
    {
        return PromotionResult {
            block: block.to_string(),
            item_new_visibility: item.visibility.clone(),
            promoted_entries: Vec::new(),
            skipped_fields: Vec::new(),
            warnings: Vec::new(),
        };
    }
    let Some(tree) = parser.parse(block, None) else {
        return PromotionResult {
            block: block.to_string(),
            item_new_visibility: item.visibility.clone(),
            promoted_entries: Vec::new(),
            skipped_fields: Vec::new(),
            warnings: Vec::new(),
        };
    };

    let root = tree.root_node();
    let mut cursor = root.walk();
    let Some(item_node) = root.children(&mut cursor).find(|ch| {
        matches!(
            ch.kind(),
            "function_item"
                | "struct_item"
                | "enum_item"
                | "trait_item"
                | "type_item"
                | "const_item"
                | "static_item"
                | "mod_item"
        )
    }) else {
        return PromotionResult {
            block: block.to_string(),
            item_new_visibility: item.visibility.clone(),
            promoted_entries: Vec::new(),
            skipped_fields: Vec::new(),
            warnings: Vec::new(),
        };
    };

    let bytes = block.as_bytes();
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut promoted_entries: Vec<(String, String)> = Vec::new();
    let mut skipped_fields: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    let (target_vis_opt, warn) =
        resolve_target_visibility(&item.visibility, min_needed, explicit, &item.name);
    if let Some(w) = warn {
        warnings.push(w);
    }

    let item_new_visibility = if let Some(new_vis) = target_vis_opt {
        let vis_str = new_vis.as_str();
        push_vis_edit(item_node, vis_str, &mut edits);
        promoted_entries.push((item.name.clone(), vis_str.to_string()));
        vis_str.to_string()
    } else {
        item.visibility.clone()
    };

    if item.kind == "struct" {
        if let Some(access) = accessed_fields {
            if !access.is_empty() {
                collect_struct_field_edits(
                    item_node,
                    bytes,
                    &item.name,
                    access,
                    field_min_needed,
                    explicit,
                    &mut edits,
                    &mut promoted_entries,
                    &mut skipped_fields,
                    &mut warnings,
                );
            }
        }
    }

    if edits.is_empty() {
        return PromotionResult {
            block: block.to_string(),
            item_new_visibility,
            promoted_entries,
            skipped_fields,
            warnings,
        };
    }

    edits.sort_by_key(|(s, e, _)| (*s, *e));
    let mut out = String::with_capacity(block.len() + 64);
    let mut pos = 0usize;
    for (s, e, repl) in edits {
        if s < pos {
            continue;
        }
        out.push_str(&block[pos..s]);
        out.push_str(&repl);
        pos = e;
    }
    out.push_str(&block[pos..]);

    PromotionResult {
        block: out,
        item_new_visibility,
        promoted_entries,
        skipped_fields,
        warnings,
    }
}

pub(crate) fn find_node_visibility(node: tree_sitter::Node<'_>, bytes: &[u8]) -> String {
    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        if ch.kind() == "visibility_modifier" {
            return ch.utf8_text(bytes).unwrap_or("").trim().to_string();
        }
    }
    String::new()
}

pub(crate) fn push_vis_edit(
    node: tree_sitter::Node<'_>,
    new_vis: &str,
    edits: &mut Vec<(usize, usize, String)>,
) {
    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        if ch.kind() == "visibility_modifier" {
            edits.push((ch.start_byte(), ch.end_byte(), new_vis.to_string()));
            return;
        }
    }
    let pos = node.start_byte();
    edits.push((pos, pos, format!("{new_vis} ")));
}

pub(crate) struct ExternalCallerSource<'a> {
    pub non_use_code: &'a str,
    pub mod_segs: Option<&'a [String]>,
    pub is_external_crate: bool,
    pub is_direct_child_of_src: bool,
}

pub(crate) struct BatchPromotionOutput {
    pub moved_blocks: Vec<String>,
    pub effective_visibilities: Vec<String>,
    pub promoted_entries: Vec<(String, String)>,
    pub skipped_fields: Vec<String>,
    pub warnings: Vec<String>,
}

/// Computes minimal needed visibility across all outside callers (plus transitive signature
/// types and accessed private struct fields) and applies visibility promotion uniformly across
/// all moved items.
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_and_promote_moved_items(
    src_content: &str,
    selected: &[&TopItem],
    dst_mod_segs: Option<&[String]>,
    explicit: Option<TargetVisibility>,
    callers: &[ExternalCallerSource<'_>],
    extra_min_needed: &[TargetVisibility],
) -> BatchPromotionOutput {
    let n = selected.len();
    let cleaned_callers: Vec<String> = callers
        .iter()
        .map(|c| strip_comments_and_non_attr_strings(c.non_use_code))
        .collect();

    let mut min_needed: Vec<TargetVisibility> = vec![TargetVisibility::Private; n];
    for (i, it) in selected.iter().enumerate() {
        if let Some(&extra) = extra_min_needed.get(i) {
            min_needed[i] = min_needed[i].max(extra);
        }
        if it.is_cfg_test || matches!(it.kind.as_str(), "impl" | "use" | "macro_rules") {
            continue;
        }
        for (caller, cleaned) in callers.iter().zip(cleaned_callers.iter()) {
            if contains_code_ident(cleaned, &it.name) {
                let req = min_visibility_for_caller(
                    dst_mod_segs,
                    caller.mod_segs,
                    caller.is_external_crate,
                    caller.is_direct_child_of_src,
                );
                min_needed[i] = min_needed[i].max(req);
            }
        }
    }

    // Propagate visibility to moved types exposed in the signature of another promoted moved item
    // (e.g. `pub(super) fn probe() -> ProbeInfo` requires `ProbeInfo` to also be `pub(super)`).
    let sigs: Vec<String> = selected
        .iter()
        .map(|it| {
            let raw = &src_content[it.full_start_byte..it.end_byte];
            strip_comments_and_non_attr_strings(item_signature_slice(raw, &it.kind))
        })
        .collect();

    for _ in 0..n {
        let mut changed = false;
        for i in 0..n {
            let eff_i = match explicit {
                None => min_needed[i],
                Some(TargetVisibility::Private) => TargetVisibility::Private,
                Some(req) => req.max(min_needed[i]),
            };
            if eff_i == TargetVisibility::Private {
                continue;
            }
            for (j, target_it) in selected.iter().enumerate() {
                if i == j
                    || target_it.is_cfg_test
                    || !matches!(target_it.kind.as_str(), "struct" | "enum" | "trait" | "type")
                {
                    continue;
                }
                if contains_code_ident(&sigs[i], &target_it.name) && eff_i > min_needed[j] {
                    min_needed[j] = eff_i;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    let moved_structs: HashSet<String> = selected
        .iter()
        .filter(|it| !it.is_cfg_test && it.kind == "struct")
        .map(|it| it.name.clone())
        .collect();

    let mut indirect_structs: HashSet<String> = HashSet::new();
    for (i, &need) in min_needed.iter().enumerate() {
        if need == TargetVisibility::Private {
            continue;
        }
        for s in &moved_structs {
            if contains_code_ident(&sigs[i], s) {
                indirect_structs.insert(s.clone());
            }
        }
    }

    let caller_slices: Vec<&str> = callers.iter().map(|c| c.non_use_code).collect();
    let field_accesses =
        detect_accessed_struct_fields(&caller_slices, &moved_structs, &indirect_structs);

    let mut moved_blocks = Vec::with_capacity(n);
    let mut effective_visibilities = Vec::with_capacity(n);
    let mut promoted_entries = Vec::new();
    let mut skipped_fields = Vec::new();
    let mut warnings = Vec::new();

    for (i, it) in selected.iter().enumerate() {
        let raw = &src_content[it.full_start_byte..it.end_byte];
        let is_struct_used_outside = it.kind == "struct"
            && (min_needed[i] > TargetVisibility::Private || indirect_structs.contains(&it.name));
        let accessed_for_item = if is_struct_used_outside {
            field_accesses.get(&it.name)
        } else {
            None
        };
        let field_min = if min_needed[i] > TargetVisibility::Private {
            min_needed[i]
        } else {
            TargetVisibility::PubSuper
        };
        let res = promote_item_and_struct_fields(
            raw,
            it,
            min_needed[i],
            explicit,
            accessed_for_item,
            field_min,
        );
        moved_blocks.push(res.block);
        effective_visibilities.push(res.item_new_visibility);
        promoted_entries.extend(res.promoted_entries);
        skipped_fields.extend(res.skipped_fields);
        warnings.extend(res.warnings);
    }

    BatchPromotionOutput {
        moved_blocks,
        effective_visibilities,
        promoted_entries,
        skipped_fields,
        warnings,
    }
}
