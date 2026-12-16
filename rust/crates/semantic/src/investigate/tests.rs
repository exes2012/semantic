use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use tempfile::TempDir;

use super::config_keys::extract_config_tokens;
use super::extract_csharp::extract_csharp_file;
use super::extract_rust::extract_rust_file;
use super::model::{ConfigTokKind, DefKind, ExitCounts, FileLang, OccKind};
use super::{is_stop_name, normalize_ident, FactIndex, HIGH_DEGREE_CUTOFF, STOP_NAMES};

#[test]
fn normalize_ident_handles_camel_pascal_kebab_screaming_and_acronyms() {
    assert_eq!(normalize_ident("HasWallDemo"), "has_wall_demo");
    assert_eq!(normalize_ident("hasWallDemo"), "has_wall_demo");
    assert_eq!(normalize_ident("has-wall-demo"), "has_wall_demo");
    assert_eq!(normalize_ident("HAS_WALL_DEMO"), "has_wall_demo");
    assert_eq!(normalize_ident("has_wall_demo"), "has_wall_demo");
    assert_eq!(normalize_ident("HTTPServer"), "http_server");
    assert_eq!(normalize_ident("startLine"), "start_line");
    assert_eq!(normalize_ident("__v2Mode__"), "v2_mode");
}

#[test]
fn stop_names_and_cutoff_match_spec() {
    assert_eq!(HIGH_DEGREE_CUTOFF, 60);
    assert!(STOP_NAMES.contains(&"new"));
    assert!(STOP_NAMES.contains(&"clone"));
    assert!(STOP_NAMES.contains(&"unwrap"));
    assert!(is_stop_name("to_string"));
    assert!(!is_stop_name("handle_eval"));
}

#[test]
fn rust_extractor_extracts_defs_occs_qualifiers_writes_patterns_and_test_flags() {
    let src = r#"
use std::collections::HashMap;

const MAX_RETRIES: usize = 3;
static GLOBAL_FLAG: bool = true;
type AliasMap = HashMap<String, i32>;

macro_rules! make_thing {
    ($x:expr) => { $x };
}

#[derive(Debug)]
struct MyConfig {
    #[serde(rename = "startLine", default)]
    pub start_line: usize,
    pub count: i32,
}

enum EventKind {
    Variant { code: i32 },
    Idle,
}

trait Runner {
    fn check(&self);
}

impl Runner for MyConfig {
    fn check(&self) {}
}

impl MyConfig {
    fn handle(&mut self, session: &mut Session, map: &HashMap<String, i32>, ev: EventKind) {
        session.replace(spec);
        let built = MyConfig { start_line: 1, count: self.count };
        self.count = 10;
        self.count += 1;
        take_mut(&mut self.start_line);
        let _ = Type::new();
        let _x = map.get("startLine");
        let _plain = "some_ident";
        let _ignored = "has spaces and is not identifier like";
        println!("ok");
        let _closure = || {
            helper_in_closure(built.start_line);
        };
        let a: AliasMap = AliasMap::default();
        match ev {
            EventKind::Variant { code } => {
                let _ = code;
            }
            EventKind::Variant { .. } => {}
            EventKind::Idle => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inside_test_mod() {
        let _c = MyConfig { start_line: 0, count: 0 };
        helper_call();
    }
}
"#;

    let (defs, occs, had_err) = extract_rust_file("src/demo.rs", src);
    assert!(!had_err);

    // Const, static, type alias, macro
    assert!(defs.iter().any(|d| d.kind == DefKind::Const && d.name == "MAX_RETRIES"));
    assert!(defs.iter().any(|d| d.kind == DefKind::Static && d.name == "GLOBAL_FLAG"));
    assert!(defs.iter().any(|d| d.kind == DefKind::TypeAlias && d.name == "AliasMap"));
    assert!(defs.iter().any(|d| d.kind == DefKind::Macro && d.name == "make_thing"));

    // Struct fields with serde attrs
    let start_field = defs
        .iter()
        .find(|d| d.kind == DefKind::Field && d.name == "start_line")
        .expect("start_line field");
    assert_eq!(start_field.container.as_deref(), Some("MyConfig"));
    assert_eq!(start_field.decl_type.as_deref(), Some("usize"));
    assert!(start_field
        .attrs
        .iter()
        .any(|a| a.contains("serde") && a.contains("startLine")));

    // Enum + variant
    let variant = defs
        .iter()
        .find(|d| d.kind == DefKind::Variant && d.name == "Variant")
        .expect("Variant");
    assert_eq!(variant.container.as_deref(), Some("EventKind"));

    // Trait method & impl method container
    let trait_check = defs
        .iter()
        .find(|d| d.kind == DefKind::Method && d.container.as_deref() == Some("Runner"))
        .expect("Runner::check");
    assert_eq!(trait_check.qualified, "Runner::check");

    let handle_idx = defs
        .iter()
        .position(|d| d.kind == DefKind::Method && d.name == "handle")
        .expect("MyConfig::handle");
    assert_eq!(defs[handle_idx].container.as_deref(), Some("MyConfig"));
    assert_eq!(defs[handle_idx].qualified, "MyConfig::handle");
    assert!(!defs[handle_idx].test);

    let handle_occs: Vec<_> = occs
        .iter()
        .filter(|o| o.local_enclosing_def == handle_idx)
        .collect();

    // Method call qualifier vs path call qualifier vs macro
    assert!(handle_occs.iter().any(|o| {
        o.kind == OccKind::Call && o.name == "replace" && o.qualifier.as_deref() == Some("session")
    }));
    assert!(handle_occs.iter().any(|o| {
        o.kind == OccKind::Call && o.name == "new" && o.qualifier.as_deref() == Some("Type")
    }));
    assert!(handle_occs
        .iter()
        .any(|o| o.kind == OccKind::Call && o.name == "println!"));

    // Closure belongs to enclosing fn
    assert!(handle_occs
        .iter()
        .any(|o| o.kind == OccKind::Call && o.name == "helper_in_closure"));

    // FieldWrite for `self.count = 10`, `self.count += 1`, `&mut self.start_line`
    let count_writes = handle_occs
        .iter()
        .filter(|o| {
            o.kind == OccKind::FieldWrite
                && o.name == "count"
                && o.qualifier.as_deref() == Some("self")
        })
        .count();
    assert_eq!(count_writes, 2);
    assert!(handle_occs.iter().any(|o| {
        o.kind == OccKind::FieldWrite
            && o.name == "start_line"
            && o.qualifier.as_deref() == Some("self")
    }));
    // FieldRead for `self.count` on RHS of struct init and `built.start_line`
    assert!(handle_occs.iter().any(|o| {
        o.kind == OccKind::FieldRead
            && o.name == "count"
            && o.qualifier.as_deref() == Some("self")
    }));

    // Construct with field names
    let construct = handle_occs
        .iter()
        .find(|o| o.kind == OccKind::Construct && o.name == "MyConfig")
        .expect("Construct MyConfig");
    assert_eq!(construct.construct_fields, vec!["start_line", "count"]);

    // Pattern for `EventKind::Variant { code }`, `EventKind::Variant { .. }`, and unit `EventKind::Idle`
    let variant_pats: Vec<_> = handle_occs
        .iter()
        .filter(|o| o.kind == OccKind::Pattern && o.name == "Variant")
        .collect();
    assert_eq!(variant_pats.len(), 2);
    assert_eq!(variant_pats[0].qualifier.as_deref(), Some("EventKind"));
    assert_eq!(variant_pats[0].construct_fields, vec!["code"]);
    assert!(variant_pats[1].construct_fields.is_empty());
    assert!(handle_occs.iter().any(|o| {
        o.kind == OccKind::Pattern
            && o.name == "Idle"
            && o.qualifier.as_deref() == Some("EventKind")
    }));

    // TypeUse deduped per line (`AliasMap` appears twice on one line)
    let alias_uses = handle_occs
        .iter()
        .filter(|o| o.kind == OccKind::TypeUse && o.name == "AliasMap")
        .count();
    assert_eq!(alias_uses, 1);

    // Literal key_arg vs non-key
    let key_lit = handle_occs
        .iter()
        .find(|o| o.kind == OccKind::Literal && o.name == "startLine")
        .expect("startLine literal");
    assert!(key_lit.key_arg);
    let plain_lit = handle_occs
        .iter()
        .find(|o| o.kind == OccKind::Literal && o.name == "some_ident")
        .expect("some_ident literal");
    assert!(!plain_lit.key_arg);
    assert!(!handle_occs
        .iter()
        .any(|o| o.kind == OccKind::Literal && o.name.contains("spaces")));

    // #[cfg(test)] mod tests flags
    let test_fn_idx = defs
        .iter()
        .position(|d| d.name == "inside_test_mod")
        .expect("inside_test_mod");
    assert!(defs[test_fn_idx].test);
    assert!(occs
        .iter()
        .filter(|o| o.local_enclosing_def == test_fn_idx)
        .all(|o| o.test));
}

#[test]
fn csharp_extractor_extracts_defs_occs_initializers_writes_and_key_args() {
    let src = r#"
using System.Collections.Generic;
using System.Text.Json.Serialization;

namespace Demo.Orders;

public enum OrderState { Pending, Done }

public record OrderSummary(string Id, int Total);

public class OrderService
{
    private readonly IClock _clock;

    [JsonPropertyName("max_retries")]
    public int MaxRetries { get; set; }

    public OrderService(IClock clock)
    {
        _clock = clock;
    }

    public OrderSummary Run(Dictionary<string, string> cfg)
    {
        this.MaxRetries = 5;
        var current = this.MaxRetries;
        var now = _clock.UtcNow();
        var item = new OrderDto { Name = "alpha", Retries = current };
        var v1 = cfg["k"];
        var hit = cfg.ContainsKey("has_wall_demo");
        cfg.TryGetValue("mode_flag", out var v2);
        var note = "non_key_tok";
        return new OrderSummary(v1, now);
    }
}
"#;

    let (defs, occs, had_err) = extract_csharp_file("Orders/OrderService.cs", src);
    assert!(!had_err);

    assert!(defs.iter().any(|d| d.kind == DefKind::Enum && d.name == "OrderState"));
    assert!(defs
        .iter()
        .any(|d| d.kind == DefKind::Variant && d.name == "Pending" && d.container.as_deref() == Some("OrderState")));
    assert!(defs.iter().any(|d| d.kind == DefKind::Record && d.name == "OrderSummary"));
    assert!(defs
        .iter()
        .any(|d| d.kind == DefKind::Property && d.name == "Id" && d.container.as_deref() == Some("OrderSummary")));

    let prop = defs
        .iter()
        .find(|d| d.kind == DefKind::Property && d.name == "MaxRetries")
        .expect("MaxRetries property");
    assert_eq!(prop.container.as_deref(), Some("OrderService"));
    assert_eq!(prop.decl_type.as_deref(), Some("int"));
    assert!(prop
        .attrs
        .iter()
        .any(|a| a.contains("JsonPropertyName") && a.contains("max_retries")));

    let run_idx = defs
        .iter()
        .position(|d| d.kind == DefKind::Method && d.name == "Run")
        .expect("OrderService::Run");
    assert_eq!(defs[run_idx].container.as_deref(), Some("OrderService"));
    assert_eq!(defs[run_idx].qualified, "OrderService::Run");

    let run_occs: Vec<_> = occs
        .iter()
        .filter(|o| o.local_enclosing_def == run_idx)
        .collect();

    // Invocation with qualifier
    assert!(run_occs.iter().any(|o| {
        o.kind == OccKind::Call && o.name == "UtcNow" && o.qualifier.as_deref() == Some("_clock")
    }));

    // Object creation with initializer members
    let dto_construct = run_occs
        .iter()
        .find(|o| o.kind == OccKind::Construct && o.name == "OrderDto")
        .expect("OrderDto construct");
    assert_eq!(dto_construct.construct_fields, vec!["Name", "Retries"]);

    // Assignment to member -> FieldWrite, read -> FieldRead
    assert!(run_occs.iter().any(|o| {
        o.kind == OccKind::FieldWrite
            && o.name == "MaxRetries"
            && o.qualifier.as_deref() == Some("this")
    }));
    assert!(run_occs.iter().any(|o| {
        o.kind == OccKind::FieldRead
            && o.name == "MaxRetries"
            && o.qualifier.as_deref() == Some("this")
    }));

    // Indexer literal key + ContainsKey + TryGetValue vs non-key literal
    assert!(run_occs
        .iter()
        .any(|o| o.kind == OccKind::Literal && o.name == "k" && o.key_arg));
    assert!(run_occs
        .iter()
        .any(|o| o.kind == OccKind::Literal && o.name == "has_wall_demo" && o.key_arg));
    assert!(run_occs
        .iter()
        .any(|o| o.kind == OccKind::Literal && o.name == "mode_flag" && o.key_arg));
    assert!(run_occs
        .iter()
        .any(|o| o.kind == OccKind::Literal && o.name == "non_key_tok" && !o.key_arg));
}

#[test]
fn config_keys_extracts_yaml_toml_and_json() {
    let yaml = r#"
rules:
  - name: wall_rule
    when: [has_wall_demo, another_flag]
  - name: fallback
    tags:
      - mobile_mode
"#;
    let (ytoks, yerr) = extract_config_tokens("rules.yaml", FileLang::Yaml, yaml);
    assert!(!yerr);
    assert!(ytoks.iter().any(|t| {
        t.kind == ConfigTokKind::Key && t.key_path == "rules.when" && t.token == "when"
    }));
    assert!(ytoks.iter().any(|t| {
        t.kind == ConfigTokKind::Value
            && t.key_path == "rules.when"
            && t.token == "has_wall_demo"
    }));
    assert!(ytoks.iter().any(|t| {
        t.kind == ConfigTokKind::Value
            && t.key_path == "rules.tags"
            && t.token == "mobile_mode"
    }));

    let toml = r#"
[features]
default = ["has_wall_demo"]
retry_limit = 3
"#;
    let (ttoks, terr) = extract_config_tokens("Cargo.toml", FileLang::Toml, toml);
    assert!(!terr);
    assert!(ttoks.iter().any(|t| {
        t.kind == ConfigTokKind::Key
            && t.key_path == "features.retry_limit"
            && t.token == "retry_limit"
    }));
    assert!(ttoks.iter().any(|t| {
        t.kind == ConfigTokKind::Value
            && t.key_path == "features.default"
            && t.token == "has_wall_demo"
    }));

    let json = r#"{
  "investigation": {
    "hasWallDemo": true,
    "modes": ["fast_mode", "not identifier"]
  }
}"#;
    let (jtoks, jerr) = extract_config_tokens("settings.json", FileLang::Json, json);
    assert!(!jerr);
    assert!(jtoks.iter().any(|t| {
        t.kind == ConfigTokKind::Key
            && t.key_path == "investigation.hasWallDemo"
            && t.token == "hasWallDemo"
            && t.line == 3
    }));
    assert!(jtoks.iter().any(|t| {
        t.kind == ConfigTokKind::Value
            && t.key_path == "investigation.modes"
            && t.token == "fast_mode"
            && t.line == 4
    }));

    let (_bad, bad_err) = extract_config_tokens("broken.json", FileLang::Json, "{ broken json");
    assert!(bad_err);
}

#[test]
fn fact_index_walk_incremental_refresh_and_delete() {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();

    // Create .git + .gitignore, ignored dirs, lock files, TS file, Rust, C#, YAML
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::write(root.join(".gitignore"), "ignored_dir/\n").unwrap();
    fs::create_dir_all(root.join("ignored_dir")).unwrap();
    fs::write(root.join("ignored_dir/skip.rs"), "pub fn never_indexed() {}").unwrap();
    fs::create_dir_all(root.join("target")).unwrap();
    fs::write(root.join("target/gen.rs"), "pub fn target_skip() {}").unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("Cargo.lock"), "[[package]]\nname = \"ignored\"").unwrap();
    fs::write(root.join("package-lock.json"), "{\"ignored_lock_tok\": true}").unwrap();
    fs::write(root.join("pnpm-lock.yaml"), "lockfileVersion: 9\nignored_pnpm: true\n").unwrap();
    fs::write(root.join("src/ui.ts"), "export const x = 1;").unwrap();
    fs::write(
        root.join("src/lib.rs"),
        r#"
pub struct Alpha { pub val: i32 }
impl Alpha {
    pub fn run(&self) -> i32 { self.val }
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/Service.cs"),
        r#"
public class Beta {
    public void Execute() { Helper(); }
    private void Helper() {}
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("config.yaml"),
        "feature:\n  when: [HasWallDemo]\n",
    )
    .unwrap();

    let mut idx = FactIndex::new();
    let s1 = idx.refresh(root);
    assert_eq!(s1.rust_files, 1);
    assert_eq!(s1.csharp_files, 1);
    assert_eq!(s1.ts_files, 1);
    assert_eq!(s1.config_files, 1);
    assert_eq!(s1.total_files, 4);
    assert_eq!(s1.reparsed_files, 4);
    assert_eq!(s1.removed_files, 0);
    assert!(s1.skipped_by_language.is_empty());
    assert_eq!(idx.defs_by_name("x").len(), 1);
    assert!(idx.defs_by_name("never_indexed").is_empty());
    assert!(idx.defs_by_name("target_skip").is_empty());

    // Qualified & bare lookups
    let alpha_run = idx.defs_by_name("Alpha::run");
    assert_eq!(alpha_run.len(), 1);
    let run_id = alpha_run[0].id;
    assert_eq!(idx.def(run_id).map(|d| d.name.as_str()), Some("run"));
    assert!(idx
        .occurrences_in(run_id)
        .iter()
        .any(|o| o.kind == OccKind::FieldRead && o.name == "val"));

    assert_eq!(idx.defs_by_name("Beta::Execute").len(), 1);
    assert_eq!(
        idx.occurrences_of_name("Helper", &[OccKind::Call]).len(),
        1
    );
    assert_eq!(idx.config_tokens("has_wall_demo").len(), 1);
    assert!(idx.config_tokens("ignored_lock_tok").is_empty());
    assert!(idx.config_tokens("ignored_pnpm").is_empty());

    // Warm no-op refresh: 0 reparsed
    let s2 = idx.refresh(root);
    assert_eq!(s2.reparsed_files, 0);
    assert_eq!(s2.removed_files, 0);

    // Modify one file -> only 1 reparsed
    std::thread::sleep(Duration::from_millis(25));
    fs::write(
        root.join("src/lib.rs"),
        r#"
pub struct Alpha { pub val: i32, pub extra: bool }
impl Alpha {
    pub fn run(&self) -> i32 { self.val }
    pub fn renamed_fn(&self) {}
}
"#,
    )
    .unwrap();
    let s3 = idx.refresh(root);
    assert_eq!(s3.reparsed_files, 1);
    assert_eq!(s3.removed_files, 0);
    assert_eq!(idx.defs_by_name("Alpha::renamed_fn").len(), 1);
    assert_eq!(idx.defs_by_name("Alpha::extra").len(), 1);

    // Delete a file -> its defs gone
    fs::remove_file(root.join("src/Service.cs")).unwrap();
    let s4 = idx.refresh(root);
    assert_eq!(s4.removed_files, 1);
    assert_eq!(s4.reparsed_files, 0);
    assert!(idx.defs_by_name("Beta::Execute").is_empty());
    assert!(idx.occurrences_of_name("Helper", &[OccKind::Call]).is_empty());
}

#[test]
#[ignore]
fn bench_index_repo_rust_dir() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let rust_dir = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("rust workspace root");

    let mut idx = FactIndex::new();
    let cold = idx.refresh(rust_dir);
    let warm = idx.refresh(rust_dir);

    println!(
        "RUST_BENCH files={} (rs={}, cs={}, cfg={}) defs={} occs={} cfg_toks={} parse_errs={} skipped={:?} cold_ms={} warm_ms={} warm_reparsed={}",
        cold.total_files,
        cold.rust_files,
        cold.csharp_files,
        cold.config_files,
        cold.defs,
        cold.occs,
        cold.config_tokens,
        cold.parse_errors,
        cold.skipped_by_language,
        cold.build_ms,
        warm.build_ms,
        warm.reparsed_files,
    );
}

#[test]
fn v1a_const_values_screaming_case_uses_exits_method_flags_and_lookups() {
    let rust_src = r#"
pub const ENGINE_CHANNELS: usize = 2;
pub static DEFAULT_NAME: &str = "alpha";
pub enum Mode {
    Fast = 10,
    Slow,
}

pub fn use_consts(x: usize, flag: bool) -> Option<usize> {
    let UNUSED_BINDING = 1;
    let a = ENGINE_CHANNELS;
    let _ = vec![DEFAULT_NAME];
    let _single = A;
    if flag {
        return None;
    }
    let _c = || -> Option<usize> {
        let _y = check_inner()?;
        return Some(1);
    };
    let v = check_inner().ok()?;
    match x {
        ENGINE_CHANNELS => Some(a + v),
        _ => Some(a),
    }
}

fn check_inner() -> Result<usize, ()> {
    Ok(1)
}
"#;
    let (r_defs, r_occs, r_err) = extract_rust_file("src/audio.rs", rust_src);
    assert!(!r_err);

    let ec = r_defs
        .iter()
        .find(|d| d.kind == DefKind::Const && d.name == "ENGINE_CHANNELS")
        .expect("ENGINE_CHANNELS");
    assert_eq!(ec.value.as_deref(), Some("2"));
    assert_eq!(ec.decl_type.as_deref(), Some("usize"));

    let dn = r_defs
        .iter()
        .find(|d| d.kind == DefKind::Static && d.name == "DEFAULT_NAME")
        .expect("DEFAULT_NAME");
    assert_eq!(dn.value.as_deref(), Some("\"alpha\""));

    let fast = r_defs
        .iter()
        .find(|d| d.kind == DefKind::Variant && d.name == "Fast")
        .expect("Mode::Fast");
    assert_eq!(fast.value.as_deref(), Some("10"));
    let slow = r_defs
        .iter()
        .find(|d| d.kind == DefKind::Variant && d.name == "Slow")
        .expect("Mode::Slow");
    assert_eq!(slow.value, None);

    let fn_idx = r_defs
        .iter()
        .position(|d| d.kind == DefKind::Fn && d.name == "use_consts")
        .expect("use_consts");
    assert_eq!(
        r_defs[fn_idx].exits,
        ExitCounts {
            returns: 1,
            tries: 1,
            throws: 0
        },
        "closure return/? must not leak into outer exits"
    );

    let fn_occs: Vec<_> = r_occs
        .iter()
        .filter(|o| o.local_enclosing_def == fn_idx)
        .collect();
    let ec_uses: Vec<_> = fn_occs
        .iter()
        .filter(|o| o.kind == OccKind::TypeUse && o.name == "ENGINE_CHANNELS")
        .collect();
    assert_eq!(ec_uses.len(), 2, "let RHS + match pattern uses of ENGINE_CHANNELS");
    assert!(fn_occs
        .iter()
        .any(|o| o.kind == OccKind::TypeUse && o.name == "DEFAULT_NAME"));
    assert!(!fn_occs.iter().any(|o| o.name == "UNUSED_BINDING"));
    assert!(!fn_occs.iter().any(|o| o.name == "A"));
    assert!(fn_occs
        .iter()
        .any(|o| o.kind == OccKind::Call && o.name == "ok" && o.is_method_call));
    assert!(fn_occs
        .iter()
        .any(|o| o.kind == OccKind::Call && o.name == "check_inner" && !o.is_method_call));

    let cs_src = r#"
public enum Status { Ok = 200, Unknown }

public class AudioCfg
{
    public const int ENGINE_CHANNELS = 2;
    public static readonly string MODE_TAG = "stereo";
    private readonly int _instanceField = 9;
    public static int MutableCounter = 0;

    public int Compute(int x)
    {
        int UNUSED_LOCAL_BIND = 1;
        var a = ENGINE_CHANNELS;
        var b = AudioCfg.ENGINE_CHANNELS;
        var c = MODE_TAG;
        Helper(NAMED_ARG: x);
        var u = this.ToString();
        if (x < 0)
        {
            throw new System.ArgumentException("neg");
        }
        System.Func<int, int> fn1 = v => { return v + 1; };
        switch (x)
        {
            case ENGINE_CHANNELS:
                return a + b + c.Length;
            default:
                return fn1(x);
        }
    }

    private void Helper(int NAMED_ARG) {}
}
"#;
    let (c_defs, c_occs, c_err) = extract_csharp_file("Audio/AudioCfg.cs", cs_src);
    assert!(!c_err);

    let cs_const = c_defs
        .iter()
        .find(|d| d.kind == DefKind::Const && d.name == "ENGINE_CHANNELS")
        .expect("C# const");
    assert_eq!(cs_const.decl_type.as_deref(), Some("int"));
    assert_eq!(cs_const.value.as_deref(), Some("2"));

    let cs_static = c_defs
        .iter()
        .find(|d| d.kind == DefKind::Static && d.name == "MODE_TAG")
        .expect("C# static readonly");
    assert_eq!(cs_static.value.as_deref(), Some("\"stereo\""));

    let cs_inst = c_defs
        .iter()
        .find(|d| d.kind == DefKind::Field && d.name == "_instanceField")
        .expect("C# instance field");
    assert_eq!(cs_inst.value, None);
    let cs_mut = c_defs
        .iter()
        .find(|d| d.kind == DefKind::Field && d.name == "MutableCounter")
        .expect("C# mutable static field");
    assert_eq!(cs_mut.value, None);

    let cs_ok = c_defs
        .iter()
        .find(|d| d.kind == DefKind::Variant && d.name == "Ok")
        .expect("Status::Ok");
    assert_eq!(cs_ok.value.as_deref(), Some("200"));

    let compute_idx = c_defs
        .iter()
        .position(|d| d.kind == DefKind::Method && d.name == "Compute")
        .expect("Compute");
    assert_eq!(
        c_defs[compute_idx].exits,
        ExitCounts {
            returns: 2,
            tries: 0,
            throws: 1
        }
    );
    let comp_occs: Vec<_> = c_occs
        .iter()
        .filter(|o| o.local_enclosing_def == compute_idx)
        .collect();
    assert_eq!(
        comp_occs
            .iter()
            .filter(|o| o.kind == OccKind::TypeUse && o.name == "ENGINE_CHANNELS")
            .count(),
        3
    );
    assert!(comp_occs
        .iter()
        .any(|o| o.kind == OccKind::TypeUse && o.name == "MODE_TAG"));
    assert!(!comp_occs.iter().any(|o| o.name == "UNUSED_LOCAL_BIND"));
    assert!(!comp_occs.iter().any(|o| o.name == "NAMED_ARG"));
    assert!(comp_occs
        .iter()
        .any(|o| o.kind == OccKind::Call && o.name == "ToString" && o.is_method_call));
    assert!(comp_occs
        .iter()
        .any(|o| o.kind == OccKind::Call && o.name == "Helper" && !o.is_method_call));

    // FactIndex lookups for V1b: def_span, const_value, const_defs_by_name across 3 files.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/vst3.rs"), "pub const ENGINE_CHANNELS: usize = 2;\n").unwrap();
    fs::write(root.join("src/clap.rs"), "pub const ENGINE_CHANNELS: usize = 2;\n").unwrap();
    fs::write(
        root.join("src/macos.rs"),
        "pub const ENGINE_CHANNELS: usize = 2;\npub fn multi_line(\n) -> usize {\n    ENGINE_CHANNELS\n}\n#[cfg(test)]\nmod t {\n    const ENGINE_CHANNELS: usize = 9;\n}\n",
    )
    .unwrap();

    let mut idx = FactIndex::new();
    idx.refresh(root);
    let ec_prod = idx.const_defs_by_name("ENGINE_CHANNELS", true);
    assert_eq!(ec_prod.len(), 3);
    for d in &ec_prod {
        assert_eq!(idx.const_value(d.id), Some("2"));
    }
    assert_eq!(idx.const_defs_by_name("ENGINE_CHANNELS", false).len(), 4);

    let ml = idx.defs_by_name("multi_line");
    assert_eq!(ml.len(), 1);
    assert_eq!(idx.def_span(ml[0].id), Some(("src/macos.rs", 2, 5)));
    assert_eq!(idx.const_value(ml[0].id), None);
}
