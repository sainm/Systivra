use app::{App, ParseTarget};
use contracts::{JobErrorItem, JobStatus};
use domain::ProjectId;
use serde_json::{json, Value};
use uuid::Uuid;

mod document;
mod engineering;
mod index;

pub use crate::scheduler::run;

pub(crate) async fn process(app: &App, job: &app::JobRow) -> Result<(), app::AppError> {
    if job.kind == "BULK_IMPORT" {
        return document::process_bulk(app, job).await;
    }
    if job.kind == "INDEX_BUILD" {
        return index::process_index_build(app, job).await;
    }
    if job.kind == "CODE_SYNC" {
        return engineering::process_code_sync(app, job).await;
    }
    if job.kind == "CODE_ANALYZE" {
        return engineering::process_code_analyze(app, job).await;
    }
    if job.kind == "IMPACT_ANALYSIS" {
        return engineering::process_impact_analysis(app, job).await;
    }
    if job.kind == "TEST_RUN" {
        return engineering::process_test_run(app, job).await;
    }
    if job.kind == "AGENT_RUN" {
        return engineering::process_agent_run(app, job).await;
    }
    if job.kind == "WORKFLOW_RUN" {
        return engineering::process_workflow_run(app, job).await;
    }
    if job.kind != "DOCUMENT_PARSE" {
        return Err(app::AppError::Validation(format!(
            "unsupported job kind: {}",
            job.kind
        )));
    }
    document::parse(app, job).await
}

pub(crate) async fn fail_job(app: &App, job: &app::JobRow, message: &str) {
    let cancelled = match app
        .job_cancel_requested(ProjectId(job.project_id), job.claim())
        .await
    {
        Ok(cancelled) => cancelled,
        Err(error) => {
            tracing::warn!(job_id = %job.id, %error, "cannot finalize an unowned job");
            return;
        }
    };
    if cancelled {
        if job.kind == "INDEX_BUILD" {
            if let Some(build_id) = job
                .input
                .get("build_id")
                .and_then(Value::as_str)
                .and_then(|value| Uuid::parse_str(value).ok())
            {
                let _ = app
                    .fail_index_build(ProjectId(job.project_id), build_id, "cancelled by user")
                    .await;
            }
        }
        if job.kind == "AGENT_RUN" {
            if let Some(run_id) = job
                .input
                .get("run_id")
                .and_then(Value::as_str)
                .and_then(|value| Uuid::parse_str(value).ok())
            {
                let _ = app
                    .cancel_agent_run_from_job(ProjectId(job.project_id), run_id)
                    .await;
            }
        }
        if let Ok(target) = ParseTarget::from_job(job) {
            let _ = app.finish_parse_cancelled(&target, 0, 0).await;
        } else {
            let _ = app
                .finish_job(
                    ProjectId(job.project_id),
                    job.claim(),
                    JobStatus::Cancelled,
                    Vec::new(),
                    json!({"phase": "CANCELLED", "done": 0, "total": 0}),
                )
                .await;
        }
        return;
    }
    if job.kind == "INDEX_BUILD" {
        if let Some(build_id) = job
            .input
            .get("build_id")
            .and_then(Value::as_str)
            .and_then(|value| Uuid::parse_str(value).ok())
        {
            let _ = app
                .fail_index_build(ProjectId(job.project_id), build_id, message)
                .await;
        }
        // The index result and the queue row are separate. Do not leave this
        // attempt RUNNING after a declared failure.
    }
    if matches!(
        job.kind.as_str(),
        "CODE_SYNC"
            | "CODE_ANALYZE"
            | "IMPACT_ANALYSIS"
            | "TEST_RUN"
            | "AGENT_RUN"
            | "WORKFLOW_RUN"
    ) {
        let code = match job.kind.as_str() {
            "CODE_SYNC" => "CODE_SYNC_FAILED",
            "CODE_ANALYZE" => "CODE_ANALYSIS_FAILED",
            _ => "JOB_FAILED",
        };
        let _ = app
            .finish_job(
                ProjectId(job.project_id),
                job.claim(),
                JobStatus::Failed,
                vec![JobErrorItem {
                    path: None,
                    code: code.into(),
                    message: message.into(),
                }],
                json!({
                    "phase": "FAILED",
                    "done": 0,
                    "total": 0,
                    "error_kind": job.kind,
                }),
            )
            .await;
        return;
    }
    if let Ok(target) = ParseTarget::from_job(job) {
        let _ = app
            .finish_parse_failure(&target, "E-PARSE-001", message)
            .await;
        return;
    }
    let _ = app
        .finish_job(
            ProjectId(job.project_id),
            job.claim(),
            JobStatus::Failed,
            vec![JobErrorItem {
                path: None,
                code: "JOB_FAILED".into(),
                message: message.into(),
            }],
            json!({"phase": "FAILED", "done": 0, "total": 0}),
        )
        .await;
}
