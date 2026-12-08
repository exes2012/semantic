use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::uri::{path_to_uri, uri_to_path};

/// Normalized diagnostic emitted by `rust-analyzer` or `cargo check`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RustDiagnostic {
    pub file: String,
    pub line: u32,
    pub column: u32,
    pub severity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub message: String,
}

/// One LSP text edit (`range` + `newText`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspTextEdit {
    pub start_line: u32,
    pub start_char: u32,
    pub end_line: u32,
    pub end_char: u32,
    pub new_text: String,
}

/// Writes one JSON-RPC 2.0 LSP message with `Content-Length` framing.
pub async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, message: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(message)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(&body).await?;
    writer.flush().await
}

/// Reads one JSON-RPC 2.0 LSP message framed by `Content-Length`.
/// Returns `Ok(None)` cleanly on EOF before a message starts.
pub async fn read_frame<R: AsyncBufRead + Unpin>(reader: &mut R) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if let Some(len) = content_length {
                let mut buf = vec![0u8; len];
                reader.read_exact(&mut buf).await?;
                let val: Value = serde_json::from_slice(&buf)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                return Ok(Some(val));
            }
            continue;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                if let Ok(len) = value.trim().parse::<usize>() {
                    content_length = Some(len);
                }
            }
        }
    }
}

/// Builds the LSP `initialize` request parameters for `rust-analyzer`.
pub fn build_initialize_params(workspace_root: &Path) -> Value {
    let root_uri = path_to_uri(workspace_root);
    let folder_name = workspace_root
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "workspace".to_string());

    json!({
        "processId": std::process::id(),
        "rootUri": root_uri,
        "workspaceFolders": [
            {
                "uri": root_uri,
                "name": folder_name,
            }
        ],
        "capabilities": {
            "general": {
                "positionEncodings": ["utf-16"],
            },
            "window": {
                "workDoneProgress": true,
            },
            "workspace": {
                "configuration": true,
                "didChangeWatchedFiles": { "dynamicRegistration": false },
                "symbol": { "dynamicRegistration": false },
                "workspaceEdit": { "documentChanges": true },
            },
            "textDocument": {
                "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
                "callHierarchy": { "dynamicRegistration": false },
                "diagnostic": { "dynamicRegistration": false },
                "rename": { "prepareSupport": true },
                "formatting": { "dynamicRegistration": false },
                "hover": { "contentFormat": ["markdown", "plaintext"] },
                "publishDiagnostics": { "relatedInformation": true },
                "codeAction": {
                    "codeActionLiteralSupport": {
                        "codeActionKind": {
                            "valueSet": [
                                "",
                                "quickfix",
                                "refactor",
                                "refactor.extract",
                                "refactor.inline",
                                "refactor.rewrite",
                                "source",
                                "source.organizeImports",
                                "source.fixAll",
                            ],
                        },
                    },
                    "dataSupport": true,
                    "resolveSupport": { "properties": ["edit"] },
                },
            },
        },
        "initializationOptions": build_settings_object(),
    })
}

/// Builds the `rust-analyzer` configuration object used in BOTH `initializationOptions`
/// and responses to server-initiated `workspace/configuration` requests.
pub fn build_settings_object() -> Value {
    json!({
        "checkOnSave": false,
        "cargo": {
            "targetDir": true,
            "buildScripts": { "enable": true },
        },
        "procMacro": { "enable": true },
        "diagnostics": {
            "enable": true,
            "experimental": { "enable": true },
        },
        "workspace": {
            "symbol": {
                "search": {
                    "kind": "all_symbols",
                    "limit": 512,
                }
            }
        }
    })
}

/// Parses an LSP `Diagnostic[]` JSON array into normalized `RustDiagnostic` entries.
pub fn parse_diagnostics(file: &Path, items: &[Value]) -> Vec<RustDiagnostic> {
    let file_str = file.to_string_lossy().into_owned();
    items
        .iter()
        .filter_map(|item| parse_single_diagnostic(&file_str, item))
        .collect()
}

fn parse_single_diagnostic(file: &str, item: &Value) -> Option<RustDiagnostic> {
    let obj = item.as_object()?;
    let start = obj.get("range")?.get("start")?;
    let line = start.get("line").and_then(Value::as_u64).unwrap_or(0) as u32 + 1;
    let column = start.get("character").and_then(Value::as_u64).unwrap_or(0) as u32 + 1;
    let severity = match obj.get("severity").and_then(Value::as_u64).unwrap_or(1) {
        1 => "Error",
        2 => "Warning",
        3 => "Info",
        _ => "Hint",
    }
    .to_string();
    let code = obj.get("code").and_then(|c| {
        if let Some(s) = c.as_str() {
            Some(s.to_string())
        } else {
            c.as_i64().map(|n| n.to_string())
        }
    });
    let raw_msg = obj.get("message").and_then(Value::as_str).unwrap_or("");
    let message = raw_msg.replace("\r\n", " ").replace('\n', " ");
    Some(RustDiagnostic {
        file: file.to_string(),
        line,
        column,
        severity,
        code,
        message,
    })
}

/// Converts a 0-based `(line, utf16_col)` LSP position into a UTF-8 byte offset in `text`.
pub fn utf16_pos_to_byte_offset(text: &str, target_line: u32, target_utf16_col: u32) -> usize {
    let mut line_start = 0usize;
    let mut current_line = 0u32;

    if target_line > 0 {
        for (idx, b) in text.bytes().enumerate() {
            if b == b'\n' {
                current_line += 1;
                line_start = idx + 1;
                if current_line == target_line {
                    break;
                }
            }
        }
        if current_line < target_line {
            return text.len();
        }
    }

    let line_slice = &text[line_start..];
    let line_end_rel = line_slice.find('\n').unwrap_or(line_slice.len());
    let line_body = line_slice[..line_end_rel].trim_end_matches('\r');

    let mut utf16_acc = 0u32;
    for (byte_idx, ch) in line_body.char_indices() {
        if utf16_acc >= target_utf16_col {
            return line_start + byte_idx;
        }
        utf16_acc += ch.len_utf16() as u32;
    }

    line_start + line_body.len()
}

/// Converts a UTF-8 byte column within a single line to a 0-based UTF-16 character column.
pub fn byte_col_to_utf16(line: &str, byte_col: usize) -> u32 {
    let clamped = byte_col.min(line.len());
    line[..clamped].encode_utf16().count() as u32
}

/// Extracts per-file `LspTextEdit` lists from an LSP `WorkspaceEdit` (`changes` or `documentChanges`).
pub fn extract_workspace_edits(workspace_edit: &Value) -> HashMap<PathBuf, Vec<LspTextEdit>> {
    let mut by_file: HashMap<PathBuf, Vec<LspTextEdit>> = HashMap::new();

    if let Some(changes) = workspace_edit.get("changes").and_then(Value::as_object) {
        for (uri, edits_val) in changes {
            if let (Some(path), Some(arr)) = (uri_to_path(uri), edits_val.as_array()) {
                collect_edits(path, arr, &mut by_file);
            }
        }
    }

    if let Some(doc_changes) = workspace_edit
        .get("documentChanges")
        .and_then(Value::as_array)
    {
        for change in doc_changes {
            let uri = change
                .get("textDocument")
                .and_then(|td| td.get("uri"))
                .and_then(Value::as_str);
            let edits = change.get("edits").and_then(Value::as_array);
            if let (Some(uri), Some(arr)) = (uri, edits) {
                if let Some(path) = uri_to_path(uri) {
                    collect_edits(path, arr, &mut by_file);
                }
            }
        }
    }

    by_file
}

fn collect_edits(path: PathBuf, arr: &[Value], map: &mut HashMap<PathBuf, Vec<LspTextEdit>>) {
    let list = map.entry(path).or_default();
    for item in arr {
        if let Some(edit) = parse_lsp_text_edit(item) {
            list.push(edit);
        }
    }
}

pub fn parse_lsp_text_edit(edit: &Value) -> Option<LspTextEdit> {
    let range = edit.get("range")?;
    let start = range.get("start")?;
    let end = range.get("end")?;
    let raw_text = edit.get("newText")?.as_str()?;
    let new_text = if edit.get("insertTextFormat").and_then(Value::as_u64) == Some(2) {
        // Strip final cursor placeholder `$0` from LSP SnippetTextEdits.
        raw_text.replace("$0", "")
    } else {
        raw_text.to_string()
    };
    Some(LspTextEdit {
        start_line: start.get("line")?.as_u64()? as u32,
        start_char: start.get("character")?.as_u64()? as u32,
        end_line: end.get("line")?.as_u64()? as u32,
        end_char: end.get("character")?.as_u64()? as u32,
        new_text,
    })
}

/// Applies LSP edits to `original` cleanly (UTF-16 positions, reverse-offset order).
pub fn apply_lsp_edits(original: &str, edits: &[LspTextEdit]) -> String {
    let mut indexed: Vec<(usize, usize, usize, &str)> = edits
        .iter()
        .enumerate()
        .map(|(idx, e)| {
            let start = utf16_pos_to_byte_offset(original, e.start_line, e.start_char);
            let end = utf16_pos_to_byte_offset(original, e.end_line, e.end_char).max(start);
            (start, end, idx, e.new_text.as_str())
        })
        .collect();

    // Apply from end of document backwards so earlier offsets remain valid.
    indexed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)).then_with(|| b.2.cmp(&a.2)));

    let mut out = original.to_string();
    for (start, end, _, new_text) in indexed {
        if start <= end && end <= out.len() {
            out.replace_range(start..end, new_text);
        }
    }
    out
}

/// Maps LSP `SymbolKind` integer to compact Rust-friendly kind name.
pub fn map_lsp_symbol_kind(kind: u64) -> &'static str {
    match kind {
        2 => "mod",
        3 => "namespace",
        5 => "class",
        6 => "method",
        7 => "property",
        8 => "field",
        10 => "enum",
        11 => "trait",
        12 => "fn",
        13 => "var",
        14 => "const",
        19 => "impl",
        22 => "enum_variant",
        23 => "struct",
        26 => "type_param",
        _ => "symbol",
    }
}
