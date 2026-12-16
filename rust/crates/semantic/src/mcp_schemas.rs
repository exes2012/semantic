use serde_json::{json, Value};

pub(crate) fn build_arguments_schema() -> Value {
    let mut props = serde_json::Map::new();
    for key in [
        "filter",
        "testName",
        "test",
        "targetDir",
        "target_dir",
        "testTarget",
        "integrationTest",
        "bin",
        "binTarget",
        "targetTriple",
        "triple",
        "lintProfile",
        "project",
        "tsconfig",
        "severity",
        "code",
        "configuration",
    ] {
        props.insert(key.to_string(), json!({ "type": "string" }));
    }
    for key in [
        "allFeatures",
        "noDefaultFeatures",
        "release",
        "tests",
        "workspaceMembers",
        "allMembers",
        "noRun",
        "doc",
        "noFailFast",
        "noRestore",
        "noBuild",
        "allTargets",
        "denyWarnings",
        "strict",
        "lib",
    ] {
        props.insert(key.to_string(), json!({ "type": "boolean" }));
    }
    props.insert(
        "fmt".to_string(),
        json!({
            "type": "boolean",
            "description": "Run formatter pre-step before checking, building, or testing (cargo fmt for Rust, prettier on changed files for TS)."
        }),
    );
    for key in ["jobs", "timeoutSec", "softTimeoutSec", "limit", "offset"] {
        props.insert(key.to_string(), json!({ "type": "integer" }));
    }
    for key in [
        "filters",
        "packages",
        "crates",
        "features",
        "testArgs",
        "extraArgs",
        "exclude",
        "excludes",
    ] {
        props.insert(
            key.to_string(),
            json!({ "type": "array", "items": { "type": "string" } }),
        );
    }
    props.insert(
        "env".to_string(),
        json!({
            "type": "object",
            "description": "Process environment variable overrides as {KEY: VALUE}."
        }),
    );
    json!({
        "type": "object",
        "description": "Optional build arguments: {filter?, filters?: [..], packages?: [..] (multiple -p crates), features?: [..], allFeatures?, noDefaultFeatures?, release?: bool (--release), tests?: bool (--tests), workspaceMembers?: bool (--workspace), jobs?: int (-j N), targetDir? (--target-dir), noRun? (--no-run for test), testTarget? (--test <name>), bin? (--bin <name>), doc?, testArgs?: [..] (args after --), targetTriple? (--target <triple>), exclude?: [..] (--exclude), noFailFast?, fmt?: bool, env?: {K: V}, noRestore?, noBuild?, allTargets?, denyWarnings?, lintProfile?: 'standard'|'strict', strict?: bool, lib?, timeoutSec?: int (5-1800, default 300; runs >165s return partial output + artifact and finish in background)}.",
        "properties": Value::Object(props)
    })
}

pub(crate) fn refactor_arguments_schema() -> Value {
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
