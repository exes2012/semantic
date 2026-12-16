use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use rust_backend::build_log::{artifacts_dir, is_valid_log_id, next_log_id};

use crate::types::AgentResult;

const MAX_ARTIFACTS_TO_KEEP: usize = 200;
const MAX_ARTIFACT_AGE_SECS: u64 = 14 * 24 * 3600;
const MAX_INVESTIGATION_ARTIFACT_BYTES: usize = 256 * 1024;
const MAX_READ_ARTIFACT_BYTES: u64 = 1024 * 1024;
const DEFAULT_READ_BUDGET: usize = 8_500;
const MAX_READ_BUDGET: usize = 32_000;
const CLIP_SOURCE_LINE_CHARS: usize = 220;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedInvestigationTarget {
    pub id: String,
    pub handle: String,
    pub evidence_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateRecord {
    pub label: String,
    pub kind: String,
    pub file: String,
    pub line: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedTargetRecord {
    pub target: String,
    pub resolved: bool,
    pub candidates: Vec<CandidateRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceRecord {
    pub id: String,
    pub kind: String,
    pub confidence: String,
    pub label: String,
    pub file: String,
    pub line: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_context: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InvestigationArtifact {
    pub id: String,
    pub handle: String,
    pub view: String,
    pub targets: Vec<String>,
    pub resolved_candidates: Vec<ResolvedTargetRecord>,
    pub evidence: Vec<EvidenceRecord>,
    #[serde(default)]
    pub omitted_evidence: usize,
}

/// Returns `true` when `raw` looks like an `artifact://investigation...` handle.
pub fn is_investigation_artifact_target(raw: &str) -> bool {
    let trimmed = raw.trim();
    strip_prefix_ci(trimmed, "artifact://investigation/").is_some()
        || trimmed.eq_ignore_ascii_case("artifact://investigation")
}

/// Parses `artifact://investigation/<id>[/E<n>]` while blocking path traversal and malformed IDs.
pub fn parse_investigation_artifact_target(raw: &str) -> Result<ParsedInvestigationTarget, String> {
    let trimmed = raw.trim();
    let Some(rest) = strip_prefix_ci(trimmed, "artifact://investigation/") else {
        return Err(format!(
            "Invalid investigation artifact handle '{trimmed}'. Expected 'artifact://investigation/<id>[/E<n>]'."
        ));
    };
    let rest = rest.trim_matches('/');
    if rest.is_empty() {
        return Err(format!(
            "Invalid investigation artifact handle '{trimmed}': missing artifact id."
        ));
    }
    let (id_part, evidence_id) = match rest.split_once('/') {
        Some((id, ev)) => {
            if ev.contains('/') {
                return Err(format!(
                    "Invalid investigation artifact handle '{trimmed}': unexpected extra '/'."
                ));
            }
            let ev_trimmed = ev.trim();
            let ev_norm = normalize_evidence_id(ev_trimmed).ok_or_else(|| {
                format!(
                    "Invalid evidence id '{ev_trimmed}' in '{trimmed}' (expected E1, E2, ...)."
                )
            })?;
            (id.trim(), Some(ev_norm))
        }
        None => (rest, None),
    };

    if !is_valid_log_id(id_part) {
        return Err(format!("Invalid investigation artifact id '{id_part}'."));
    }

    Ok(ParsedInvestigationTarget {
        id: id_part.to_string(),
        handle: format!("artifact://investigation/{id_part}"),
        evidence_id,
    })
}

/// Extracts `+-radius` lines of source context (1-based) from `root/rel_file`.
pub(crate) fn extract_source_window(
    root: &Path,
    rel_file: &str,
    center_line: usize,
    radius: usize,
    file_cache: &mut HashMap<String, Vec<String>>,
) -> Option<String> {
    if rel_file.is_empty() || center_line == 0 {
        return None;
    }
    if !file_cache.contains_key(rel_file) {
        let abs = root.join(rel_file.replace('\\', "/"));
        let lines = match fs::read_to_string(&abs) {
            Ok(text) => text.lines().map(ToString::to_string).collect(),
            Err(err) => {
                eprintln!(
                    "[investigate] failed to read snippet source '{}': {err}",
                    abs.display()
                );
                Vec::new()
            }
        };
        file_cache.insert(rel_file.to_string(), lines);
    }
    let lines = file_cache.get(rel_file)?;
    if lines.is_empty() {
        return None;
    }
    let start = center_line.saturating_sub(radius).max(1);
    let end = (center_line + radius).min(lines.len());
    if start > end {
        return None;
    }

    let mut out = String::new();
    for ln in start..=end {
        let marker = if ln == center_line { '>' } else { ' ' };
        let clipped = clip_chars(&lines[ln - 1], CLIP_SOURCE_LINE_CHARS);
        out.push_str(&format!("{marker} {ln:>5} | {clipped}\n"));
    }
    Some(out.trim_end_matches('\n').to_string())
}

/// Persists an investigation evidence bundle to the shared artifacts directory (bounded to 256 KB).
pub(crate) fn store_investigation_artifact(
    view: &str,
    targets: Vec<String>,
    resolved_candidates: Vec<ResolvedTargetRecord>,
    evidence: Vec<EvidenceRecord>,
) -> Result<String, String> {
    let dir = artifacts_dir();
    fs::create_dir_all(&dir).map_err(|e| {
        format!(
            "Failed to create investigation artifacts dir '{}': {e}",
            dir.display()
        )
    })?;
    prune_old_investigation_artifacts(&dir);

    let id = next_log_id();
    let handle = format!("artifact://investigation/{id}");
    let mut doc = InvestigationArtifact {
        id: id.clone(),
        handle: handle.clone(),
        view: view.to_string(),
        targets,
        resolved_candidates,
        evidence,
        omitted_evidence: 0,
    };

    let bytes = encode_bounded_artifact(&mut doc)?;
    let path = artifact_path(&dir, &id);
    fs::write(&path, bytes).map_err(|e| {
        format!(
            "Failed to write investigation artifact '{}': {e}",
            path.display()
        )
    })?;
    Ok(handle)
}

/// Reads an `artifact://investigation/<id>` map or `.../E<n>` evidence entry.
pub fn read_investigation_artifact(raw_target: &str, params: &Value) -> AgentResult {
    let parsed = match parse_investigation_artifact_target(raw_target) {
        Ok(p) => p,
        Err(msg) => return AgentResult::error(msg),
    };
    let path = artifact_path(&artifacts_dir(), &parsed.id);
    let doc = match load_artifact_file(&path, &parsed.handle) {
        Ok(d) => d,
        Err(msg) => return AgentResult::error(msg),
    };

    let char_budget = params
        .get("budget")
        .or_else(|| params.get("arguments").and_then(|a| a.get("budget")))
        .and_then(Value::as_u64)
        .map(|v| (v as usize).clamp(400, MAX_READ_BUDGET))
        .unwrap_or(DEFAULT_READ_BUDGET);

    if let Some(ref eid) = parsed.evidence_id {
        let Some(rec) = doc.evidence.iter().find(|e| e.id.eq_ignore_ascii_case(eid)) else {
            return AgentResult::error(format!(
                "Evidence id '{eid}' not found in '{}' (available: E1..E{}).",
                parsed.handle,
                doc.evidence.len()
            ));
        };
        let mut text = format!(
            "{}  {}  {}  {}:{}  {}\n",
            rec.id, rec.kind, rec.label, rec.file, rec.line, rec.confidence
        );
        if let Some(ref ctx) = rec.context {
            text.push_str(ctx);
            text.push('\n');
        }
        if let (Some(ref tf), Some(tl)) = (&rec.target_file, rec.target_line) {
            if tf != &rec.file || tl != rec.line {
                text.push_str(&format!("target: {tf}:{tl}\n"));
                if let Some(ref tctx) = rec.target_context {
                    text.push_str(tctx);
                    text.push('\n');
                }
            }
        }
        if text.len() > char_budget {
            text = clip_chars(&text, char_budget);
        }
        return AgentResult::ok(
            format!("{} from {}.", rec.id, parsed.handle),
            json!({
                "investigation": true,
                "handle": parsed.handle,
                "evidenceId": rec.id,
                "evidence": rec,
                "content": text.trim_end(),
            }),
        );
    }

    let mut text = String::new();
    text.push_str("TARGETS:\n");
    for rc in &doc.resolved_candidates {
        if !rc.resolved {
            text.push_str(&format!("  {} -> UNRESOLVED\n", rc.target));
        } else {
            let preview: Vec<String> = rc
                .candidates
                .iter()
                .take(5)
                .map(|c| format!("{} ({}, {}:{})", c.label, c.kind, c.file, c.line))
                .collect();
            let extra = if rc.candidates.len() > 5 {
                format!(", +{} more", rc.candidates.len() - 5)
            } else {
                String::new()
            };
            text.push_str(&format!("  {} -> {}{extra}\n", rc.target, preview.join("; ")));
        }
    }

    text.push_str(&format!("EVIDENCE MAP ({} item(s)):\n", doc.evidence.len()));
    let mut map_items: Vec<Value> = Vec::with_capacity(doc.evidence.len());
    for (shown, rec) in doc.evidence.iter().enumerate() {
        map_items.push(json!({
            "id": rec.id,
            "kind": rec.kind,
            "label": rec.label,
            "file": rec.file,
            "line": rec.line,
            "confidence": rec.confidence,
        }));
        let line = format!(
            "  {}  {}  {}  {}:{}  {}\n",
            rec.id, rec.kind, rec.label, rec.file, rec.line, rec.confidence
        );
        if shown > 0 && text.len() + line.len() + 80 > char_budget {
            let remaining = doc.evidence.len() - shown;
            text.push_str(&format!(
                "... (+{remaining} more evidence items; read specific '{}/E<n>')\n",
                parsed.handle
            ));
            break;
        }
        text.push_str(&line);
    }
    if doc.omitted_evidence > 0 {
        text.push_str(&format!(
            "note: {} trailing evidence item(s) omitted at 256 KB artifact cap.\n",
            doc.omitted_evidence
        ));
    }

    AgentResult::ok(
        format!(
            "Investigation artifact {} ({} evidence item(s)). Read one item with '{}/E<n>'.",
            parsed.handle,
            doc.evidence.len(),
            parsed.handle
        ),
        json!({
            "investigation": true,
            "handle": parsed.handle,
            "view": doc.view,
            "resolvedCandidates": doc.resolved_candidates,
            "evidenceMap": map_items,
            "content": text.trim_end(),
        }),
    )
}

fn artifact_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("inv-{id}.json"))
}

fn load_artifact_file(path: &Path, handle: &str) -> Result<InvestigationArtifact, String> {
    let meta = fs::metadata(path)
        .map_err(|_| format!("Investigation artifact not found: '{handle}'."))?;
    if !meta.is_file() {
        return Err(format!("Investigation artifact path is not a file: '{handle}'."));
    }
    if meta.len() > MAX_READ_ARTIFACT_BYTES {
        return Err(format!(
            "Investigation artifact '{handle}' exceeds size cap ({} bytes).",
            meta.len()
        ));
    }
    let bytes = fs::read(path)
        .map_err(|e| format!("Failed to read investigation artifact '{handle}': {e}"))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| format!("Corrupt investigation artifact '{handle}': {e}"))
}

fn encode_bounded_artifact(doc: &mut InvestigationArtifact) -> Result<Vec<u8>, String> {
    let mut bytes = serde_json::to_vec(doc)
        .map_err(|e| format!("Failed to serialize investigation artifact: {e}"))?;
    if bytes.len() <= MAX_INVESTIGATION_ARTIFACT_BYTES {
        return Ok(bytes);
    }

    for rec in doc.evidence.iter_mut().skip(32) {
        rec.target_context = None;
    }
    bytes = serde_json::to_vec(doc)
        .map_err(|e| format!("Failed to serialize investigation artifact: {e}"))?;
    if bytes.len() <= MAX_INVESTIGATION_ARTIFACT_BYTES {
        return Ok(bytes);
    }

    for rec in doc.evidence.iter_mut().skip(64) {
        rec.context = None;
        rec.target_context = None;
    }
    bytes = serde_json::to_vec(doc)
        .map_err(|e| format!("Failed to serialize investigation artifact: {e}"))?;
    while bytes.len() > MAX_INVESTIGATION_ARTIFACT_BYTES && doc.evidence.len() > 1 {
        doc.evidence.pop();
        doc.omitted_evidence += 1;
        bytes = serde_json::to_vec(doc)
            .map_err(|e| format!("Failed to serialize investigation artifact: {e}"))?;
    }
    Ok(bytes)
}

fn prune_old_investigation_artifacts(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(MAX_ARTIFACT_AGE_SECS))
        .unwrap_or(UNIX_EPOCH);

    let mut files: Vec<(PathBuf, SystemTime)> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("inv-") && n.ends_with(".json"))
        })
        .filter_map(|p| {
            let mtime = fs::metadata(&p).ok()?.modified().ok()?;
            Some((p, mtime))
        })
        .collect();

    files.sort_by_key(|(_, mtime)| std::cmp::Reverse(*mtime));
    for (idx, (path, mtime)) in files.into_iter().enumerate() {
        if idx >= MAX_ARTIFACTS_TO_KEEP || mtime < cutoff {
            if let Err(e) = fs::remove_file(&path) {
                eprintln!(
                    "[investigate] artifact prune skipped '{}': {e}",
                    path.display()
                );
            }
        }
    }
}

fn normalize_evidence_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let rest = trimmed.strip_prefix('E').or_else(|| trimmed.strip_prefix('e'))?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let num: usize = rest.parse().ok()?;
    (num >= 1).then(|| format!("E{num}"))
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let sb = s.as_bytes();
    let pb = prefix.as_bytes();
    if sb.len() >= pb.len()
        && sb[..pb.len()].eq_ignore_ascii_case(pb)
        && s.is_char_boundary(pb.len())
    {
        Some(&s[pb.len()..])
    } else {
        None
    }
}

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
