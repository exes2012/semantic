use std::collections::HashMap;
use std::path::PathBuf;

use serde_json::{json, Map, Value};

use crate::hub::Hub;
use crate::routing::{parse_line_range_checked, LineSpecParse};
use crate::types::{AgentResult, AgentResultExt};

/// Parsed top-level startup options shared by MCP and CLI modes.
#[derive(Debug, Clone, Default)]
pub struct GlobalOptions {
    pub dir: Option<PathBuf>,
    pub sln: Option<PathBuf>,
    pub raw: bool,
    pub pretty: bool,
    pub remaining: Vec<String>,
}

const CLI_COMMANDS: &[&str] = &[
    "workspace",
    "status",
    "solutions",
    "select",
    "tree",
    "search",
    "read",
    "context",
    "refactor",
    "cleanup",
    "verify",
    "build",
    "help",
    "--help",
    "-h",
    "--version",
    "-V",
];

/// Splits global flags (`--dir`, `-C`, `--sln`, `--raw`, `--pretty`) from command arguments.
pub fn parse_global_options(args: &[String]) -> Result<GlobalOptions, String> {
    let mut opts = GlobalOptions {
        pretty: std::env::var("SEMANTIC_PRETTY")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false),
        ..Default::default()
    };

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--dir" | "-C" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| format!("Flag '{arg}' requires a path value."))?;
                opts.dir = Some(PathBuf::from(val));
                i += 2;
            }
            "--sln" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "Flag '--sln' requires a path value.".to_string())?;
                opts.sln = Some(PathBuf::from(val));
                i += 2;
            }
            "--raw" => {
                opts.raw = true;
                i += 1;
            }
            "--pretty" => {
                opts.pretty = true;
                i += 1;
            }
            _ => {
                opts.remaining.push(arg.clone());
                i += 1;
            }
        }
    }
    Ok(opts)
}

/// Returns true when CLI subcommand arguments were passed (as opposed to MCP stdio server mode).
pub fn is_cli_invocation(remaining: &[String]) -> bool {
    let Some(first) = remaining.first() else {
        return false;
    };
    CLI_COMMANDS
        .iter()
        .any(|cmd| cmd.eq_ignore_ascii_case(first))
}

/// Translates CLI arguments into `(tool_name, params)` for `Hub::dispatch`.
pub fn build_cli_request(args: &[String]) -> Result<(String, Value), String> {
    let cmd = args
        .first()
        .ok_or_else(|| "Missing command.".to_string())?
        .to_ascii_lowercase();
    let (pos, flags) = parse_subcommand_args(&args[1..]);

    match cmd.as_str() {
        "status" => Ok(("workspace".into(), json!({ "action": "status" }))),
        "solutions" => Ok(("workspace".into(), json!({ "action": "solutions" }))),
        "select" => Ok((
            "workspace".into(),
            json!({ "action": "select", "target": pos.first().cloned() }),
        )),
        "tree" => {
            let mut obj = Map::new();
            obj.insert("action".into(), json!("tree"));
            if let Some(t) = pos.first() {
                obj.insert("target".into(), json!(t));
            }
            if let Some(d) = parse_int(&flags, &["depth", "d"]) {
                obj.insert("depth".into(), json!(d));
            }
            Ok(("workspace".into(), Value::Object(obj)))
        }
        "workspace" => {
            let mut obj = Map::new();
            obj.insert(
                "action".into(),
                json!(pos.first().map(String::as_str).unwrap_or("status")),
            );
            if let Some(t) = pos.get(1) {
                obj.insert("target".into(), json!(t));
            }
            if let Some(d) = parse_int(&flags, &["depth", "d"]) {
                obj.insert("depth".into(), json!(d));
            }
            if let Some(cfg) = flags.get("configuration").or_else(|| flags.get("config")) {
                obj.insert("configuration".into(), json!(cfg));
            }
            Ok(("workspace".into(), Value::Object(obj)))
        }
        "search" => {
            let query = pos
                .first()
                .cloned()
                .or_else(|| flags.get("query").cloned())
                .unwrap_or_default();
            let mut obj = Map::new();
            obj.insert("query".into(), json!(query));
            if let Some(k) = flags.get("kind").or_else(|| flags.get("k")) {
                obj.insert("kind".into(), json!(k));
            }
            if let Some(sc) = flags.get("scope").or_else(|| pos.get(1)) {
                obj.insert("scope".into(), json!(sc));
            }
            if let Some(l) = parse_int(&flags, &["limit", "n"]) {
                obj.insert("limit".into(), json!(l));
            }
            if let Some(o) = parse_int(&flags, &["offset"]) {
                obj.insert("offset".into(), json!(o));
            }

            let mut extra = parse_arguments_json(&flags)?;
            if let Some(p) = flags.get("path") {
                extra.insert("path".into(), json!(p));
            }
            if let Some(ext) = flags.get("ext").or_else(|| flags.get("extensions")) {
                let list: Vec<&str> = ext
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                extra.insert("extensions".into(), json!(list));
            }
            if flags.contains_key("whole-word") || flags.contains_key("wholeword") {
                extra.insert("wholeWord".into(), json!(true));
            }
            if flags.contains_key("case-sensitive") {
                extra.insert("ignoreCase".into(), json!(false));
            }
            if let Some(c) = parse_int(&flags, &["context", "context-lines"]) {
                extra.insert("contextLines".into(), json!(c));
            }
            if let Some(m) = parse_int(&flags, &["max-per-file"]) {
                extra.insert("maxPerFile".into(), json!(m));
            }
            if !extra.is_empty() {
                obj.insert("arguments".into(), Value::Object(extra));
            }
            Ok(("search".into(), Value::Object(obj)))
        }
        "read" => {
            let target = pos
                .first()
                .cloned()
                .ok_or_else(|| "Usage: semantic read <target> [view] [--lines A-B]".to_string())?;
            let mut obj = Map::new();
            obj.insert("target".into(), json!(target));

            let mut view = pos
                .get(1)
                .cloned()
                .or_else(|| flags.get("view").cloned());

            if let Some(lines) = flags.get("lines") {
                match parse_line_range_checked(lines) {
                    LineSpecParse::Valid(start, end) => {
                        obj.insert("startLine".into(), json!(start));
                        if let Some(e) = end {
                            obj.insert("endLine".into(), json!(e));
                        }
                        view.get_or_insert_with(|| "range".to_string());
                    }
                    LineSpecParse::Invalid(msg) => return Err(msg),
                    LineSpecParse::None => {
                        return Err(format!(
                            "Invalid --lines range '{lines}'. Expected e.g. '40-80'."
                        ));
                    }
                }
            }
            if let Some(s) = parse_int(&flags, &["start-line", "startline"]) {
                obj.insert("startLine".into(), json!(s));
            }
            if let Some(e) = parse_int(&flags, &["end-line", "endline"]) {
                obj.insert("endLine".into(), json!(e));
            }
            if let Some(v) = view {
                obj.insert("view".into(), json!(v));
            }
            if let Some(l) = parse_int(&flags, &["limit"]) {
                obj.insert("limit".into(), json!(l));
            }
            if let Some(o) = parse_int(&flags, &["offset"]) {
                obj.insert("offset".into(), json!(o));
            }
            if let Some(d) = parse_int(&flags, &["depth", "d"]) {
                obj.insert("depth".into(), json!(d));
            }
            if let Some(b) = parse_int(&flags, &["budget", "b"]) {
                obj.insert("budget".into(), json!(b));
            }
            let extra = parse_arguments_json(&flags)?;
            if !extra.is_empty() {
                obj.insert("arguments".into(), Value::Object(extra));
            }
            Ok(("read".into(), Value::Object(obj)))
        }
        "context" => {
            let task = pos.first().cloned().unwrap_or_default();
            let mut obj = Map::new();
            obj.insert("task".into(), json!(task));
            if let Some(b) = parse_int(&flags, &["budget", "b"]) {
                obj.insert("budget".into(), json!(b));
            }
            if let Some(sc) = flags.get("scope").or_else(|| pos.get(1)) {
                obj.insert("scope".into(), json!(sc));
            }
            Ok(("context".into(), Value::Object(obj)))
        }
        "refactor" => {
            let op = pos
                .first()
                .cloned()
                .ok_or_else(|| "Usage: semantic refactor <op> <target> [--new-name NAME] [--apply|--commit]".to_string())?;
            let target = pos.get(1).cloned().unwrap_or_default();
            let mut obj = Map::new();
            obj.insert("operation".into(), json!(op));
            obj.insert("target".into(), json!(target));

            let mode = if flags.contains_key("apply") {
                Some("apply".to_string())
            } else if flags.contains_key("commit") {
                Some("commit".to_string())
            } else {
                flags.get("mode").cloned()
            };
            if let Some(m) = mode {
                obj.insert("mode".into(), json!(m));
            }

            let mut extra = parse_arguments_json(&flags)?;
            if let Some(nn) = flags.get("new-name").or_else(|| flags.get("newname")) {
                extra.insert("newName".into(), json!(nn));
            } else if op.eq_ignore_ascii_case("rename") {
                if let Some(arg3) = pos.get(2) {
                    extra.insert("newName".into(), json!(arg3));
                }
            }
            if let Some(decl) = flags.get("declaration") {
                extra.insert("declaration".into(), json!(decl));
            } else if op.eq_ignore_ascii_case("change_signature") {
                if let Some(arg3) = pos.get(2) {
                    extra.insert("declaration".into(), json!(arg3));
                }
            }
            if !extra.is_empty() {
                obj.insert("arguments".into(), Value::Object(extra));
            }
            Ok(("refactor".into(), Value::Object(obj)))
        }
        "cleanup" => {
            let known_profiles = ["format", "safe", "auto_import", "code-actions", "imports"];
            let (profile, target) = match pos.first() {
                Some(p) if known_profiles.iter().any(|k| k.eq_ignore_ascii_case(p)) => {
                    (Some(p.clone()), pos.get(1).cloned().unwrap_or_default())
                }
                Some(t) => (flags.get("profile").cloned(), t.clone()),
                None => (flags.get("profile").cloned(), String::new()),
            };
            let mut obj = Map::new();
            obj.insert("target".into(), json!(target));
            if let Some(p) = profile {
                obj.insert("profile".into(), json!(p));
            }
            let mode = if flags.contains_key("apply") {
                Some("apply".to_string())
            } else if flags.contains_key("commit") {
                Some("commit".to_string())
            } else {
                flags.get("mode").cloned()
            };
            if let Some(m) = mode {
                obj.insert("mode".into(), json!(m));
            }
            Ok(("cleanup".into(), Value::Object(obj)))
        }
        "verify" => {
            let mut obj = Map::new();
            if let Some(t) = pos.first() {
                obj.insert("target".into(), json!(t));
            }
            if let Some(sc) = flags.get("scope") {
                obj.insert("scope".into(), json!(sc));
            }
            if let Some(lv) = flags.get("level") {
                obj.insert("level".into(), json!(lv));
            }
            if let Some(l) = parse_int(&flags, &["limit"]) {
                obj.insert("limit".into(), json!(l));
            }
            if let Some(o) = parse_int(&flags, &["offset"]) {
                obj.insert("offset".into(), json!(o));
            }
            let mut extra = parse_arguments_json(&flags)?;
            if let Some(sev) = flags.get("severity") {
                extra.insert("severity".into(), json!(sev));
            }
            if let Some(code) = flags.get("code") {
                extra.insert("code".into(), json!(code));
            }
            if !extra.is_empty() {
                obj.insert("arguments".into(), Value::Object(extra));
            }
            Ok(("verify".into(), Value::Object(obj)))
        }
        "build" => {
            let build_actions = ["check", "build", "rebuild", "restore", "test", "clippy"];
            let (action, target) = match pos.first() {
                Some(p) if build_actions.iter().any(|a| a.eq_ignore_ascii_case(p)) => {
                    (p.clone(), pos.get(1).cloned())
                }
                other => ("build".to_string(), other.cloned()),
            };
            let mut obj = Map::new();
            obj.insert("action".into(), json!(action));
            if let Some(t) = target {
                obj.insert("target".into(), json!(t));
            }
            if let Some(cfg) = flags.get("configuration").or_else(|| flags.get("config")) {
                obj.insert("configuration".into(), json!(cfg));
            }
            let mut extra = parse_arguments_json(&flags)?;
            if let Some(f) = flags.get("filter") {
                extra.insert("filter".into(), json!(f));
            }
            if !extra.is_empty() {
                obj.insert("arguments".into(), Value::Object(extra));
            }
            Ok(("build".into(), Value::Object(obj)))
        }
        other => Err(format!("Unknown CLI command '{other}'. Run 'semantic --help'.")),
    }
}

/// Prints help or version synchronously when requested, returning `Some(exit_code)`.
pub fn try_run_meta_command(opts: &GlobalOptions) -> Option<i32> {
    let first = opts.remaining.first()?.to_ascii_lowercase();
    if matches!(first.as_str(), "help" | "--help" | "-h") {
        print_help();
        return Some(0);
    }
    if matches!(first.as_str(), "--version" | "-v") {
        println!("semantic 2.0.0");
        return Some(0);
    }
    None
}

/// Runs a CLI command synchronously if it hits a compiler-free fast path (no Tokio/Winsock startup!).
pub fn try_run_cli_sync(hub: &Hub, opts: &GlobalOptions) -> Option<i32> {
    let (tool, params) = match build_cli_request(&opts.remaining) {
        Ok(pair) => pair,
        Err(e) => {
            let err = AgentResult::error(e);
            print_result(&err, opts);
            return Some(1);
        }
    };
    let result = hub.try_dispatch_sync(&tool, &params)?;
    print_result(&result, opts);
    Some(if result.is_error() { 1 } else { 0 })
}

/// Runs a single CLI subcommand, prints compact JSON (or `--raw`), and returns exit code (0 ok, 1 error).
pub async fn run_cli(hub: &Hub, opts: &GlobalOptions) -> i32 {
    let first = opts
        .remaining
        .first()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if matches!(first.as_str(), "help" | "--help" | "-h") {
        print_help();
        return 0;
    }
    if matches!(first.as_str(), "--version" | "-v") {
        println!("semantic 2.0.0");
        return 0;
    }

    let (tool, params) = match build_cli_request(&opts.remaining) {
        Ok(pair) => pair,
        Err(e) => {
            let err = AgentResult::error(e);
            print_result(&err, opts);
            return 1;
        }
    };

    let result = hub.dispatch(&tool, params).await;
    print_result(&result, opts);
    hub.shutdown().await;
    if result.is_error() { 1 } else { 0 }
}

pub fn print_result(result: &AgentResult, opts: &GlobalOptions) {
    if opts.raw {
        println!("[{}] {}", result.status, result.summary);
        if let Some(ref data) = result.data {
            if let Some(s) = data.as_str() {
                println!("{s}");
            } else if let Some(s) = data.get("skeleton").and_then(Value::as_str) {
                println!("{s}");
            } else if let Some(s) = data.get("content").and_then(Value::as_str) {
                println!("{s}");
            } else if let Ok(pretty) = serde_json::to_string_pretty(data) {
                println!("{pretty}");
            }
        }
        return;
    }

    let json_text = if opts.pretty {
        serde_json::to_string_pretty(result)
    } else {
        serde_json::to_string(result)
    };
    match json_text {
        Ok(s) => println!("{s}"),
        Err(e) => eprintln!("[error] serialize result failed: {e}"),
    }
}

fn parse_subcommand_args(args: &[String]) -> (Vec<String>, HashMap<String, String>) {
    let mut pos = Vec::new();
    let mut flags = HashMap::new();
    let bool_flags = ["apply", "commit", "whole-word", "wholeword", "case-sensitive"];

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if let Some(rest) = arg.strip_prefix("--") {
            if let Some((k, v)) = rest.split_once('=') {
                flags.insert(k.to_ascii_lowercase(), v.to_string());
                i += 1;
                continue;
            }
            let key = rest.to_ascii_lowercase();
            if bool_flags.contains(&key.as_str()) {
                flags.insert(key, "true".to_string());
                i += 1;
            } else if let Some(next) = args.get(i + 1) {
                if !next.starts_with('-') || next.chars().nth(1).map(|c| c.is_ascii_digit()).unwrap_or(false) {
                    flags.insert(key, next.clone());
                    i += 2;
                } else {
                    flags.insert(key, "true".to_string());
                    i += 1;
                }
            } else {
                flags.insert(key, "true".to_string());
                i += 1;
            }
        } else if arg.starts_with('-') && arg.len() == 2 && !arg.as_bytes()[1].is_ascii_digit() {
            let key = arg[1..].to_ascii_lowercase();
            if let Some(next) = args.get(i + 1) {
                flags.insert(key, next.clone());
                i += 2;
            } else {
                flags.insert(key, "true".to_string());
                i += 1;
            }
        } else {
            pos.push(arg.clone());
            i += 1;
        }
    }
    (pos, flags)
}

fn parse_int(flags: &HashMap<String, String>, keys: &[&str]) -> Option<usize> {
    for k in keys {
        if let Some(v) = flags.get(*k) {
            if let Ok(n) = v.parse::<usize>() {
                return Some(n);
            }
        }
    }
    None
}

fn parse_arguments_json(flags: &HashMap<String, String>) -> Result<Map<String, Value>, String> {
    let raw = flags.get("arguments").or_else(|| flags.get("args"));
    let Some(json_str) = raw else {
        return Ok(Map::new());
    };
    let val: Value = serde_json::from_str(json_str)
        .map_err(|e| format!("--arguments is not valid JSON: {e}"))?;
    match val {
        Value::Object(map) => Ok(map),
        _ => Err("--arguments must be a JSON object.".to_string()),
    }
}

fn print_help() {
    println!(
        "\
semantic 2.0.0 - Unified Fast Rust & .NET MCP Server + CLI

Usage:
  semantic [--dir <path>] [--sln <path>]                     Start MCP stdio server
  semantic [--dir <path>] [--sln <path>] <command> [args]    Run instant CLI command

Commands:
  workspace [status|solutions|select|tree|projects|crates|capabilities|reload] [target]
  search <query> [--kind symbol|text|regex|file] [--scope S] [--path P] [--limit N] [--offset N]
  read <target> [view] [--lines A-B] [--limit N] [--offset N] [--depth N] [--budget N]
  context <task> [--budget N] [--scope S]
  refactor <op> <target> [--new-name NAME] [--apply|--commit]
  cleanup [profile] <target> [--apply|--commit]
  verify [target] [--scope file|project|solution|workspace] [--level semantic|analyzers|cargo]
  build [check|build|rebuild|restore|test|clippy] [target] [--configuration CFG]

Global Flags:
  --dir <path>, -C <path>   Workspace root directory (or env SEMANTIC_DIR)
  --sln <path>              Explicit .sln/.slnx/.csproj/Cargo.toml (or env SEMANTIC_SLN)
  --raw                     Print readable summary + raw text instead of JSON envelope
  --pretty                  Pretty-print JSON output (or env SEMANTIC_PRETTY=1)"
    );
}
