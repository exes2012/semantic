use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use serde_json::json;
use tempfile::tempdir;

use super::*;

struct FailOnTargetOps {
    fail_replace_key: Option<String>,
    fail_delete_key: Option<String>,
}

impl BatchFsOps for FailOnTargetOps {
    fn replace_file<'a>(
        &'a mut self,
        tmp_path: &'a Path,
        full_path: &'a Path,
        content: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        let should_fail = self
            .fail_replace_key
            .as_deref()
            .is_some_and(|k| crate::uri::path_key(full_path) == k);
        Box::pin(async move {
            if should_fail {
                return Err("simulated rename+fallback failure".to_string());
            }
            default_replace_target_file(tmp_path, full_path, content).await
        })
    }

    fn delete_file<'a>(
        &'a mut self,
        path: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        let should_fail = self
            .fail_delete_key
            .as_deref()
            .is_some_and(|k| crate::uri::path_key(path) == k);
        Box::pin(async move {
            if should_fail {
                return Err("simulated delete failure".to_string());
            }
            default_delete_target_file(path).await
        })
    }
}

fn has_any_semantic_tmp(root: &Path) -> bool {
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_map(Result::ok)
        .any(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(".semantic-tmp-"))
        })
}

fn setup_demo_crate(root: &Path, files: &[(&str, &str)]) {
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"tx_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    for (rel, content) in files {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(full, content).unwrap();
    }
}

#[tokio::test]
async fn stale_preview_rejects_modified_file_and_newline_drift_and_drops_tx() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    setup_demo_crate(
        root,
        &[
            ("src/lib.rs", "pub mod a;\npub mod b;\n"),
            ("src/a.rs", "pub fn a() -> i32 {\n    1\n}\n"),
            ("src/b.rs", "pub fn b() -> i32 {\n    2\n}\n"),
        ],
    );

    let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));
    let preview = backend
        .handle_refactor(&json!({
            "operation": "edit",
            "mode": "preview",
            "arguments": {
                "edits": [
                    { "target": "src/a.rs", "oldText": "    1", "newText": "    10" },
                    { "target": "src/b.rs", "oldText": "    2", "newText": "    20" }
                ]
            }
        }))
        .await;
    assert_eq!(preview.status, "ok", "preview failed: {}", preview.summary);
    let tx_id = preview.data.as_ref().unwrap()["transaction"]
        .as_str()
        .unwrap()
        .to_string();

    // External agent modifies src/b.rs (including CRLF vs LF sensitivity check on second test below).
    let b_ext = "pub fn b() -> i32 {\n    999\n}\n";
    std::fs::write(root.join("src/b.rs"), b_ext).unwrap();

    let commit = backend
        .handle_refactor(&json!({ "operation": "commit", "target": tx_id }))
        .await;
    assert_eq!(commit.status, "error");
    assert!(
        commit.summary.contains("stale_preview") && commit.summary.contains("src/b.rs"),
        "expected stale_preview naming src/b.rs: {}",
        commit.summary
    );
    let data = commit.data.as_ref().unwrap();
    assert_eq!(data["reason"], "stale_preview");
    assert_eq!(data["dropped"], true);
    assert_eq!(data["changedFiles"], json!(["src/b.rs"]));

    // Neither file was overwritten.
    assert_eq!(
        std::fs::read_to_string(root.join("src/a.rs")).unwrap(),
        "pub fn a() -> i32 {\n    1\n}\n"
    );
    assert_eq!(std::fs::read_to_string(root.join("src/b.rs")).unwrap(), b_ext);

    // Transaction was dropped: retrying commit reports unknown/expired.
    let retry = backend
        .handle_refactor(&json!({ "operation": "commit", "target": tx_id }))
        .await;
    assert_eq!(retry.status, "error");
    assert!(
        retry.summary.contains("Unknown or expired"),
        "dropped tx must not be reusable: {}",
        retry.summary
    );

    // Verify byte-exact newline check: changing LF -> CRLF must also trigger stale_preview.
    let preview2 = backend
        .handle_refactor(&json!({
            "operation": "edit",
            "mode": "preview",
            "target": "src/a.rs",
            "arguments": { "oldText": "    1", "newText": "    11" }
        }))
        .await;
    let tx_id2 = preview2.data.as_ref().unwrap()["transaction"]
        .as_str()
        .unwrap()
        .to_string();
    std::fs::write(root.join("src/a.rs"), "pub fn a() -> i32 {\r\n    1\r\n}\r\n").unwrap();
    let commit2 = backend
        .handle_refactor(&json!({ "operation": "commit", "target": tx_id2 }))
        .await;
    assert_eq!(commit2.status, "error");
    assert_eq!(commit2.data.as_ref().unwrap()["reason"], "stale_preview");
}

#[tokio::test]
async fn stale_preview_rejects_created_file_appearing_and_deleted_file_changing() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    setup_demo_crate(
        root,
        &[
            ("src/lib.rs", "pub fn keep() {}\n"),
            ("src/old_mod.rs", "pub fn old() -> i32 { 1 }\n"),
        ],
    );
    let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));

    // 1. Created file appears between preview and commit.
    let preview = backend
        .handle_refactor(&json!({
            "operation": "edit",
            "mode": "preview",
            "arguments": {
                "edits": [
                    { "target": "src/lib.rs", "oldText": "pub fn keep() {}", "newText": "pub mod fresh;\npub fn keep() {}" },
                    { "target": "src/fresh.rs", "create": true, "registerMod": false, "code": "pub fn fresh() {}" }
                ]
            }
        }))
        .await;
    assert_eq!(preview.status, "ok");
    let tx_id = preview.data.as_ref().unwrap()["transaction"]
        .as_str()
        .unwrap()
        .to_string();

    std::fs::write(root.join("src/fresh.rs"), "// created concurrently\n").unwrap();
    let commit = backend
        .handle_refactor(&json!({ "operation": "commit", "target": tx_id }))
        .await;
    assert_eq!(commit.status, "error");
    assert_eq!(commit.data.as_ref().unwrap()["reason"], "stale_preview");
    assert_eq!(commit.data.as_ref().unwrap()["changedFiles"], json!(["src/fresh.rs"]));
    assert_eq!(
        std::fs::read_to_string(root.join("src/lib.rs")).unwrap(),
        "pub fn keep() {}\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("src/fresh.rs")).unwrap(),
        "// created concurrently\n"
    );

    // 2. File scheduled for deletion (`split_to_dir_mod`) modified externally before commit.
    let split_prev = backend
        .handle_refactor(&json!({
            "operation": "split_to_dir_mod",
            "target": "src/old_mod.rs",
            "mode": "preview"
        }))
        .await;
    assert_eq!(split_prev.status, "ok");
    let split_tx = split_prev.data.as_ref().unwrap()["transaction"]
        .as_str()
        .unwrap()
        .to_string();

    std::fs::write(root.join("src/old_mod.rs"), "pub fn old() -> i32 { 2 }\n").unwrap();
    let split_commit = backend
        .handle_refactor(&json!({ "operation": "commit", "target": split_tx }))
        .await;
    assert_eq!(split_commit.status, "error");
    assert_eq!(split_commit.data.as_ref().unwrap()["reason"], "stale_preview");
    assert!(!root.join("src/old_mod/mod.rs").exists());
}

#[tokio::test]
async fn phase1_staging_failure_touches_no_targets_and_leaves_no_temps() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    setup_demo_crate(
        root,
        &[
            ("src/f1.rs", "orig1\n"),
            ("src/blocker", "not a directory\n"),
            ("src/f3.rs", "orig3\n"),
        ],
    );
    let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));

    let files = vec![
        (root.join("src/f1.rs"), "new1\n".to_string()),
        (root.join("src/blocker/f2.rs"), "new2\n".to_string()),
        (root.join("src/f3.rs"), "new3\n".to_string()),
    ];
    let originals = vec![
        (root.join("src/f1.rs"), "orig1\n".to_string()),
        (root.join("src/f3.rs"), "orig3\n".to_string()),
    ];

    let err = backend
        .write_files_atomically(&files, &originals, None)
        .await
        .expect_err("Phase 1 must fail when parent is a regular file");
    assert!(
        err.contains("src/blocker/f2.rs") && err.contains("no target files were modified"),
        "unexpected error: {err}"
    );
    assert_eq!(std::fs::read_to_string(root.join("src/f1.rs")).unwrap(), "orig1\n");
    assert_eq!(std::fs::read_to_string(root.join("src/f3.rs")).unwrap(), "orig3\n");
    assert!(!has_any_semantic_tmp(root), "temp files leaked on Phase 1 failure");
}

#[tokio::test]
async fn mid_write_failure_on_second_of_three_files_rolls_back_all_and_removes_created() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    setup_demo_crate(
        root,
        &[
            ("src/f1.rs", "orig1\n"),
            ("src/f2.rs", "orig2\n"),
            ("src/f3.rs", "orig3\n"),
        ],
    );
    let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));

    let preview = backend
        .handle_refactor(&json!({
            "operation": "edit",
            "mode": "preview",
            "arguments": {
                "edits": [
                    { "target": "src/f1.rs", "oldText": "orig1", "newText": "new1" },
                    { "target": "src/new_created.rs", "create": true, "registerMod": false, "code": "pub fn created() {}" },
                    { "target": "src/f2.rs", "oldText": "orig2", "newText": "new2" },
                    { "target": "src/f3.rs", "oldText": "orig3", "newText": "new3" }
                ]
            }
        }))
        .await;
    assert_eq!(preview.status, "ok", "preview failed: {}", preview.summary);
    let tx_id = preview.data.as_ref().unwrap()["transaction"]
        .as_str()
        .unwrap()
        .to_string();

    let mut ops = FailOnTargetOps {
        fail_replace_key: Some(crate::uri::path_key(&root.join("src/f2.rs"))),
        fail_delete_key: None,
    };
    let commit = backend.commit_transaction_with(&tx_id, &mut ops).await;
    assert_eq!(commit.status, "error");
    assert!(
        commit.summary.contains("src/f2.rs") && commit.summary.contains("rolled back"),
        "expected failing file and rollback notice: {}",
        commit.summary
    );

    assert_eq!(std::fs::read_to_string(root.join("src/f1.rs")).unwrap(), "orig1\n");
    assert_eq!(std::fs::read_to_string(root.join("src/f2.rs")).unwrap(), "orig2\n");
    assert_eq!(std::fs::read_to_string(root.join("src/f3.rs")).unwrap(), "orig3\n");
    assert!(!root.join("src/new_created.rs").exists(), "created file must be deleted on rollback");
    assert!(!has_any_semantic_tmp(root), "temp files leaked on Phase 2 failure");
}

#[tokio::test]
async fn real_fs_directory_target_and_delete_failure_both_roll_back_cleanly() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    setup_demo_crate(
        root,
        &[
            ("src/f1.rs", "orig1\n"),
            ("src/f3.rs", "orig3\n"),
            ("src/del1.rs", "del1_orig\n"),
            ("src/del2.rs", "del2_orig\n"),
        ],
    );
    // Make 2nd target an actual directory on disk so real rename + antivirus fallback both fail.
    std::fs::create_dir_all(root.join("src/dir_target")).unwrap();
    let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));

    let files = vec![
        (root.join("src/f1.rs"), "new1\n".to_string()),
        (root.join("src/created_sub/new.rs"), "created\n".to_string()),
        (root.join("src/dir_target"), "cannot overwrite dir\n".to_string()),
        (root.join("src/f3.rs"), "new3\n".to_string()),
    ];
    let originals = vec![
        (root.join("src/f1.rs"), "orig1\n".to_string()),
        (root.join("src/f3.rs"), "orig3\n".to_string()),
    ];
    let err = backend
        .write_files_atomically(&files, &originals, None)
        .await
        .expect_err("directory target must fail rename + fallback");
    assert!(
        err.contains("src/dir_target") && err.contains("rolled back"),
        "unexpected directory error: {err}"
    );
    assert_eq!(std::fs::read_to_string(root.join("src/f1.rs")).unwrap(), "orig1\n");
    assert_eq!(std::fs::read_to_string(root.join("src/f3.rs")).unwrap(), "orig3\n");
    assert!(root.join("src/dir_target").is_dir());
    assert!(!root.join("src/created_sub/new.rs").exists());
    assert!(!root.join("src/created_sub").exists());
    assert!(!has_any_semantic_tmp(root));

    // Delete failure in commit_transaction rolls back writes, created files, AND earlier deletes!
    let tx_id = "tx:del-fail".to_string();
    {
        let mut map = backend.inner.pending_transactions.lock().unwrap();
        map.insert(
            tx_id.clone(),
            PendingTransaction {
                label: "delete rollback test".to_string(),
                old_name: None,
                new_name: None,
                prepared: vec![
                    (root.join("src/f1.rs"), "new1\n".to_string()),
                    (root.join("src/created.rs"), "created\n".to_string()),
                ],
                originals: vec![
                    (root.join("src/f1.rs"), "orig1\n".to_string()),
                    (root.join("src/del1.rs"), "del1_orig\n".to_string()),
                    (root.join("src/del2.rs"), "del2_orig\n".to_string()),
                ],
                created_files: vec![root.join("src/created.rs")],
                files_to_delete: vec![root.join("src/del1.rs"), root.join("src/del2.rs")],
            },
        );
    }
    let mut ops = FailOnTargetOps {
        fail_replace_key: None,
        fail_delete_key: Some(crate::uri::path_key(&root.join("src/del2.rs"))),
    };
    let commit = backend.commit_transaction_with(&tx_id, &mut ops).await;
    assert_eq!(commit.status, "error");
    assert!(
        commit.summary.contains("src/del2.rs") && commit.summary.contains("rolled back"),
        "expected delete failure rollback notice: {}",
        commit.summary
    );
    assert_eq!(std::fs::read_to_string(root.join("src/f1.rs")).unwrap(), "orig1\n");
    assert!(!root.join("src/created.rs").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("src/del1.rs")).unwrap(),
        "del1_orig\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("src/del2.rs")).unwrap(),
        "del2_orig\n"
    );
    assert!(!has_any_semantic_tmp(root));
}

#[tokio::test]
async fn happy_path_preview_commit_and_undo_still_work() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    setup_demo_crate(
        root,
        &[
            ("src/lib.rs", "pub mod a;\n"),
            ("src/a.rs", "pub fn a() -> i32 {\n    1\n}\n"),
        ],
    );
    let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));

    let preview = backend
        .handle_refactor(&json!({
            "operation": "edit",
            "mode": "preview",
            "arguments": {
                "edits": [
                    { "target": "src/a.rs", "oldText": "    1", "newText": "    42" },
                    { "target": "src/b.rs", "create": true, "code": "pub fn b() -> i32 { 7 }" }
                ]
            }
        }))
        .await;
    assert_eq!(preview.status, "ok");
    let tx_id = preview.data.as_ref().unwrap()["transaction"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!root.join("src/b.rs").exists(), "preview must not touch disk");

    let commit = backend
        .handle_refactor(&json!({ "operation": "commit", "target": tx_id }))
        .await;
    assert_eq!(commit.status, "ok", "commit failed: {}", commit.summary);
    assert_eq!(
        std::fs::read_to_string(root.join("src/a.rs")).unwrap(),
        "pub fn a() -> i32 {\n    42\n}\n"
    );
    assert!(root.join("src/b.rs").is_file());
    assert!(std::fs::read_to_string(root.join("src/lib.rs"))
        .unwrap()
        .contains("pub mod b;"));

    let undo_id = commit.data.as_ref().unwrap()["undoId"]
        .as_str()
        .unwrap()
        .to_string();
    let undo = backend
        .handle_refactor(&json!({ "operation": "undo", "target": undo_id }))
        .await;
    assert_eq!(undo.status, "ok", "undo failed: {}", undo.summary);
    assert_eq!(
        std::fs::read_to_string(root.join("src/a.rs")).unwrap(),
        "pub fn a() -> i32 {\n    1\n}\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("src/lib.rs")).unwrap(),
        "pub mod a;\n"
    );
    assert!(!root.join("src/b.rs").exists());
    assert!(!has_any_semantic_tmp(root));
}
