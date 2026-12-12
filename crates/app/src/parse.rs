use contracts::{ErrorCode, JobStatus};
use domain::{DocumentId, JobId, ParseRunId, ProjectId, RevisionId};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::error::AppError;
use crate::App;

#[derive(Debug, Clone)]
pub struct ParseTarget {
    pub project_id: ProjectId,
    pub job_id: JobId,
    pub claim: crate::job::JobClaim,
    pub document_id: DocumentId,
    pub revision_id: RevisionId,
    pub parse_run_id: ParseRunId,
    pub object_key: String,
    pub mime_type: String,
    pub file_size: i64,
}

pub struct ParsePage<'a> {
    pub page: i32,
    pub nodes: &'a [store::NodeDraft],
    pub chunks: &'a [store::ChunkDraft],
    pub evidence: &'a [store::EvidenceDraft],
    pub files_total: i64,
    pub chunks_done: i64,
}

impl ParseTarget {
    pub fn from_job(job: &store::JobRow) -> Result<Self, AppError> {
        if job.kind != "DOCUMENT_PARSE" {
            return Err(AppError::Validation("not a document parse job".into()));
        }
        let input = &job.input;
        let get_uuid = |key: &str| -> Result<Uuid, AppError> {
            input
                .get(key)
                .and_then(Value::as_str)
                .and_then(|v| v.parse::<Uuid>().ok())
                .ok_or_else(|| AppError::Validation(format!("job input に {key} がありません")))
        };
        let project = get_uuid("project_id")?;
        if project != job.project_id {
            return Err(AppError::Validation(
                "parse job project does not match claim".into(),
            ));
        }
        Ok(Self {
            project_id: ProjectId(project),
            job_id: JobId(job.id),
            claim: job.claim(),
            document_id: DocumentId(get_uuid("document_id")?),
            revision_id: RevisionId(get_uuid("revision_id")?),
            parse_run_id: ParseRunId(get_uuid("parse_run_id")?),
            object_key: input
                .get("object_key")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            mime_type: input
                .get("mime_type")
                .and_then(Value::as_str)
                .unwrap_or("application/pdf")
                .to_string(),
            file_size: input.get("file_size").and_then(Value::as_i64).unwrap_or(0),
        })
    }
}

impl App {
    pub async fn begin_parse(&self, target: &ParseTarget, resume: bool) -> Result<(), AppError> {
        let mut tx = self.store().begin_scoped(target.project_id).await?;
        if self.store().lock_job_claim(&mut tx, target.claim).await? {
            return Err(AppError::Validation("parse cancellation requested".into()));
        }
        if !resume {
            self.store()
                .purge_revision(&mut tx, target.revision_id.0)
                .await?;
        }
        self.store()
            .update_parse_run(
                &mut tx,
                target.parse_run_id.0,
                "RUNNING",
                &json!({"page_count": 0, "chunk_count": 0}),
                None,
            )
            .await?;
        store::commit(tx).await?;
        Ok(())
    }

    pub async fn save_parse_page(
        &self,
        target: &ParseTarget,
        page: &ParsePage<'_>,
    ) -> Result<(), AppError> {
        let mut tx = self.store().begin_scoped(target.project_id).await?;
        let (model_id, _model_name, revision) = self
            .store()
            .active_embedding_model(&mut tx, target.project_id.0)
            .await?;
        let mut chunks: Vec<store::ChunkDraft> = page.chunks.to_vec();
        for chunk in &mut chunks {
            chunk.embedding = engine_rag::embed_for_revision(&chunk.text, &revision);
        }
        if self.store().lock_job_claim(&mut tx, target.claim).await? {
            return Err(AppError::Validation("parse cancellation requested".into()));
        }
        self.store().insert_nodes(&mut tx, page.nodes).await?;
        self.store()
            .sync_document_nodes(
                &mut tx,
                target.project_id.0,
                target.document_id.0,
                target.revision_id.0,
                page.nodes,
            )
            .await?;
        self.store()
            .insert_chunks(&mut tx, model_id, &chunks)
            .await?;
        for item in page.evidence {
            self.store().insert_evidence(&mut tx, item).await?;
        }
        let progress = json!({
            "phase": "PARSE",
            "files_done": page.page,
            "files_total": page.files_total,
            "cells_done": 0,
            "cells_total": 0,
            "chunks_done": page.chunks_done,
            "done": page.page,
            "total": page.files_total,
        });
        self.store()
            .update_progress(&mut tx, target.claim, &progress, "progress")
            .await?;
        // A recovered attempt can only resume committed pages.
        self.store()
            .put_checkpoint(
                &mut tx,
                target.claim,
                page.page,
                &json!({"page": page.page, "chunks_done": page.chunks_done}),
            )
            .await?;
        store::commit(tx).await?;
        Ok(())
    }

    pub async fn finish_parse_success(
        &self,
        target: &ParseTarget,
        page_count: i64,
        chunk_count: i64,
    ) -> Result<(), AppError> {
        self.finish_parse(target, JobStatus::Succeeded, page_count, chunk_count, None)
            .await
    }

    pub async fn finish_parse_failure(
        &self,
        target: &ParseTarget,
        code: &str,
        message: &str,
    ) -> Result<(), AppError> {
        self.finish_parse(target, JobStatus::Failed, 0, 0, Some((code, message)))
            .await
    }

    pub async fn finish_parse_cancelled(
        &self,
        target: &ParseTarget,
        page_count: i64,
        chunk_count: i64,
    ) -> Result<(), AppError> {
        self.finish_parse(target, JobStatus::Cancelled, page_count, chunk_count, None)
            .await
    }

    async fn finish_parse(
        &self,
        target: &ParseTarget,
        requested: JobStatus,
        page_count: i64,
        chunk_count: i64,
        failure: Option<(&str, &str)>,
    ) -> Result<(), AppError> {
        let mut tx = self.store().begin_scoped(target.project_id).await?;
        let cancelled = self.store().lock_job_claim(&mut tx, target.claim).await?
            || requested == JobStatus::Cancelled;
        let status = if cancelled {
            JobStatus::Cancelled
        } else {
            requested
        };
        let phase = match status {
            JobStatus::Succeeded => "DONE",
            JobStatus::Cancelled => "CANCELLED",
            _ => "FAILED",
        };
        // If cancellation arrived after page processing, report what was already indexed.
        let (page_count, chunk_count) = if cancelled {
            let checkpoint = self
                .store()
                .last_checkpoint(&mut tx, target.job_id.0)
                .await?;
            match checkpoint {
                Some((page, cursor)) => (
                    i64::from(page),
                    cursor
                        .get("chunks_done")
                        .and_then(Value::as_i64)
                        .unwrap_or(chunk_count),
                ),
                None => (page_count, chunk_count),
            }
        } else {
            (page_count, chunk_count)
        };
        let errors = self
            .finish_parse_domain(&mut tx, target, status, (page_count, chunk_count), failure)
            .await?;
        let progress = json!({
            "phase": phase, "files_done": page_count, "files_total": page_count,
            "cells_done": 0, "cells_total": 0, "chunks_done": chunk_count,
            "done": page_count, "total": page_count,
        });
        self.finish_claim_in(&mut tx, target.claim, status, errors, progress)
            .await?;
        store::commit(tx).await?;
        Ok(())
    }

    /// Terminal queue recovery has already updated the locked row, but has not
    /// committed. Finish domain state and audit in that same database transaction.
    pub(crate) async fn finalize_recovered_parse(
        &self,
        tx: &mut store::Tx<'_>,
        target: &ParseTarget,
        job: &store::JobRow,
    ) -> Result<(), AppError> {
        let (status, failure) = if job.status == "CANCELLED" {
            (JobStatus::Cancelled, None)
        } else {
            (
                JobStatus::Failed,
                Some(("WORKER_HEARTBEAT_LOST", "parse worker attempts exhausted")),
            )
        };
        let (page, chunks) = self
            .store()
            .last_checkpoint(tx, target.job_id.0)
            .await?
            .map(|(page, cursor)| {
                (
                    i64::from(page),
                    cursor
                        .get("chunks_done")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                )
            })
            .unwrap_or_default();
        self.finish_parse_domain(tx, target, status, (page, chunks), failure)
            .await?;
        Ok(())
    }

    async fn finish_parse_domain(
        &self,
        tx: &mut store::Tx<'_>,
        target: &ParseTarget,
        status: JobStatus,
        (page_count, chunk_count): (i64, i64),
        failure: Option<(&str, &str)>,
    ) -> Result<Vec<contracts::JobErrorItem>, AppError> {
        // The claim lock makes cancellation and completion mutually exclusive.
        // Job, parse run, revision, and evidence status cannot disagree at commit.
        let action = match status {
            JobStatus::Succeeded => "document.parse.completed",
            JobStatus::Cancelled => "document.parse.cancelled",
            _ => "document.parse.failed",
        };
        let failure = if status == JobStatus::Failed {
            failure
        } else {
            None
        };
        let errors: Vec<_> = failure
            .into_iter()
            .map(|(code, message)| contracts::JobErrorItem {
                path: Some(target.object_key.clone()),
                code: code.into(),
                message: message.into(),
            })
            .collect();
        let error = (!errors.is_empty()).then(|| json!(errors));
        let stats = json!({"page_count": page_count, "chunk_count": chunk_count});
        self.store()
            .update_parse_run(
                tx,
                target.parse_run_id.0,
                status.as_str(),
                &stats,
                error.as_ref(),
            )
            .await?;
        if status == JobStatus::Succeeded {
            self.store()
                .mark_revision_parsed(tx, target.revision_id.0)
                .await?;
        }
        self.store().append_audit(tx, &store::AuditDraft {
            project_id: Some(target.project_id.0),
            actor_type: "SYSTEM".into(),
            actor_id: "fumishiru-worker".into(),
            action: action.into(),
            target_type: Some("document".into()),
            target_id: Some(target.document_id.to_string()),
            input_digest: None,
            result: if status == JobStatus::Succeeded { "SUCCESS".into() } else { status.as_str().into() },
            detail: json!({
                "revision_id": target.revision_id, "parse_run_id": target.parse_run_id,
                "page_count": page_count, "chunk_count": chunk_count,
                "code": failure.map(|(code, _)| code), "message": failure.map(|(_, message)| message),
            }),
            trace_id: None,
        }).await?;
        Ok(errors)
    }

    pub async fn audit_parse_rejected(&self, job: &store::JobRow, message: &str) {
        if let Ok(project) = Self::job_project(job) {
            let _ = self
                .append_system_audit(
                    project,
                    "document.parse.rejected",
                    "job",
                    &job.id.to_string(),
                    json!({"message": message}),
                )
                .await;
        }
    }

    pub fn job_project(job: &store::JobRow) -> Result<ProjectId, AppError> {
        Ok(ProjectId(job.project_id))
    }

    pub fn not_found_document() -> AppError {
        AppError::NotFound(ErrorCode::NotFoundDocument)
    }
}

pub async fn chunk_count(app: &App, target: &ParseTarget) -> Result<i64, AppError> {
    let mut tx = app.store().begin_scoped(target.project_id).await?;
    let count = app
        .store()
        .inserted_chunk_count(&mut tx, target.revision_id.0)
        .await?;
    store::commit(tx).await?;
    Ok(count)
}
