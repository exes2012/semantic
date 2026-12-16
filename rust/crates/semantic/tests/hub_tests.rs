use std::fs;
use std::path::Path;

use semantic::cli::{build_cli_request, is_cli_invocation, parse_global_options};
use semantic::discovery::discover_workspace;
use semantic::dotnet_client::{pipe_path_for, solution_hash16, DotnetDaemonClient};
use semantic::format::render_compact;
use semantic::hub::Hub;
use semantic::mcp::{handle_tool_call, tool_schemas};
use semantic::routing::{
    prefix_value_ids_in_place, route_unit, split_known_alias, strip_alias_in_params, RouteDecision,
};
use semantic::types::{AgentResultExt, WorkspaceUnitKind};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[test]
fn discovery_collapses_cargo_workspace_and_routes_monorepo_longest_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    // Root C# solution + project
    fs::create_dir_all(root.join("src/App")).unwrap();
    fs::write(
        root.join("App.sln"),
        "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"App\", \"src\\App\\App.csproj\", \"{11111111-1111-1111-1111-111111111111}\"\nEndProject\n",
    )
    .unwrap();
    fs::write(root.join("src/App/App.csproj"), "<Project />").unwrap();
    fs::write(root.join("src/App/Program.cs"), "class Program {}").unwrap();

    // Nested Cargo workspace with 2 member crates
    fs::create_dir_all(root.join("rust/crates/core/src")).unwrap();
    fs::create_dir_all(root.join("rust/crates/cli/src")).unwrap();
    fs::write(
        root.join("rust/Cargo.toml"),
        "[workspace]\nmembers = [\"crates/core\", \"crates/cli\"]\n",
    )
    .unwrap();
    fs::write(
        root.join("rust/crates/core/Cargo.toml"),
        "[package]\nname = \"core\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(root.join("rust/crates/core/src/lib.rs"), "pub fn hi() {}").unwrap();
    fs::write(
        root.join("rust/crates/cli/Cargo.toml"),
        "[package]\nname = \"cli\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    // Ignored directories must NEVER produce units
    fs::create_dir_all(root.join("target/fake")).unwrap();
    fs::write(root.join("target/fake/Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
    fs::create_dir_all(root.join(".worktrees/other")).unwrap();
    fs::write(root.join(".worktrees/other/Other.sln"), "").unwrap();

    let disc = discover_workspace(Some(root), None).unwrap();
    // DERIVATION: 1 Solution (App.sln) + 1 collapsed RustWorkspace (rust/Cargo.toml) = 2 units.
    // src/App/App.csproj is claimed by App.sln; member Cargo.tomls are collapsed; target/.worktrees skipped.
    assert_eq!(disc.units.len(), 2, "units: {:?}", disc.units);
    assert!(disc.units.iter().any(|u| u.kind == WorkspaceUnitKind::Solution));
    let rust_unit = disc
        .units
        .iter()
        .find(|u| u.kind == WorkspaceUnitKind::RustWorkspace)
        .expect("rust unit");
    assert_eq!(rust_unit.alias, "rust");

    // Longest-prefix routing: nested rust path -> rust unit, root cs path -> Solution unit.
    match route_unit(&disc.units, root, Some("rust/crates/core/src/lib.rs"), None) {
        RouteDecision::Unit(u) => assert_eq!(u.kind, WorkspaceUnitKind::RustWorkspace),
        other => panic!("expected rust unit, got {other:?}"),
    }
    match route_unit(&disc.units, root, Some("src/App/Program.cs"), None) {
        RouteDecision::Unit(u) => assert_eq!(u.kind, WorkspaceUnitKind::Solution),
        other => panic!("expected Solution unit, got {other:?}"),
    }

    // Rust path syntax `crate::foo::Bar` must NEVER be mistaken for an alias prefix!
    assert!(split_known_alias(&disc.units, "crate::foo::Bar").is_none());
    let (aliased_unit, rest) =
        split_known_alias(&disc.units, "rust::crate::foo::Bar").expect("known alias");
    assert_eq!(aliased_unit.alias, "rust");
    assert_eq!(rest, "crate::foo::Bar");
}

#[test]
fn single_pass_alias_prefixing_and_stripping() {
    let mut data = json!({
        "items": [
            { "id": "T:Demo.Foo", "handle": "sym:1", "name": "Foo" },
            { "id": "api::T:Demo.Already", "containingHandle": "sym:2" }
        ]
    });
    prefix_value_ids_in_place(&mut data, "api");
    assert_eq!(data["items"][0]["id"], "api::T:Demo.Foo");
    assert_eq!(data["items"][0]["handle"], "api::sym:1");
    assert_eq!(data["items"][0]["name"], "Foo");
    // Idempotent: already-prefixed value is not double-prefixed.
    assert_eq!(data["items"][1]["id"], "api::T:Demo.Already");
    assert_eq!(data["items"][1]["containingHandle"], "api::sym:2");

    let mut params = json!({
        "target": "api::T:Demo.Foo",
        "scope": "api"
    });
    strip_alias_in_params(&mut params, "api");
    assert_eq!(params["target"], "T:Demo.Foo");
    assert!(params["scope"].is_null());
}

#[tokio::test]
async fn fast_engine_search_read_outline_skeleton_and_missing_mod_hint() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    fs::create_dir_all(root.join("src/entities")).unwrap();
    fs::create_dir_all(root.join("target")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    // Fixture with known lines for exact derivation:
    // Line 1: use std::fmt;
    // Line 3: pub struct Point {
    // Line 4:     pub x: f64,
    // Line 5:     pub y: f64,
    // Line 6: }
    // Line 8: pub enum Shape {
    // Line 9:     Circle(f64),
    // Line 10: }
    // Line 12: impl Point {
    // Line 13:     pub fn distance(&self) -> f64 {
    // Line 14:         (self.x * self.x + self.y * self.y).sqrt()
    // Line 15:     }
    // Line 16: }
    let rs_src = "\
use std::fmt;

pub struct Point {
    pub x: f64,
    pub y: f64,
}

pub enum Shape {
    Circle(f64),
}

impl Point {
    pub fn distance(&self) -> f64 {
        (self.x * self.x + self.y * self.y).sqrt()
    }
}
";
    fs::write(root.join("src/lib.rs"), rs_src).unwrap();
    fs::write(root.join("src/entities/mod.rs"), "pub mod line;\n").unwrap();
    fs::write(root.join("src/entities/line.rs"), "pub struct Line;\n").unwrap();
    // Noise in target/ must be ignored by search!
    fs::write(root.join("target/noise.rs"), "pub struct Point { /* noise */ }\n").unwrap();

    let cs_src = "\
using System;

namespace Demo.Core;

public sealed class Calculator
{
    private readonly int _seed;

    public int Value { get; set; }

    public int Add(int a, int b)
    {
        return a + b + _seed;
    }
}
";
    fs::write(root.join("Calculator.cs"), cs_src).unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Workspace status & tree are instant and local.
    let st = hub.dispatch("workspace", json!({"action": "status"})).await;
    assert!(!st.is_error());
    assert_eq!(st.data.as_ref().unwrap()["units"].as_array().unwrap().len(), 1);

    let tr = hub.dispatch("workspace", json!({"action": "tree", "depth": 2})).await;
    assert!(!tr.is_error());
    let tree_text = tr.data.as_ref().unwrap().as_str().unwrap();
    assert!(tree_text.contains("src/"));
    assert!(!tree_text.contains("target/"));

    // 2. Fast text search finds Point in src/lib.rs and skips target/noise.rs.
    let txt = hub
        .dispatch("search", json!({"query": "Point", "kind": "text"}))
        .await;
    assert!(!txt.is_error());
    let items = txt.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert_eq!(items.len(), 2); // lines 3 and 12 in src/lib.rs
    assert!(items.iter().all(|i| i["file"] == "src/lib.rs"));

    // 3. Fast file search.
    let fsearch = hub
        .dispatch("search", json!({"query": "line.rs", "kind": "file"}))
        .await;
    assert!(!fsearch.is_error());
    let fitems = fsearch.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert_eq!(fitems, &vec![json!("src/entities/line.rs")]);

    // 4. Cold tree-sitter Rust outline: mode == "syntax", exact items & line numbers.
    let rs_out = hub
        .dispatch("read", json!({"target": "src/lib.rs", "view": "outline"}))
        .await;
    assert!(!rs_out.is_error());
    let rs_data = rs_out.data.as_ref().unwrap();
    assert_eq!(rs_data["mode"], "syntax");
    assert_eq!(rs_data["language"], "rust");
    let rs_items = rs_data["items"].as_array().unwrap();
    assert!(rs_items.iter().any(|i| i["kind"] == "struct" && i["name"] == "Point" && i["line"] == 3));
    assert!(rs_items.iter().any(|i| i["kind"] == "enum" && i["name"] == "Shape" && i["line"] == 8));
    assert!(rs_items.iter().any(|i| i["kind"] == "method" && i["name"] == "distance" && i["line"] == 13));

    // 5. Cold tree-sitter C# outline & skeleton.
    let cs_out = hub
        .dispatch("read", json!({"target": "Calculator.cs", "view": "outline"}))
        .await;
    assert!(!cs_out.is_error());
    let cs_data = cs_out.data.as_ref().unwrap();
    assert_eq!(cs_data["mode"], "syntax");
    assert_eq!(cs_data["language"], "csharp");
    let cs_items = cs_data["items"].as_array().unwrap();
    assert!(cs_items.iter().any(|i| i["kind"] == "class" && i["name"] == "Calculator" && i["line"] == 5));
    assert!(cs_items.iter().any(|i| i["kind"] == "property" && i["name"] == "Value" && i["line"] == 9));
    assert!(cs_items.iter().any(|i| i["kind"] == "method" && i["name"] == "Add" && i["line"] == 11));

    let cs_skel = hub
        .dispatch("read", json!({"target": "Calculator.cs", "view": "skeleton"}))
        .await;
    assert!(!cs_skel.is_error());
    assert_eq!(cs_skel.data.as_ref().unwrap()["mode"], "syntax");
    let skel_str = cs_skel.data.as_ref().unwrap()["skeleton"].as_str().unwrap();
    assert!(skel_str.contains("public sealed class Calculator"));
    assert!(skel_str.contains("public int Add(int a, int b)"));
    assert!(!skel_str.contains("return a + b"));

    // 6. Direct disk line range via `file:3-6` and `view: "12-16"`.
    let range1 = hub.dispatch("read", json!({"target": "src/lib.rs:3-6"})).await;
    assert!(!range1.is_error());
    let r1 = range1.data.as_ref().unwrap();
    assert_eq!(r1["startLine"], 3);
    assert_eq!(r1["endLine"], 6);
    assert!(r1["content"].as_str().unwrap().contains("pub struct Point"));

    let range2 = hub
        .dispatch("read", json!({"target": "src/lib.rs", "view": "12-16"}))
        .await;
    assert!(!range2.is_error());
    assert!(range2.data.as_ref().unwrap()["content"]
        .as_str()
        .unwrap()
        .contains("pub fn distance"));

    // 7. Sibling Rust module auto-resolve: `src/entities.rs` -> `src/entities/mod.rs`!
    let auto_mod = hub
        .dispatch("read", json!({"target": "src/entities.rs", "view": "outline"}))
        .await;
    assert!(
        !auto_mod.is_error(),
        "expected src/entities.rs to auto-resolve to src/entities/mod.rs, got: {}",
        auto_mod.summary
    );
    assert!(
        auto_mod.summary.contains("resolved from 'src/entities.rs' -> 'src/entities/mod.rs'"),
        "expected provenance tag, got: {}",
        auto_mod.summary
    );
    assert_eq!(
        auto_mod.data.as_ref().unwrap()["resolvedTo"].as_str(),
        Some("src/entities/mod.rs")
    );

    // 7b. Actionable missing-file hint still applies when directory has no `mod.rs`.
    fs::create_dir_all(root.join("src/nomod")).unwrap();
    fs::write(root.join("src/nomod/helper.rs"), "pub fn help() {}\n").unwrap();
    let missing = hub
        .dispatch("read", json!({"target": "src/nomod.rs", "view": "outline"}))
        .await;
    assert!(missing.is_error());
    assert!(missing.summary.contains("src/nomod/"));
    let mdata = missing.data.as_ref().unwrap();
    assert_eq!(mdata["hasModRs"], false);
    let mfiles = mdata["files"].as_array().unwrap();
    assert!(mfiles.contains(&json!("src/nomod/helper.rs")));
}

#[test]
fn canonical_solution_hash16_matches_dotnet_contract() {
    let p1 = Path::new(r"C:\Work\Demo\Repo\MyApp.sln");
    let p2 = Path::new("c:/work/demo/repo/sub/../MyApp.sln");
    let h1 = solution_hash16(p1);
    let h2 = solution_hash16(p2);
    assert_eq!(h1, h2);
    assert_eq!(h1.len(), 16);

    // DERIVATION: SHA-256 of exact lowercase backslash path "c:\work\demo\repo\myapp.sln", first 8 bytes hex.
    let expected = hex::encode(&Sha256::digest(b"c:\\work\\demo\\repo\\myapp.sln")[..8]);
    assert_eq!(h1, expected);
}

#[cfg(windows)]
#[tokio::test]
async fn named_pipe_client_warm_probe_and_ndjson_roundtrip_and_cold_vs_warm_outline() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::ServerOptions;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let sln = root.join("PipeTest.sln");
    fs::write(&sln, "").unwrap();
    fs::write(root.join("Demo.cs"), "public class Demo { public void Run() {} }\n").unwrap();

    let hub = Hub::discover(None, Some(&sln)).unwrap();
    let client = DotnetDaemonClient::new(sln.clone());

    // Cold check BEFORE pipe exists: is_warm_fast() == false, outline returns tree-sitter ("mode": "syntax")!
    assert!(!client.is_warm_fast());
    let cold_outline = hub
        .dispatch("read", json!({"target": "Demo.cs", "view": "outline"}))
        .await;
    assert!(!cold_outline.is_error());
    assert_eq!(cold_outline.data.as_ref().unwrap()["mode"], "syntax");

    // Start mock Named Pipe server implementing the exact NDJSON wire protocol.
    let pipe_path = pipe_path_for(&sln);
    let mut first_server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&pipe_path)
        .expect("create mock named pipe");

    let pipe_path_loop = pipe_path.clone();
    let server_task = tokio::spawn(async move {
        for _ in 0..8 {
            if first_server.connect().await.is_err() {
                break;
            }
            let conn = first_server;
            first_server = match ServerOptions::new().create(&pipe_path_loop) {
                Ok(s) => s,
                Err(_) => break,
            };
            tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(conn);
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 {
                        break;
                    }
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    let id = req["id"].as_str().unwrap_or("1");
                    let method = req["method"].as_str().unwrap_or("");
                    let resp = match method {
                        "health" => json!({
                            "id": id,
                            "result": { "status": "ok", "summary": "warm", "data": { "ready": true } }
                        }),
                        "search" => json!({
                            "id": id,
                            "result": {
                                "status": "ok",
                                "summary": "1 symbol",
                                "data": { "items": [{ "id": "T:Demo", "name": "Demo" }], "total": 1, "returned": 1, "truncated": false }
                            }
                        }),
                        "read" => json!({
                            "id": id,
                            "result": {
                                "status": "ok",
                                "summary": "semantic outline",
                                "data": { "mode": "semantic", "items": [{ "id": "T:Demo", "name": "Demo" }] }
                            }
                        }),
                        _ => json!({
                            "id": id,
                            "error": { "code": -32000, "message": format!("unknown method {method}") }
                        }),
                    };
                    let mut out = serde_json::to_string(&resp).unwrap();
                    out.push('\n');
                    let _ = w.write_all(out.as_bytes()).await;
                    let _ = w.flush().await;
                    line.clear();
                }
            });
        }
    });

    // Warm check: pipe reachable + health returns ok -> semantic search & outline delegate via pipe!
    assert!(client.is_warm().await);
    let search_res = client
        .call_tool("search", json!({"query": "Demo", "kind": "symbol"}))
        .await;
    assert!(!search_res.is_error());
    assert_eq!(search_res.data.as_ref().unwrap()["items"][0]["id"], "T:Demo");

    // Warm hub read(outline) now delegates to C# daemon and gets mode == "semantic"!
    let warm_outline = hub
        .dispatch("read", json!({"target": "Demo.cs", "view": "outline"}))
        .await;
    assert!(!warm_outline.is_error());
    assert_eq!(warm_outline.data.as_ref().unwrap()["mode"], "semantic");

    server_task.abort();
}

#[tokio::test]
async fn mcp_tool_catalog_has_exact_eight_tools_and_valid_call_envelope() {
    let tools = tool_schemas();
    let arr = tools.as_array().expect("tools array");
    // DERIVATION: AGENTS.md Public Tools Budget mandates exactly 8 tools.
    assert_eq!(arr.len(), 8);
    let names: Vec<&str> = arr.iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(
        names,
        vec![
            "workspace",
            "search",
            "read",
            "context",
            "refactor",
            "cleanup",
            "verify",
            "build"
        ]
    );

    // Every tool exposes `_meta["anthropic/alwaysLoad"] == true`.
    assert!(arr
        .iter()
        .all(|t| t["_meta"]["anthropic/alwaysLoad"] == json!(true)));

    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::discover(Some(tmp.path()), None).unwrap();

    // Default MCP wire format is compact text (dense, non-JSON).
    let rpc_compact = handle_tool_call(
        &hub,
        json!(42),
        json!({ "name": "workspace", "arguments": { "action": "status" } }),
    )
    .await;
    assert_eq!(rpc_compact["jsonrpc"], "2.0");
    assert_eq!(rpc_compact["id"], 42);
    assert_eq!(rpc_compact["result"]["isError"], false);
    let compact_text = rpc_compact["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        compact_text.starts_with("OK: "),
        "default MCP wire format must be compact text, got: {compact_text}"
    );

    // Explicit `format: "json"` returns structured JSON envelope.
    let rpc_json = handle_tool_call(
        &hub,
        json!(43),
        json!({ "name": "workspace", "arguments": { "action": "status", "format": "json" } }),
    )
    .await;
    let payload_text = rpc_json["result"]["content"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(payload_text).unwrap();
    assert_eq!(parsed["status"], "ok");
}

#[test]
fn cli_flag_parsing_covers_ergonomic_subcommands() {
    let raw: Vec<String> = vec![
        "--dir", "C:/repo", "search", "Calc", "--kind", "text", "--path", "src", "--limit", "10",
        "--offset", "2",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let opts = parse_global_options(&raw).unwrap();
    assert_eq!(opts.dir.unwrap().to_string_lossy(), "C:/repo");
    assert!(is_cli_invocation(&opts.remaining));
    let (tool, params) = build_cli_request(&opts.remaining).unwrap();
    assert_eq!(tool, "search");
    assert_eq!(params["query"], "Calc");
    assert_eq!(params["kind"], "text");
    assert_eq!(params["limit"], 10);
    assert_eq!(params["offset"], 2);
    assert_eq!(params["arguments"]["path"], "src");

    let read_args: Vec<String> = vec!["read", "src/lib.rs", "--lines", "10-25", "--depth", "2"]
        .into_iter()
        .map(String::from)
        .collect();
    let (tool, params) = build_cli_request(&read_args).unwrap();
    assert_eq!(tool, "read");
    assert_eq!(params["target"], "src/lib.rs");
    assert_eq!(params["view"], "range");
    assert_eq!(params["startLine"], 10);
    assert_eq!(params["endLine"], 25);
    assert_eq!(params["depth"], 2);

    let ref_args: Vec<String> = vec![
        "refactor", "rename", "OldName", "--new-name", "NewName", "--apply",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let (tool, params) = build_cli_request(&ref_args).unwrap();
    assert_eq!(tool, "refactor");
    assert_eq!(params["operation"], "rename");
    assert_eq!(params["target"], "OldName");
    assert_eq!(params["mode"], "apply");
    assert_eq!(params["arguments"]["newName"], "NewName");

    let ver_args: Vec<String> = vec!["verify", "src/lib.rs", "--scope", "file", "--level", "cargo"]
        .into_iter()
        .map(String::from)
        .collect();
    let (tool, params) = build_cli_request(&ver_args).unwrap();
    assert_eq!(tool, "verify");
    assert_eq!(params["target"], "src/lib.rs");
    assert_eq!(params["scope"], "file");
    assert_eq!(params["level"], "cargo");
}

#[test]
fn single_semantic_unit_with_frontend_routes_unambiguously() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    fs::create_dir_all(root.join("cloud/src")).unwrap();
    fs::write(
        root.join("cloud/package.json"),
        r#"{"devDependencies":{"typescript":"^5.0.0"}}"#,
    )
    .unwrap();
    fs::write(root.join("cloud/src/app.ts"), "export const x = 1;\n").unwrap();

    let disc = discover_workspace(Some(root), None).unwrap();
    assert_eq!(disc.units.len(), 2);

    // Explicit path inside cloud/ still routes to Frontend.
    match route_unit(&disc.units, root, Some("cloud/src/app.ts"), None) {
        RouteDecision::Unit(u) => assert_eq!(u.kind, WorkspaceUnitKind::Frontend),
        other => panic!("expected Frontend, got {other:?}"),
    }

    // Bare symbol / unspecified target routes unambiguously to the unique RustWorkspace unit.
    match route_unit(&disc.units, root, None, None) {
        RouteDecision::Unit(u) => assert_eq!(u.kind, WorkspaceUnitKind::RustWorkspace),
        other => panic!("expected RustWorkspace, got {other:?}"),
    }
}

#[test]
fn mcp_stdio_subprocess_handshake_tools_and_clean_eof_shutdown() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"mini\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn answer() -> i32 { 42 }\n").unwrap();

    let exe = env!("CARGO_BIN_EXE_semantic");
    let mut child = Command::new(exe)
        .arg("--dir")
        .arg(root)
        .env("SEMANTIC_PREWARM", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn semantic");

    {
        let mut stdin = child.stdin.take().unwrap();
        let reqs = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}),
            json!({"jsonrpc":"2.0","id":2,"method":"ping","params":{}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"read","arguments":{"target":"src/lib.rs","view":"outline"}}}),
        ];
        for r in reqs {
            writeln!(stdin, "{}", serde_json::to_string(&r).unwrap()).unwrap();
        }
        stdin.flush().unwrap();
        // Dropping stdin signals EOF -> clean shutdown.
    }

    let stdout = child.stdout.take().unwrap();
    let lines: Vec<Value> = BufReader::new(stdout)
        .lines()
        .map(|l| serde_json::from_str::<Value>(&l.unwrap()).expect("strict JSON-RPC frame"))
        .collect();

    let status = child.wait().expect("wait semantic");
    assert!(status.success(), "semantic exited with {status}");
    // 4 responses (notification produces 0 responses).
    assert_eq!(lines.len(), 4);

    let init_resp = lines.iter().find(|v| v["id"] == 1).unwrap();
    assert_eq!(init_resp["result"]["protocolVersion"], "2025-03-26");
    assert!(
        init_resp["result"]["instructions"]
            .as_str()
            .is_some_and(|s| s.contains("include='body'")),
        "initialize response must include concise server instructions"
    );

    let ping_resp = lines.iter().find(|v| v["id"] == 2).unwrap();
    assert!(ping_resp["result"].is_object());

    let list_resp = lines.iter().find(|v| v["id"] == 3).unwrap();
    assert_eq!(list_resp["result"]["tools"].as_array().unwrap().len(), 8);

    let call_resp = lines.iter().find(|v| v["id"] == 4).unwrap();
    assert_eq!(call_resp["result"]["isError"], false);
    let compact_outline = call_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        compact_outline.starts_with("OK:") && compact_outline.contains("answer"),
        "expected compact outline with 'answer', got: {compact_outline}"
    );
}

#[tokio::test]
async fn wired_rust_backend_verify_cargo_catches_real_compile_error() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"verify_probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn broken() -> i32 { missing_ident }\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();
    let res = hub
        .dispatch("verify", json!({"level": "cargo"}))
        .await;
    // Must surface real E0425 from cargo check via wired rust-backend!
    let serialized = serde_json::to_string(&res).unwrap();
    assert!(
        serialized.contains("E0425") || serialized.contains("missing_ident"),
        "expected E0425/missing_ident in verify output, got: {serialized}"
    );
    hub.shutdown().await;
}

#[tokio::test]
async fn rust_symbol_handle_and_file_colon_symbol_route_and_read_cleanly() {
    use semantic::routing::{
        looks_like_file_path, parse_rust_symbol_handle, resolve_target_path, split_file_symbol,
    };

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    // Monorepo fixture: root C# solution + nested `rust/` Cargo workspace.
    fs::write(root.join("Root.sln"), "").unwrap();
    fs::create_dir_all(root.join("rust/crates/calc/src")).unwrap();
    fs::write(
        root.join("rust/Cargo.toml"),
        "[workspace]\nmembers = [\"crates/calc\"]\n",
    )
    .unwrap();
    fs::write(
        root.join("rust/crates/calc/Cargo.toml"),
        "[package]\nname = \"calc\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    // Line 1: pub struct Metrics {
    // Line 2:     pub total: i32,
    // Line 3: }
    // Line 5: pub fn compute_ukosi(x: i32) -> i32 {
    // Line 6:     x * 2
    // Line 7: }
    let src = "\
pub struct Metrics {
    pub total: i32,
}

pub fn compute_ukosi(x: i32) -> i32 {
    x * 2
}
";
    fs::write(root.join("rust/crates/calc/src/lib.rs"), src).unwrap();

    let disc = discover_workspace(Some(root), None).unwrap();
    let rs_handle = "rs:crates/calc/src/lib.rs:5:7:compute_ukosi";
    let rs_monorepo_handle = "rs:rust/crates/calc/src/lib.rs:5:7:compute_ukosi";
    let file_sym = "crates/calc/src/lib.rs::compute_ukosi";
    let monorepo_file_sym = "rust/crates/calc/src/lib.rs::compute_ukosi";

    // Classification invariants: neither `rs:...` nor `<file>::<symbol>` is ever a plain file path!
    assert!(!looks_like_file_path(rs_handle));
    assert!(!looks_like_file_path(file_sym));
    assert_eq!(
        parse_rust_symbol_handle(rs_handle),
        Some(("crates/calc/src/lib.rs", ":5:7:compute_ukosi"))
    );
    assert_eq!(
        split_file_symbol(file_sym),
        Some(("crates/calc/src/lib.rs", "compute_ukosi"))
    );
    assert!(split_file_symbol("Type::method").is_none());
    assert!(resolve_target_path(&disc.units, root, rs_handle).is_none());
    assert!(resolve_target_path(&disc.units, root, file_sym).is_none());

    // Monorepo routing: all 4 forms route cleanly to the nested `rust` unit, NOT root C# unit!
    for target in [rs_handle, rs_monorepo_handle, file_sym, monorepo_file_sym] {
        match route_unit(&disc.units, root, Some(target), None) {
            RouteDecision::Unit(u) => assert_eq!(
                u.kind,
                WorkspaceUnitKind::RustWorkspace,
                "target '{target}' routed to wrong unit '{}'",
                u.alias
            ),
            other => panic!("target '{target}' unexpected route: {other:?}"),
        }
    }

    // End-to-end Hub read(view="body") & read(view="signature") through wired rust-backend!
    let hub = Hub::discover(Some(root), None).unwrap();
    for target in [rs_handle, rs_monorepo_handle, file_sym, monorepo_file_sym] {
        let body_res = hub
            .dispatch("read", json!({"target": target, "view": "body"}))
            .await;
        assert!(
            !body_res.is_error(),
            "read(body) failed for '{target}': {}",
            body_res.summary
        );
        let body_json = serde_json::to_string(&body_res).unwrap();
        assert!(
            body_json.contains("compute_ukosi") && body_json.contains("x * 2"),
            "read(body) for '{target}' missing function body: {body_json}"
        );

        let sig_res = hub
            .dispatch("read", json!({"target": target, "view": "signature"}))
            .await;
        assert!(
            !sig_res.is_error(),
            "read(signature) failed for '{target}': {}",
            sig_res.summary
        );
    }

    hub.shutdown().await;
}


// ---------------- Phase 3 Regression & Adversarial Tests ----------------

#[test]
fn detect_anchor_level_by_level_worktree_priority_no_ancestor_container_and_strict_flags() {
    use semantic::discovery::{detect_anchor, discover_from_anchor};

    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path();

    // Parent has a workspace manifest (multi-unit monorepo schema) AND two git repos AND a non-git scratch folder.
    fs::write(
        parent.join("semantic.workspace.json"),
        r#"{
            "aliases": { "a": "repo_a/App.sln" },
            "configurations": { "a": "Debug.R27" },
            "frontends": [{ "path": "web/package.json", "engine": "tsserver" }]
        }"#,
    )
    .unwrap();
    fs::create_dir_all(parent.join("repo_a/.git/worktrees/feat-a")).unwrap();
    fs::write(parent.join("repo_a/App.sln"), "").unwrap();
    fs::create_dir_all(parent.join("repo_b/.git")).unwrap();
    fs::write(parent.join("repo_b/Cargo.toml"), "[package]\nname=\"b\"\nversion=\"0.1.0\"\n").unwrap();
    fs::create_dir_all(parent.join("web/src")).unwrap();
    fs::write(parent.join("web/package.json"), "{}").unwrap();
    fs::create_dir_all(parent.join("scratch_non_git")).unwrap();
    fs::write(parent.join("scratch_non_git/note.txt"), "hello").unwrap();

    // Nested worktree inside repo_a/.worktrees/feat-a with `.git` file pointing to repo_a/.git/worktrees/feat-a.
    let wt_dir = parent.join("repo_a/.worktrees/feat-a");
    let wt_sub = wt_dir.join("src");
    fs::create_dir_all(&wt_sub).unwrap();
    let gitdir_target = parent.join("repo_a/.git/worktrees/feat-a");
    fs::write(
        wt_dir.join(".git"),
        format!("gitdir: {}\n", gitdir_target.display()),
    )
    .unwrap();
    fs::write(wt_dir.join("App.sln"), "").unwrap();

    // 1. Starting inside `.worktrees/feat-a/src` MUST anchor to `feat-a` (source="git-worktree", is_worktree=true)
    // and MUST NOT be hijacked by parent's `semantic.workspace.json`!
    let anchor_wt = detect_anchor(&wt_sub);
    assert_eq!(anchor_wt.source, "git-worktree");
    assert!(anchor_wt.is_worktree);
    assert_eq!(
        anchor_wt.root.file_name().and_then(|s| s.to_str()),
        Some("feat-a")
    );
    assert!(anchor_wt.git_common_root.is_some());

    // 2. Starting inside non-git child folder next to 2 git repos MUST NOT promote parent to "container"!
    let tmp2 = tempfile::tempdir().unwrap();
    let plain_container = tmp2.path().join("plain_repos");
    fs::create_dir_all(plain_container.join("r1/.git")).unwrap();
    fs::create_dir_all(plain_container.join("r2/.git")).unwrap();
    fs::create_dir_all(plain_container.join("notes")).unwrap();
    let anchor_notes = detect_anchor(&plain_container.join("notes"));
    assert_eq!(
        anchor_notes.source, "cwd",
        "non-git child folder must stay 'cwd', never promote parent to 'container'"
    );
    assert_eq!(
        anchor_notes.root.file_name().and_then(|s| s.to_str()),
        Some("notes")
    );

    // 3. Starting directly at `plain_repos` (2 direct git repos, no own code entry) IS a "container"!
    let anchor_container = detect_anchor(&plain_container);
    assert_eq!(anchor_container.source, "container");

    // 4. Starting directly at `parent` detects manifest, parses `configurations` AND object `frontends`!
    let anchor_manifest = detect_anchor(parent);
    assert_eq!(anchor_manifest.source, "manifest");
    let disc_manifest = discover_from_anchor(anchor_manifest);
    let sol_unit = disc_manifest
        .units
        .iter()
        .find(|u| u.alias == "a")
        .expect("manifest solution unit 'a'");
    assert_eq!(sol_unit.configuration.as_deref(), Some("Debug.R27"));
    assert!(
        disc_manifest
            .units
            .iter()
            .any(|u| u.kind == WorkspaceUnitKind::Frontend && u.root_dir.ends_with("web")),
        "object-style frontend entry must be parsed: {:?}",
        disc_manifest.units
    );

    // 5. Explicit nonexistent --dir and --sln MUST fail loudly!
    let missing_dir = parent.join("does_not_exist_dir");
    assert!(discover_workspace(Some(&missing_dir), None).is_err());
    let missing_sln = parent.join("does_not_exist.sln");
    assert!(discover_workspace(None, Some(&missing_sln)).is_err());
}

#[tokio::test]
async fn hub_registry_dynamically_binds_mid_session_worktree_and_prevents_false_green_verify() {
    use std::process::Command;

    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("main_repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"wt_probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn healthy() -> i32 { 7 }\n").unwrap();

    // Initialize a real git repo and make an initial commit so `git worktree add` works.
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&repo)
            .args(args)
            .output()
            .expect("git command");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);

    // Start Hub BEFORE the worktree exists (mid-session simulation!).
    let hub = Hub::discover(Some(&repo), None).unwrap();

    // Now create `.worktrees/fix-1` mid-session and introduce a real compile error in it!
    run_git(&["worktree", "add", ".worktrees/fix-1", "-b", "fix-1"]);
    let wt_lib = repo.join(".worktrees/fix-1/src/lib.rs");
    fs::write(
        &wt_lib,
        "pub fn broken_in_wt() -> i32 { missing_wt_ident }\n",
    )
    .unwrap();

    // 1. Mid-session verify(target=".worktrees/fix-1/src/lib.rs", level="cargo") MUST NOT false-green!
    let verify_res = hub
        .dispatch(
            "verify",
            json!({"target": ".worktrees/fix-1/src/lib.rs", "level": "cargo"}),
        )
        .await;
    let verify_json = serde_json::to_string(&verify_res).unwrap();
    assert!(
        verify_json.contains("E0425") || verify_json.contains("missing_wt_ident"),
        "mid-session worktree verify must catch E0425 (not false-green!), got: {verify_json}"
    );
    let ws_root = verify_res
        .data
        .as_ref()
        .and_then(|d| d.get("workspaceRoot"))
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        ws_root.to_ascii_lowercase().contains("fix-1"),
        "expected data.workspaceRoot to identify fix-1 worktree, got: '{ws_root}'"
    );

    // 2. Fast text search explicitly targeting `.worktrees/fix-1/**` dynamically binds and finds it!
    let search_res = hub
        .dispatch(
            "search",
            json!({
                "query": "missing_wt_ident",
                "kind": "text",
                "arguments": { "path": ".worktrees/fix-1/**" }
            }),
        )
        .await;
    assert!(!search_res.is_error(), "search failed: {}", search_res.summary);
    let items = search_res.data.as_ref().unwrap()["items"]
        .as_array()
        .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["file"], "src/lib.rs");
    assert!(search_res.data.as_ref().unwrap()["workspaceRoot"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase()
        .contains("fix-1"));

    // 3. `workspace(action="worktrees")` discovers both main repo and fix-1!
    let wts = hub
        .dispatch("workspace", json!({"action": "worktrees"}))
        .await;
    assert!(!wts.is_error(), "worktrees failed: {}", wts.summary);
    let wt_arr = wts.data.as_ref().unwrap()["worktrees"].as_array().unwrap();
    assert!(
        wt_arr.len() >= 2,
        "expected >= 2 worktrees (main + fix-1), got: {wt_arr:?}"
    );
    assert!(wt_arr.iter().any(|w| w["name"] == "fix-1"));

    // 4. `workspace(action="open", target="fix-1")` switches primary context to fix-1!
    let switched = hub
        .dispatch("workspace", json!({"action": "open", "target": "fix-1"}))
        .await;
    assert!(!switched.is_error(), "open failed: {}", switched.summary);
    let status = hub.dispatch("workspace", json!({"action": "status"})).await;
    assert_eq!(status.data.as_ref().unwrap()["anchor"]["isWorktree"], true);

    hub.shutdown().await;
}

#[tokio::test]
async fn zero_silent_misrouting_blocks_os_traversal_binary_oom_and_binds_cross_repo_safely() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_a = tmp.path().join("repo_a");
    let repo_b = tmp.path().join("repo_b");
    fs::create_dir_all(repo_a.join("src")).unwrap();
    fs::create_dir_all(repo_b.join("src")).unwrap();

    fs::write(
        repo_a.join("Cargo.toml"),
        "[package]\nname = \"repo_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(repo_a.join("src/lib.rs"), "pub fn ok_a() -> i32 { 1 }\n").unwrap();
    // Binary file with NUL bytes and oversized (>2 MB) JSON code file inside repo_a.
    fs::write(repo_a.join("blob.bin"), b"\x00\x01\x02BINARY\x00DATA").unwrap();
    fs::write(repo_a.join("huge.json"), vec![b' '; 2_200_000]).unwrap();

    fs::write(
        repo_b.join("Cargo.toml"),
        "[package]\nname = \"repo_b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        repo_b.join("src/lib.rs"),
        "pub fn broken_b() -> i32 { missing_repo_b_ident }\n",
    )
    .unwrap();

    // 1. route_unit NEVER silently routes an outside path onto a single unit!
    let disc_a = discover_workspace(Some(&repo_a), None).unwrap();
    let outside_b = repo_b.join("src/lib.rs");
    match route_unit(
        &disc_a.units,
        &repo_a,
        Some(&outside_b.to_string_lossy()),
        None,
    ) {
        RouteDecision::OutsideWorkspace(_) => {}
        other => panic!("expected OutsideWorkspace, got {other:?}"),
    }

    let hub = Hub::discover(Some(&repo_a), None).unwrap();

    // 2. Path traversal attempts to OS and home files MUST be blocked (even if %USERPROFILE%\.git exists)!
    let mut bad_targets: Vec<String> = vec![
        "../../../../../../../../Windows/System32/drivers/etc/hosts".to_string(),
        r"C:\Windows\System32\drivers\etc\hosts".to_string(),
        "repo_a/../../../../../../../../Windows/System32/drivers/etc/hosts".to_string(),
    ];
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        let p = Path::new(&home).join(".gitconfig");
        bad_targets.push(p.to_string_lossy().to_string());
    }
    for bad_target in &bad_targets {
        let res = hub
            .dispatch("read", json!({"target": bad_target, "view": "body"}))
            .await;
        assert!(
            res.is_error(),
            "OS/home path traversal '{bad_target}' MUST be rejected, got ok: {:?}",
            res.data
        );
    }

    // 3. Binary file and >2 MB file MUST be rejected cleanly without OOM or garbled output!
    let bin_res = hub
        .dispatch("read", json!({"target": "blob.bin", "view": "body"}))
        .await;
    assert!(bin_res.is_error());
    assert!(
        bin_res.summary.to_ascii_lowercase().contains("binary"),
        "expected binary error, got: {}",
        bin_res.summary
    );

    let huge_res = hub
        .dispatch("read", json!({"target": "huge.json", "view": "body"}))
        .await;
    assert!(huge_res.is_error());
    assert!(
        huge_res.summary.contains("too large") && huge_res.summary.contains("2.00 MB"),
        "expected size guard error, got: {}",
        huge_res.summary
    );

    // 4. workspace(tree) skips reading huge.json (>2 MB) and prints MB size instead of line count.
    let tree_res = hub
        .dispatch("workspace", json!({"action": "tree", "depth": 2}))
        .await;
    assert!(!tree_res.is_error());
    let tree_txt = tree_res.data.as_ref().unwrap().as_str().unwrap();
    assert!(
        tree_txt.contains("huge.json") && tree_txt.contains("MB"),
        "expected huge.json to show MB instead of reading lines, got:\n{tree_txt}"
    );

    // 5. Valid cross-repo absolute path dynamically binds repo_b and catches E0425!
    let cross_res = hub
        .dispatch(
            "verify",
            json!({"target": outside_b.to_string_lossy(), "level": "cargo"}),
        )
        .await;
    let cross_json = serde_json::to_string(&cross_res).unwrap();
    assert!(
        cross_json.contains("E0425") || cross_json.contains("missing_repo_b_ident"),
        "cross-repo verify should bind repo_b and catch E0425, got: {cross_json}"
    );
    assert!(cross_res
        .data
        .as_ref()
        .and_then(|d| d.get("workspaceRoot"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase()
        .contains("repo_b"));

    hub.shutdown().await;
}

#[tokio::test]
async fn utf8_cyrillic_paths_and_long_lines_never_panic() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("привет")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"utf8_demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let long_cyrillic = "привет_мир_тестируем_длинные_строки_".repeat(8);
    let src = format!("pub const GREETING: &str = \"{long_cyrillic}\";\npub fn скажи() {{}}\n");
    fs::write(root.join("привет/файл.rs"), src).unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    let out = hub
        .dispatch("read", json!({"target": "привет/файл.rs", "view": "outline"}))
        .await;
    assert!(!out.is_error(), "Cyrillic outline failed: {}", out.summary);

    let skel = hub
        .dispatch("read", json!({"target": "привет/файл.rs", "view": "skeleton"}))
        .await;
    assert!(!skel.is_error(), "Cyrillic skeleton failed: {}", skel.summary);
    assert!(skel.data.as_ref().unwrap()["skeleton"]
        .as_str()
        .unwrap()
        .contains("GREETING"));

    // Non-ASCII target shorter/longer than 3 bytes must NEVER panic when checking `rs:` / `file:` prefixes!
    let miss = hub
        .dispatch("read", json!({"target": "абвгдежз", "view": "body"}))
        .await;
    assert!(miss.is_error());
}

#[tokio::test]
async fn tree_sitter_csharp_preproc_region_top_level_and_rust_mod_macros() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("App.sln"), "").unwrap();

    let cs_preproc = "\
namespace Demo;

public class DataPlaneService
{
#if !TEST_ENV
    #region Actions
    public void InsidePreproc()
    {
        var x = 1;
    }
    #endregion
#else
    public void InsideElse()
    {
        var y = 2;
    }
#endif
}
";
    fs::write(root.join("DataPlaneService.cs"), cs_preproc).unwrap();

    let cs_top_level = "\
using System;

var app = 123;
Console.WriteLine(Helper(app));

static int Helper(int x)
{
    return x + 1;
}
";
    fs::write(root.join("Program.cs"), cs_top_level).unwrap();

    let rs_src = "\
macro_rules! my_mac {
    ($x:expr) => { $x + 1 };
}

bitflags! {
    pub struct Flags: u32 {
        const A = 1;
    }
}

extern \"C\" {
    fn ext_c(x: i32) -> i32;
}

pub union MyUnion {
    pub a: u32,
    pub b: f32,
}

pub mod nested {
    pub fn free_in_mod() -> i32 { 1 }
}

pub struct S;
impl S {
    pub fn real_method(&self) {}
}
";
    fs::write(root.join("lib.rs"), rs_src).unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. C# #if / #region / #else methods appear in BOTH outline AND skeleton!
    let dp_out = hub
        .dispatch("read", json!({"target": "DataPlaneService.cs", "view": "outline"}))
        .await;
    assert!(!dp_out.is_error());
    let dp_items = dp_out.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert!(
        dp_items.iter().any(|i| i["name"] == "InsidePreproc"),
        "expected InsidePreproc inside #if/#region, got: {dp_items:?}"
    );
    assert!(
        dp_items.iter().any(|i| i["name"] == "InsideElse"),
        "expected InsideElse inside #else, got: {dp_items:?}"
    );

    let dp_skel = hub
        .dispatch("read", json!({"target": "DataPlaneService.cs", "view": "skeleton"}))
        .await;
    assert!(!dp_skel.is_error());
    let dp_skel_str = dp_skel.data.as_ref().unwrap()["skeleton"].as_str().unwrap();
    assert!(dp_skel_str.contains("InsidePreproc"));
    assert!(dp_skel_str.contains("InsideElse"));

    // 2. Modern C# top-level Program.cs returns non-empty outline (<top-level> + local function Helper)!
    let prog_out = hub
        .dispatch("read", json!({"target": "Program.cs", "view": "outline"}))
        .await;
    assert!(!prog_out.is_error());
    let prog_items = prog_out.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert!(
        prog_items.iter().any(|i| i["name"] == "<top-level>"),
        "expected <top-level> item for Program.cs, got: {prog_items:?}"
    );
    assert!(
        prog_items.iter().any(|i| i["name"] == "Helper"),
        "expected local function Helper in Program.cs, got: {prog_items:?}"
    );

    // 3. Rust `mod { fn }` has kind == "fn", `impl { fn }` has kind == "method",
    //    `macro_rules!` header is compact, and skeleton includes macro_invocation/extern/union!
    let rs_out = hub
        .dispatch("read", json!({"target": "lib.rs", "view": "outline"}))
        .await;
    assert!(!rs_out.is_error());
    let rs_items = rs_out.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert!(
        rs_items.iter().any(|i| i["name"] == "free_in_mod" && i["kind"] == "fn"),
        "fn inside mod must be kind='fn', not 'method': {rs_items:?}"
    );
    assert!(
        rs_items.iter().any(|i| i["name"] == "real_method" && i["kind"] == "method"),
        "fn inside impl must be kind='method': {rs_items:?}"
    );
    let mac_item = rs_items
        .iter()
        .find(|i| i["name"] == "my_mac")
        .expect("macro_rules! my_mac");
    assert_eq!(mac_item["signature"], "macro_rules! my_mac");

    let rs_skel = hub
        .dispatch("read", json!({"target": "lib.rs", "view": "skeleton"}))
        .await;
    assert!(!rs_skel.is_error());
    let rs_skel_str = rs_skel.data.as_ref().unwrap()["skeleton"].as_str().unwrap();
    assert!(rs_skel_str.contains("bitflags!"), "missing macro_invocation:\n{rs_skel_str}");
    assert!(rs_skel_str.contains("extern \"C\""), "missing foreign_mod_item:\n{rs_skel_str}");
    assert!(rs_skel_str.contains("union MyUnion"), "missing union_item:\n{rs_skel_str}");
}

#[tokio::test]
async fn discovery_and_fast_engine_phase3_regressions() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    // 1. .slnx with lowercase `path=` + transient `.semantic-load-*.slnx` + standalone unreferenced Tool.csproj
    fs::create_dir_all(root.join("Sub")).unwrap();
    fs::create_dir_all(root.join("Tools")).unwrap();
    fs::write(
        root.join("Main.slnx"),
        "<Solution><Project path=\"Sub/Sub.csproj\" /></Solution>",
    )
    .unwrap();
    fs::write(root.join(".semantic-load-9999.slnx"), "<Solution />").unwrap();
    fs::write(root.join("Sub/Sub.csproj"), "<Project />").unwrap();
    fs::write(root.join("Tools/Tool.csproj"), "<Project />").unwrap();

    // 2. Cargo workspace with `exclude` + nested file for `*.rs` glob test + `.venv` / `.artifacts` noise
    fs::create_dir_all(root.join("rust/crates/a/src/deep")).unwrap();
    fs::create_dir_all(root.join("rust/excluded_crate/src")).unwrap();
    fs::create_dir_all(root.join(".venv/lib")).unwrap();
    fs::create_dir_all(root.join(".artifacts")).unwrap();
    fs::write(
        root.join("rust/Cargo.toml"),
        "[workspace]\nmembers = [\"crates/a\"]\nexclude = [\"excluded_crate\"]\n",
    )
    .unwrap();
    fs::write(
        root.join("rust/crates/a/Cargo.toml"),
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(root.join("rust/crates/a/src/deep/mod.rs"), "pub fn deep() {}\n").unwrap();
    fs::write(
        root.join("rust/excluded_crate/Cargo.toml"),
        "[package]\nname = \"excluded\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(root.join(".venv/lib/site.py"), "def venv_noise(): pass\n").unwrap();
    fs::write(root.join(".artifacts/dump.txt"), "def artifact_noise(): pass\n").unwrap();

    let disc = discover_workspace(Some(root), None).unwrap();
    // Transient `.semantic-load-*.slnx` MUST be ignored!
    assert!(
        !disc.units.iter().any(|u| u.entry_point.to_string_lossy().contains(".semantic-load-")),
        "transient slnx leaked into units: {:?}",
        disc.units
    );
    // Sub.csproj is claimed by Main.slnx (lowercase path=), while standalone Tool.csproj IS preserved!
    assert!(
        !disc.units.iter().any(|u| u.entry_point.ends_with("Sub.csproj")),
        "Sub.csproj should be claimed by Main.slnx: {:?}",
        disc.units
    );
    assert!(
        disc.units.iter().any(|u| u.kind == WorkspaceUnitKind::Project && u.entry_point.ends_with("Tool.csproj")),
        "standalone Tool.csproj should be preserved: {:?}",
        disc.units
    );
    // Per Cargo spec: `crates/a` (in `members`) collapses into `rust` unit,
    // while `excluded_crate` (in `exclude`) is NOT owned by `rust` and stands as its own RustWorkspace unit!
    assert!(
        !disc.units.iter().any(|u| u.root_dir.ends_with("crates\\a") || u.root_dir.ends_with("crates/a")),
        "workspace member crates/a must collapse into root rust unit: {:?}",
        disc.units
    );
    assert!(
        disc.units.iter().any(|u| u.kind == WorkspaceUnitKind::RustWorkspace && u.root_dir.ends_with("excluded_crate")),
        "Cargo [workspace] exclude crate must remain its own independent RustWorkspace unit: {:?}",
        disc.units
    );

    let hub = Hub::discover(Some(root), None).unwrap();

    // 3. Basename glob `*.rs` MUST match nested `rust/crates/a/src/deep/mod.rs`!
    let rs_files = hub
        .dispatch("search", json!({"query": "*.rs", "kind": "file"}))
        .await;
    assert!(!rs_files.is_error());
    let fitems = rs_files.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert!(
        fitems.iter().any(|v| v.as_str() == Some("rust/crates/a/src/deep/mod.rs")),
        "search('*.rs', kind='file') must match nested .rs files, got: {fitems:?}"
    );

    // 4. `.venv` and `.artifacts` MUST be ignored by search!
    let noise = hub
        .dispatch("search", json!({"query": "_noise", "kind": "text"}))
        .await;
    assert!(!noise.is_error());
    assert_eq!(
        noise.data.as_ref().unwrap()["items"].as_array().unwrap().len(),
        0,
        "expected .venv and .artifacts to be ignored"
    );

    // 5. Strict line-range validation: `:0-5`, `:50-10`, and `view: "50-10"` MUST error!
    for bad_req in [
        json!({"target": "rust/crates/a/src/deep/mod.rs:0-5"}),
        json!({"target": "rust/crates/a/src/deep/mod.rs:50-10"}),
        json!({"target": "rust/crates/a/src/deep/mod.rs", "view": "50-10"}),
    ] {
        let res = hub.dispatch("read", bad_req.clone()).await;
        assert!(
            res.is_error(),
            "invalid line range {bad_req} must return error, got ok: {:?}",
            res.data
        );
    }
}

#[cfg(windows)]
#[tokio::test]
async fn mcp_bom_corrupt_loading_marker_degraded_health_and_cli_precedence() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
    use tokio::net::windows::named_pipe::ServerOptions;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"bom_test\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn ping_bom() {}\n").unwrap();

    // 1. MCP stdio stdin starting with UTF-8 BOM `\u{feff}` parses cleanly!
    let exe = env!("CARGO_BIN_EXE_semantic");
    let mut child = Command::new(exe)
        .arg("--dir")
        .arg(root)
        .env("SEMANTIC_PREWARM", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn semantic");
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "\u{feff}{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"params\":{{}}}}"
        )
        .unwrap();
        stdin.flush().unwrap();
    }
    let lines: Vec<Value> = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(|l| serde_json::from_str::<Value>(&l.unwrap()).expect("valid JSON-RPC after BOM"))
        .collect();
    assert!(child.wait().unwrap().success());
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["id"], 1);
    assert!(lines[0]["result"].is_object());

    // 2. CLI strict precedence: `--dir <valid>` outranks nonexistent `SEMANTIC_SLN`,
    //    and explicit missing `--dir` exits with code 1!
    let ok_cli = Command::new(exe)
        .args(["--dir", &root.to_string_lossy(), "workspace", "status"])
        .env("SEMANTIC_SLN", root.join("nonexistent.sln"))
        .output()
        .expect("cli run");
    assert!(
        ok_cli.status.success(),
        "--dir must outrank SEMANTIC_SLN: stderr={}",
        String::from_utf8_lossy(&ok_cli.stderr)
    );

    let fail_cli = Command::new(exe)
        .args([
            "--dir",
            &root.join("no_such_dir").to_string_lossy(),
            "workspace",
            "status",
        ])
        .output()
        .expect("cli missing dir");
    assert!(
        !fail_cli.status.success(),
        "explicit missing --dir must exit non-zero"
    );

    // 3. Corrupt `loading/<hash16>.json` older than 250ms is treated as stale & deleted!
    let sln = root.join("DegradedPipe.sln");
    fs::write(&sln, "").unwrap();
    let loading_path = semantic::dotnet_client::loading_marker_path_for(&sln);
    if let Some(p) = loading_path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(&loading_path, "{corrupt_truncated_json").unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(320)).await;
    let client = DotnetDaemonClient::new(sln.clone());
    assert!(!client.is_warm_fast());
    assert!(
        !loading_path.exists(),
        "corrupt stale loading marker >250ms old must be deleted"
    );

    // 4. Mock C# daemon returning `degraded: true` in `health` is surfaced by `workspace(status)`!
    let pipe_path = pipe_path_for(&sln);
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&pipe_path)
        .expect("mock degraded pipe");
    let pipe_loop = pipe_path.clone();
    let srv_task = tokio::spawn(async move {
        for _ in 0..6 {
            if server.connect().await.is_err() {
                break;
            }
            let conn = server;
            server = match ServerOptions::new().create(&pipe_loop) {
                Ok(s) => s,
                Err(_) => break,
            };
            tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(conn);
                let mut reader = TokioBufReader::new(r);
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 {
                        break;
                    }
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    let id = req["id"].as_str().unwrap_or("1");
                    let resp = json!({
                        "id": id,
                        "result": {
                            "status": "ok",
                            "summary": "degraded",
                            "degraded": true,
                            "data": { "ready": true, "degraded": true, "unresolvedProjects": 1 }
                        }
                    });
                    let mut out = serde_json::to_string(&resp).unwrap();
                    out.push('\n');
                    let _ = w.write_all(out.as_bytes()).await;
                    let _ = w.flush().await;
                    line.clear();
                }
            });
        }
    });

    let hub = Hub::discover(None, Some(&sln)).unwrap();
    let status = hub.dispatch("workspace", json!({"action": "status"})).await;
    assert!(!status.is_error());
    let units = status.data.as_ref().unwrap()["units"].as_array().unwrap();
    assert_eq!(units[0]["warm"], true);
    assert_eq!(
        units[0]["degraded"], true,
        "workspace(status) must surface C# daemon degraded=true: {units:?}"
    );
    srv_task.abort();
}

#[tokio::test]
async fn stateless_workspace_param_cross_context_alias_idle_evict_and_fixtures_skip() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_a = tmp.path().join("repo_a");
    let repo_b = tmp.path().join("repo_b");

    // Repo A: Rust crate + benchmarks/fixtures/Fixture.sln (fixtures MUST be ignored by discovery!)
    fs::create_dir_all(repo_a.join(".git")).unwrap();
    fs::create_dir_all(repo_a.join("src")).unwrap();
    fs::create_dir_all(repo_a.join("benchmarks/fixtures/BenchFix")).unwrap();
    fs::write(
        repo_a.join("Cargo.toml"),
        "[package]\nname = \"alpha_crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(repo_a.join("src/lib.rs"), "pub fn alpha_only() -> i32 { 1 }\n").unwrap();
    fs::write(repo_a.join("benchmarks/fixtures/BenchFix/BenchFix.sln"), "").unwrap();

    // Repo B: Separate Rust crate (simulating concurrent subagent working on a different repo)
    fs::create_dir_all(repo_b.join(".git")).unwrap();
    fs::create_dir_all(repo_b.join("src")).unwrap();
    fs::write(
        repo_b.join("Cargo.toml"),
        "[package]\nname = \"beta_crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(repo_b.join("src/lib.rs"), "pub fn beta_only() -> i32 { 2 }\n").unwrap();

    // 1. benchmarks/fixtures/BenchFix.sln is NOT discovered as a live unit!
    let hub = Hub::discover(Some(&repo_a), None).unwrap();
    let unit_aliases: Vec<String> = hub.units().into_iter().map(|u| u.alias).collect();
    assert_eq!(unit_aliases, vec!["repo_a"]);

    // 2. Stateless `workspace` parameter routes to repo_b WITHOUT mutating global primary (still repo_a)!
    let res_b = hub
        .dispatch(
            "search",
            json!({
                "query": "beta_only",
                "kind": "text",
                "workspace": repo_b.to_string_lossy()
            }),
        )
        .await;
    assert!(!res_b.is_error(), "stateless search failed: {}", res_b.summary);
    let b_json = serde_json::to_string(&res_b).unwrap();
    assert!(b_json.contains("beta_only"), "expected beta_only hit: {b_json}");
    assert_eq!(
        hub.anchor().root.file_name().and_then(|s| s.to_str()),
        Some("repo_a"),
        "stateless `workspace` param MUST NOT mutate global primary!"
    );

    // 3. Cross-context `<alias>::` routing: while primary is STILL `repo_a`, targeting `repo_b::src/lib.rs`
    // resolves cleanly against the loaded `repo_b` context instead of failing with File not found!
    let res_alias = hub
        .dispatch(
            "read",
            json!({
                "target": "repo_b::src/lib.rs",
                "view": "outline"
            }),
        )
        .await;
    assert!(
        !res_alias.is_error(),
        "cross-context alias read failed: {}",
        res_alias.summary
    );
    let alias_json = serde_json::to_string(&res_alias).unwrap();
    assert!(alias_json.contains("beta_only"), "expected beta_only outline: {alias_json}");

    // 4. `workspace(action="close", target="repo_b")` evicts repo_b cleanly, leaving primary intact.
    let close_res = hub
        .dispatch("workspace", json!({"action": "close", "target": "repo_b"}))
        .await;
    assert!(!close_res.is_error(), "workspace close failed: {}", close_res.summary);
    assert_eq!(close_res.data.as_ref().unwrap()["evicted"], true);

    // 5. Idle TTL eviction evicts non-primary contexts cleanly when Duration::ZERO is passed.
    let _ = hub
        .dispatch(
            "workspace",
            json!({"action": "status", "workspace": repo_b.to_string_lossy()}),
        )
        .await;
    let evicted = hub.evict_idle_contexts(std::time::Duration::ZERO).await;
    assert_eq!(evicted, 1, "expected 1 non-primary context evicted");

    hub.shutdown().await;
}

#[tokio::test]
async fn wave1_batch_read_compact_format_compression_local_impl_and_diag_enrichment() {
    use semantic::format::render_compact;
    use rust_backend::diag_enrich::enrich_rust_diagnostics;
    use rust_backend::syntax::{extract_block_range_at_line, find_trait_impl_header_line};

    // 1. Function-local trait impl detection (handles local, qualified, generic, multiline, rejects bounds/inherent).
    let impl_src = "\
pub fn eval_scope() {
    struct LocalRes;
    impl Resolver for LocalRes {
        fn get(&self) -> f64 { 1.0 }
    }
}
impl dxf_model::Resolver for Outer<'_> {
    fn get(&self) -> f64 { 2.0 }
}
impl<T: Resolver> OtherTrait for Wrapper<T> {}
impl Resolver {}
";
    assert_eq!(find_trait_impl_header_line(impl_src, 3, "Resolver"), Some(3));
    assert_eq!(extract_block_range_at_line(impl_src, 3), (3, 5));
    assert_eq!(find_trait_impl_header_line(impl_src, 7, "Resolver"), Some(7));
    assert_eq!(extract_block_range_at_line(impl_src, 7), (7, 9));
    // Must reject trait bound `impl<T: Resolver> OtherTrait` and inherent `impl Resolver {}`!
    assert_eq!(find_trait_impl_header_line(impl_src, 10, "Resolver"), None);
    assert_eq!(find_trait_impl_header_line(impl_src, 11, "Resolver"), None);

    // 2. Batch `read(targets=[...])` + search auto-members + diag enrichment on temp Rust crate.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"w1_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "\
pub struct Config {
    pub timeout_ms: u64,
    pub max_retries: usize,
}

impl Config {
    pub fn with_timeout(&self, ms: u64) -> u64 {
        self.timeout_ms + ms
    }
}

pub fn alpha(x: i32) -> i32 {
    x + 1
}

pub fn beta(y: i32) -> i32 {
    y * 2
}
",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // Batch read two symbols in 1 call!
    let batch = hub
        .dispatch(
            "read",
            json!({
                "targets": ["src/lib.rs::alpha", "src/lib.rs::beta"],
                "view": "body"
            }),
        )
        .await;
    assert!(!batch.is_error(), "batch read failed: {}", batch.summary);
    let batch_items = batch.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert_eq!(batch_items.len(), 2);
    let compact_batch = render_compact("read", &batch);
    assert!(compact_batch.contains("x + 1"), "missing alpha body: {compact_batch}");
    assert!(compact_batch.contains("y * 2"), "missing beta body: {compact_batch}");

    // Symbol search on `Config` ranks `struct Config` first and auto-attaches its fields (members)!
    let sym = hub
        .dispatch("search", json!({"query": "Config", "kind": "symbol"}))
        .await;
    assert!(!sym.is_error());
    let sym_items = sym.data.as_ref().unwrap()["items"].as_array().unwrap();
    // DERIVATION: fixture declares `struct Config` and `impl Config { fn with_timeout }` -> 2 matches, struct first.
    assert_eq!(sym_items.len(), 2);
    assert_eq!(sym_items[0]["kind"], "struct");
    assert_eq!(sym_items[0]["name"], "Config");
    let members = sym_items[0]["members"].as_array().expect("auto-attached struct fields");
    assert!(members.iter().any(|m| m.as_str().unwrap_or("").contains("timeout_ms")));
    assert!(members.iter().any(|m| m.as_str().unwrap_or("").contains("max_retries")));

    // Compact format achieves >= 2.5x compression over JSON on repeated file-grouped references!
    let mut big_hits = Vec::new();
    for line_no in 1..=40 {
        big_hits.push(json!({
            "file": "source/Acme.PluginModule/Commands/DocumentTools/CopyItemToTemplate/Services/CopyItemToTemplateCommandService.cs",
            "line": line_no,
            "text": "_processLauncher.OpenFileWithDefaultApp(reportPath);",
            "containingHandle": "acme-plugin-v2::sym:99d4f948171f",
            "containingSymbol": "Acme.PluginModule.Commands.DocumentTools.CopyItemToTemplate.Services.CopyItemToTemplateCommandService.Execute(System.String)"
        }));
    }
    let refs_res = semantic::types::AgentResult::ok(
        "Semantic references.",
        json!({ "items": big_hits, "returned": 40, "total": 40, "truncated": false }),
    );
    let json_len = serde_json::to_string(&refs_res).unwrap().len();
    let compact_len = render_compact("read", &refs_res).len();
    // DERIVATION: 40 identical-file references repeat ~300 chars of JSON keys + full path + namespace;
    // file-grouped compact rendering must compress by at least 2.5x.
    assert!(
        compact_len * 5 < json_len * 2,
        "expected >=2.5x compression: compact={compact_len}, json={json_len}"
    );

    // Rust diagnostic enrichment resolves E0599 (no method), E0609 (no field), and E0425 (cannot find).
    let fake_diags = vec![
        json!({
            "file": "src/lib.rs", "line": 12, "col": 5, "severity": "Error", "code": "E0599",
            "message": "no method named `set_timeout` found for struct `Config` in the current scope"
        }),
        json!({
            "file": "src/lib.rs", "line": 12, "col": 5, "severity": "Error", "code": "E0609",
            "message": "no field `retries` on type `&Config`"
        }),
        json!({
            "file": "src/lib.rs", "line": 12, "col": 5, "severity": "Error", "code": "E0425",
            "message": "cannot find function `alph` in this scope"
        }),
    ];
    let hints = enrich_rust_diagnostics(root, &fake_diags);
    let joined = hints.join("\n");
    assert!(joined.contains("with_timeout"), "E0599 hint must suggest real Config method: {joined}");
    assert!(joined.contains("max_retries"), "E0609 hint must list real Config fields: {joined}");
    assert!(joined.contains("alpha"), "E0425 hint must list similar workspace symbol: {joined}");

    hub.shutdown().await;
}

#[test]
fn wave2_route_unit_prefers_solution_over_auxiliary_csproj() {
    use semantic::routing::{route_unit, RouteDecision};
    use semantic::types::{WorkspaceUnit, WorkspaceUnitKind};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let units = vec![
        WorkspaceUnit {
            alias: "MainApp".to_string(),
            kind: WorkspaceUnitKind::Solution,
            entry_point: root.join("MainApp.sln"),
            root_dir: root.to_path_buf(),
            configuration: None,
            referenced_project_dirs: vec![],
        },
        WorkspaceUnit {
            alias: "TestBridge".to_string(),
            kind: WorkspaceUnitKind::Project,
            entry_point: root.join("tools").join("TestBridge.csproj"),
            root_dir: root.join("tools"),
            configuration: None,
            referenced_project_dirs: vec![],
        },
        WorkspaceUnit {
            alias: "UiTests".to_string(),
            kind: WorkspaceUnitKind::Project,
            entry_point: root.join("tests").join("UiTests.csproj"),
            root_dir: root.join("tests"),
            configuration: None,
            referenced_project_dirs: vec![],
        },
    ];

    // No target (e.g. `workspace(action="projects")`) resolves cleanly to the .sln instead of Ambiguous.
    match route_unit(&units, root, None, None) {
        RouteDecision::Unit(u) => assert_eq!(u.alias, "MainApp"),
        other => panic!("expected MainApp solution, got {other:?}"),
    }

    // Bare C# symbol handle resolves to the .sln even when auxiliary .csproj units exist.
    match route_unit(&units, root, Some("sym:0123456789ab"), None) {
        RouteDecision::Unit(u) => assert_eq!(u.alias, "MainApp"),
        other => panic!("expected MainApp solution for sym handle, got {other:?}"),
    }

    // Explicit `<alias>::` still targets the auxiliary .csproj directly.
    match route_unit(&units, root, Some("TestBridge::Runner"), None) {
        RouteDecision::Unit(u) => assert_eq!(u.alias, "TestBridge"),
        other => panic!("expected explicit TestBridge alias to route directly, got {other:?}"),
    }
}

#[tokio::test]
async fn wave2_inflight_context_is_never_evicted_by_lru() {
    use semantic::discovery::discover_workspace;

    let tmp = tempfile::tempdir().unwrap();
    let p_root = tmp.path().join("primary_ws");
    let ws1 = tmp.path().join("ws1");
    let ws2 = tmp.path().join("ws2");
    let ws3 = tmp.path().join("ws3");
    for (dir, name) in [
        (&p_root, "primary_ws"),
        (&ws1, "ws1"),
        (&ws2, "ws2"),
        (&ws3, "ws3"),
    ] {
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        fs::write(dir.join("src/lib.rs"), format!("pub fn {name}_fn() -> i32 {{ 1 }}\n")).unwrap();
    }

    let disc = discover_workspace(Some(&p_root), None).unwrap();
    // Tight cap of 2 contexts (primary + 1 non-primary) to force LRU pressure deterministically.
    let hub = Hub::from_discovery_with_max_contexts(disc, 2);

    // Load ws1 via stateless workspace param -> loaded count = 2 (primary + ws1).
    let r1 = hub
        .dispatch(
            "read",
            json!({ "target": "src/lib.rs:1-1", "workspace": ws1.to_string_lossy() }),
        )
        .await;
    assert!(!r1.is_error());
    assert_eq!(hub.loaded_context_count(), 2);

    // Pin ws1 as in-flight (simulating a long-running LSP call), then load ws2!
    let pin = hub.pin_loaded_context(&ws1).expect("ws1 must be loaded");
    let r2 = hub
        .dispatch(
            "read",
            json!({ "target": "src/lib.rs:1-1", "workspace": ws2.to_string_lossy() }),
        )
        .await;
    assert!(!r2.is_error());
    // DERIVATION: primary is pinned, ws1 has in_flight=1, ws2 was just loaded -> soft cap holds 3 contexts without killing ws1!
    assert_eq!(hub.loaded_context_count(), 3);
    assert!(hub.pin_loaded_context(&ws1).is_some(), "ws1 must still be resident while in-flight");

    // Once the in-flight request completes, loading ws3 reclaims idle contexts back down to cap = 2.
    drop(pin);
    let r3 = hub
        .dispatch(
            "read",
            json!({ "target": "src/lib.rs:1-1", "workspace": ws3.to_string_lossy() }),
        )
        .await;
    assert!(!r3.is_error());
    assert_eq!(hub.loaded_context_count(), 2);

    hub.shutdown().await;
}

#[cfg(windows)]
#[tokio::test]
async fn wave2_rust_named_pipe_daemon_roundtrip_and_shutdown() {
    use semantic::rust_daemon::{serve_rust_daemon_on_pipe, RustDaemonClient};
    use rust_backend::RustWorkspaceBackend;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"daemon_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn compute_answer() -> i32 {\n    42\n}\n",
    )
    .unwrap();

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pipe_path = format!(r"\\.\pipe\semantic-rust-test-{}-{nonce}", std::process::id());
    let backend = Arc::new(RustWorkspaceBackend::new(root.join("Cargo.toml")));

    let server_pipe = pipe_path.clone();
    let server_backend = Arc::clone(&backend);
    let server_task = tokio::spawn(async move {
        serve_rust_daemon_on_pipe(&server_pipe, server_backend, Some(Duration::from_secs(30))).await
    });

    // Give the server task a moment to publish the first pipe instance.
    let client1 = RustDaemonClient::with_pipe_path(root.join("Cargo.toml"), pipe_path.clone());
    let mut ready = false;
    for _ in 0..40 {
        if let Ok(res) = client1.send_rpc_once("health", json!({})).await {
            if !res.is_error() && res.data.as_ref().and_then(|d| d["ready"].as_bool()) == Some(true) {
                ready = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(ready, "Rust Named Pipe daemon did not become ready");

    // Client 1 runs symbol search over Named Pipe.
    let search_res = client1
        .send_rpc_once("search", json!({ "query": "compute_answer", "kind": "symbol" }))
        .await
        .expect("daemon search RPC");
    assert!(!search_res.is_error(), "search failed: {}", search_res.summary);
    let items = search_res.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["name"], "compute_answer");

    // Independent Client 2 connects to the SAME running daemon and reads the body!
    let client2 = RustDaemonClient::with_pipe_path(root.join("Cargo.toml"), pipe_path.clone());
    let read_res = client2
        .send_rpc_once("read", json!({ "target": "src/lib.rs::compute_answer", "view": "body" }))
        .await
        .expect("daemon read RPC");
    assert!(!read_res.is_error(), "read failed: {}", read_res.summary);
    assert!(read_res.data.as_ref().unwrap()["content"]
        .as_str()
        .unwrap_or("")
        .contains("42"));

    // Graceful remote shutdown stops the pipe server cleanly.
    client2.shutdown_remote().await;
    let joined = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("server task should exit promptly on shutdown")
        .expect("server join ok");
    assert!(joined.is_ok(), "server exited with error: {joined:?}");
    backend.shutdown().await;
}

#[tokio::test]
async fn wave2_context_program_slicer_and_session_dedup() {
    use semantic::format::render_compact;
    use semantic::mcp::handle_tool_call_with_cache;
    use semantic::session_cache::SessionWorkingSet;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"slice_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let lib_rs = root.join("src/lib.rs");
    fs::write(
        &lib_rs,
        "pub trait Engine {\n    fn run(&self) -> i32;\n}\n\npub fn run_engine(e: &dyn Engine) -> i32 {\n    e.run() + 10\n}\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Semantic program slicer `context(targets=[...])` deduplicates repeated targets and renders compactly.
    let slice_res = hub
        .dispatch(
            "context",
            json!({
                "targets": ["src/lib.rs::Engine", "src/lib.rs::run_engine", "src/lib.rs::Engine"],
                "include": "body"
            }),
        )
        .await;
    assert!(!slice_res.is_error(), "slice failed: {}", slice_res.summary);
    let data = slice_res.data.as_ref().unwrap();
    assert_eq!(data["slice"], true);
    let targets = data["targets"].as_array().unwrap();
    // DERIVATION: 3 input targets with 1 duplicate -> 2 unique targets in slice.
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0]["kind"], "interface/trait");
    assert_eq!(targets[1]["kind"], "callable");

    let compact_slice = render_compact("context", &slice_res);
    assert!(compact_slice.contains("=== [1] src/lib.rs::Engine (interface/trait) ==="), "compact:\n{compact_slice}");
    assert!(compact_slice.contains("e.run() + 10"), "compact:\n{compact_slice}");
    assert!(!compact_slice.contains("\"slice\":true"), "must render dense text, not raw JSON");

    // 2. Session working-set dedup: 1st read returns full body -> 2nd read returns compact [unchanged]
    // -> different session still gets full body -> force=true returns full body -> disk edit invalidates!
    let cache = SessionWorkingSet::new();
    let call_read = |session: &str, force: bool| {
        let mut args = json!({
            "target": "src/lib.rs:1-7",
            "session": session
        });
        if force {
            args["force"] = json!(true);
        }
        json!({ "name": "read", "arguments": args })
    };

    let r1 = handle_tool_call_with_cache(&hub, Some(&cache), json!(1), call_read("agent-a", false)).await;
    let t1 = r1["result"]["content"][0]["text"].as_str().unwrap();
    assert!(t1.contains("e.run() + 10"), "first read must return code: {t1}");

    let r2 = handle_tool_call_with_cache(&hub, Some(&cache), json!(2), call_read("agent-a", false)).await;
    let t2 = r2["result"]["content"][0]["text"].as_str().unwrap();
    assert!(t2.contains("Unchanged since earlier read"), "second read must dedup: {t2}");
    assert!(!t2.contains("e.run() + 10"), "dedup must omit repeated code: {t2}");

    // Different session (agent-b) must NOT get agent-a's dedup stub!
    let r3 = handle_tool_call_with_cache(&hub, Some(&cache), json!(3), call_read("agent-b", false)).await;
    let t3 = r3["result"]["content"][0]["text"].as_str().unwrap();
    assert!(t3.contains("e.run() + 10"), "isolated session must receive full code: {t3}");

    // force=true bypasses dedup for agent-a.
    let r4 = handle_tool_call_with_cache(&hub, Some(&cache), json!(4), call_read("agent-a", true)).await;
    let t4 = r4["result"]["content"][0]["text"].as_str().unwrap();
    assert!(t4.contains("e.run() + 10"), "force=true must re-read full code: {t4}");

    // Modify file on disk (different length + mtime) -> agent-a MUST see updated content without force!
    fs::write(
        &lib_rs,
        "pub trait Engine {\n    fn run(&self) -> i32;\n}\n\npub fn run_engine(e: &dyn Engine) -> i32 {\n    e.run() + 99999\n}\n",
    )
    .unwrap();
    let r5 = handle_tool_call_with_cache(&hub, Some(&cache), json!(5), call_read("agent-a", false)).await;
    let t5 = r5["result"]["content"][0]["text"].as_str().unwrap();
    assert!(t5.contains("e.run() + 99999"), "disk edit must invalidate session cache immediately: {t5}");

    hub.shutdown().await;
}

#[tokio::test]
async fn wave3_rust_semantic_edit_add_member_inherent_impl_patch_preview_undo_and_compact_diff() {
    rust_backend::scope_test_disable_ra(true, async {
    use semantic::format::render_compact;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"edit_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let lib_rs = root.join("src/lib.rs");
    let original = "pub struct Counter {\n    pub value: i32,\n}\n\nimpl Counter {\n    pub fn new(value: i32) -> Self {\n        Self { value }\n    }\n}\n";
    fs::write(&lib_rs, original).unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Preview mode must NEVER write to disk (`AGENTS.md` Preview Isolation).
    let preview = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/lib.rs::Counter",
                "mode": "preview",
                "arguments": {
                    "position": "add_member",
                    "code": "pub fn doubled(&self) -> i32 {\n    self.value * 2\n}"
                }
            }),
        )
        .await;
    assert!(!preview.is_error(), "preview edit failed: {}", preview.summary);
    assert_eq!(fs::read_to_string(&lib_rs).unwrap(), original, "preview must not touch disk");

    // 2. Apply add_member on `struct Counter` with a method -> MUST insert inside `impl Counter`, NOT inside `struct Counter`!
    let applied = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/lib.rs::Counter",
                "mode": "apply",
                "arguments": {
                    "position": "add_member",
                    "code": "pub fn doubled(&self) -> i32 {\n    self.value * 2\n}",
                    "verify": false
                }
            }),
        )
        .await;
    assert!(!applied.is_error(), "apply edit failed: {}", applied.summary);
    let after_add = fs::read_to_string(&lib_rs).unwrap();
    let struct_pos = after_add.find("pub struct Counter").unwrap();
    let impl_pos = after_add.find("impl Counter").unwrap();
    let doubled_pos = after_add.find("pub fn doubled").unwrap();
    assert!(
        doubled_pos > impl_pos && impl_pos > struct_pos,
        "method must be inserted inside `impl Counter`, got:\n{after_add}"
    );

    // Compact renderer must show Rust diffs cleanly!
    let compact = render_compact("refactor", &applied);
    assert!(compact.contains("diff src/lib.rs:"), "compact must include diff header:\n{compact}");
    assert!(compact.contains("pub fn doubled"), "compact must include diff lines:\n{compact}");

    let undo_id = applied.data.as_ref().unwrap()["undoId"].as_str().unwrap().to_string();

    // 3. Scoped oldText/newText patch inside `Counter::new`.
    let patched = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/lib.rs::Counter::new",
                "mode": "apply",
                "arguments": {
                    "oldText": "Self { value }",
                    "newText": "Self { value: value.max(0) }",
                    "verify": false
                }
            }),
        )
        .await;
    assert!(!patched.is_error(), "scoped patch failed: {}", patched.summary);
    assert!(fs::read_to_string(&lib_rs).unwrap().contains("value.max(0)"));

    // 4. Undo patch + undo add_member -> exact original file restored!
    let u1 = hub
        .dispatch("refactor", json!({ "operation": "undo", "target": "" }))
        .await;
    assert!(!u1.is_error(), "undo 1 failed: {}", u1.summary);
    let u2 = hub
        .dispatch("refactor", json!({ "operation": "undo", "target": undo_id }))
        .await;
    assert!(!u2.is_error(), "undo 2 failed: {}", u2.summary);
    assert_eq!(fs::read_to_string(&lib_rs).unwrap(), original);

    hub.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn wave32_antispill_range_search_short_file_auto_and_clippy_test() {
    use semantic::format::render_compact;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"w32_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn adds() { assert_eq!(super::add(2, 3), 5); }\n}\n",
    )
    .unwrap();
    let mut big = String::new();
    for i in 1..=250 {
        big.push_str(&format!(
            "pub fn generated_item_{i:03}() -> usize {{ {i} }} // padding line to exceed 10KB without inline cap\n"
        ));
    }
    fs::write(root.join("src/big.rs"), &big).unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Default inline budget on compact range (< 180 lines) stays < 9.5 KB and includes nextStartLine;
    //    explicit large ranges (>= 180 lines, e.g. 1-250) use the 44 KB ceiling without 8.5 KB truncation!
    let range_res = hub
        .dispatch("read", json!({ "target": "src/big.rs:1-150", "view": "range" }))
        .await;
    assert!(!range_res.is_error(), "range failed: {}", range_res.summary);
    let rendered_range = render_compact("read", &range_res);
    assert!(
        rendered_range.len() < 9_500,
        "compact range must stay below 10KB inline threshold, got {} chars",
        rendered_range.len()
    );
    assert!(
        rendered_range.contains("startLine="),
        "truncated range must tell caller how to continue: {rendered_range}"
    );
    let large_range_res = hub
        .dispatch("read", json!({ "target": "src/big.rs:1-250", "view": "range" }))
        .await;
    assert!(!large_range_res.is_error(), "large range failed: {}", large_range_res.summary);
    assert_eq!(
        large_range_res.data.as_ref().unwrap()["endLine"],
        json!(250),
        "explicit 1-250 range must deliver all 250 lines without 8.5KB truncation"
    );

    // 2. Oversized compact search output stays below 10 KB inline with offset hint!
    let search_res = hub
        .dispatch("search", json!({ "query": "generated_item_", "kind": "text", "limit": 250 }))
        .await;
    let rendered_search = render_compact("search", &search_res);
    assert!(
        rendered_search.len() < 9_800,
        "search must stay below 10KB inline threshold, got {} chars",
        rendered_search.len()
    );
    assert!(
        rendered_search.contains("inline cap reached"),
        "expected inline cap footer: {}",
        &rendered_search[rendered_search.len().saturating_sub(200)..]
    );

    // 3. `view="auto"` on a short file (<=90 lines) returns full numbered source in 1 shot,
    //    while explicit `view="outline"` still returns syntax outline!
    let auto_res = hub
        .dispatch("read", json!({ "target": "src/lib.rs", "view": "auto" }))
        .await;
    assert!(auto_res.data.as_ref().unwrap().get("content").is_some(), "auto on short file must return content");
    let out_res = hub
        .dispatch("read", json!({ "target": "src/lib.rs", "view": "outline" }))
        .await;
    assert_eq!(out_res.data.as_ref().unwrap()["mode"], "syntax");

    // 4. Synchronous `build(action="clippy_test", arguments={lib: true})` runs clippy -D warnings + cargo test --lib in 1 call!
    let bt_res = hub
        .dispatch("build", json!({ "action": "clippy_test", "arguments": { "lib": true } }))
        .await;
    assert!(!bt_res.is_error(), "clippy_test failed: {}", bt_res.summary);
    assert!(bt_res.summary.contains("clippy") && bt_res.summary.contains("test"));

    hub.shutdown().await;
}

#[tokio::test]
async fn wave5_exclude_tests_prod_lines_verify_all_targets_and_build_env() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("tests")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"w5_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    // 5 prod lines + 7 test lines = 12 total lines
    fs::write(
        root.join("src/lib.rs"),
        "pub mod attestation;\n\npub fn prod_calc() -> i32 {\n    42\n}\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn calc_fact_kind_inline_test() {\n        assert_eq!(std::env::var(\"WAVE5_MAGIC\").as_deref(), Ok(\"ok_42\"));\n    }\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/attestation.rs"),
        "pub fn attest_marker() -> &'static str {\n    \"calc_fact_kind_in_prod\"\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("tests/it.rs"),
        "use w5_demo::nonexistent_broken_import;\n#[test]\nfn calc_fact_kind_it() {}\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. outline reports exact totalLines (12) and prodLines (5) excluding #[cfg(test)] block!
    let out = hub
        .dispatch("read", json!({ "target": "src/lib.rs", "view": "outline" }))
        .await;
    assert!(!out.is_error(), "outline failed: {}", out.summary);
    let out_data = out.data.as_ref().unwrap();
    // DERIVATION: 5 lines before #[cfg(test)] + 7 lines inside #[cfg(test)] mod tests { ... } = 12 total.
    assert_eq!(out_data["lines"], 12);
    assert_eq!(out_data["prodLines"], 5);
    assert!(out.summary.contains("12 lines, 5 prod"), "summary: {}", out.summary);

    // 2. search(text, excludeTests=true) skips tests/it.rs AND inline #[cfg(test)], keeps src/attestation.rs!
    let with_tests = hub
        .dispatch("search", json!({ "query": "calc_fact_kind", "kind": "text" }))
        .await;
    let all_items = with_tests.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert_eq!(all_items.len(), 3, "expected prod + inline test + it.rs hits");

    let prod_only = hub
        .dispatch(
            "search",
            json!({
                "query": "calc_fact_kind",
                "kind": "text",
                "arguments": { "excludeTests": true }
            }),
        )
        .await;
    let prod_items = prod_only.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert_eq!(prod_items.len(), 1, "only src/attestation.rs must remain: {prod_items:?}");
    assert_eq!(prod_items[0]["file"], "src/attestation.rs");

    // 3. search(file, excludeTests=true) skips tests/it.rs and keeps src/attestation.rs!
    let files_only = hub
        .dispatch(
            "search",
            json!({ "query": ".rs", "kind": "file", "arguments": { "excludeTests": true } }),
        )
        .await;
    let file_items = files_only.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert!(file_items.iter().any(|v| v == "src/attestation.rs"));
    assert!(!file_items.iter().any(|v| v == "tests/it.rs"));

    // 4. verify(level="cargo") defaults allTargets=true -> catches broken import in tests/it.rs!
    let ver = hub
        .dispatch("verify", json!({ "scope": "workspace", "level": "cargo" }))
        .await;
    let vdata = ver.data.as_ref().unwrap();
    assert!(
        vdata["errors"].as_u64().unwrap_or(0) >= 1,
        "verify(level=cargo) must catch broken integration test by default: {}",
        ver.summary
    );
    // With allTargets=false, lib-only check passes with 0 errors.
    let ver_lib = hub
        .dispatch(
            "verify",
            json!({ "scope": "workspace", "level": "cargo", "arguments": { "allTargets": false } }),
        )
        .await;
    assert_eq!(ver_lib.data.as_ref().unwrap()["errors"], 0);

    // 5. build(action="test", arguments={lib: true, noFailFast: true, env: {"WAVE5_MAGIC": "ok_42"}}) passes env var!
    let t_res = hub
        .dispatch(
            "build",
            json!({
                "action": "test",
                "arguments": {
                    "lib": true,
                    "noFailFast": true,
                    "env": { "WAVE5_MAGIC": "ok_42" }
                }
            }),
        )
        .await;
    assert!(!t_res.is_error(), "build test with env failed: {}", t_res.summary);
    assert!(t_res.summary.contains("1 passed"), "summary: {}", t_res.summary);

    hub.shutdown().await;
}

#[tokio::test]
async fn ts_angular_polyglot_routing_outline_slice_paired_html_and_batch_edit_work() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src/app")).unwrap();
    // Polyglot shared root (.sln/.slnx + Angular package.json in the same folder)
    fs::write(
        root.join("Demo.sln"),
        "Microsoft Visual Studio Solution File, Format Version 12.00\n",
    )
    .unwrap();
    fs::write(
        root.join("package.json"),
        r#"{"name":"demo-ui","dependencies":{"@angular/core":"^22.0.0"},"devDependencies":{"typescript":"^6.0.0"}}"#,
    )
    .unwrap();
    fs::write(
        root.join("tsconfig.json"),
        r#"{"compilerOptions":{"target":"ES2022","module":"ESNext","strict":true}}"#,
    )
    .unwrap();
    fs::write(
        root.join("src/app/widget.component.ts"),
        "@Component({\n  selector: 'fc-widget',\n  standalone: true,\n  templateUrl: './widget.component.html',\n})\nexport class WidgetComponent {\n  readonly count = signal(0);\n  increment(): void {\n    this.count.update(v => v + 1);\n  }\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/app/widget.component.html"),
        "<button (click)=\"increment()\">{{ count() }}</button>\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Outline on .component.ts routes to Frontend (not .sln!) and includes pairedTemplate!
    let out = hub
        .dispatch(
            "read",
            json!({ "target": "src/app/widget.component.ts", "view": "outline" }),
        )
        .await;
    assert!(!out.is_error(), "TS outline failed: {}", out.summary);
    assert!(
        out.summary.contains("widget.component.html"),
        "outline must show paired template: {}",
        out.summary
    );
    assert!(
        out.summary.contains("11 lines, 11 prod"),
        "outline must report prod lines: {}",
        out.summary
    );

    // 2. context(targets=[...]) slices TS component AND automatically attaches paired .component.html!
    let slice = hub
        .dispatch(
            "context",
            json!({ "targets": ["src/app/widget.component.ts::WidgetComponent"], "include": "body" }),
        )
        .await;
    assert!(!slice.is_error(), "TS context slice failed: {}", slice.summary);
    let compact = render_compact("context", &slice);
    assert!(
        compact.contains("WidgetComponent") && compact.contains("pairedTemplate") && compact.contains("(click)=\"increment()\""),
        "slice must include both TS body and paired HTML template:\n{compact}"
    );

    // 3. Atomic batch refactor(edit) across .component.ts + .component.html + undo!
    let edit = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "mode": "apply",
                "arguments": {
                    "verify": false,
                    "autoImport": false,
                    "edits": [
                        {
                            "target": "src/app/widget.component.ts::WidgetComponent",
                            "position": "add_member",
                            "code": "reset(): void { this.count.set(0); }"
                        },
                        {
                            "target": "src/app/widget.component.html",
                            "oldText": "<button (click)=\"increment()\">{{ count() }}</button>",
                            "newText": "<button (click)=\"increment()\">{{ count() }}</button>\n<button (click)=\"reset()\">Reset</button>"
                        }
                    ]
                }
            }),
        )
        .await;
    assert!(!edit.is_error(), "TS+HTML batch edit failed: {}", edit.summary);
    assert!(fs::read_to_string(root.join("src/app/widget.component.ts"))
        .unwrap()
        .contains("reset(): void"));
    assert!(fs::read_to_string(root.join("src/app/widget.component.html"))
        .unwrap()
        .contains("(click)=\"reset()\""));

    let undo_id = edit.data.as_ref().unwrap()["undoId"].as_str().unwrap();
    let undo2 = hub
        .dispatch("refactor", json!({ "operation": "undo", "target": undo_id }))
        .await;
    assert!(!undo2.is_error(), "TS undo failed: {}", undo2.summary);
    assert!(!fs::read_to_string(root.join("src/app/widget.component.ts"))
        .unwrap()
        .contains("reset(): void"));

    hub.shutdown().await;
}

#[tokio::test]
async fn wave51_compact_outline_inline_cap_and_batch_file_line_ranges() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"w51_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub mod alpha;\npub mod beta;\npub mod big;\n",
    )
    .unwrap();
    fs::write(
        root.join("src/alpha.rs"),
        "// ALPHA_L1\npub fn a2() -> i32 { 2 } // ALPHA_L2\npub fn a3() -> i32 { 3 } // ALPHA_L3\npub fn a4() -> i32 { 4 } // ALPHA_L4\n// ALPHA_L5\n// ALPHA_L6\n",
    )
    .unwrap();
    fs::write(
        root.join("src/beta.rs"),
        "// BETA_L1\n// BETA_L2\npub fn b3() -> i32 { 3 } // BETA_L3\npub fn b4() -> i32 { 4 } // BETA_L4\npub fn b5() -> i32 { 5 } // BETA_L5\n// BETA_L6\n",
    )
    .unwrap();
    let mut big_src = String::new();
    for i in 1..=140 {
        big_src.push_str(&format!(
            "pub fn compute_structural_geometry_variant_{i:03}(input_length_mm: f64, tolerance_mm: f64) -> f64 {{ input_length_mm + tolerance_mm + {i}.0 }}\n"
        ));
    }
    fs::write(root.join("src/big.rs"), &big_src).unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Batch read with explicit `file:start-end` targets in 1 call (even with default view="auto")
    let batch = hub
        .dispatch(
            "read",
            json!({ "targets": ["src/alpha.rs:2-4", "src/beta.rs:3-5"] }),
        )
        .await;
    assert!(!batch.is_error(), "batch range read failed: {}", batch.summary);
    let batch_txt = render_compact("read", &batch);
    assert!(
        batch_txt.contains("ALPHA_L2")
            && batch_txt.contains("ALPHA_L4")
            && batch_txt.contains("BETA_L3")
            && batch_txt.contains("BETA_L5"),
        "expected requested slices in batch output:\n{batch_txt}"
    );
    assert!(
        !batch_txt.contains("ALPHA_L1")
            && !batch_txt.contains("ALPHA_L5")
            && !batch_txt.contains("BETA_L1")
            && !batch_txt.contains("BETA_L6"),
        "batch slices must not leak out-of-range lines:\n{batch_txt}"
    );

    // 2. Compact outline omits redundant `[rs:...]` path handles AND stays < 9.5 KB inline on 140 decls
    let big_out = hub
        .dispatch("read", json!({ "target": "src/big.rs", "view": "outline" }))
        .await;
    assert!(!big_out.is_error(), "big outline failed: {}", big_out.summary);
    let big_txt = render_compact("read", &big_out);
    assert!(
        !big_txt.contains("[rs:") && !big_txt.contains("::rs:"),
        "outline lines must not repeat path-bearing handles:\n{big_txt}"
    );
    assert!(
        big_txt.len() < 9_500,
        "outline must stay inside ~10 KB inline ceiling, got {} chars",
        big_txt.len()
    );
    assert!(
        big_txt.contains("compute_structural_geometry_variant_001")
            && big_txt.contains("outline capped at inline budget"),
        "expected capped outline with offset footer:\n{big_txt}"
    );

    // 3. Batch outline renders both files compactly without redundant handles or budgetSkipped
    let batch_out = hub
        .dispatch(
            "read",
            json!({ "targets": ["src/alpha.rs", "src/beta.rs"], "view": "outline" }),
        )
        .await;
    assert!(!batch_out.is_error(), "batch outline failed: {}", batch_out.summary);
    let bo_txt = render_compact("read", &batch_out);
    assert!(
        bo_txt.contains("pub fn a2")
            && bo_txt.contains("pub fn b3")
            && !bo_txt.contains("[rs:")
            && !bo_txt.contains("budgetSkipped"),
        "unexpected batch outline:\n{bo_txt}"
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn wave6_build_log_drilldown_strict_clippy_and_angular_degraded_gate() {
    use semantic::format::render_compact;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"wave6_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        r#"pub fn risky_parse(s: &str) -> i32 {
    s.parse::<i32>().unwrap()
}

#[cfg(test)]
mod tests {
    #[test]
    fn noisy_failure_exceeding_tail() {
        println!("EARLY_DIAGNOSTIC_MARKER_LINE_ONE");
        for i in 0..55 {
            println!("extra trailing noise row {i}");
        }
        panic!("boom_after_noise");
    }
}
"#,
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Failing cargo test persists full log (`artifact://build/<id>`) + TOC, drillable via read & search
    let test_res = hub
        .dispatch("build", json!({ "action": "test", "arguments": { "lib": true } }))
        .await;
    assert!(test_res.is_error(), "expected failing test to return status=error");
    let handle = test_res
        .artifact
        .clone()
        .expect("failing cargo test must attach durable artifact://build/<id> handle");
    assert!(handle.starts_with("artifact://build/"), "unexpected handle: {handle}");

    let compact_build = render_compact("build", &test_res);
    assert!(
        compact_build.contains("LOG MAP:") && compact_build.contains(&handle),
        "compact build output must include LOG MAP and LOG handle:\n{compact_build}"
    );
    // Tail is capped at 40 lines, so EARLY_DIAGNOSTIC_MARKER_LINE_ONE was truncated out of inline output,
    // yet MUST be retrievable via search(scope=handle) and read(target=handle)!
    assert!(
        !compact_build.contains("EARLY_DIAGNOSTIC_MARKER_LINE_ONE"),
        "inline tail should stay bounded at 40 lines"
    );

    let log_search = hub
        .dispatch(
            "search",
            json!({ "query": "EARLY_DIAGNOSTIC_MARKER_LINE_ONE", "scope": handle, "kind": "text" }),
        )
        .await;
    assert!(!log_search.is_error(), "build log search failed: {}", log_search.summary);
    let search_txt = render_compact("search", &log_search);
    assert!(
        search_txt.contains("EARLY_DIAGNOSTIC_MARKER_LINE_ONE"),
        "search(scope=artifact) must find truncated lines:\n{search_txt}"
    );

    let matched_line = log_search.data.as_ref().unwrap()["items"][0]["line"]
        .as_u64()
        .unwrap();
    let log_slice = hub
        .dispatch(
            "read",
            json!({ "target": format!("{handle}:{}-{}", matched_line, matched_line + 2) }),
        )
        .await;
    assert!(!log_slice.is_error(), "build log slice read failed: {}", log_slice.summary);
    assert!(
        render_compact("read", &log_slice).contains("EARLY_DIAGNOSTIC_MARKER_LINE_ONE"),
        "read(artifact:L1-L2) must return the exact requested lines"
    );

    // 2. Strict clippy profile catches production `.unwrap()` via `clippy::unwrap_used`
    let strict_res = hub
        .dispatch(
            "build",
            json!({ "action": "clippy", "arguments": { "lintProfile": "strict" } }),
        )
        .await;
    assert!(strict_res.is_error(), "strict clippy must fail on production .unwrap()");
    let strict_txt = render_compact("build", &strict_res);
    assert!(
        strict_txt.contains("LINT PROFILE: strict") && strict_txt.contains("unwrap_used"),
        "expected strict profile + unwrap_used diagnostic:\n{strict_txt}"
    );

    hub.shutdown().await;

    // 3. Angular workspace without local `ngc` must honestly mark typecheck as degraded
    let ng_tmp = tempfile::tempdir().unwrap();
    let ng_root = ng_tmp.path();
    fs::write(
        ng_root.join("package.json"),
        r#"{"name":"ng-degraded-test","dependencies":{"@angular/core":"^18.0.0"}}"#,
    )
    .unwrap();
    fs::write(ng_root.join("angular.json"), r#"{"version":1,"projects":{}}"#).unwrap();
    fs::write(ng_root.join("tsconfig.json"), r#"{"compilerOptions":{"noEmit":true}}"#).unwrap();
    let ng_hub = Hub::discover(Some(ng_root), None).unwrap();
    let ng_res = ng_hub.dispatch("build", json!({ "action": "typecheck" })).await;
    assert!(
        ng_res.degraded,
        "Angular typecheck without local ngc must report degraded=true: {ng_res:?}"
    );
    let ng_txt = render_compact("build", &ng_res);
    assert!(
        ng_txt.contains("DEGRADED:") && ng_txt.contains("angular-templates"),
        "expected DEGRADED notice naming skipped angular-templates:\n{ng_txt}"
    );
    ng_hub.shutdown().await;
}

#[tokio::test]
async fn wave6_batch_search_include_parallel_read_default_dedup_and_file_cache() {
    use semantic::file_cache::FileContentCache;
    use semantic::format::render_compact;
    use semantic::mcp::handle_tool_call_with_cache;
    use semantic::session_cache::SessionWorkingSet;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"batch_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let a_rs = root.join("src/a.rs");
    let b_rs = root.join("src/b.rs");
    let c_rs = root.join("src/c.rs");
    fs::write(&a_rs, "// header a\npub fn alpha_calc(x: i32) -> i32 {\n    x + 101\n}\n").unwrap();
    fs::write(&b_rs, "// header b\npub fn beta_calc(x: i32) -> i32 {\n    x + 202\n}\n").unwrap();
    fs::write(&c_rs, "// header c\npub fn gamma_calc(x: i32) -> i32 {\n    x + 303\n}\n").unwrap();
    fs::write(root.join("src/lib.rs"), "pub mod a;\npub mod b;\npub mod c;\n").unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Batch search (`queries: [...]`) with `include: "context"` runs all 3 queries in 1 call
    let batch_search = hub
        .dispatch(
            "search",
            json!({
                "queries": ["alpha_calc", "beta_calc", "gamma_calc"],
                "kind": "text",
                "include": "context"
            }),
        )
        .await;
    assert!(!batch_search.is_error(), "batch search failed: {}", batch_search.summary);
    let bs_data = batch_search.data.as_ref().unwrap();
    assert_eq!(bs_data["batch"], true);
    // DERIVATION: 3 distinct queries -> 3 ordered result blocks.
    assert_eq!(bs_data["total"], 3);
    let bs_txt = render_compact("search", &batch_search);
    assert!(
        bs_txt.contains("=== [1] alpha_calc")
            && bs_txt.contains("=== [2] beta_calc")
            && bs_txt.contains("=== [3] gamma_calc")
            && bs_txt.contains("x + 101")
            && bs_txt.contains("x + 202"),
        "expected ordered batch blocks + context lines:\n{bs_txt}"
    );

    // 2. Default-ON session dedup (NO explicit `session` or `dedup` flag!) works on single AND batch reads
    let cache = SessionWorkingSet::new();
    let single_req = json!({ "name": "read", "arguments": { "target": "src/a.rs:1-4" } });
    let r1 = handle_tool_call_with_cache(&hub, Some(&cache), json!(1), single_req.clone()).await;
    let t1 = r1["result"]["content"][0]["text"].as_str().unwrap();
    assert!(t1.contains("x + 101"), "first read returns full code: {t1}");

    let r2 = handle_tool_call_with_cache(&hub, Some(&cache), json!(2), single_req).await;
    let t2 = r2["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        t2.contains("Unchanged since earlier read") && !t2.contains("x + 101"),
        "second read must dedup by default without explicit session flag: {t2}"
    );

    // Explicit `dedup: false` opts out cleanly
    let opt_out = json!({ "name": "read", "arguments": { "target": "src/a.rs:1-4", "dedup": false } });
    let r3 = handle_tool_call_with_cache(&hub, Some(&cache), json!(3), opt_out).await;
    assert!(
        r3["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("x + 101"),
        "dedup: false must return full code"
    );

    // Batch parallel read: first batch warms src/b.rs + src/c.rs; second batch deduplicates unchanged targets!
    let batch_req = json!({
        "name": "read",
        "arguments": { "targets": ["src/b.rs:1-4", "src/c.rs:1-4"] }
    });
    let br1 = handle_tool_call_with_cache(&hub, Some(&cache), json!(4), batch_req.clone()).await;
    let bt1 = br1["result"]["content"][0]["text"].as_str().unwrap();
    assert!(bt1.contains("x + 202") && bt1.contains("x + 303"), "batch 1 must return both bodies: {bt1}");

    let br2 = handle_tool_call_with_cache(&hub, Some(&cache), json!(5), batch_req.clone()).await;
    let bt2 = br2["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        bt2.contains("Unchanged since earlier read") && !bt2.contains("x + 202") && !bt2.contains("x + 303"),
        "batch 2 must dedup both unchanged items: {bt2}"
    );

    // Edit src/b.rs on disk -> batch 3 MUST return updated src/b.rs while still deduping unchanged src/c.rs!
    fs::write(&b_rs, "// header b updated\npub fn beta_calc(x: i32) -> i32 {\n    x + 9999\n}\n").unwrap();
    let br3 = handle_tool_call_with_cache(&hub, Some(&cache), json!(6), batch_req).await;
    let bt3 = br3["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        bt3.contains("x + 9999") && bt3.contains("Unchanged since earlier read") && !bt3.contains("x + 303"),
        "disk edit must invalidate only modified target in batch: {bt3}"
    );

    // 3. RAM FileContentCache tracks hits/misses and invalidates on disk edits & workspace invalidation
    let fc = FileContentCache::with_max_bytes(1024 * 1024);
    let first = fc.read_text_file(&c_rs, root).unwrap();
    let second = fc.read_text_file(&c_rs, root).unwrap();
    assert!(std::sync::Arc::ptr_eq(&first, &second), "cache hit must reuse the exact Arc<String>");
    assert_eq!(fc.stats().0, 1);
    assert_eq!(fc.stats().1, 1);

    fc.invalidate_workspace(root);
    assert_eq!(fc.stats().2, 0);

    hub.shutdown().await;
}

#[tokio::test]
async fn wave7_hybrid_bm25_intent_context_ranks_prod_above_tests_and_splits_identifiers() {
    use semantic::format::render_compact;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("tests")).unwrap();
    fs::create_dir_all(root.join("web/src")).unwrap();

    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"billing_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/invoice_billing_service.rs"),
        r#"/// Reconciles invoice payment watermark checkpoints for ledger sync.
pub struct InvoiceBillingService;

impl InvoiceBillingService {
    pub fn reconcile_payment_watermark(&self, invoice_id: u64, watermark: u64) -> u64 {
        invoice_id + watermark
    }
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/unrelated_config.rs"),
        "pub struct AppConfig { pub invoice_prefix: String }\n",
    )
    .unwrap();
    // Spammy test file mentioning the exact keywords 20 times to verify test penalty keeps prod first!
    let mut spam_test = String::from("#[test]\nfn test_invoice_payment_watermark_reconcile() {\n");
    for i in 0..20 {
        spam_test.push_str(&format!(
            "    let invoice_payment_watermark_{i} = {i}; // reconcile watermark invoice payment\n"
        ));
    }
    spam_test.push_str("}\n");
    fs::write(root.join("tests/invoice_billing_tests.rs"), spam_test).unwrap();

    fs::write(
        root.join("web/package.json"),
        r#"{"name":"billing-ui","devDependencies":{"typescript":"^5.0.0"}}"#,
    )
    .unwrap();
    fs::write(
        root.join("web/src/billing.service.ts"),
        "export class BillingService {\n  syncInvoicePaymentWatermark(id: number): number { return id; }\n}\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();
    let res = hub
        .dispatch(
            "context",
            json!({ "task": "where does invoicePayment watermark reconciliation happen" }),
        )
        .await;
    assert!(!res.is_error(), "intent context failed: {}", res.summary);
    let data = res.data.as_ref().unwrap();
    assert_eq!(data["intentContext"], true);

    let terms: Vec<&str> = data["terms"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        terms.contains(&"invoice")
            && terms.contains(&"payment")
            && terms.contains(&"watermark")
            && !terms.contains(&"where")
            && !terms.contains(&"does"),
        "expected CamelCase split + stop-word filtering, got: {terms:?}"
    );

    let syms = data["symbols"].as_array().unwrap();
    assert!(!syms.is_empty(), "expected ranked symbols");
    assert_ne!(
        syms[0]["role"].as_str(),
        Some("test"),
        "production symbol must outrank spammy test file; got top symbol: {:?}",
        syms[0]
    );
    let top_file = syms[0]["file"].as_str().unwrap();
    assert!(
        top_file.contains("invoice_billing_service.rs") || top_file.contains("billing.service.ts"),
        "expected production billing service at rank #1, got: {top_file}"
    );

    let compact = render_compact("context", &res);
    assert!(
        compact.contains("TERMS:")
            && compact.contains("RANKED SYMBOLS:")
            && compact.contains("TOP FILES:")
            && compact.len() < 9_200,
        "unexpected compact intent context:\n{compact}"
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn wave7_semantic_changed_context_maps_git_diff_hunks_to_exact_symbols() {
    use semantic::format::render_compact;
    use std::process::Command as StdCommand;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"diff_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let calc_rs = root.join("src/calc.rs");
    fs::write(
        &calc_rs,
        r#"pub fn unchanged_helper(a: i32) -> i32 {
    a * 2
}

pub fn compute_tax(amount: i32) -> i32 {
    let rate = 10;
    amount * rate / 100
}
"#,
    )
    .unwrap();

    // Initialize a real git repo and make an initial commit.
    let run_git = |args: &[&str]| {
        let st = StdCommand::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .expect("git exec failed");
        assert!(st.success(), "git {args:?} failed");
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "initial"]);

    // Modify ONLY `compute_tax` and create one untracked file `src/extra.rs`.
    fs::write(
        &calc_rs,
        r#"pub fn unchanged_helper(a: i32) -> i32 {
    a * 2
}

pub fn compute_tax(amount: i32) -> i32 {
    let rate = 20;
    let bonus = 5;
    (amount * rate / 100) + bonus
}
"#,
    )
    .unwrap();
    fs::write(root.join("src/extra.rs"), "pub fn brand_new_hook() -> bool { true }\n").unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // Flag-injection base ref must be rejected cleanly.
    let bad = hub
        .dispatch("context", json!({ "target": "changed:--exec=evil" }))
        .await;
    assert!(bad.is_error(), "git flag injection ref must be rejected");

    let res = hub
        .dispatch("context", json!({ "target": "changed" }))
        .await;
    assert!(!res.is_error(), "changed context failed: {}", res.summary);
    let data = res.data.as_ref().unwrap();
    assert_eq!(data["changedContext"], true);
    // DERIVATION: 1 modified tracked file (src/calc.rs) + 1 untracked file (src/extra.rs) = 2 files.
    assert_eq!(data["totalFiles"], 2);

    let files = data["files"].as_array().unwrap();
    let calc_entry = files
        .iter()
        .find(|f| f["file"] == "src/calc.rs")
        .expect("src/calc.rs missing from changed context");
    let calc_syms: Vec<&str> = calc_entry["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert!(
        calc_syms.contains(&"compute_tax") && !calc_syms.contains(&"unchanged_helper"),
        "expected only modified compute_tax, got: {calc_syms:?}"
    );

    let extra_entry = files
        .iter()
        .find(|f| f["file"] == "src/extra.rs")
        .expect("src/extra.rs missing from changed context");
    assert_eq!(extra_entry["untracked"], true);

    let compact = render_compact("context", &res);
    assert!(
        compact.contains("src/calc.rs")
            && compact.contains("compute_tax")
            && compact.contains("brand_new_hook")
            && !compact.contains("unchanged_helper"),
        "unexpected compact changed context:\n{compact}"
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn wave7_multi_unit_build_auto_routing_and_graph_prod_first_collapse() {
    use semantic::format::render_compact;
    use rust_backend::AgentResult;

    // 1. Multi-unit workspace (Rust crate `alpha_core` + Frontend `cloud`)
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("cloud")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"alpha_core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn ok_val() -> i32 { 7 }\n#[cfg(test)]\nmod t { #[test] fn passes() { assert_eq!(super::ok_val(), 7); } }\n",
    )
    .unwrap();
    fs::write(
        root.join("cloud/package.json"),
        r#"{"name":"cloud-ui","devDependencies":{"typescript":"^5.0.0"}}"#,
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();
    assert_eq!(hub.units().len(), 2, "expected Rust + Frontend units");

    // `build(action="test", arguments={lib: true})` with NO target must auto-route to Rust unit!
    let r1 = hub
        .dispatch("build", json!({ "action": "test", "arguments": { "lib": true } }))
        .await;
    assert!(!r1.is_error(), "Rust-arg build(test) must auto-route in multi-unit repo: {}", r1.summary);

    // `build(action="test", target="alpha_core")` with bare Cargo crate name must auto-route to Rust unit!
    let r2 = hub
        .dispatch("build", json!({ "action": "test", "target": "alpha_core" }))
        .await;
    assert!(!r2.is_error(), "Bare crate target build(test) must auto-route in multi-unit repo: {}", r2.summary);

    hub.shutdown().await;

    // 2. Graph renderer puts production hits ahead of tests AND collapses noisy >5-hit files (>12 total).
    let mut items = Vec::new();
    for i in 1..=12 {
        items.push(json!({
            "file": "tests/noisy_tests.rs",
            "line": i * 10,
            "name": format!("test_case_{i}"),
            "text": "call_target()"
        }));
    }
    items.push(json!({
        "file": "src/core.rs",
        "line": 42,
        "name": "Core::dispatch",
        "text": "call_target()"
    }));
    items.push(json!({
        "file": "src/core.rs",
        "line": 84,
        "name": "Core::flush",
        "text": "call_target()"
    }));
    let fake = AgentResult::ok("14 references", json!({ "items": items, "total": 14, "returned": 14 }));
    let rendered = render_compact("read", &fake);
    let prod_pos = rendered.find("src/core.rs").expect("prod file missing");
    let test_sep_pos = rendered
        .find("--- tests (12) ---")
        .expect("tests separator missing");
    assert!(
        prod_pos < test_sep_pos,
        "production references must render before test references:\n{rendered}"
    );
    // DERIVATION: 12 hits in tests/noisy_tests.rs -> 3 shown + 9 collapsed = "+9 more hit(s)".
    assert!(
        rendered.contains("+9 more hit(s) in this file"),
        "expected per-file repetition collapse for 12-hit test file:\n{rendered}"
    );
}

#[test]
fn wave7_changed_context_does_not_deadlock_with_open_mcp_stdin() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"stdin_deadlock_guard\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn calculate_fee(amount: i32) -> i32 {\n    amount + 1\n}\n",
    )
    .unwrap();

    for args in [
        &["init"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test User"],
        &["add", "."],
        &["commit", "-m", "initial"],
    ] {
        let st = Command::new("git")
            .current_dir(root)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("git must be available");
        assert!(st.success(), "git {args:?} failed");
    }

    // Non-vacuous premise: mutate calculate_fee in working tree so git diff has real hunks.
    fs::write(
        root.join("src/lib.rs"),
        "pub fn calculate_fee(amount: i32) -> i32 {\n    amount * 2 + 5\n}\n",
    )
    .unwrap();

    let exe = env!("CARGO_BIN_EXE_semantic");
    let mut child = Command::new(exe)
        .arg("--dir")
        .arg(root)
        .env("SEMANTIC_PREWARM", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn semantic");

    // Keep stdin OPEN across initialize + tools/call to replicate a live MCP host session.
    // Without `.stdin(Stdio::null())` in `run_bounded_command`, git inherits the live STDIN pipe
    // while tokio::io::stdin() holds an active Windows ReadFile and times out after 5s.
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "1" }
        }
    });
    writeln!(stdin, "{}", serde_json::to_string(&init_req).unwrap()).unwrap();
    stdin.flush().unwrap();

    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let init_resp: Value = serde_json::from_str(line.trim()).expect("valid initialize frame");
    assert_eq!(init_resp["id"], 1);

    let started = Instant::now();
    let call_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "context",
            "arguments": {
                "target": "changed",
                "workspace": root.to_string_lossy()
            }
        }
    });
    writeln!(stdin, "{}", serde_json::to_string(&call_req).unwrap()).unwrap();
    stdin.flush().unwrap();

    line.clear();
    reader.read_line(&mut line).unwrap();
    let elapsed = started.elapsed();

    // Only close stdin AFTER receiving the tool response.
    drop(stdin);
    let status = child.wait().expect("wait semantic");
    assert!(status.success(), "semantic exited with {status}");

    let call_resp: Value = serde_json::from_str(line.trim()).expect("valid tools/call frame");
    assert_eq!(call_resp["id"], 2);
    assert_ne!(
        call_resp["result"]["isError"],
        json!(true),
        "context(target=changed) failed with open MCP stdin (elapsed={elapsed:?}): {call_resp}"
    );
    let text = call_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        text.contains("src/lib.rs") && text.contains("calculate_fee"),
        "expected semantic diff for src/lib.rs::calculate_fee, got:\n{text}"
    );
    // DERIVATION: git diff on a 3-line repo takes <1s; GIT_TIMEOUT is 5s so <4s proves no deadlock.
    assert!(
        elapsed.as_secs_f64() < 4.0,
        "context(target=changed) was unexpectedly slow ({elapsed:?})"
    );
}

#[tokio::test]
async fn wave7_intent_context_penalizes_inline_mod_tests_and_markdown_docs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("docs")).unwrap();

    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"pipe_guard_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/pipe_guard.rs"),
        r#"/// Enforces hung pipe cutoff window for spawned child processes.
pub fn enforce_pipe_cutoff(grace_ms: u64) -> bool {
    grace_ms > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hung_pipe_cutoff_guard_descendant_behavior() {
        // Repeat task keywords heavily inside inline test to prove inline test penalty works.
        let hung_pipe_cutoff_guard_1 = enforce_pipe_cutoff(200);
        let hung_pipe_cutoff_guard_2 = enforce_pipe_cutoff(200);
        let hung_pipe_cutoff_guard_3 = enforce_pipe_cutoff(200);
        assert!(hung_pipe_cutoff_guard_1 && hung_pipe_cutoff_guard_2 && hung_pipe_cutoff_guard_3);
    }
}
"#,
    )
    .unwrap();
    // Markdown plan whose filename contains "engine" — must NOT get [entry] boost or displace code.
    fs::write(
        root.join("docs/2026-08-28-engine-pipe-cutoff-plan.md"),
        "# Hung Pipe Cutoff Guard Plan\n\
         hung pipe cutoff guard hung pipe cutoff guard hung pipe cutoff guard\n\
         hung pipe cutoff guard hung pipe cutoff guard hung pipe cutoff guard\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();
    let res = hub
        .dispatch(
            "context",
            json!({ "task": "how does hung pipe cutoff guard work" }),
        )
        .await;
    assert!(!res.is_error(), "intent context failed: {}", res.summary);
    let data = res.data.as_ref().unwrap();

    let symbols = data["symbols"].as_array().unwrap();
    assert!(!symbols.is_empty(), "expected ranked symbols");
    assert_eq!(
        symbols[0]["name"].as_str(),
        Some("enforce_pipe_cutoff"),
        "production function must outrank inline #[cfg(test)] mod tests function: {symbols:?}"
    );
    assert_eq!(symbols[0]["role"].as_str(), Some("prod"));

    for sym in symbols {
        if sym["name"]
            .as_str()
            .is_some_and(|n| n.contains("hung_pipe_cutoff_guard_descendant"))
        {
            assert_eq!(
                sym["role"].as_str(),
                Some("test"),
                "inline mod tests fn must be classified as role='test', not 'prod': {sym:?}"
            );
        }
    }

    let files = data["files"].as_array().unwrap();
    assert_eq!(
        files[0]["file"].as_str(),
        Some("src/pipe_guard.rs"),
        "code file must outrank markdown plan doc: {files:?}"
    );
    if let Some(doc_entry) = files
        .iter()
        .find(|f| f["file"].as_str().is_some_and(|p| p.ends_with(".md")))
    {
        assert_eq!(
            doc_entry["role"].as_str(),
            Some("doc"),
            "markdown doc containing 'engine' must have role='doc', not 'entry'/'prod': {doc_entry:?}"
        );
    }
}

#[tokio::test]
async fn efficiency_batch_read_uneven_slices_uses_budget_without_premature_truncation() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"batch_budget_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    // 3 short files (~450 chars each) + 1 medium file (70 lines ~3000 chars): total ~4.5KB < 9KB anti-spill cap.
    // Under rigid `9000 / 4 = 2250`, the medium file was truncated even though half the batch budget went unused.
    let mut targets = Vec::new();
    for idx in 0..3 {
        let rel = format!("src/short_{idx}.rs");
        let mut body = String::new();
        for ln in 1..=10 {
            body.push_str(&format!("pub fn s_{idx}_{ln}() -> usize {{ {ln} }}\n"));
        }
        fs::write(root.join(&rel), body).unwrap();
        targets.push(format!("{rel}:1-10"));
    }
    let med_rel = "src/medium.rs";
    let mut med_body = String::new();
    for ln in 1..=70 {
        med_body.push_str(&format!("pub fn medium_item_{ln:02}() -> usize {{ {ln} }}\n"));
    }
    fs::write(root.join(med_rel), med_body).unwrap();
    targets.push(format!("{med_rel}:1-70"));

    let hub = Hub::discover(Some(root), None).expect("hub");
    let res = hub
        .dispatch(
            "read",
            json!({
                "targets": targets,
            }),
        )
        .await;
    assert_eq!(res.status, "ok", "batch read failed: {}", res.summary);
    let rendered = render_compact("read", &res);
    assert!(
        rendered.len() < 9_800,
        "batch read must still honor <10KB anti-spill cap, got {} chars",
        rendered.len()
    );
    let data = res.data.expect("data");
    assert_eq!(data["truncated"], json!(false), "4.5KB uneven batch must not truncate: {data}");
    let items = data["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    assert_eq!(items[3]["data"]["endLine"], json!(70), "medium file must not truncate prematurely: {}", items[3]);
}

#[tokio::test]
async fn efficiency_mixed_rust_and_frontend_build_test_routes_to_rust_unit() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("cloud/src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"mixed_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "#[test]\nfn mixed_smoke() { assert_eq!(2 + 2, 4); }\n",
    )
    .unwrap();
    fs::write(
        root.join("cloud/package.json"),
        "{\"name\":\"cloud\",\"devDependencies\":{\"typescript\":\"5.0.0\"}}",
    )
    .unwrap();
    fs::write(root.join("cloud/tsconfig.json"), "{\"compilerOptions\":{}}").unwrap();
    fs::write(root.join("cloud/src/index.ts"), "export const x = 1;\n").unwrap();

    let hub = Hub::discover(Some(root), None).expect("hub");
    let res = hub
        .dispatch(
            "build",
            json!({
                "action": "test",
                "target": "mixed_smoke",
            }),
        )
        .await;
    assert!(
        !res.summary.contains("spans multiple workspace units"),
        "mixed Rust + Frontend repo must not fail with multi-unit ambiguity on Rust test target: {}",
        res.summary
    );

    // Passing the unit alias itself (`target="<alias>"`) must run all tests in the unit,
    // NOT pass the alias down as a substring test filter that matches 0 tests!
    let status = hub.dispatch("workspace", json!({ "action": "status" })).await;
    let alias = status.data.as_ref().unwrap()["units"][0]["alias"]
        .as_str()
        .unwrap()
        .to_string();
    let alias_res = hub
        .dispatch(
            "build",
            json!({
                "action": "test",
                "target": alias,
            }),
        )
        .await;
    assert_eq!(alias_res.status, "ok", "alias test build failed: {}", alias_res.summary);
    assert!(
        alias_res.summary.contains("1 passed"),
        "unit alias target must run full unit tests, not filter to 0 passed: {}",
        alias_res.summary
    );
}

#[tokio::test]
async fn build_composite_test_compile_failure_reports_compiler_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("tests")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"combo_fail_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn ok() -> i32 { 1 }\n").unwrap();
    fs::write(
        root.join("tests/broken_it.rs"),
        "#[test]\nfn fails_to_compile() {\n    let _ = missing_test_symbol;\n}\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).expect("hub");
    // `allTargets: false` lets the `check` / `clippy` phase succeed on prod `lib`,
    // isolating compile failure to the `cargo test` phase of composite actions.
    // (`build_test` shares the `check_test` code path and is unit-tested in build.rs.)
    for action in ["check_test", "clippy_test"] {
        let res = hub
            .dispatch(
                "build",
                json!({
                    "action": action,
                    "arguments": {
                        "allTargets": false,
                        "packages": "combo_fail_demo, combo_fail_demo"
                    }
                }),
            )
            .await;
        assert_eq!(res.status, "error", "{action} should fail: {}", res.summary);
        assert!(
            res.summary.contains("failed to compile")
                && res.summary.contains("error(s)")
                && res.summary.contains("E0425")
                && res.summary.replace('\\', "/").contains("tests/broken_it.rs"),
            "{action} summary must report test compile error + location: {}",
            res.summary
        );
    }

    hub.shutdown().await;
}
