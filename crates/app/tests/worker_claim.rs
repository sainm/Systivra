//! Run against an empty disposable database with the repository migrations and roles.
//! Set FUMISHIRU_JOB_TEST_DATABASE_URL (scheduler) and FUMISHIRU_JOB_TEST_APP_DATABASE_URL (API).
//! Run with cargo test -p app --test worker_claim -- --ignored.

use app::{App, AppError, ParsePage, ParseTarget};
use contracts::JobStatus;
use domain::ProjectId;
use serde_json::json;
use store::{CancelOutcome, NewDocument, NewJob, NewRevision, Store, StoreError};
use uuid::Uuid;

fn assert_lost<T: std::fmt::Debug>(result: Result<T, AppError>) {
    assert!(
        matches!(
            result,
            Err(AppError::Store(StoreError::JobClaimLost { .. }))
        ),
        "{result:?}"
    );
}

#[tokio::test]
#[ignore = "requires FUMISHIRU_JOB_TEST_DATABASE_URL and an empty migrated PostgreSQL database"]
async fn stale_parse_claim_cannot_write_and_cancel_is_atomic() {
    let url = std::env::var("FUMISHIRU_JOB_TEST_DATABASE_URL").expect("disposable database URL");
    let app = App::new(Store::connect(&url).await.unwrap());
    let api_url = std::env::var("FUMISHIRU_JOB_TEST_APP_DATABASE_URL")
        .expect("API role for the same disposable database");
    let api_store = Store::connect(&api_url).await.unwrap();
    let project = ProjectId(Uuid::new_v4());
    let document = Uuid::new_v4();
    let revision = Uuid::new_v4();
    let mut tx = app.store().begin_scoped(project).await.unwrap();
    app.store()
        .insert_document(
            &mut tx,
            &NewDocument {
                id: document,
                project_id: project.0,
                doc_type: "BASIC_DESIGN".into(),
                title: "claim-fence fixture".into(),
                business_domain: None,
                acl_groups: vec![],
            },
        )
        .await
        .unwrap();
    app.store()
        .insert_revision(
            &mut tx,
            &NewRevision {
                id: revision,
                document_id: document,
                source_revision: Some("1".into()),
                content_hash: vec![0; 32],
                object_key: "claim-fence.pdf".into(),
                file_size: 1,
                mime_type: "application/pdf".into(),
                acquired_at: chrono::Utc::now(),
            },
        )
        .await
        .unwrap();
    let parse_run = app
        .store()
        .insert_parse_run(&mut tx, revision, "fixture", "1")
        .await
        .unwrap();
    let job = app.store().enqueue_job(&mut tx, &NewJob {
        project_id: project.0, kind: "DOCUMENT_PARSE".into(), idempotency_key: document.to_string(),
        input: json!({"project_id": project.0, "document_id": document, "revision_id": revision,
                      "parse_run_id": parse_run, "object_key": "claim-fence.pdf"}),
    }).await.unwrap().job;
    store::commit(tx).await.unwrap();
    let first = app.claim_next_job().await.unwrap().unwrap();
    assert_eq!(first.id, job.id);
    let first_target = ParseTarget::from_job(&first).unwrap();
    app.begin_parse(&first_target, false).await.unwrap();
    assert_eq!(app.requeue_stalled_jobs(-1).await.unwrap(), (1, 0));
    let second = app.claim_next_job().await.unwrap().unwrap();
    assert_eq!(second.id, first.id);
    assert_eq!(second.attempt, first.attempt + 1);

    assert_lost(app.heartbeat_job(project, first.claim()).await);
    assert_lost(
        app.heartbeat_job(ProjectId(Uuid::new_v4()), second.claim())
            .await,
    );
    assert_lost(
        app.mark_job_progress(project, first.claim(), "stale", 1, 1, 1)
            .await,
    );
    assert_lost(
        app.save_checkpoint(project, first.claim(), 9, &json!({"stale":true}))
            .await,
    );
    assert_lost(
        app.finish_job(
            project,
            first.claim(),
            JobStatus::Succeeded,
            vec![],
            json!({}),
        )
        .await,
    );
    assert_lost(app.begin_parse(&first_target, false).await);
    assert_lost(app.finish_parse_success(&first_target, 9, 9).await);

    let target = ParseTarget::from_job(&second).unwrap();
    app.begin_parse(&target, false).await.unwrap();
    let page = ParsePage {
        page: 1,
        nodes: &[],
        chunks: &[],
        evidence: &[],
        files_total: 1,
        chunks_done: 0,
    };
    assert_lost(app.save_parse_page(&first_target, &page).await);
    app.save_parse_page(&target, &page).await.unwrap();
    assert_eq!(
        app.load_checkpoint(project, second.claim()).await.unwrap(),
        Some((1, json!({"page": 1, "chunks_done": 0})))
    );
    let mut tx = api_store.begin_scoped(project).await.unwrap();
    assert_eq!(
        api_store.request_job_cancel(&mut tx, job.id).await.unwrap(),
        Some(CancelOutcome::Flagged)
    );
    store::commit(tx).await.unwrap();
    // Model a cancellation arriving right before completion, not just between pages.
    app.finish_parse_success(&target, 9, 9).await.unwrap();

    let mut tx = api_store.begin_scoped(project).await.unwrap();
    let observed = api_store.find_job(&mut tx, job.id).await.unwrap().unwrap();
    assert_eq!(observed.status, "CANCELLED");
    assert_eq!(observed.progress["files_done"], 1);
    let revision_row = api_store
        .find_revision(&mut tx, revision)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(revision_row.parse_status, "CANCELLED");
    assert!(revision_row.parsed_at.is_none());
    let audit = api_store.list_audit(&mut tx, project.0, 20).await.unwrap();
    assert!(audit
        .iter()
        .any(|row| row.action == "document.parse.cancelled"));
    assert!(!audit
        .iter()
        .any(|row| row.action == "document.parse.completed"));
    let events = api_store
        .events_since(&mut tx, job.id, 0, 50)
        .await
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|row| row.data["status"] == "CANCELLED")
            .count(),
        1
    );
    assert!(!events.iter().any(|row| row.data["status"] == "SUCCEEDED"));
    store::commit(tx).await.unwrap();
    assert_lost(app.finish_parse_success(&target, 9, 9).await);
    // Recovery also has to complete the parse if the dead worker never comes back.
    for cancellation in [false, true] {
        let mut tx = app.store().begin_scoped(project).await.unwrap();
        let run = app
            .store()
            .insert_parse_run(&mut tx, revision, "fixture", "2")
            .await
            .unwrap();
        let mut input = job.input.clone();
        input["parse_run_id"] = json!(run);
        let next = app
            .store()
            .enqueue_job(
                &mut tx,
                &NewJob {
                    project_id: project.0,
                    kind: "DOCUMENT_PARSE".into(),
                    idempotency_key: run.to_string(),
                    input,
                },
            )
            .await
            .unwrap()
            .job;
        store::commit(tx).await.unwrap();
        let mut worker = app.claim_next_job().await.unwrap().unwrap();
        assert_eq!(worker.id, next.id);
        if !cancellation {
            while worker.attempt < worker.max_attempts {
                assert_eq!(app.requeue_stalled_jobs(-1).await.unwrap(), (1, 0));
                worker = app.claim_next_job().await.unwrap().unwrap();
            }
        }
        app.begin_parse(&ParseTarget::from_job(&worker).unwrap(), false)
            .await
            .unwrap();
        if cancellation {
            let mut tx = api_store.begin_scoped(project).await.unwrap();
            assert_eq!(
                api_store
                    .request_job_cancel(&mut tx, next.id)
                    .await
                    .unwrap(),
                Some(CancelOutcome::Flagged)
            );
            store::commit(tx).await.unwrap();
        }
        assert_eq!(
            app.requeue_stalled_jobs(-1).await.unwrap(),
            (0, u64::from(!cancellation))
        );
        let expected = if cancellation { "CANCELLED" } else { "FAILED" };
        let mut tx = app.store().begin_scoped(project).await.unwrap();
        assert_eq!(
            app.store()
                .find_job(&mut tx, next.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            expected
        );
        assert_eq!(
            app.store()
                .find_revision(&mut tx, revision)
                .await
                .unwrap()
                .unwrap()
                .parse_status,
            expected
        );
        assert!(app
            .store()
            .events_since(&mut tx, next.id, 0, 50)
            .await
            .unwrap()
            .iter()
            .any(|row| row.data["status"] == expected));
        store::commit(tx).await.unwrap();
    }
}
