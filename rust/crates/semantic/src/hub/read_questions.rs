use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::types::{AgentResult, AgentResultExt};

use super::WorkspaceContext;

const MAX_QUESTIONS: usize = 12;
const MIN_PER_QUESTION_BUDGET: usize = 600;
const MAX_CONCURRENT_QUESTIONS: usize = 8;

pub(super) fn has_questions_param(params: &Value) -> bool {
    params.get("questions").is_some_and(|v| !v.is_null())
}

pub(super) async fn try_handle_read_questions(
    ctx_arc: &Arc<WorkspaceContext>,
    params: &Value,
) -> Option<AgentResult> {
    let raw_questions = params.get("questions").filter(|v| !v.is_null())?;

    let has_target = params
        .get("target")
        .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()));
    let has_targets = params.get("targets").is_some_and(|v| !v.is_null());
    if has_target || has_targets {
        return Some(AgentResult::error(
            "read(questions=[...]) cannot be combined with 'target' or 'targets'; pass targets inside each question.",
        ));
    }

    let Some(items) = raw_questions.as_array() else {
        return Some(AgentResult::error(
            "read(questions=...) requires an array of 1 to 12 question objects.",
        ));
    };
    if items.is_empty() {
        return Some(AgentResult::error(
            "read(questions=[...]) requires at least one question (max 12).",
        ));
    }
    if items.len() > MAX_QUESTIONS {
        return Some(AgentResult::error(format!(
            "read(questions=[...]) supports at most {MAX_QUESTIONS} questions per call (got {}). Split into multiple calls.",
            items.len()
        )));
    }

    let client_budget = crate::client_budget::current_budget();
    let total_budget = params
        .get("budget")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
        .map(|v| (v as usize).clamp(MIN_PER_QUESTION_BUDGET, client_budget.max_explicit_budget))
        .unwrap_or(client_budget.inline_read);
    let per_question_budget = (total_budget / items.len()).max(MIN_PER_QUESTION_BUDGET);

    if let Err(msg) = crate::investigate::views::refresh_workspace_index(&ctx_arc.anchor.root).await
    {
        return Some(AgentResult::error(msg));
    }

    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_QUESTIONS));
    let mut set: JoinSet<(usize, String, String, AgentResult)> = JoinSet::new();
    let mut ordered: Vec<(usize, String, String, AgentResult)> = Vec::with_capacity(items.len());

    for (idx, item) in items.iter().enumerate() {
        match prepare_question(idx, item, per_question_budget) {
            Ok((id, view, q_params)) => {
                let ctx = Arc::clone(ctx_arc);
                let permit_sem = Arc::clone(&sem);
                set.spawn(async move {
                    let _permit = permit_sem.acquire_owned().await.ok();
                    let res = crate::investigate::views::with_reused_index(
                        &ctx.anchor.root,
                        crate::investigate::views::run(&view, &q_params, &ctx),
                    )
                    .await;
                    (idx, id, view, res)
                });
            }
            Err((id, view, msg)) => {
                ordered.push((idx, id, view, AgentResult::error(msg)));
            }
        }
    }

    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(entry) => ordered.push(entry),
            Err(err) => {
                eprintln!("[investigate] question worker panicked: {err}");
            }
        }
    }
    ordered.sort_by_key(|(idx, _, _, _)| *idx);

    let total = ordered.len();
    let mut ok_count = 0usize;
    let mut sections: Vec<String> = Vec::with_capacity(total);
    let mut question_records: Vec<Value> = Vec::with_capacity(total);
    let mut artifact_handles: Vec<String> = Vec::new();
    let mut artifact_labels: Vec<String> = Vec::new();

    for (_, id, view, res) in ordered {
        let is_ok = !res.is_error();
        if is_ok {
            ok_count += 1;
        }
        let artifact = res.artifact.clone().or_else(|| {
            res.data
                .as_ref()
                .and_then(|d| d.get("artifact"))
                .and_then(Value::as_str)
                .map(ToString::to_string)
        });
        if let Some(ref handle) = artifact {
            artifact_handles.push(handle.clone());
            artifact_labels.push(format!("{id}={handle}"));
        }

        let body = if is_ok {
            res.data
                .as_ref()
                .and_then(|d| d.get("content"))
                .and_then(Value::as_str)
                .map(str::trim_end)
                .unwrap_or(res.summary.as_str())
                .to_string()
        } else {
            format!("ERROR: {}", res.summary)
        };
        sections.push(format!("=== [{id}] {view} ===\n{body}"));

        question_records.push(json!({
            "id": id,
            "view": view,
            "status": res.status,
            "summary": res.summary,
            "artifact": artifact,
            "data": res.data,
        }));
    }

    let mut content = sections.join("\n\n");
    if !artifact_labels.is_empty() {
        content.push_str(&format!("\n\nartifacts: {}", artifact_labels.join(", ")));
    }

    let status = if ok_count == total {
        "ok"
    } else if ok_count == 0 {
        "error"
    } else {
        "partial"
    };

    Some(AgentResult {
        status: status.to_string(),
        summary: format!("Investigation questions: {ok_count}/{total} succeeded."),
        data: Some(json!({
            "investigation": true,
            "total": total,
            "succeeded": ok_count,
            "failed": total.saturating_sub(ok_count),
            "perQuestionBudget": per_question_budget,
            "artifacts": artifact_handles,
            "questions": question_records,
            "content": content,
        })),
        version: None,
        artifact: None,
        next: None,
        degraded: false,
    })
}

fn prepare_question(
    idx: usize,
    item: &Value,
    per_question_budget: usize,
) -> Result<(String, String, Value), (String, String, String)> {
    let fallback_id = format!("q{}", idx + 1);
    let Some(obj) = item.as_object() else {
        return Err((
            fallback_id,
            "?".to_string(),
            format!("Question #{} must be an object with 'id' and 'view'.", idx + 1),
        ));
    };

    let raw_view = obj
        .get("view")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let Some(id) = obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
    else {
        return Err((
            fallback_id,
            raw_view.unwrap_or_else(|| "?".to_string()),
            format!("Question #{} requires a non-empty string 'id'.", idx + 1),
        ));
    };

    let Some(view) = raw_view else {
        return Err((
            id,
            "?".to_string(),
            format!(
                "Question '{}' requires 'view' (connect | shape | compare | timeline).",
                obj.get("id").and_then(Value::as_str).unwrap_or("")
            ),
        ));
    };

    if !crate::investigate::views::is_investigation_view(&view) {
        return Err((
            id,
            view.clone(),
            format!(
                "Question view '{view}' is not supported (expected connect | shape | compare | timeline)."
            ),
        ));
    }

    let mut q_map = obj.clone();
    q_map.insert("budget".to_string(), json!(per_question_budget));
    Ok((id, view, Value::Object(q_map)))
}
