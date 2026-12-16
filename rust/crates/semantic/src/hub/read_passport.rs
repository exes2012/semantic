use std::collections::HashSet;
use std::path::Path;

use crate::investigate::views::try_inspect_cached_index;
use crate::investigate::{
    is_stop_name, normalize_ident, Def, DefKind, FactIndex, Occ, OccKind, ReceiverHint,
};

const MAX_PASSPORT_BYTES: usize = 700;

/// Builds a compact `PASSPORT <rel> (<N> lines): ...` summary from the cached `FactIndex`
/// without triggering a synchronous workspace rebuild if the index is not yet built.
pub(super) fn build_file_passport(
    root: &Path,
    rel_file: &str,
    total_lines: usize,
    exclude_tests: bool,
) -> Option<String> {
    try_inspect_cached_index(root, |index| {
        render_passport_from_index(index, rel_file, total_lines, exclude_tests)
    })
    .flatten()
}

/// Builds `entry points: ...` and `config keys: ...` header lines for `view="outline"`
/// from the cached `FactIndex` without synchronously building it if missing.
pub(super) fn build_outline_header_extras(
    root: &Path,
    rel_file: &str,
    exclude_tests: bool,
    max_bytes: usize,
) -> Option<String> {
    try_inspect_cached_index(root, |index| {
        render_outline_extras_from_index(index, rel_file, exclude_tests, max_bytes)
    })
    .flatten()
}

fn collect_file_defs<'a>(
    index: &'a FactIndex,
    rel_file: &str,
    exclude_tests: bool,
) -> Vec<&'a Def> {
    let mut file_defs: Vec<&Def> = index
        .defs()
        .iter()
        .filter(|d| d.file == rel_file && (!exclude_tests || !d.test))
        .collect();
    #[cfg(windows)]
    if file_defs.is_empty() {
        file_defs = index
            .defs()
            .iter()
            .filter(|d| d.file.eq_ignore_ascii_case(rel_file) && (!exclude_tests || !d.test))
            .collect();
    }
    file_defs
}

fn collect_entry_point_labels(index: &FactIndex, file_defs: &[&Def]) -> Vec<String> {
    let method_names: HashSet<&str> = file_defs
        .iter()
        .filter(|d| d.kind == DefKind::Method)
        .map(|d| d.name.as_str())
        .collect();
    let mut entry_points: Vec<(&Def, usize, usize)> = file_defs
        .iter()
        .copied()
        .filter(|d| {
            d.is_pub
                && !d.test
                && (matches!(d.kind, DefKind::Fn | DefKind::Method | DefKind::Macro)
                    || (matches!(d.kind, DefKind::Struct | DefKind::Class | DefKind::Record)
                        && !method_names.contains(d.name.as_str())))
        })
        .filter_map(|d| {
            let callers = count_def_callers(index, d, true);
            if callers > 0 {
                let span = d.end_line.saturating_sub(d.line).saturating_add(1);
                Some((d, callers, span))
            } else {
                None
            }
        })
        .collect();
    entry_points.sort_by(|(da, ca, spa), (db, cb, spb)| {
        cb.cmp(ca)
            .then_with(|| spb.cmp(spa))
            .then_with(|| da.line.cmp(&db.line))
    });
    entry_points
        .into_iter()
        .take(5)
        .map(|(d, callers, _)| format!("{}({callers})", display_def_name(d)))
        .collect()
}

fn render_outline_extras_from_index(
    index: &FactIndex,
    rel_file: &str,
    exclude_tests: bool,
    max_bytes: usize,
) -> Option<String> {
    let file_defs = collect_file_defs(index, rel_file, exclude_tests);
    if file_defs.is_empty() {
        return None;
    }
    let entry_labels = collect_entry_point_labels(index, &file_defs);
    let cfg_labels = collect_file_config_keys(index, &file_defs);

    let entry_line = join_capped_section("entry points: ", &entry_labels, max_bytes.min(320));
    let remaining = max_bytes.saturating_sub(if entry_line.is_empty() {
        0
    } else {
        entry_line.len() + 1
    });
    let cfg_line = join_capped_section("config keys: ", &cfg_labels, remaining.min(180));

    match (entry_line.is_empty(), cfg_line.is_empty()) {
        (true, true) => None,
        (false, true) => Some(entry_line),
        (true, false) => Some(cfg_line),
        (false, false) => Some(format!("{entry_line}\n{cfg_line}")),
    }
}

fn render_passport_from_index(
    index: &FactIndex,
    rel_file: &str,
    total_lines: usize,
    exclude_tests: bool,
) -> Option<String> {
    let file_defs = collect_file_defs(index, rel_file, exclude_tests);
    let def_count = file_defs.len();
    let head = format!("PASSPORT {rel_file} ({total_lines} lines): defs {def_count}");
    if head.len() > MAX_PASSPORT_BYTES {
        return None;
    }

    let mut top_cands: Vec<&Def> = file_defs
        .iter()
        .copied()
        .filter(|d| {
            !matches!(d.kind, DefKind::Field | DefKind::Variant)
                && (d.kind != DefKind::Property || d.end_line > d.line)
        })
        .collect();
    if top_cands.is_empty() {
        top_cands = file_defs.clone();
    }

    let mut scored_top: Vec<(&Def, usize, usize)> = top_cands
        .into_iter()
        .map(|d| {
            let span = d.end_line.saturating_sub(d.line).saturating_add(1);
            let callers = count_def_callers(index, d, false);
            let score = callers.saturating_mul(25).saturating_add(span);
            (d, score, span)
        })
        .collect();
    scored_top.sort_by(|(da, sa, spa), (db, sb, spb)| {
        sb.cmp(sa)
            .then_with(|| da.test.cmp(&db.test))
            .then_with(|| spb.cmp(spa))
            .then_with(|| da.line.cmp(&db.line))
    });
    let top_labels: Vec<String> = scored_top
        .into_iter()
        .take(10)
        .map(|(d, _, _)| {
            let name = display_def_name(d);
            if d.end_line > d.line {
                format!("{name} L{}-{}", d.line, d.end_line)
            } else {
                format!("{name} L{}", d.line)
            }
        })
        .collect();

    let entry_labels = collect_entry_point_labels(index, &file_defs);
    let cfg_labels = collect_file_config_keys(index, &file_defs);

    let avail_after_head = MAX_PASSPORT_BYTES.saturating_sub(head.len());
    let entry_cap = avail_after_head.min(240);
    let entry_str = join_capped_section(" | entry points: ", &entry_labels, entry_cap);
    let cfg_cap = avail_after_head
        .saturating_sub(entry_str.len())
        .min(140);
    let cfg_str = join_capped_section(" | config keys: ", &cfg_labels, cfg_cap);
    let top_budget = avail_after_head.saturating_sub(entry_str.len() + cfg_str.len());
    let top_str = join_capped_section(" | top: ", &top_labels, top_budget);

    let mut passport = format!("{head}{top_str}{entry_str}{cfg_str}");
    if passport.len() > MAX_PASSPORT_BYTES {
        passport = format!("{head}{top_str}{entry_str}");
        if passport.len() > MAX_PASSPORT_BYTES {
            passport = format!("{head}{top_str}");
        }
        if passport.len() > MAX_PASSPORT_BYTES {
            passport = head;
        }
    }
    Some(passport)
}

fn join_capped_section(prefix: &str, items: &[String], max_bytes: usize) -> String {
    if items.is_empty() || max_bytes <= prefix.len() {
        return String::new();
    }
    let avail = max_bytes - prefix.len();
    let mut joined = String::new();
    for (idx, item) in items.iter().enumerate() {
        let sep = if idx == 0 { "" } else { ", " };
        if joined.len() + sep.len() + item.len() > avail {
            break;
        }
        joined.push_str(sep);
        joined.push_str(item);
    }
    if joined.is_empty() {
        String::new()
    } else {
        format!("{prefix}{joined}")
    }
}

fn display_def_name(d: &Def) -> &str {
    if d.qualified.is_empty() {
        d.name.as_str()
    } else {
        d.qualified.as_str()
    }
}

fn files_equal(a: &str, b: &str) -> bool {
    #[cfg(windows)]
    {
        a.eq_ignore_ascii_case(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn count_def_callers(index: &FactIndex, def: &Def, other_files_only: bool) -> usize {
    let lookup_name;
    let (name, kinds): (&str, &[OccKind]) = match def.kind {
        DefKind::Macro => {
            lookup_name = format!("{}!", def.name);
            (lookup_name.as_str(), &[OccKind::Call])
        }
        DefKind::Fn | DefKind::Method => (def.name.as_str(), &[OccKind::Call]),
        DefKind::Struct | DefKind::Class | DefKind::Record => {
            (def.name.as_str(), &[OccKind::Construct, OccKind::TypeUse])
        }
        DefKind::Enum | DefKind::Trait | DefKind::Interface | DefKind::TypeAlias => {
            (def.name.as_str(), &[OccKind::TypeUse, OccKind::Pattern])
        }
        _ => (def.name.as_str(), &[OccKind::FieldRead, OccKind::FieldWrite]),
    };

    let mut callers: HashSet<u32> = HashSet::new();
    for occ in index.occurrences_of_name(name, kinds) {
        if occ.test {
            continue;
        }
        if other_files_only && files_equal(&occ.file, &def.file) {
            continue;
        }
        if !occ_matches_def(occ, def) {
            continue;
        }
        callers.insert(occ.enclosing_def);
    }
    callers.len()
}

fn occ_matches_def(occ: &Occ, def: &Def) -> bool {
    if is_stop_name(&def.name) {
        let Some(container) = def.container.as_deref() else {
            return false;
        };
        if let Some(ReceiverHint::Exact(ty)) = occ.receiver_hint.as_deref() {
            return ty.eq_ignore_ascii_case(container);
        }
        if !occ.is_method_call {
            if let Some(ref q) = occ.qualifier {
                return qualifier_tail(q).eq_ignore_ascii_case(container);
            }
        }
        return false;
    }

    if let Some(ReceiverHint::Exact(ty)) = occ.receiver_hint.as_deref() {
        if let Some(container) = def.container.as_deref() {
            if !ty.eq_ignore_ascii_case(container) {
                return false;
            }
        }
    }

    if !occ.is_method_call {
        if let Some(ref q) = occ.qualifier {
            let q_last = qualifier_tail(q);
            if let Some(container) = def.container.as_deref() {
                if !q_last.is_empty() && !q_last.eq_ignore_ascii_case(container) {
                    return false;
                }
            }
        }
    }

    if def.kind == DefKind::Fn && def.file.ends_with(".rs") && occ.is_method_call {
        return false;
    }

    true
}

fn qualifier_tail(raw: &str) -> &str {
    let clean = raw.split('<').next().unwrap_or(raw).trim();
    clean
        .rsplit("::")
        .next()
        .unwrap_or(clean)
        .rsplit('.')
        .next()
        .unwrap_or(clean)
        .trim()
}

fn collect_file_config_keys(index: &FactIndex, file_defs: &[&Def]) -> Vec<String> {
    let mut keys = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for want_key_arg in [true, false] {
        for d in file_defs {
            for occ in index.occurrences_in(d.id) {
                if occ.kind != OccKind::Literal || (want_key_arg && !occ.key_arg) {
                    continue;
                }
                if is_stop_name(&occ.name) {
                    continue;
                }
                let norm = normalize_ident(&occ.name);
                if norm.len() < 2 {
                    continue;
                }
                push_config_matches(index, &norm, &mut seen, &mut keys);
                if keys.len() >= 3 {
                    return keys;
                }
            }
        }
    }

    for d in file_defs {
        if !matches!(
            d.kind,
            DefKind::Const | DefKind::Static | DefKind::Field | DefKind::Property
        ) {
            continue;
        }
        let norm = normalize_ident(&d.name);
        if norm.len() < 4 || is_stop_name(&d.name) || is_manifest_noise_key(&norm) {
            continue;
        }
        push_config_matches(index, &norm, &mut seen, &mut keys);
        if keys.len() >= 3 {
            return keys;
        }
    }

    keys
}

fn push_config_matches(
    index: &FactIndex,
    norm: &str,
    seen: &mut HashSet<String>,
    keys: &mut Vec<String>,
) {
    for tok in index.config_tokens(norm) {
        let label = if tok.key_path.is_empty() {
            tok.token.clone()
        } else {
            tok.key_path.clone()
        };
        if seen.insert(label.to_ascii_lowercase()) {
            keys.push(label);
            if keys.len() >= 3 {
                return;
            }
        }
    }
}

fn is_manifest_noise_key(norm: &str) -> bool {
    matches!(
        norm,
        "name"
            | "version"
            | "edition"
            | "description"
            | "authors"
            | "license"
            | "repository"
            | "homepage"
            | "keywords"
            | "categories"
            | "dependencies"
            | "dev_dependencies"
            | "build_dependencies"
            | "workspace"
            | "package"
            | "members"
            | "resolver"
    )
}
