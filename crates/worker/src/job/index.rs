use app::App;
use contracts::JobStatus;
use domain::ProjectId;
use serde_json::{json, Value};
use uuid::Uuid;

pub(super) async fn process_index_build(app: &App, job: &app::JobRow) -> Result<(), app::AppError> {
    let project = ProjectId(job.project_id);
    let build_id = job
        .input
        .get("build_id")
        .and_then(Value::as_str)
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or_else(|| app::AppError::Validation("build_id がありません".into()))?;
    let model_id = job
        .input
        .get("model_id")
        .and_then(Value::as_str)
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or_else(|| app::AppError::Validation("model_id がありません".into()))?;
    let revision = job
        .input
        .get("revision")
        .and_then(Value::as_str)
        .ok_or_else(|| app::AppError::Validation("revision がありません".into()))?;

    loop {
        if app.job_cancel_requested(project, job.claim()).await? {
            let _ = app
                .fail_index_build(project, build_id, "cancelled by user")
                .await;
            let progress = json!({
                "phase": "CANCELLED",
                "files_done": 0,
                "files_total": 0,
                "cells_done": 0,
                "cells_total": 0,
                "chunks_done": 0,
            });
            return app
                .finish_job(
                    project,
                    job.claim(),
                    JobStatus::Cancelled,
                    Vec::new(),
                    progress,
                )
                .await;
        }
        let (processed, count) = app
            .build_index_batch(project, build_id, model_id, revision, 200)
            .await?;
        app.mark_job_progress(project, job.claim(), "INDEX", count, count, count)
            .await?;
        app.save_checkpoint(
            project,
            job.claim(),
            count as i32,
            &json!({"chunks_done": count}),
        )
        .await?;
        if processed == 0 {
            break;
        }
    }
    let total = app.finish_index_build(project, build_id).await?;
    let progress = json!({
        "phase": "DONE",
        "files_done": total,
        "files_total": total,
        "cells_done": 0,
        "cells_total": 0,
        "chunks_done": total,
    });
    app.finish_job(
        project,
        job.claim(),
        JobStatus::Succeeded,
        Vec::new(),
        progress,
    )
    .await?;
    tracing::info!(job_id = %job.id, build_id = %build_id, chunks = total, "index build ready");
    Ok(())
}
