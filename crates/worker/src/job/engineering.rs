use app::App;
use contracts::{JobErrorItem, JobStatus};
use domain::ProjectId;
use serde_json::{json, Value};
use uuid::Uuid;

pub(super) async fn process_impact_analysis(
    app: &App,
    job: &app::JobRow,
) -> Result<(), app::AppError> {
    let project = ProjectId(job.project_id);
    let impact_id = job
        .input
        .get("impact_id")
        .and_then(Value::as_str)
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or_else(|| app::AppError::Validation("impact_id がありません".into()))?;
    app.mark_job_progress(project, job.claim(), "IMPACT", 0, 0, 0)
        .await?;
    let report = match app
        .run_impact_assessment_from_job(project, job.id, &job.input)
        .await
    {
        Ok(report) => report,
        Err(error) => {
            let _ = app
                .fail_impact_assessment(project, impact_id, &error.to_string())
                .await;
            return Err(error);
        }
    };
    let errors = report
        .degraded
        .iter()
        .map(|reason| JobErrorItem {
            path: None,
            code: "IMPACT_PARTIAL".into(),
            message: reason.clone(),
        })
        .collect::<Vec<_>>();
    let progress = json!({
        "phase": "DONE",
        "files_done": 0,
        "files_total": 0,
        "cells_done": 0,
        "cells_total": 0,
        "chunks_done": report.stats.total,
        "impact_id": impact_id,
        "unverified": report.unverified.len(),
    });
    let status = if report.degraded.is_empty() && report.unverified.is_empty() {
        JobStatus::Succeeded
    } else {
        JobStatus::SucceededWithErrors
    };
    app.finish_job(project, job.claim(), status, errors, progress)
        .await?;
    tracing::info!(
        job_id = %job.id,
        impact_id = %impact_id,
        items = report.stats.total,
        "impact analysis finished"
    );
    Ok(())
}

/// TEST_RUN は「実行準備」だけを行う。
/// Playwright Runner は本縦切では未接続なので、PASSED / FAILED を生成しない。
/// READY（実行待ち）まで進め、結果は `executions:import` から取り込む。
pub(super) async fn process_test_run(app: &App, job: &app::JobRow) -> Result<(), app::AppError> {
    let project = ProjectId(job.project_id);
    app.mark_job_progress(project, job.claim(), "TEST_PREPARE", 0, 0, 0)
        .await?;
    let case_count = match app
        .prepare_test_run_from_job(project, job.id, &job.input)
        .await
    {
        Ok(count) => count,
        Err(error) => return Err(error),
    };
    let progress = json!({
        "phase": "READY",
        "files_done": 0,
        "files_total": 0,
        "cells_done": 0,
        "cells_total": 0,
        "chunks_done": case_count,
        "case_count": case_count,
        "runner": "EXTERNAL_PROCESS",
    });
    let errors = vec![JobErrorItem {
        path: None,
        code: "RUNNER_EXTERNAL_PROCESS".into(),
        message: "Runner は別プロセス（workers/runner）。準備は READY で完了し、結果は executions:import で戻る".into(),
    }];
    app.finish_job(
        project,
        job.claim(),
        JobStatus::SucceededWithErrors,
        errors,
        progress,
    )
    .await?;
    tracing::info!(job_id = %job.id, case_count, "test run prepared (runner not connected)");
    Ok(())
}

/// AGENT_RUN は AI が未設定でも「失敗として記録」して正常終了する。
/// job を FAILED にすると worker が再試行し、同じ失敗を繰り返すため。
pub(super) async fn process_agent_run(app: &App, job: &app::JobRow) -> Result<(), app::AppError> {
    let project = ProjectId(job.project_id);
    app.mark_job_progress(project, job.claim(), "AGENT", 0, 0, 0)
        .await?;
    let run = app.run_agent_from_job(project, job.id, &job.input).await?;
    let code = run
        .error
        .as_ref()
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("AGENT_FAILED")
        .to_owned();
    let message = run
        .error
        .as_ref()
        .and_then(|error| error.get("detail"))
        .and_then(Value::as_str)
        .unwrap_or("agent run did not succeed")
        .to_owned();
    let errors = if run.status == "SUCCEEDED" {
        Vec::new()
    } else {
        vec![JobErrorItem {
            path: None,
            code,
            message,
        }]
    };
    let progress = json!({
        "phase": "DONE",
        "files_done": 0,
        "files_total": 0,
        "cells_done": 0,
        "cells_total": 0,
        "chunks_done": 0,
        "run_id": run.id,
        "agent": run.agent_code,
        "status": run.status,
    });
    let job_status = if run.status == "CANCELLED" {
        JobStatus::Cancelled
    } else if run.status == "SUCCEEDED" {
        JobStatus::Succeeded
    } else {
        JobStatus::SucceededWithErrors
    };
    app.finish_job(project, job.claim(), job_status, errors, progress)
        .await?;
    tracing::info!(job_id = %job.id, status = %run.status, "agent run finished");
    Ok(())
}

/// WORKFLOW_RUN は承認ノードで WAITING_APPROVAL になっても job は成功で閉じる。
/// 再開は承認後に別 job として投入される。
pub(super) async fn process_workflow_run(
    app: &App,
    job: &app::JobRow,
) -> Result<(), app::AppError> {
    let project = ProjectId(job.project_id);
    app.mark_job_progress(project, job.claim(), "WORKFLOW", 0, 0, 0)
        .await?;
    let run = app
        .run_workflow_from_job(project, job.id, &job.input)
        .await?;
    let progress = json!({
        "phase": "DONE",
        "files_done": 0,
        "files_total": 0,
        "cells_done": 0,
        "cells_total": 0,
        "chunks_done": 0,
        "run_id": run.id,
        "workflow": run.code,
        "status": run.status,
        "current_node": run.current_node,
    });
    app.finish_job(
        project,
        job.claim(),
        JobStatus::Succeeded,
        Vec::new(),
        progress,
    )
    .await?;
    tracing::info!(job_id = %job.id, status = %run.status, "workflow run finished");
    Ok(())
}

pub(super) async fn process_code_sync(app: &App, job: &app::JobRow) -> Result<(), app::AppError> {
    let project = ProjectId(job.project_id);
    app.mark_job_progress(project, job.claim(), "SCAN", 0, 0, 0)
        .await?;
    let revision = app
        .sync_code_revision_from_job(project, job.claim(), &job.input)
        .await?;
    let progress = json!({
        "phase": "DONE",
        "files_done": 0,
        "files_total": 0,
        "cells_done": 0,
        "cells_total": 0,
        "chunks_done": 0,
        "revision_id": revision.id,
        "revision": revision.revision,
    });
    app.finish_job(
        project,
        job.claim(),
        JobStatus::Succeeded,
        Vec::new(),
        progress,
    )
    .await?;
    tracing::info!(
        job_id = %job.id,
        revision_id = %revision.id,
        "code revision synchronized"
    );
    Ok(())
}

pub(super) async fn process_code_analyze(
    app: &App,
    job: &app::JobRow,
) -> Result<(), app::AppError> {
    let project = ProjectId(job.project_id);
    let run_id = job
        .input
        .get("run_id")
        .and_then(Value::as_str)
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or_else(|| app::AppError::Validation("run_id がありません".into()))?;
    let result = app
        .analyze_code_run_from_job(project, job.claim(), &job.input)
        .await;
    let report = match result {
        Ok(report) => report,
        Err(error) => {
            let _ = app
                .fail_code_analysis_run(project, job.claim(), run_id, &error.to_string())
                .await;
            return Err(error);
        }
    };
    let unresolved = report
        .facts
        .iter()
        .filter(|fact| fact.resolution != engine_code::FactResolution::Resolved)
        .count() as i64;
    let errors = report
        .errors
        .iter()
        .map(|error| JobErrorItem {
            path: Some(error.path.clone()),
            code: error.code.clone(),
            message: error.message.clone(),
        })
        .collect::<Vec<_>>();
    let total = report.files_analyzed as i64;
    let progress = json!({
        "phase": "DONE",
        "files_done": total,
        "files_total": total,
        "cells_done": 0,
        "cells_total": 0,
        "chunks_done": report.facts.len() as i64,
        "run_id": run_id,
        "unresolved": unresolved,
    });
    let status = if errors.is_empty() {
        JobStatus::Succeeded
    } else {
        JobStatus::SucceededWithErrors
    };
    app.finish_job(project, job.claim(), status, errors, progress)
        .await?;
    tracing::info!(
        job_id = %job.id,
        run_id = %run_id,
        files = total,
        symbols = report.symbols.len(),
        facts = report.facts.len(),
        "code analysis finished"
    );
    Ok(())
}
