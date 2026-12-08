use std::sync::OnceLock;

use regex::Regex;

use crate::protocol::byte_col_to_utf16;

/// One parsed top-level or impl-member Rust declaration with exact line bounds and identifier column.
#[derive(Debug, Clone)]
pub struct RustDeclaration {
    pub kind: String,
    pub name: String,
    pub container: Option<String>,
    pub signature: String,
    /// 1-based start line.
    pub start_line: usize,
    /// 1-based end line (inclusive).
    pub end_line: usize,
    /// 0-based UTF-16 column of the declaration identifier on `start_line`.
    pub name_column: u32,
    /// Full list of struct fields or enum variants (NO silent cap!).
    pub members: Option<Vec<String>>,
}

fn decl_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:default\s+)?(?:async\s+)?(?:const\s+)?(?:unsafe\s+)?(?:extern\s+(?:"[^"]*"\s+)?)?(?P<kind>fn|struct|enum|trait|mod|type|const|static|macro_rules!)\s+(?P<name>[A-Za-z_][A-Za-z0-9_]*)"#,
        )
        .expect("valid decl regex")
    })
}

fn impl_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(?:unsafe\s+)?impl(?:\s*<|\s+)").expect("valid impl regex"))
}

fn field_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:pub(?:\([^)]*\))?\s+)?(?P<name>[A-Za-z_][A-Za-z0-9_]*)\s*:\s*(?P<ty>.+)$")
            .expect("valid field regex")
    })
}

fn variant_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?P<name>[A-Za-z_][A-Za-z0-9_]*)\b").expect("valid variant regex"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    Mod,
    Impl,
    Trait,
}

/// Parses declarations from Rust source text with exact brace-matched line ranges
/// and complete (uncapped) struct fields / enum variants, including arbitrarily nested `mod` blocks.
pub fn parse_declarations(content: &str) -> Vec<RustDeclaration> {
    let normalized = content.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let depths = compute_line_start_depths(&lines);

    let mut results = Vec::new();
    let mut scope_stack: Vec<(ScopeKind, String, i32)> = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        let depth = depths[idx];
        while let Some(&(_, _, close_depth)) = scope_stack.last() {
            if depth <= close_depth {
                scope_stack.pop();
            } else {
                break;
            }
        }

        let trimmed = line.trim();
        if is_skippable_line(trimmed) {
            continue;
        }

        // Only parse items at the current module/impl/trait declaration level (never inside fn bodies).
        let expected_depth = scope_stack.len() as i32;
        if depth > expected_depth {
            continue;
        }

        let inside_impl_or_trait = scope_stack
            .last()
            .is_some_and(|(k, _, _)| matches!(k, ScopeKind::Impl | ScopeKind::Trait));

        if !inside_impl_or_trait {
            if let Some((impl_decl, impl_target)) = try_parse_impl(&lines, idx) {
                let push_scope = if impl_decl.end_line > impl_decl.start_line
                    && lines[idx..impl_decl.end_line].iter().any(|l| l.contains('{'))
                {
                    Some((ScopeKind::Impl, impl_target, depth))
                } else {
                    None
                };
                results.push(impl_decl);
                if let Some(entry) = push_scope {
                    scope_stack.push(entry);
                }
                continue;
            }
        }

        let container = scope_stack
            .iter()
            .rev()
            .find(|(k, _, _)| matches!(k, ScopeKind::Impl | ScopeKind::Trait))
            .map(|(_, target, _)| target.clone());

        if let Some(item) = try_parse_item(&lines, idx, container) {
            let push_scope = if matches!(item.kind.as_str(), "mod" | "trait")
                && item.end_line > item.start_line
                && lines[idx..item.end_line].iter().any(|l| l.contains('{'))
            {
                let sk = if item.kind == "mod" {
                    ScopeKind::Mod
                } else {
                    ScopeKind::Trait
                };
                Some((sk, item.name.clone(), depth))
            } else {
                None
            };
            results.push(item);
            if let Some(entry) = push_scope {
                scope_stack.push(entry);
            }
        }
    }

    results
}

/// Finds the best matching declaration in a file by bare or qualified name
/// (e.g. `emit_hatch` or `DisplayList::push`).
pub fn find_by_name<'a>(
    declarations: &'a [RustDeclaration],
    name: &str,
) -> Option<&'a RustDeclaration> {
    let wanted = name.trim();
    if let Some(sep) = wanted.rfind("::") {
        let owner = wanted[..sep].trim();
        let member = wanted[sep + 2..].trim();
        // Exact container match first
        if let Some(exact) = declarations.iter().find(|d| {
            d.name == member
                && d.container
                    .as_deref()
                    .is_some_and(|c| c == owner || c.ends_with(&format!("::{owner}")))
        }) {
            return Some(exact);
        }
        // Substring container match next (e.g. `Trait for Type`)
        if let Some(scoped) = declarations.iter().find(|d| {
            d.name == member
                && d.container
                    .as_deref()
                    .is_some_and(|c| c.contains(owner))
        }) {
            return Some(scoped);
        }
        // Fallback to bare member name
        if let Some(d) = declarations.iter().find(|d| d.name == member) {
            return Some(d);
        }
        return declarations
            .iter()
            .find(|d| d.name.eq_ignore_ascii_case(member));
    }

    declarations
        .iter()
        .find(|d| d.name == wanted)
        .or_else(|| {
            declarations
                .iter()
                .find(|d| d.name.eq_ignore_ascii_case(wanted))
        })
}

/// Finds the innermost declaration covering 1-based `line`.
pub fn find_at_line(declarations: &[RustDeclaration], line: usize) -> Option<&RustDeclaration> {
    declarations
        .iter()
        .filter(|d| line >= d.start_line && line <= d.end_line)
        .min_by_key(|d| d.end_line.saturating_sub(d.start_line))
}

/// Returns true if 1-based `line` in `content` is a `use` / `pub use` re-export
/// (including lines inside a multi-line `pub use foo::{ ... };` import block).
pub fn is_reexport_line(content: &str, line_1based: usize) -> bool {
    if line_1based == 0 {
        return false;
    }
    let lines: Vec<&str> = content.lines().collect();
    if line_1based > lines.len() {
        return false;
    }
    let idx = line_1based - 1;
    let trimmed = strip_line_comment(lines[idx]).trim();
    if starts_with_use_keyword(trimmed) {
        return true;
    }

    // Check up to 30 lines upwards for an unclosed multi-line `use ... {` block.
    let mut brace_balance = 0i32;
    let start_scan = idx.saturating_sub(30);
    for prev_idx in (start_scan..idx).rev() {
        let prev = strip_line_comment(lines[prev_idx]).trim();
        if prev.ends_with(';') {
            return false;
        }
        for ch in prev.chars().rev() {
            match ch {
                '}' => brace_balance += 1,
                '{' => brace_balance -= 1,
                _ => {}
            }
        }
        if brace_balance < 0 && starts_with_use_keyword(prev) {
            return true;
        }
    }
    false
}

fn starts_with_use_keyword(trimmed: &str) -> bool {
    if trimmed.starts_with("use ") || trimmed.starts_with("pub use ") {
        return true;
    }
    if trimmed.starts_with("pub(") {
        if let Some(close) = trimmed.find(')') {
            let rest = trimmed[close + 1..].trim_start();
            return rest.starts_with("use ");
        }
    }
    false
}

/// Extracts all struct fields or enum variants from lines `[start_line_1based..=end_line_1based]`.
/// Exposed so semantic LSP `signature`/`members` views can also extract complete uncapped fields!
pub fn extract_members_in_range(
    content: &str,
    kind: &str,
    start_line_1based: usize,
    end_line_1based: usize,
) -> Option<Vec<String>> {
    let normalized = content.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    if lines.is_empty() || start_line_1based == 0 {
        return None;
    }
    let start_idx = (start_line_1based - 1).min(lines.len() - 1);
    let end_idx = end_line_1based
        .saturating_sub(1)
        .min(lines.len() - 1);

    match kind {
        "struct" => extract_struct_fields(&lines, start_idx, end_idx),
        "enum" => extract_enum_variants(&lines, start_idx, end_idx),
        _ => None,
    }
}

/// Extracts a compact header signature starting at 1-based `start_line_1based`.
pub fn extract_header_at_line(content: &str, start_line_1based: usize) -> Option<String> {
    let normalized = content.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    if start_line_1based == 0 || start_line_1based > lines.len() {
        return None;
    }
    let (header, _) = collect_header(&lines, start_line_1based - 1);
    let compact = compact_header(&header);
    (!compact.is_empty()).then_some(compact)
}

/// Finds the 1-based `(start_line, end_line)` brace-matched range for a declaration or `impl` block
/// starting at or near 1-based `line_1based`, working at ANY nesting depth (including function-local `impl`s).
pub fn extract_block_range_at_line(content: &str, line_1based: usize) -> (usize, usize) {
    let normalized = content.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    if lines.is_empty() {
        return (1, 1);
    }
    let idx = line_1based.saturating_sub(1).min(lines.len() - 1);
    let start_idx = find_header_start_idx(&lines, idx);
    let (_, header_end) = collect_header(&lines, start_idx);
    let end_line = find_block_end_line(&lines, start_idx, header_end);
    (start_idx + 1, end_line.max(start_idx + 1))
}

/// Checks whether 1-based `line_1based` sits inside a trait implementation header `impl ... <trait_name> ... for ...`.
/// Returns the 1-based start line of that `impl` header if so (excluding inherent impls and generic bounds like `impl<T: Trait> Other for X`).
pub fn find_trait_impl_header_line(
    content: &str,
    line_1based: usize,
    trait_name: &str,
) -> Option<usize> {
    if line_1based == 0 || trait_name.is_empty() {
        return None;
    }
    let normalized = content.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    if line_1based > lines.len() {
        return None;
    }
    let idx = line_1based - 1;
    let start_idx = find_impl_start_idx(&lines, idx)?;
    let (header, header_end) = collect_header(&lines, start_idx);
    if idx > header_end {
        return None;
    }
    let compact = compact_header(&header);
    if !impl_regex().is_match(&compact) {
        return None;
    }
    let after_impl = strip_impl_prefix(&compact);
    let (trait_part, _for_part) = after_impl.split_once(" for ")?;
    let clean_trait = trait_part
        .trim()
        .trim_start_matches('!')
        .trim();
    let without_generics = match clean_trait.find('<') {
        Some(pos) => clean_trait[..pos].trim(),
        None => clean_trait,
    };
    let last_segment = without_generics
        .rsplit("::")
        .next()
        .unwrap_or(without_generics)
        .trim();
    if last_segment == trait_name {
        Some(start_idx + 1)
    } else {
        None
    }
}

fn find_impl_start_idx(lines: &[&str], idx: usize) -> Option<usize> {
    if impl_regex().is_match(strip_line_comment(lines[idx])) {
        return Some(idx);
    }
    let min_idx = idx.saturating_sub(4);
    for cand in (min_idx..idx).rev() {
        let stripped = strip_line_comment(lines[cand]);
        if stripped.contains('{') || stripped.contains(';') {
            return None;
        }
        if impl_regex().is_match(stripped) {
            return Some(cand);
        }
    }
    None
}

fn find_header_start_idx(lines: &[&str], idx: usize) -> usize {
    let cur = strip_line_comment(lines[idx]);
    if impl_regex().is_match(cur) || decl_regex().is_match(cur) {
        return idx;
    }
    let min_idx = idx.saturating_sub(4);
    for cand in (min_idx..idx).rev() {
        let stripped = strip_line_comment(lines[cand]);
        if stripped.contains('{') || stripped.contains(';') {
            break;
        }
        if impl_regex().is_match(stripped) || decl_regex().is_match(stripped) {
            return cand;
        }
    }
    idx
}

fn is_skippable_line(trimmed: &str) -> bool {
    trimmed.is_empty()
        || trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || trimmed.starts_with('#')
}

fn try_parse_impl(lines: &[&str], idx: usize) -> Option<(RustDeclaration, String)> {
    if !impl_regex().is_match(lines[idx]) {
        return None;
    }
    let (header, header_end) = collect_header(lines, idx);
    let end_line = find_block_end_line(lines, idx, header_end);
    let target = extract_impl_target(&header);
    let name_col = lines[idx]
        .find(&target)
        .map(|b| byte_col_to_utf16(lines[idx], b))
        .unwrap_or(0);
    let decl = RustDeclaration {
        kind: "impl".to_string(),
        name: target.clone(),
        container: None,
        signature: compact_header(&header),
        start_line: idx + 1,
        end_line,
        name_column: name_col,
        members: None,
    };
    Some((decl, target))
}

fn try_parse_item(
    lines: &[&str],
    idx: usize,
    container: Option<String>,
) -> Option<RustDeclaration> {
    let caps = decl_regex().captures(lines[idx])?;
    let kind = caps.name("kind")?.as_str().to_string();
    let name_match = caps.name("name")?;
    let name = name_match.as_str().to_string();
    let name_column = byte_col_to_utf16(lines[idx], name_match.start());

    let (header, header_end) = collect_header(lines, idx);
    let end_line = find_block_end_line(lines, idx, header_end);

    let members = match kind.as_str() {
        "struct" => extract_struct_fields(lines, idx, end_line.saturating_sub(1)),
        "enum" => extract_enum_variants(lines, idx, end_line.saturating_sub(1)),
        _ => None,
    };

    Some(RustDeclaration {
        kind,
        name,
        container,
        signature: compact_header(&header),
        start_line: idx + 1,
        end_line,
        name_column,
        members,
    })
}

fn collect_header(lines: &[&str], start_idx: usize) -> (String, usize) {
    let mut parts = Vec::new();
    let mut header_end = start_idx;
    let limit = (start_idx + 16).min(lines.len().saturating_sub(1));
    for (i, line) in lines.iter().enumerate().take(limit + 1).skip(start_idx) {
        let part = strip_line_comment(line).trim();
        if !part.is_empty() {
            parts.push(part);
        }
        header_end = i;
        if part.contains('{') || part.contains(';') {
            break;
        }
    }
    (parts.join(" "), header_end)
}

fn compact_header(header: &str) -> String {
    let trimmed = match header.find('{') {
        Some(brace) => header[..brace].trim(),
        None => header.trim_end_matches(';').trim(),
    };
    if trimmed.len() > 240 {
        let mut end = 237;
        while !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &trimmed[..end])
    } else {
        trimmed.to_string()
    }
}

fn extract_impl_target(header: &str) -> String {
    let compact = compact_header(header);
    let tail = if let Some(for_idx) = compact.find(" for ") {
        compact[for_idx + 5..].trim()
    } else {
        strip_impl_prefix(&compact)
    };
    let tail = match tail.find(" where ") {
        Some(w) => tail[..w].trim(),
        None => tail,
    };
    match tail.find('<') {
        Some(g) => tail[..g].trim().to_string(),
        None => tail.trim().to_string(),
    }
}

fn strip_impl_prefix(compact: &str) -> &str {
    let mut s = compact.trim();
    if let Some(rest) = s.strip_prefix("unsafe ") {
        s = rest.trim_start();
    }
    if let Some(rest) = s.strip_prefix("impl") {
        s = rest.trim_start();
    }
    if s.starts_with('<') {
        let mut depth = 0i32;
        for (i, ch) in s.char_indices() {
            match ch {
                '<' => depth += 1,
                '>' => {
                    depth -= 1;
                    if depth == 0 {
                        return s[i + 1..].trim_start();
                    }
                }
                _ => {}
            }
        }
    }
    s
}

#[derive(Default)]
struct BraceScanState {
    depth: i32,
    saw_brace: bool,
    block_comment_depth: u32,
    in_string: bool,
    raw_string_hashes: Option<usize>,
}

fn scan_braces(line: &str, state: &mut BraceScanState) {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        // Inside raw string literal r#"..."#
        if let Some(hashes) = state.raw_string_hashes {
            if bytes[i] == b'"' && i + hashes < len && bytes[i + 1..=i + hashes].iter().all(|&b| b == b'#') {
                state.raw_string_hashes = None;
                i += 1 + hashes;
            } else {
                i += 1;
            }
            continue;
        }

        // Inside nested /* ... */ block comment
        if state.block_comment_depth > 0 {
            if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                state.block_comment_depth += 1;
                i += 2;
            } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                state.block_comment_depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }

        // Inside regular string literal "..."
        if state.in_string {
            if bytes[i] == b'\\' {
                i += 2;
            } else if bytes[i] == b'"' {
                state.in_string = false;
                i += 1;
            } else {
                i += 1;
            }
            continue;
        }

        // Line comment
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            break;
        }
        // Block comment open
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            state.block_comment_depth += 1;
            i += 2;
            continue;
        }
        // Raw string open: r"...", r#"..."#, br#"..."#
        if (bytes[i] == b'r' || (bytes[i] == b'b' && i + 1 < len && bytes[i + 1] == b'r'))
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            let r_pos = if bytes[i] == b'b' { i + 1 } else { i };
            let mut j = r_pos + 1;
            let mut hashes = 0;
            while j < len && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                state.raw_string_hashes = Some(hashes);
                i = j + 1;
                continue;
            }
        }
        // Char literal like '{', '}', '\'', '\\' (distinguished from lifetime `'a`)
        if bytes[i] == b'\'' {
            if i + 2 < len && bytes[i + 1] != b'\\' && bytes[i + 2] == b'\'' {
                i += 3;
                continue;
            }
            if i + 3 < len && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                i += 4;
                continue;
            }
        }
        // Regular string open
        if bytes[i] == b'"' {
            state.in_string = true;
            i += 1;
            continue;
        }

        if bytes[i] == b'{' {
            state.depth += 1;
            state.saw_brace = true;
        } else if bytes[i] == b'}' {
            state.depth -= 1;
        }
        i += 1;
    }
}

fn find_block_end_line(lines: &[&str], start_idx: usize, header_end_idx: usize) -> usize {
    let mut state = BraceScanState::default();
    for (i, line) in lines.iter().enumerate().skip(start_idx) {
        scan_braces(line, &mut state);
        if state.saw_brace && state.depth <= 0 {
            return i + 1;
        }
        if !state.saw_brace && i >= header_end_idx && strip_line_comment(line).contains(';') {
            return i + 1;
        }
    }
    lines.len()
}

fn compute_line_start_depths(lines: &[&str]) -> Vec<i32> {
    let mut depths = Vec::with_capacity(lines.len());
    let mut state = BraceScanState::default();
    for line in lines {
        depths.push(state.depth);
        scan_braces(line, &mut state);
        if state.depth < 0 {
            state.depth = 0;
        }
    }
    depths
}

/// Extracts ALL struct fields (no 40-field silent cap!). Supports named structs and tuple structs.
fn extract_struct_fields(lines: &[&str], start_idx: usize, end_idx: usize) -> Option<Vec<String>> {
    // Handle single-line or multi-line tuple struct: `pub struct Foo(pub i32, String);`
    let joined_header = lines[start_idx..=end_idx.min(lines.len() - 1)].join(" ");
    if !joined_header.contains('{') {
        if let (Some(open), Some(close)) = (joined_header.find('('), joined_header.rfind(')')) {
            if close > open + 1 {
                let inner = &joined_header[open + 1..close];
                let tuple_fields: Vec<String> = split_top_level_commas(inner)
                    .into_iter()
                    .enumerate()
                    .filter_map(|(i, part)| {
                        let t = part.trim();
                        if t.is_empty() {
                            None
                        } else {
                            Some(format!("{i}: {t}"))
                        }
                    })
                    .collect();
                if !tuple_fields.is_empty() {
                    return Some(tuple_fields);
                }
            }
        }
        return None;
    }

    if end_idx <= start_idx {
        // Inline braced struct on a single line: `struct Pt { x: f64, y: f64 }`
        let line = strip_line_comment(lines[start_idx]);
        if let (Some(open), Some(close)) = (line.find('{'), line.rfind('}')) {
            if close > open + 1 {
                let mut inline_fields = Vec::new();
                for part in split_top_level_commas(&line[open + 1..close]) {
                    let trimmed = part.trim();
                    if let Some(caps) = field_regex().captures(trimmed) {
                        inline_fields.push(format!(
                            "{}: {}",
                            caps["name"].trim(),
                            caps["ty"].trim_end_matches(',').trim()
                        ));
                    }
                }
                return (!inline_fields.is_empty()).then_some(inline_fields);
            }
        }
        return None;
    }

    let mut fields = Vec::new();
    let mut brace_state = BraceScanState::default();
    let mut i = start_idx;
    // Advance until opening `{` of struct body.
    while i <= end_idx && !brace_state.saw_brace {
        scan_braces(lines[i], &mut brace_state);
        i += 1;
    }

    while i < end_idx {
        let depth_before = brace_state.depth;
        scan_braces(lines[i], &mut brace_state);
        if depth_before != 1 {
            i += 1;
            continue;
        }
        let trimmed = strip_line_comment(lines[i]).trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('}') {
            i += 1;
            continue;
        }
        if let Some(caps) = field_regex().captures(trimmed) {
            let name = caps["name"].trim().to_string();
            let mut ty = caps["ty"].trim().to_string();
            // Collect continuation lines if the field type spans multiple lines (e.g. unclosed `<` or `(`).
            while !is_balanced_field_type(&ty) && i + 1 < end_idx {
                i += 1;
                scan_braces(lines[i], &mut brace_state);
                let next_part = strip_line_comment(lines[i]).trim();
                if !next_part.is_empty() {
                    ty.push(' ');
                    ty.push_str(next_part);
                }
            }
            let clean_ty = ty.trim_end_matches(',').trim();
            fields.push(format!("{name}: {clean_ty}"));
        }
        i += 1;
    }

    (!fields.is_empty()).then_some(fields)
}

/// Extracts ALL enum variants (no 50-variant silent cap!).
fn extract_enum_variants(lines: &[&str], start_idx: usize, end_idx: usize) -> Option<Vec<String>> {
    if end_idx <= start_idx {
        let line = strip_line_comment(lines[start_idx]);
        if let (Some(open), Some(close)) = (line.find('{'), line.rfind('}')) {
            if close > open + 1 {
                let vars: Vec<String> = split_top_level_commas(&line[open + 1..close])
                    .into_iter()
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty() && variant_regex().is_match(p))
                    .collect();
                return (!vars.is_empty()).then_some(vars);
            }
        }
        return None;
    }

    let mut variants = Vec::new();
    let mut brace_state = BraceScanState::default();
    let mut i = start_idx;
    while i <= end_idx && !brace_state.saw_brace {
        scan_braces(lines[i], &mut brace_state);
        i += 1;
    }

    while i < end_idx {
        let depth_before = brace_state.depth;
        scan_braces(lines[i], &mut brace_state);
        if depth_before != 1 {
            i += 1;
            continue;
        }
        let trimmed = strip_line_comment(lines[i]).trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('}') {
            i += 1;
            continue;
        }
        if variant_regex().is_match(trimmed) {
            let raw = trimmed.trim_end_matches(',').trim();
            variants.push(raw.to_string());
        }
        i += 1;
    }

    (!variants.is_empty()).then_some(variants)
}

fn is_balanced_field_type(s: &str) -> bool {
    let mut angle = 0i32;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    for ch in s.chars() {
        match ch {
            '<' => angle += 1,
            '>' => angle -= 1,
            '(' => paren += 1,
            ')' => paren -= 1,
            '[' => bracket += 1,
            ']' => bracket -= 1,
            _ => {}
        }
    }
    angle <= 0 && paren <= 0 && bracket <= 0
}

fn split_top_level_commas(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    for (i, ch) in input.char_indices() {
        match ch {
            '<' | '(' | '[' | '{' => depth += 1,
            '>' | ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(&input[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if start <= input.len() {
        parts.push(&input[start..]);
    }
    parts
}

pub fn strip_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_str = false;
    let mut i = 0;
    while i < bytes.len() {
        if in_str {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                in_str = false;
            }
        } else {
            if bytes[i] == b'"' {
                in_str = true;
            } else if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                return &line[..i];
            }
        }
        i += 1;
    }
    line
}
