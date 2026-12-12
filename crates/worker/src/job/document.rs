use app::{App, ParseTarget};
use contracts::{BulkDuplicate, BulkImportMode, DocType, JobErrorItem, JobStatus};
use domain::ProjectId;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

const ID_NAMESPACE: Uuid = Uuid::from_u128(0x6f9619ff_8b86_d011_b42d_00c04fc964ff);

pub(super) async fn parse(app: &App, job: &app::JobRow) -> Result<(), app::AppError> {
    let target = ParseTarget::from_job(job)?;
    let checkpoint = app.load_checkpoint(target.project_id, target.claim).await?;
    let start_page = checkpoint
        .as_ref()
        .and_then(|(_, cursor)| cursor.get("page").and_then(Value::as_i64))
        .unwrap_or(0) as i32;
    let start_chunks = checkpoint
        .as_ref()
        .and_then(|(_, cursor)| cursor.get("chunks_done").and_then(Value::as_i64))
        .unwrap_or(0);

    app.begin_parse(&target, checkpoint.is_some()).await?;
    app.mark_job_progress(
        target.project_id,
        target.claim,
        "EXTRACT",
        0,
        0,
        start_chunks,
    )
    .await?;

    let bytes = app.read_object(&target.object_key).await?;
    if is_xlsx(&target) {
        return process_xlsx(app, &target, &bytes, start_page, start_chunks).await;
    }
    if is_docx(&target) {
        return process_docx(app, &target, &bytes, start_page, start_chunks).await;
    }
    if is_pptx(&target) {
        return process_pptx(app, &target, &bytes, start_page, start_chunks).await;
    }
    let temp = std::env::temp_dir().join(format!(
        "fumishiru-{}-{}.pdf",
        target.job_id, target.claim.attempt
    ));
    tokio::fs::write(&temp, &bytes).await?;
    let pages =
        crate::pdf::extract_pages(&temp).map_err(|e| app::AppError::Validation(e.to_string()));
    let _ = tokio::fs::remove_file(&temp).await;
    let pages = pages?;
    let page_count = pages.len() as i64;

    let mut chunks_done = start_chunks;
    for (index, text) in pages.iter().enumerate() {
        let page = (index + 1) as i32;
        if page <= start_page {
            continue;
        }
        if app
            .job_cancel_requested(target.project_id, target.claim)
            .await?
        {
            let chunk_count = app::parse::chunk_count(app, &target).await?;
            return app
                .finish_parse_cancelled(&target, (page - 1) as i64, chunk_count)
                .await;
        }
        let nodes = page_nodes(&target, page, text);
        let plans = engine_rag::chunk_page(target.revision_id.0, page, text, chunks_done as i32);
        let mut chunks = Vec::with_capacity(plans.len());
        let mut evidence = Vec::with_capacity(plans.len());
        for plan in &plans {
            if !text.contains(&plan.text) {
                return Err(app::AppError::Validation(
                    "evidence quote is not a substring of page text".into(),
                ));
            }
            let embedding = engine_rag::embed(&plan.text);
            let locator = json!({
                "kind": "pdf",
                "page": plan.page,
                "page_end": plan.page_end,
                "char_range": plan.char_range,
                "bbox": null,
            });
            let chunk_id = plan.id;
            chunks.push(app::ChunkDraft {
                id: chunk_id,
                project_id: target.project_id.0,
                document_id: target.document_id.0,
                revision_id: target.revision_id.0,
                chunk_type: "TEXT".into(),
                ordinal: plan.ordinal,
                text: plan.text.clone(),
                tokenized: plan.tokenized.clone(),
                token_count: plan.token_count,
                char_count: plan.text.chars().count() as i32,
                content_hash: engine_rag::sha256(engine_rag::normalize_nfc(&plan.text).as_bytes()),
                locator: locator.clone(),
                node_path: vec!["DOCUMENT".into(), format!("SECTION:{page}")],
                metadata: json!({"page": page, "parser": "in-process-pdf", "tokenizer": "lindera-ipadic", "tokenizer_version": engine_rag::TOKENIZER_VERSION}),
                embedding,
            });
            evidence.push(app::EvidenceDraft {
                id: Uuid::new_v5(&ID_NAMESPACE, format!("evidence:{chunk_id}").as_bytes()),
                project_id: target.project_id.0,
                source_type: "PDF_PAGE_TEXT".into(),
                document_id: Some(target.document_id.0),
                revision_id: Some(target.revision_id.0),
                chunk_id: Some(chunk_id),
                locator,
                quote: engine_rag::normalize_nfc(&plan.text),
                quote_hash: engine_rag::quote_hash(&plan.text),
                resolution: "RESOLVED".into(),
                confidence: 1.0,
            });
        }
        chunks_done += plans.len() as i64;
        app.save_parse_page(
            &target,
            &app::ParsePage {
                page,
                nodes: &nodes,
                chunks: &chunks,
                evidence: &evidence,
                files_total: page_count,
                chunks_done,
            },
        )
        .await?;
        tracing::info!(job_id = %target.job_id, page, page_count, chunks_done, "page indexed");
        if let Ok(ms) = std::env::var("WORKER_PAGE_DELAY_MS") {
            if let Ok(ms) = ms.parse::<u64>() {
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
        }
    }

    let chunk_count = app::parse::chunk_count(app, &target).await?;
    app.finish_parse_success(&target, page_count, chunk_count)
        .await?;
    Ok(())
}

#[derive(Debug, Deserialize)]
struct ManifestEntry {
    path: String,
    doc_type: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    business_domain: Option<String>,
    #[serde(default)]
    acl_groups: Vec<String>,
    #[serde(default)]
    source_revision: Option<String>,
}

pub(super) async fn process_bulk(app: &App, job: &app::JobRow) -> Result<(), app::AppError> {
    let project = ProjectId(job.project_id);
    let manifest_key = job
        .input
        .get("manifest_key")
        .and_then(Value::as_str)
        .ok_or_else(|| app::AppError::Validation("manifest_key がありません".into()))?;
    let mode: BulkImportMode = serde_json::from_value(
        job.input
            .get("mode")
            .cloned()
            .unwrap_or_else(|| json!("FULL")),
    )
    .map_err(|_| app::AppError::Validation("mode が不正です".into()))?;
    let on_duplicate: BulkDuplicate = serde_json::from_value(
        job.input
            .get("on_duplicate")
            .cloned()
            .unwrap_or_else(|| json!("SKIP")),
    )
    .map_err(|_| app::AppError::Validation("on_duplicate が不正です".into()))?;

    let bytes = app.read_object(manifest_key).await?;
    let text = String::from_utf8(bytes)
        .map_err(|_| app::AppError::Validation("manifest は UTF-8 で保存してください".into()))?;
    let lines: Vec<(usize, &str)> = text
        .lines()
        .enumerate()
        .map(|(index, line)| (index + 1, line))
        .filter(|(_, line)| !line.trim().is_empty())
        .collect();
    let total = lines.len() as i64;

    let checkpoint = app.load_checkpoint(project, job.claim()).await?;
    let (start_line, mut done, mut skipped, mut failed) = checkpoint
        .as_ref()
        .map(|(_, cursor)| {
            (
                cursor.get("line").and_then(Value::as_i64).unwrap_or(0),
                cursor
                    .get("files_done")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                cursor
                    .get("skipped_duplicate")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                cursor
                    .get("files_failed")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            )
        })
        .unwrap_or((0, 0, 0, 0));
    let data_dir = app
        .data_dir()
        .canonicalize()
        .unwrap_or_else(|_| app.data_dir().to_path_buf());
    let manifest_dir = manifest_key
        .rsplit_once('/')
        .map(|(dir, _)| dir)
        .unwrap_or("");
    let mut errors: Vec<JobErrorItem> = Vec::new();

    app.mark_job_progress(project, job.claim(), "BULK", done, total, 0)
        .await?;

    for (line_number, line) in lines {
        if (line_number as i64) <= start_line {
            continue;
        }
        if app.job_cancel_requested(project, job.claim()).await? {
            let progress = json!({
                "phase": "CANCELLED",
                "files_done": done,
                "files_total": total,
                "cells_done": 0,
                "cells_total": 0,
                "chunks_done": 0,
                "done": done,
                "total": total,
                "skipped_duplicate": skipped,
                "files_failed": failed,
            });
            return app
                .finish_job(project, job.claim(), JobStatus::Cancelled, errors, progress)
                .await;
        }
        match serde_json::from_str::<ManifestEntry>(line) {
            Ok(entry) => {
                match import_manifest_entry(
                    app,
                    project,
                    job.id,
                    &data_dir,
                    manifest_dir,
                    &entry,
                    mode,
                    on_duplicate,
                    line_number,
                )
                .await
                {
                    Ok(app::document::BulkEntryOutcome::SkippedDuplicate) => skipped += 1,
                    Ok(_) => {}
                    Err(error) => {
                        failed += 1;
                        errors.push(JobErrorItem {
                            path: Some(entry.path.clone()),
                            code: error.code().as_str().to_string(),
                            message: error.to_string(),
                        });
                    }
                }
            }
            Err(error) => {
                failed += 1;
                errors.push(JobErrorItem {
                    path: None,
                    code: "VALIDATION_SCHEMA".into(),
                    message: format!("line {line_number}: {error}"),
                });
            }
        }
        done += 1;
        app.save_checkpoint(
            project,
            job.claim(),
            line_number as i32,
            &json!({
                "line": line_number,
                "files_done": done,
                "skipped_duplicate": skipped,
                "files_failed": failed,
            }),
        )
        .await?;
        if line_number % 20 == 0 {
            app.mark_job_progress(project, job.claim(), "BULK", done, total, 0)
                .await?;
        }
        if let Ok(ms) = std::env::var("BULK_LINE_DELAY_MS") {
            if let Ok(ms) = ms.parse::<u64>() {
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
        }
    }

    let status = if failed > 0 {
        JobStatus::SucceededWithErrors
    } else {
        JobStatus::Succeeded
    };
    let progress = json!({
        "phase": "DONE",
        "files_done": done,
        "files_total": total,
        "cells_done": 0,
        "cells_total": 0,
        "chunks_done": 0,
        "done": done,
        "total": total,
        "skipped_duplicate": skipped,
        "files_failed": failed,
    });
    app.finish_job(project, job.claim(), status, errors, progress)
        .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn import_manifest_entry(
    app: &App,
    project: ProjectId,
    parent_job: Uuid,
    data_dir: &std::path::Path,
    manifest_dir: &str,
    entry: &ManifestEntry,
    mode: BulkImportMode,
    on_duplicate: BulkDuplicate,
    line: usize,
) -> Result<app::document::BulkEntryOutcome, app::AppError> {
    let candidate = data_dir.join(manifest_dir).join(&entry.path);
    let canonical = candidate.canonicalize().map_err(|_| {
        app::AppError::Validation(format!("ファイルが見つかりません: {}", entry.path))
    })?;
    if !canonical.starts_with(data_dir) {
        return Err(app::AppError::Validation(
            "manifest の path がデータディレクトリ外です".into(),
        ));
    }
    let bytes = tokio::fs::read(&canonical).await?;
    let filename = canonical
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&entry.path)
        .to_string();
    let title = entry
        .title
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            filename
                .rsplit_once('.')
                .map(|(stem, _)| stem.to_string())
                .unwrap_or_else(|| filename.clone())
        });
    let doc_type = DocType::parse(&entry.doc_type).ok_or_else(|| {
        app::AppError::Validation(format!("doc_type が不正です: {}", entry.doc_type))
    })?;
    app.bulk_import_entry(
        project,
        app::document::BulkEntry {
            doc_type,
            title,
            business_domain: entry.business_domain.clone(),
            acl_groups: entry.acl_groups.clone(),
            source_revision: entry.source_revision.clone(),
            filename,
            bytes,
        },
        mode,
        on_duplicate,
        parent_job,
        line,
    )
    .await
}

fn is_xlsx(target: &ParseTarget) -> bool {
    let mime = target.mime_type.to_ascii_lowercase();
    let key = target.object_key.to_ascii_lowercase();
    mime.contains("spreadsheetml")
        || mime.contains("ms-excel.sheet")
        || key.ends_with(".xlsx")
        || key.ends_with(".xlsm")
}

fn is_docx(target: &ParseTarget) -> bool {
    let mime = target.mime_type.to_ascii_lowercase();
    let key = target.object_key.to_ascii_lowercase();
    mime.contains("wordprocessingml") || key.ends_with(".docx")
}

fn is_pptx(target: &ParseTarget) -> bool {
    let mime = target.mime_type.to_ascii_lowercase();
    let key = target.object_key.to_ascii_lowercase();
    mime.contains("presentationml") || key.ends_with(".pptx")
}

struct OfficePageView<'a> {
    index: i32,
    label: &'a str,
    nodes: &'a [app::NodeDraft],
    chunks: &'a [app::ChunkDraft],
    evidence: &'a [app::EvidenceDraft],
}

async fn process_docx(
    app: &App,
    target: &ParseTarget,
    bytes: &[u8],
    start_page: i32,
    start_chunks: i64,
) -> Result<(), app::AppError> {
    let ingest = match crate::docx::read(
        target.project_id.0,
        target.document_id.0,
        target.revision_id.0,
        &target.object_key,
        bytes,
    ) {
        Ok(ingest) => ingest,
        Err(error) => {
            app.finish_parse_failure(target, error.code(), &error.message())
                .await?;
            return Ok(());
        }
    };
    let pages: Vec<OfficePageView<'_>> = ingest
        .pages
        .iter()
        .map(|page| OfficePageView {
            index: page.index,
            label: &page.label,
            nodes: &page.nodes,
            chunks: &page.chunks,
            evidence: &page.evidence,
        })
        .collect();
    save_office_pages(app, target, &pages, start_page, start_chunks).await
}

async fn process_pptx(
    app: &App,
    target: &ParseTarget,
    bytes: &[u8],
    start_page: i32,
    start_chunks: i64,
) -> Result<(), app::AppError> {
    let ingest = match crate::pptx::read(
        target.project_id.0,
        target.document_id.0,
        target.revision_id.0,
        &target.object_key,
        bytes,
    ) {
        Ok(ingest) => ingest,
        Err(error) => {
            app.finish_parse_failure(target, error.code(), &error.message())
                .await?;
            return Ok(());
        }
    };
    let pages: Vec<OfficePageView<'_>> = ingest
        .pages
        .iter()
        .map(|page| OfficePageView {
            index: page.index,
            label: &page.label,
            nodes: &page.nodes,
            chunks: &page.chunks,
            evidence: &page.evidence,
        })
        .collect();
    save_office_pages(app, target, &pages, start_page, start_chunks).await
}

async fn save_office_pages(
    app: &App,
    target: &ParseTarget,
    pages: &[OfficePageView<'_>],
    start_page: i32,
    start_chunks: i64,
) -> Result<(), app::AppError> {
    let total = pages.len() as i64;
    let mut chunks_done = start_chunks;
    for page in pages {
        if page.index <= start_page {
            continue;
        }
        if app
            .job_cancel_requested(target.project_id, target.claim)
            .await?
        {
            let chunk_count = app::parse::chunk_count(app, target).await?;
            return app
                .finish_parse_cancelled(target, (page.index - 1) as i64, chunk_count)
                .await;
        }
        chunks_done += page.chunks.len() as i64;
        app.save_parse_page(
            target,
            &app::ParsePage {
                page: page.index,
                nodes: page.nodes,
                chunks: page.chunks,
                evidence: page.evidence,
                files_total: total,
                chunks_done,
            },
        )
        .await?;
        tracing::info!(
            job_id = %target.job_id.0,
            section = page.label,
            page_index = page.index,
            page_count = total,
            chunks_done,
            "document section indexed"
        );
    }
    let chunk_count = app::parse::chunk_count(app, target).await?;
    app.finish_parse_success(target, total, chunk_count).await?;
    Ok(())
}

async fn process_xlsx(
    app: &App,
    target: &ParseTarget,
    bytes: &[u8],
    start_page: i32,
    start_chunks: i64,
) -> Result<(), app::AppError> {
    let include_hidden = std::env::var("XLSX_INCLUDE_HIDDEN")
        .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let ingest = match crate::xlsx::read_xlsx(
        target.project_id.0,
        target.document_id.0,
        target.revision_id.0,
        &target.object_key,
        u64::try_from(target.file_size).unwrap_or(u64::MAX),
        bytes,
        include_hidden,
    ) {
        Ok(ingest) => ingest,
        Err(error) => {
            app.finish_parse_failure(target, error.code(), &error.message())
                .await?;
            return Ok(());
        }
    };
    for warning in &ingest.warnings {
        tracing::warn!(job_id = %target.job_id.0, warning, "xlsx parse warning");
    }

    let total = ingest.pages.len() as i64;
    let mut chunks_done = start_chunks;
    for page in &ingest.pages {
        if page.index <= start_page {
            continue;
        }
        if app
            .job_cancel_requested(target.project_id, target.claim)
            .await?
        {
            let chunk_count = app::parse::chunk_count(app, target).await?;
            return app
                .finish_parse_cancelled(target, (page.index - 1) as i64, chunk_count)
                .await;
        }
        chunks_done += page.chunks.len() as i64;
        app.save_parse_page(
            target,
            &app::ParsePage {
                page: page.index,
                nodes: &page.nodes,
                chunks: &page.chunks,
                evidence: &page.evidence,
                files_total: total,
                chunks_done,
            },
        )
        .await?;
        tracing::info!(
            job_id = %target.job_id.0,
            sheet = %page.sheet,
            sheet_index = page.index,
            sheet_count = total,
            chunks_done,
            "sheet indexed"
        );
    }

    let chunk_count = app::parse::chunk_count(app, target).await?;
    app.finish_parse_success(target, total, chunk_count).await?;
    Ok(())
}

fn page_nodes(target: &ParseTarget, page: i32, text: &str) -> Vec<app::NodeDraft> {
    let document_node = Uuid::new_v5(
        &ID_NAMESPACE,
        format!("document:{}", target.revision_id).as_bytes(),
    );
    let section_node = Uuid::new_v5(
        &ID_NAMESPACE,
        format!("section:{}:{page}", target.revision_id).as_bytes(),
    );
    let mut nodes = Vec::new();
    if page == 1 {
        nodes.push(app::NodeDraft {
            id: document_node,
            revision_id: target.revision_id.0,
            parent_id: None,
            node_type: "DOCUMENT".into(),
            locator: json!({"kind": "pdf"}),
            ordinal: 0,
            text: None,
            meta: json!({"filename": target.object_key}),
        });
    }
    nodes.push(app::NodeDraft {
        id: section_node,
        revision_id: target.revision_id.0,
        parent_id: Some(document_node),
        node_type: "SECTION".into(),
        locator: json!({"kind": "pdf", "page": page}),
        ordinal: page,
        text: Some(text.to_string()),
        meta: json!({"page": page}),
    });

    let mut paragraph_ordinal = 0;
    let mut offset = 0usize;
    for paragraph in text.split("\n\n") {
        let trimmed = paragraph.trim();
        if !trimmed.is_empty() {
            let start = text[offset..]
                .find(trimmed)
                .map(|v| v + offset)
                .unwrap_or(offset);
            nodes.push(app::NodeDraft {
                id: Uuid::new_v5(
                    &ID_NAMESPACE,
                    format!(
                        "paragraph:{}:{page}:{paragraph_ordinal}",
                        target.revision_id
                    )
                    .as_bytes(),
                ),
                revision_id: target.revision_id.0,
                parent_id: Some(section_node),
                node_type: "PARAGRAPH".into(),
                locator: json!({
                    "kind": "pdf",
                    "page": page,
                    "char_range": [start, start + trimmed.len()],
                }),
                ordinal: paragraph_ordinal,
                text: Some(engine_rag::normalize_nfc(trimmed)),
                meta: json!({"page": page}),
            });
            paragraph_ordinal += 1;
        }
        offset += paragraph.len() + 2;
    }
    nodes
}
