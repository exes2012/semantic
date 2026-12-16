use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use crate::file_cache::invalidate_workspace_file_cache;
use crate::format::render_compact;
use crate::hub::Hub;
use crate::session_cache::SessionWorkingSet;
use crate::telemetry::record_call_anomaly;
use crate::types::AgentResultExt;

const SERVER_NAME: &str = "semantic";
const SERVER_VERSION: &str = "2.0.0";
const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
pub const SERVER_INSTRUCTIONS: &str = "\
semantic provides compiler-exact navigation, refactoring, and fast verification for C#/.NET (Roslyn), Rust (rust-analyzer), and TypeScript/Angular (TS LSP + ngc/tsc).
- Always pass `workspace` (repo/worktree root path) in parallel/multi-agent sessions instead of `workspace(action='open')`.
- Use `context(task='...')` for hybrid BM25 + graph intent mapping, `context(target='changed')` for semantic git diff, or `context(targets=['Sym1','Sym2'])` to fetch definitions + implementations/callers/callees in 1 bounded call.
- Use `read(target, view='implementations'|'callers'|'references', include='body'|'context', contextLines=3)` to get code in 1 call without opening full files via read_file.
- Use `read(view='connect'|'shape'|'compare'|'timeline')` (or `questions=[...]`) for reachability, field usage, fn diffs, or execution timeline instead of reading many files.
- Use `read(targets=[...], view='body'|'outline'|'auto')` for batch symbol/range/file reads in 1 call (`view='outline'` on C# types lists members + `file:line` + partial files; `view='auto'` returns full numbered source for short files <=90 lines).
- Use `build(action='build_test', target, arguments={filter})` (C# / Rust / TS), `build(action='clippy_test', arguments={lib:true})` (Rust), `build(action='build', configuration='release')` (Rust/C#), or `build(action='typecheck'|'lint'|'test')` (TypeScript/Angular) to run check + tests in 1 compact call with indexed `artifact://build/<id>` logs (runs exceeding 165s hand off to background without killing the process and attach completion to the next call).
- Use `verify(scope='changed')` or `verify(targets=[...])` to check all edited files in 1 call (errors include target type signatures/hints).
- Use `refactor(operation='edit', target, mode='apply', arguments={position:'add_member'|'replace'|'insert_after'|'insert_before', code})` or `{oldText, newText}` or `{create:true, code}` (or atomic multi-file batch `arguments={edits:[...]}`) to create/edit files WITHOUT reading full files — automatically infers C# `namespace` / Rust `pub mod`, injects missing imports (`using`/`use`), tolerates indentation shifts in `oldText`, and returns compiler-exact diagnostics (Roslyn in C#, `rust-analyzer` + `rustc` check in Rust) + `HINTS` in 1 call!
- Use `refactor(operation='safe_delete', target, mode='apply')` to safely remove dead C#, Rust, or TypeScript/Angular symbols after verifying zero external references (including Angular `.html` template bindings).
- Parallel `refactor` calls on the same workspace are safely serialized server-side (e.g., two `rename` calls in one turn work cleanly without races).
- Use `refactor(operation='rename', target, mode='apply', arguments={newName})` — automatically reports residualTextMatches and compact diff.
- If a semantic call fails, returns incomplete results, or you work around it with read_file/edit_file/fastsh, log why in 1 line via `workspace(action='feedback', target='bug|missing_feature|ergonomics|fallback|slow', arguments={tool, message, suggestion})`.
- Responses default to compact text; pass `format='json'` if structured JSON is needed.";

/// Runs the newline-delimited JSON-RPC 2.0 MCP server over stdin/stdout.
/// Strictly keeps stdout for MCP frames; diagnostics go exclusively to stderr.
pub async fn serve_stdio(hub: Arc<Hub>) -> i32 {
    // Prewarm only the shared single-instance C# daemon; rust-analyzer starts lazily on the first
    // request routed to the Rust backend (see WorkspaceContext::start_prewarm).
    hub.start_prewarm();

    let idle_secs = std::env::var("SEMANTIC_IDLE_EVICT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(600);
    let reaper_handle = if idle_secs > 0 {
        let hub_reaper = Arc::clone(&hub);
        Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            interval.tick().await;
            let ttl = std::time::Duration::from_secs(idle_secs);
            loop {
                interval.tick().await;
                hub_reaper.evict_idle_contexts(ttl).await;
            }
        }))
    } else {
        None
    };

    let stdin = tokio::io::stdin();
    let stdout = Arc::new(Mutex::new(tokio::io::stdout()));
    let session_cache = Arc::new(SessionWorkingSet::new());
    let mut reader = BufReader::new(stdin);
    let mut in_flight: JoinSet<()> = JoinSet::new();
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) => break, // EOF
            Ok(_) => {}
            Err(e) => {
                eprintln!("[semantic] stdin read error: {e}");
                break;
            }
        }

        // Strip UTF-8 BOM (PowerShell StreamWriter emits U+FEFF on line 1).
        let trimmed = line.trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() {
            continue;
        }

        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = jsonrpc_error(Value::Null, -32700, format!("Parse error: {e}"));
                let _ = write_frame(&stdout, &err_resp).await;
                continue;
            }
        };

        let id = msg.get("id").cloned();
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        // JSON-RPC notifications have no "id" and MUST NOT produce a response.
        let Some(req_id) = id else {
            continue;
        };

        // Fast protocol calls execute inline so initialize/ping/tools/list are immediate.
        match method.as_str() {
            "initialize" => {
                let proto = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or(DEFAULT_PROTOCOL_VERSION);
                let client_name = params
                    .get("clientInfo")
                    .and_then(|c| c.get("name"))
                    .and_then(Value::as_str);
                let budget = crate::client_budget::configure_from_client(client_name);
                eprintln!(
                    "[semantic] clientInfo={} -> budget profile={} (inline={}, batch={})",
                    budget.client_name, budget.profile, budget.inline_read, budget.batch_read
                );
                let resp = jsonrpc_ok(
                    req_id,
                    json!({
                        "protocolVersion": proto,
                        "capabilities": {
                            "tools": { "listChanged": false }
                        },
                        "serverInfo": {
                            "name": SERVER_NAME,
                            "version": SERVER_VERSION
                        },
                        "instructions": SERVER_INSTRUCTIONS
                    }),
                );
                let _ = write_frame(&stdout, &resp).await;
            }
            "ping" => {
                let _ = write_frame(&stdout, &jsonrpc_ok(req_id, json!({}))).await;
            }
            "tools/list" => {
                let resp = jsonrpc_ok(req_id, json!({ "tools": tool_schemas() }));
                let _ = write_frame(&stdout, &resp).await;
            }
            "tools/call" => {
                let hub_clone = Arc::clone(&hub);
                let stdout_clone = Arc::clone(&stdout);
                let cache_clone = Arc::clone(&session_cache);
                in_flight.spawn(async move {
                    let resp = handle_tool_call_with_cache(&hub_clone, Some(&cache_clone), req_id, params).await;
                    let _ = write_frame(&stdout_clone, &resp).await;
                });
            }
            other => {
                let resp = jsonrpc_error(req_id, -32601, format!("Method not found: '{other}'"));
                let _ = write_frame(&stdout, &resp).await;
            }
        }
    }

    // Drain in-flight requests briefly before shutting down backends cleanly.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while in_flight.join_next().await.is_some() {}
    })
    .await;

    if let Some(handle) = reaper_handle {
        handle.abort();
    }
    hub.shutdown().await;
    0
}

/// Handles one `tools/call` JSON-RPC request without session cache (exported for integration tests).
pub async fn handle_tool_call(hub: &Hub, req_id: Value, params: Value) -> Value {
    handle_tool_call_with_cache(hub, None, req_id, params).await
}

/// Handles one `tools/call` JSON-RPC request with optional disk-mtime-validated session dedup cache.
pub async fn handle_tool_call_with_cache(
    hub: &Hub,
    cache: Option<&SessionWorkingSet>,
    req_id: Value,
    params: Value,
) -> Value {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return jsonrpc_error(req_id, -32602, "tools/call requires 'name'.".to_string());
    };
    let mut arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    crate::normalize::normalize_tool_arguments(name, &mut arguments);

    let env_json = std::env::var("SEMANTIC_FORMAT")
        .map(|v| v.trim().eq_ignore_ascii_case("json"))
        .unwrap_or(false);
    let requested_format = arguments
        .as_object_mut()
        .and_then(|m| m.remove("format"))
        .and_then(|v| v.as_str().map(str::to_ascii_lowercase));
    let use_json = match requested_format.as_deref() {
        Some("json") => true,
        Some("compact") | Some("text") => false,
        _ => env_json,
    };

    let primary_root = hub.anchor().root;
    let explicit_ws = arguments
        .get("workspace")
        .or_else(|| arguments.get("root"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let is_questions_read = name.eq_ignore_ascii_case("read")
        && arguments.get("questions").is_some_and(|v| !v.is_null());
    let guidance_session = if name.eq_ignore_ascii_case("read") && !is_questions_read {
        Some(SessionWorkingSet::extract_session_id(&arguments))
    } else {
        None
    };
    let dedup_req = if is_questions_read {
        None
    } else {
        cache.and_then(|_| {
            SessionWorkingSet::parse_read_request(name, &mut arguments, &primary_root)
        })
    };
    if let (Some(sess), Value::Object(ref mut map)) = (guidance_session, &mut arguments) {
        if cache.is_some() {
            if use_json {
                map.insert(crate::hub::GUIDANCE_SKIP_KEY.to_string(), json!(true));
            } else if !map.contains_key("targets")
                && !map.get("target").is_some_and(Value::is_array)
            {
                map.insert(crate::hub::GUIDANCE_SESSION_KEY.to_string(), json!(sess));
            }
        }
    }

    let started = std::time::Instant::now();
    let telemetry_params = arguments.clone();
    let mut result = if let (Some(c), Some(ref req)) = (cache, &dedup_req) {
        if let Some(mut hit) = c.try_hit(req) {
            let effective_root = explicit_ws.as_deref().unwrap_or(&primary_root);
            hub.attach_completed_bg_verify(effective_root, &mut hit);
            hit
        } else {
            let res = hub.dispatch_with_cache(name, arguments, cache).await;
            let effective_root = explicit_ws.as_deref().unwrap_or(&primary_root);
            c.record_read(req, &res, effective_root);
            res
        }
    } else {
        let res = hub.dispatch_with_cache(name, arguments, cache).await;
        if let Some(c) = cache {
            let lower = name.to_ascii_lowercase();
            if matches!(lower.as_str(), "refactor" | "cleanup") && !res.is_error() {
                let is_applied = res.status.eq_ignore_ascii_case("applied")
                    || res
                        .data
                        .as_ref()
                        .and_then(|d| d.get("mode"))
                        .and_then(Value::as_str)
                        .is_some_and(|m| m.eq_ignore_ascii_case("applied"));
                if is_applied {
                    let effective_root = res
                        .data
                        .as_ref()
                        .and_then(|d| d.get("workspaceRoot"))
                        .and_then(Value::as_str)
                        .map(PathBuf::from)
                        .or_else(|| explicit_ws.clone())
                        .unwrap_or_else(|| primary_root.clone());
                    c.invalidate_workspace(&effective_root);
                    invalidate_workspace_file_cache(&effective_root);
                }
            }
        }
        res
    };

    let is_error = result.is_error();
    let is_feedback_call = name.eq_ignore_ascii_case("workspace")
        && telemetry_params
            .get("action")
            .and_then(Value::as_str)
            .is_some_and(|a| a.eq_ignore_ascii_case("feedback"));
    let needs_feedback_hint = (is_error || result.degraded) && !is_feedback_call;
    let feedback_hint_line = format!(
        "If you work around this, note why: workspace(action=\"feedback\", target=\"fallback\", arguments={{tool: \"{}\", message: \"...\"}})",
        name.to_ascii_lowercase()
    );

    let mut text = if use_json {
        crate::hub::strip_guidance_fields(&mut result);
        if needs_feedback_hint {
            let mut val = serde_json::to_value(&result).unwrap_or_else(|_| json!({}));
            if let Value::Object(ref mut map) = val {
                map.insert("feedbackHint".to_string(), Value::String(feedback_hint_line.clone()));
            }
            serde_json::to_string(&val)
                .unwrap_or_else(|e| format!("{{\"status\":\"error\",\"summary\":\"Serialize error: {e}\"}}"))
        } else {
            serde_json::to_string(&result)
                .unwrap_or_else(|e| format!("{{\"status\":\"error\",\"summary\":\"Serialize error: {e}\"}}"))
        }
    } else {
        render_compact(&name.to_ascii_lowercase(), &result)
    };
    if needs_feedback_hint && !use_json {
        text.push('\n');
        text.push_str(&feedback_hint_line);
    }

    let telemetry_ws = result
        .data
        .as_ref()
        .and_then(|d| d.get("workspaceRoot"))
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .or(explicit_ws)
        .unwrap_or(primary_root);
    record_call_anomaly(
        name,
        &telemetry_params,
        &telemetry_ws,
        &result,
        is_error,
        text.len(),
        started.elapsed().as_millis() as u64,
    );

    jsonrpc_ok(
        req_id,
        json!({
            "content": [{ "type": "text", "text": text }],
            "isError": is_error
        }),
    )
}

async fn write_frame(stdout: &Arc<Mutex<tokio::io::Stdout>>, frame: &Value) -> std::io::Result<()> {
    let mut encoded = serde_json::to_string(frame).unwrap_or_else(|_| "{}".to_string());
    encoded.push('\n');
    let mut out = stdout.lock().await;
    out.write_all(encoded.as_bytes()).await?;
    out.flush().await
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i32, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

/// Exact 8-tool MCP catalog (AGENTS.md tool budget) covering both Rust and C# workspaces.
pub fn tool_schemas() -> Value {
    let ws_prop = json!({
        "type": "string",
        "description": "Optional repo or git worktree root path for stateless per-call routing without changing the global workspace (strongly recommended in parallel/multi-agent sessions instead of workspace(action='open'))."
    });
    let fmt_prop = json!({
        "type": "string",
        "description": "Response format: compact (default, dense text) | json."
    });
    let always_load = json!({ "anthropic/alwaysLoad": true });
    json!([
        {
            "name": "workspace",
            "description": "Inspect workspace status, discovered C#/.NET, Rust, and TypeScript/Angular units (solutions), list/switch/close git worktrees (worktrees, open, switch, close), select active unit, render compact tree, list projects/crates, capabilities, reload, or record/inspect agent feedback & friction telemetry (feedback, telemetry).",
            "_meta": always_load,
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "description": "status | solutions | worktrees | open | switch | close | select | tree | projects | crates | configurations | capabilities | reload | feedback | telemetry | shutdown"
                    },
                    "target": { "type": "string", "description": "Unit alias, git worktree name, folder/solution path, or feedback category ('bug'|'missing_feature'|'ergonomics'|'fallback'|'slow')." },
                    "workspace": ws_prop,
                    "configuration": { "type": "string", "description": "Solution configuration (C#)." },
                    "depth": { "type": "integer", "description": "Folder depth for action='tree' (default 2)." },
                    "format": fmt_prop,
                    "arguments": {
                        "type": "object",
                        "description": "Extra arguments: for action='feedback': {message, category?, tool?, suggestion?}; for action='telemetry': {limit?, clear?}."
                    }
                }
            }
        },
        {
            "name": "search",
            "description": "Search Rust, C#, and TypeScript/Angular symbols semantically (returns signatures, Angular decorators, type members, and optional inline body/context snippets), run instant parallel text/regex/file search, batch multiple queries via queries=[...] in 1 call, or query stored build logs via scope='artifact://build/<id>'. Page with offset=<nextOffset>.",
            "_meta": always_load,
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Symbol name, text literal, regex pattern, or file name/glob (required unless queries=[...] is given)." },
                    "queries": {
                        "type": "array",
                        "items": { "type": "string", "description": "Query string or {query, kind?} object to mix kinds." },
                        "description": "Batch list of up to 12 independent search queries (strings or {query, kind?} objects to mix symbol/text/regex/file) executed in parallel in 1 call within a shared 8.8 KB budget; omitting kind applies per-query auto routing."
                    },
                    "kind": { "type": "string", "description": "auto when omitted (classifies text/regex/declaration-keyword->symbol and falls back to wholeWord text on 0 symbol hits) | symbol | text | regex | file" },
                    "scope": { "type": "string", "description": "Optional unit alias, 'alias::folder/**', subfolder path, or stored build log handle ('artifact://build/<id>')." },
                    "workspace": ws_prop,
                    "include": { "type": "string", "description": "Optional: 'members' (type members), 'context' (+/- context lines around hits), or 'body' (inline symbol bodies for top hits in 1 call)." },
                    "contextLines": { "type": "integer", "description": "Lines of surrounding context when include='context' (default 2, max 5)." },
                    "maxLines": { "type": "integer", "description": "Max lines per inline symbol body when include='body' (default 25, max 80)." },
                    "limit": { "type": "integer", "description": "Max items to return (default 30)." },
                    "offset": { "type": "integer", "description": "Zero-based pagination offset." },
                    "format": fmt_prop,
                    "arguments": {
                        "type": "object",
                        "description": "Extra filters: {path, extensions, wholeWord, ignoreCase, maxPerFile, contextLines, excludeTests} for text/regex/file (excludeTests also skips #[cfg(test)] blocks and works on symbol search); {symbolKinds, project, implements, inherits, withAttribute, accessibility, include, excludeTests} for symbols."
                    }
                }
            }
        },
        {
            "name": "read",
            "description": "Compiler-exact semantic views (implementations, callers, callees, references, signature, body, outline, skeleton, diagnostics) for Rust, C#, and TypeScript/Angular (including paired .component.html template refs), hub-synthesized investigation views (connect, shape, compare, timeline; with artifact://investigation/<id>[/E<n>] evidence), plus surgical drill-down into stored build logs ('artifact://build/<id>[:L1-L2]'). Supports include='body'|'context' directly on graph views, parallel batch targets=[...] in 1 call, and disk-mtime-validated session dedup (pass force=true or dedup=false to re-read unchanged files). Instead of reading many files, use view=connect|shape|compare|timeline (or questions=[...]) for: how does A reach B / what fields and who uses them / how do these differ / what happens in which order.",
            "_meta": always_load,
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "File path, 'file:40-80', 'file:15', 'file::symbol', symbol handle, symbol name (Type::method / Type.Method), or stored build log handle ('artifact://build/<id>[:L1-L2]' or 'build-log:<id>')." },
                    "targets": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Parallel batch list of targets to read in one call (files, symbols, line ranges, build log slices), OR target symbols/types/functions for investigation views (connect: 2-8 symbols/keys, shape: 1-6 types, compare: 2-4 functions)."
                    },
                    "questions": {
                        "type": "array",
                        "description": "Batch of up to 12 investigation questions (connect|shape|compare|timeline).",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string" },
                                "view": { "type": "string", "enum": ["connect", "shape", "compare", "timeline"] },
                                "target": { "type": "string" },
                                "targets": { "type": "array", "items": { "type": "string" } },
                                "depth": { "type": "integer" },
                                "events": { "type": "array", "items": { "type": "string" } },
                                "include": { "type": "string" },
                                "verify": { "type": "boolean" },
                                "excludeTests": { "type": "boolean" }
                            },
                            "required": ["id", "view"]
                        }
                    },
                    "view": { "type": "string", "description": "auto | outline | skeleton | range | content | signature | body | callers | callees | references | implementations | diagnostics | members | hierarchy | impact | connect | shape | compare | timeline | '40-80'" },
                    "include": { "type": "string", "description": "For implementations/callers/callees/references: 'body' (enclosing/impl block up to maxLines) or 'context' (+/- contextLines around each site); for view='connect': 'summary' (default, includes per-node body summaries) or 'tree'; for view='compare': 'diff' (default), 'all', or 'summary'; for view='timeline': 'events' (default) or 'summary'; for view='shape': optional 'fields', 'sites', or 'consts'." },
                    "events": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional event name or kind substrings for view='timeline' (keeps matching events and their enclosing control/closure/spawn nodes)."
                    },
                    "contextLines": { "type": "integer", "description": "Lines of surrounding context per hit when include='context' (default 3, max 15)." },
                    "maxLines": { "type": "integer", "description": "Max lines per item body when include='body' (default 35, max 150)." },
                    "workspace": ws_prop,
                    "startLine": { "type": "integer", "description": "1-based start line for range reads." },
                    "endLine": { "type": "integer", "description": "1-based inclusive end line for range reads." },
                    "limit": { "type": "integer", "description": "Max items for paged views." },
                    "offset": { "type": "integer", "description": "Zero-based offset for paged views." },
                    "depth": { "type": "integer", "description": "Traversal depth for callers/callees/impact/connect (connect default 4, max 8)." },
                    "verify": { "type": "boolean", "description": "Verify syntactic call edges via compiler backend for view='connect' (default false)." },
                    "budget": { "type": "integer", "description": "Optional character budget cap." },
                    "session": { "type": "string", "description": "Optional caller session ID to isolate disk-mtime-validated read deduplication." },
                    "dedup": { "type": "boolean", "description": "Enable/disable session read dedup for this call (defaults to true; set false or SEMANTIC_SESSION_DEDUP=0 to disable)." },
                    "force": { "type": "boolean", "description": "Bypass session read dedup cache and re-read full content." },
                    "format": fmt_prop,
                    "arguments": { "type": "object", "description": "Optional view-specific arguments ({severity, code, depth, to, include, events, contextLines, maxLines, excludeTests, query} — `query` filters stored build logs; `events` filters view='timeline'; `excludeTests: true` skips Rust #[cfg(test)] blocks)." }
                }
            }
        },
        {
            "name": "context",
            "description": "3-in-1 bounded semantic context builder for Rust, C#, and TypeScript/Angular: (1) `task` -> hybrid BM25 + identifier-split + tree-sitter + warm-graph intent map for unfamiliar codebases (prod-first, penalized tests, ~8.5 KB in 1 call); (2) `target='changed'` or `'changed:<git-ref>'` -> semantic symbol-level git diff with per-symbol +/- deltas, warm callers, and affected tests; (3) `targets=[...]` -> compiler-exact semantic program slice (definitions + paired Angular .html + implementations/callers/callees/references).",
            "_meta": always_load,
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": { "type": "string", "description": "Natural-language task or intent description for BM25-ranked architectural discovery (works cold across all languages)." },
                    "target": { "type": "string", "description": "Single symbol/file to slice, OR 'changed' / 'changed:<git-ref>' for semantic symbol-level git diff." },
                    "targets": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Batch list of symbols/files to slice in 1 call (auto-expands traits/interfaces -> implementations, functions/methods -> callers+callees, types -> references)."
                    },
                    "include": { "type": "string", "description": "Comma-separated slice sections: auto (default) | body,signature,implementations,callers,callees,references." },
                    "budget": { "type": "integer", "description": "Character budget cap (default 8500 for both task intent map and targets slice)." },
                    "limit": { "type": "integer", "description": "Max graph items per target in slice mode (default 15)." },
                    "maxLines": { "type": "integer", "description": "Max lines per implementation body in slice mode (default 25)." },
                    "contextLines": { "type": "integer", "description": "Context lines around caller/reference sites (default 2)." },
                    "depth": { "type": "integer", "description": "Graph traversal depth (1-3)." },
                    "scope": { "type": "string", "description": "Optional unit alias, subfolder, or 'changed' (for semantic git diff)." },
                    "workspace": ws_prop,
                    "format": fmt_prop
                }
            }
        },
        {
            "name": "refactor",
            "description": "Preview or apply compiler-exact semantic refactoring & surgical symbol editing (edit, create_file, rename, change_signature, safe_delete, auto_import, code_action, commit, undo) for Rust, C#, and TypeScript/Angular. `edit` supports single, new-file creation (`create: true`, auto C# `namespace` / Rust `pub mod`), or atomic multi-file batch (`arguments.edits: [{target, ...}]`, including `.component.ts` + `.component.html` together) with automatic imports, indent-tolerant `oldText` matching, Myers hunk-diff, and immediate compiler diagnostics; `rename` reports residualTextMatches (including `.html`); `safe_delete` verifies zero live references (including paired Angular `.html`). Parallel `refactor` calls on one workspace serialize safely server-side.",
            "_meta": always_load,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "operation": { "type": "string", "description": "edit (or apply_patch/add_member/create_file) | rename | change_signature | safe_delete | auto_import | code_action | split_to_dir_mod | extract_module | move_items | delete_file | move_file | rewrite_use_path | commit | undo" },
                    "target": { "type": "string", "description": "Symbol handle, type/member name, 'file::symbol', 'file:start-end', file path (existing or new with create=true), or transaction id (optional when arguments.edits provides per-edit targets)." },
                    "mode": { "type": "string", "description": "preview (default) | apply | commit" },
                    "workspace": ws_prop,
                    "format": fmt_prop,
                    "arguments": refactor_arguments_schema()
                },
                "required": ["operation"]
            }
        },
        {
            "name": "cleanup",
            "description": "Format or fix imports / code actions in Rust or C# files.",
            "_meta": always_load,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "File path or unit alias." },
                    "profile": { "type": "string", "description": "format | auto_import | code-actions | safe" },
                    "mode": { "type": "string", "description": "preview (default) | apply | commit" },
                    "workspace": ws_prop,
                    "format": fmt_prop
                },
                "required": ["target"]
            }
        },
        {
            "name": "verify",
            "description": "Collect fast compiler and semantic diagnostics after edits for Rust (LSP + rustc or cargo check), C# (SemanticModel/analyzers), and TypeScript/Angular (tsserver LSP or level='ngc'|'tsc' for Angular template checking). Supports scope='changed', batch targets=[...], and enriches API errors with real type signatures/hints.",
            "_meta": always_load,
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Optional file path, project name, or unit alias." },
                    "targets": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Batch list of file paths to verify in one call."
                    },
                    "scope": { "type": "string", "description": "file | changed | project | solution | workspace" },
                    "level": { "type": "string", "description": "semantic (default; Rust merges rustc warnings, TS uses fast tsserver LSP) | lsp | syntax | analyzers | cargo | ngc | tsc" },
                    "workspace": ws_prop,
                    "limit": { "type": "integer", "description": "Max diagnostic items." },
                    "offset": { "type": "integer", "description": "Zero-based pagination offset." },
                    "format": fmt_prop,
                    "arguments": { "type": "object", "description": "Optional diagnostic filters: {severity, code, allTargets? (default true for level='cargo'), targetTriple?, exclude?, env?}." }
                }
            }
        },
        {
            "name": "build",
            "description": "Run compact cargo (check, build, clippy, test, build_test, clippy_test, check_test, fmt, fmt_check), dotnet (restore, build, rebuild, test, build_test), or TypeScript/Angular (check/typecheck/ngc, build, lint, test, check_test) commands with bounded output, non-killing 165s background handoff (updates artifact://build/<id> and piggybacks onto the next tool call), hung-pipe cutoff, honest degraded-check reporting, and durable indexed build logs drillable via `read`/`search`.",
            "_meta": always_load,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "description": "check | typecheck | build | rebuild | restore | lint | test | clippy | build_test | clippy_test | check_test | fmt | fmt_check" },
                    "target": { "type": "string", "description": "Optional project, crate, unit alias, or test filter target." },
                    "configuration": { "type": "string", "description": "Build configuration (Debug/Release; passes --release for Rust)." },
                    "workspace": ws_prop,
                    "format": fmt_prop,
                    "arguments": { "type": "object", "description": "Optional build arguments: {filter?, filters?: [..], packages?: [..] (multiple -p crates), features?: [..], allFeatures?, noDefaultFeatures?, release?: bool (--release), tests?: bool (--tests), workspaceMembers?: bool (--workspace), jobs?: int (-j N), targetDir? (--target-dir), noRun? (--no-run for test), testTarget? (--test <name>), bin? (--bin <name>), doc?, testArgs?: [..] (args after --), targetTriple? (--target <triple>), exclude?: [..] (--exclude), noFailFast?, env?: {K: V}, noRestore?, noBuild?, allTargets?, denyWarnings?, lintProfile?: 'standard'|'strict', strict?: bool, lib?, timeoutSec?: int (5-1800, default 300; runs >165s return partial output + artifact and finish in background)}." }
                }
            }
        }
    ])
}

fn refactor_arguments_schema() -> Value {
    let mut props = serde_json::Map::new();
    for key in [
        "code", "oldText", "newText", "position", "namespace", "newName", "to", "from",
        "rewriteUseFrom", "rewriteUseTo", "declaration", "visibility",
    ] {
        props.insert(key.to_string(), json!({ "type": "string" }));
    }
    for key in [
        "create", "overwrite", "registerMod", "pubMod", "autoImport", "format", "force",
        "copyImports", "reExport", "updateReferences",
    ] {
        props.insert(key.to_string(), json!({ "type": "boolean" }));
    }
    for key in ["lineHint", "verifyTimeoutSec"] {
        props.insert(key.to_string(), json!({ "type": "integer" }));
    }
    for key in ["items", "ranges"] {
        props.insert(
            key.to_string(),
            json!({ "type": "array", "items": { "type": "string" } }),
        );
    }
    props.insert(
        "occurrence".to_string(),
        json!({ "type": "string", "description": "1-based match index as a string (\"2\") or \"all\"; numbers are accepted too" }),
    );
    props.insert(
        "verify".to_string(),
        json!({ "type": "string", "description": "\"lsp\" (fast default in Rust) | \"cargo\" | \"true\" | \"false\"; booleans are accepted too" }),
    );
    props.insert(
        "edits".to_string(),
        json!({
            "type": "array",
            "items": {
                "type": "object",
                "properties": {
                    "target": { "type": "string" },
                    "position": { "type": "string" },
                    "code": { "type": "string" },
                    "oldText": { "type": "string" },
                    "newText": { "type": "string" },
                    "occurrence": { "type": "string", "description": "1-based match index as a string (\"2\") or \"all\"; numbers are accepted too" },
                    "lineHint": { "type": "integer" },
                    "create": { "type": "boolean" },
                    "overwrite": { "type": "boolean" }
                }
            }
        }),
    );
    json!({
        "type": "object",
        "description": "Operation arguments: for edit: {code, position?: 'add_member'|'replace'|'insert_before'|'insert_after'|'create', oldText?, newText?, occurrence?, lineHint?, create?: false, overwrite?: false, namespace?, registerMod?: true, pubMod?: true, edits?: [{target?, position?, code?, oldText?, newText?, occurrence?, lineHint?, create?}], autoImport?: true, format?: false, verify?: true|'lsp'|'cargo'|false, verifyTimeoutSec?: 22}; for move_items/extract_module: {to, items?: [..], ranges?: [..], visibility?: 'pub(super)'|'pub(crate)'|'pub'|'private', copyImports?: true, reExport?: false, updateReferences?: true}; for rename: {newName}; for move_file: {to, rewriteUseFrom?, rewriteUseTo?}; for delete_file: {force?: false}; for rewrite_use_path: {from, to, scope?}; for change_signature: {declaration}.",
        "properties": Value::Object(props)
    })
}

#[cfg(test)]
mod tests {
    use super::tool_schemas;
    use serde_json::Value;

    /// Gemini FunctionDeclaration rejects schemas with missing `type`, union/ref combinators
    /// (`anyOf`/`oneOf`/`allOf`/`$ref`), or open-ended `additionalProperties: {}`.
    fn assert_gemini_compatible_schema(path: &str, schema: &Value) {
        let obj = schema
            .as_object()
            .unwrap_or_else(|| panic!("{path}: schema node must be an object, got {schema}"));

        for forbidden in [
            "anyOf",
            "oneOf",
            "allOf",
            "$ref",
            "$schema",
            "not",
            "additionalProperties",
        ] {
            assert!(
                !obj.contains_key(forbidden),
                "{path}: forbidden Gemini JSON-schema keyword '{forbidden}' in {schema}"
            );
        }

        let ty = obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{path}: schema node lacks string 'type': {schema}"));
        assert!(
            matches!(
                ty,
                "string" | "integer" | "number" | "boolean" | "array" | "object"
            ),
            "{path}: unexpected schema type '{ty}'"
        );

        if ty == "array" {
            let items = obj
                .get("items")
                .unwrap_or_else(|| panic!("{path}: array schema lacks 'items': {schema}"));
            assert_gemini_compatible_schema(&format!("{path}.items"), items);
        }

        if ty == "object" {
            if let Some(props_val) = obj.get("properties") {
                let props = props_val
                    .as_object()
                    .unwrap_or_else(|| panic!("{path}.properties must be an object"));
                for (name, prop_schema) in props {
                    assert_gemini_compatible_schema(
                        &format!("{path}.properties.{name}"),
                        prop_schema,
                    );
                }
                if let Some(req_val) = obj.get("required") {
                    let req = req_val
                        .as_array()
                        .unwrap_or_else(|| panic!("{path}.required must be an array"));
                    for key in req {
                        let k = key
                            .as_str()
                            .unwrap_or_else(|| panic!("{path}.required entry must be a string"));
                        assert!(
                            props.contains_key(k),
                            "{path}.required references missing property '{k}'"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn all_tool_schemas_have_explicit_types_and_no_gemini_rejected_forms() {
        let tools_val = tool_schemas();
        let tools = tools_val.as_array().expect("tool_schemas must be an array");
        assert_eq!(tools.len(), 8);

        for tool in tools {
            let name = tool["name"].as_str().expect("tool name");
            let input_schema = &tool["inputSchema"];
            assert_gemini_compatible_schema(&format!("{name}.inputSchema"), input_schema);
        }

        let search = tools.iter().find(|t| t["name"] == "search").unwrap();
        assert_eq!(
            search["inputSchema"]["properties"]["queries"]["items"]["type"],
            "string"
        );

        let refactor = tools.iter().find(|t| t["name"] == "refactor").unwrap();
        let ref_args = &refactor["inputSchema"]["properties"]["arguments"]["properties"];
        assert_eq!(ref_args["occurrence"]["type"], "string");
        assert_eq!(ref_args["verify"]["type"], "string");
        assert_eq!(
            ref_args["edits"]["items"]["properties"]["occurrence"]["type"],
            "string"
        );
    }
}
