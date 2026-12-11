//! ワークフロー登録・実行と履歴。
use super::*;

impl App {
    pub async fn create_workflow(
        &self,
        auth: &Authenticated,
        project: ProjectId,
        request: CreateWorkflowRequest,
        trace: Option<String>,
    ) -> Result<WorkflowView, AppError> {
        self.require_agent_write(auth, project).await?;
        validate_workflow(&request.definition)?;
        // 書き込み・破壊的操作は「承認ノードを前に置いた場合だけ」許可する。
        // 承認は同意ボタンではなく、何を・どの引数で実行するかを人が見て決める工程
        // （04 §4.7）。承認なしの自動実行は作らない。
        let tools = mcp_tools();
        let preceded = approval_preceded(&request.definition);
        for node in &request.definition.nodes {
            if node.kind != "capability" {
                continue;
            }
            let name = node.capability.as_deref().unwrap_or("");
            if Capability::parse(name).is_none() {
                return Err(AppError::Validation(format!("未知の capability: {name}")));
            }
            let read_only = tools
                .iter()
                .find(|tool| tool.capability == name)
                .map(|tool| tool.side_effects == "read")
                .unwrap_or(false);
            if !read_only && !preceded.contains(&node.id) {
                return Err(AppError::Validation(format!(
                    "{name} は read ではありません。承認ノードを前に置いてください"
                )));
            }
        }
        let mut tx = self.store().begin_scoped(project).await?;
        let existing = self
            .store()
            .list_workflow_defs(&mut tx, project.0)
            .await?
            .into_iter()
            .filter(|row| row.code == request.code)
            .map(|row| row.version)
            .max()
            .unwrap_or(0);
        let version = existing + 1;
        let id = stable_uuid(project, &["workflow", &request.code, &version.to_string()]);
        self.store()
            .insert_workflow_def(
                &mut tx,
                project.0,
                id,
                &request.code,
                version,
                &serde_json::to_value(&request.definition).unwrap_or(json!({})),
            )
            .await?;
        self.store()
            .append_audit(
                &mut tx,
                &store::AuditDraft {
                    project_id: Some(project.0),
                    actor_type: "USER".into(),
                    actor_id: auth.user_id.to_string(),
                    action: "ai.workflow.create".into(),
                    target_type: Some("ai.workflow_def".into()),
                    target_id: Some(id.to_string()),
                    input_digest: None,
                    result: "OK".into(),
                    detail: json!({"code": request.code, "version": version}),
                    trace_id: trace,
                },
            )
            .await?;
        store::commit(tx).await?;
        Ok(WorkflowView {
            id,
            code: request.code,
            version,
            status: "PUBLISHED".to_owned(),
            node_count: request.definition.nodes.len(),
            created_at: chrono::Utc::now(),
        })
    }

    pub async fn list_workflows(
        &self,
        auth: &Authenticated,
        project: ProjectId,
    ) -> Result<WorkflowListResponse, AppError> {
        self.require_agent_read(auth, project).await?;
        let mut tx = self.store().begin_scoped(project).await?;
        let rows = self.store().list_workflow_defs(&mut tx, project.0).await?;
        store::commit(tx).await?;
        Ok(WorkflowListResponse {
            items: rows
                .iter()
                .map(|row| WorkflowView {
                    id: row.id,
                    code: row.code.clone(),
                    version: row.version,
                    status: row.status.clone(),
                    node_count: row
                        .definition
                        .get("nodes")
                        .and_then(Value::as_array)
                        .map(|nodes| nodes.len())
                        .unwrap_or(0),
                    created_at: row.created_at,
                })
                .collect(),
        })
    }

    pub async fn workflow_detail(
        &self,
        auth: &Authenticated,
        project: ProjectId,
        workflow_id: Uuid,
    ) -> Result<WorkflowDetailResponse, AppError> {
        self.require_agent_read(auth, project).await?;
        let mut tx = self.store().begin_scoped(project).await?;
        let row = self
            .store()
            .workflow_def(&mut tx, project.0, workflow_id)
            .await?
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        store::commit(tx).await?;
        let definition: WorkflowDefinition = serde_json::from_value(row.definition.clone())
            .map_err(|error| AppError::Validation(error.to_string()))?;
        Ok(WorkflowDetailResponse {
            id: row.id,
            code: row.code,
            version: row.version,
            status: row.status,
            definition,
            created_at: row.created_at,
        })
    }

    pub async fn create_workflow_run(
        &self,
        auth: &Authenticated,
        project: ProjectId,
        workflow_id: Uuid,
        request: CreateWorkflowRunRequest,
        trace: Option<String>,
    ) -> Result<contracts::WorkflowRunAcceptedResponse, AppError> {
        self.require_agent_write(auth, project).await?;
        let mut tx = self.store().begin_scoped(project).await?;
        let def = self
            .store()
            .workflow_def(&mut tx, project.0, workflow_id)
            .await?
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        let run_id = stable_uuid(
            project,
            &[
                "workflow-run",
                &def.code,
                &chrono::Utc::now().timestamp_millis().to_string(),
            ],
        );
        self.store()
            .insert_workflow_run(
                &mut tx,
                &store::NewWorkflowRun {
                    id: run_id,
                    project_id: project.0,
                    workflow_def_id: workflow_id,
                    input: request.input,
                    requested_by: Some(auth.user_id.to_string()),
                },
            )
            .await?;
        let enqueued = self
            .store()
            .enqueue_job(
                &mut tx,
                &store::NewJob {
                    project_id: project.0,
                    kind: "WORKFLOW_RUN".into(),
                    idempotency_key: format!("workflow-run:{run_id}"),
                    input: json!({"run_id": run_id}),
                },
            )
            .await?;
        self.store()
            .append_audit(
                &mut tx,
                &store::AuditDraft {
                    project_id: Some(project.0),
                    actor_type: "USER".into(),
                    actor_id: auth.user_id.to_string(),
                    action: "ai.workflow_run.create".into(),
                    target_type: Some("ai.workflow_run".into()),
                    target_id: Some(run_id.to_string()),
                    input_digest: None,
                    result: "QUEUED".into(),
                    detail: json!({"workflow": def.code, "job_id": enqueued.job.id}),
                    trace_id: trace,
                },
            )
            .await?;
        store::commit(tx).await?;
        Ok(contracts::WorkflowRunAcceptedResponse {
            run_id,
            job_id: enqueued.job.id,
            status: enqueued.job.status,
        })
    }

    pub async fn workflow_run_view(
        &self,
        auth: &Authenticated,
        project: ProjectId,
        run_id: Uuid,
    ) -> Result<WorkflowRunView, AppError> {
        self.require_agent_read(auth, project).await?;
        let mut tx = self.store().begin_scoped(project).await?;
        let view = self.workflow_view_in(&mut tx, project, run_id).await?;
        store::commit(tx).await?;
        view.ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))
    }

    async fn workflow_view_in(
        &self,
        tx: &mut store::Tx<'_>,
        project: ProjectId,
        run_id: Uuid,
    ) -> Result<Option<WorkflowRunView>, AppError> {
        let Some(run) = self.store().workflow_run(tx, project.0, run_id).await? else {
            return Ok(None);
        };
        let code = self
            .store()
            .workflow_def(tx, project.0, run.workflow_def_id)
            .await?
            .map(|def| def.code)
            .unwrap_or_default();
        let nodes = self.store().list_node_runs(tx, project.0, run_id).await?;
        Ok(Some(WorkflowRunView {
            id: run.id,
            code,
            status: run.status,
            current_node: run.current_node,
            input: run.input,
            output: run.output,
            nodes: nodes
                .iter()
                .map(|node| NodeRunView {
                    node_id: node.node_id.clone(),
                    attempt: node.attempt,
                    status: node.status.clone(),
                    output: node.output.clone(),
                    error: node.error.clone(),
                })
                .collect(),
            created_at: run.created_at,
            finished_at: run.finished_at,
        }))
    }

    pub async fn list_workflow_runs(
        &self,
        auth: &Authenticated,
        project: ProjectId,
    ) -> Result<contracts::WorkflowRunListResponse, AppError> {
        self.require_agent_read(auth, project).await?;
        let mut tx = self.store().begin_scoped(project).await?;
        let runs = self
            .store()
            .list_workflow_runs(&mut tx, project.0, 20)
            .await?;
        let mut items = Vec::new();
        for run in runs {
            if let Some(view) = self.workflow_view_in(&mut tx, project, run.id).await? {
                items.push(view);
            }
        }
        store::commit(tx).await?;
        Ok(contracts::WorkflowRunListResponse { items })
    }

    /// worker から呼ぶ。承認ノードで `WAITING_APPROVAL` にして停止する。
    /// 再開時は同じ関数を再実行し、承認済みなら次へ進む（冪等）。
    pub async fn run_workflow_from_job(
        &self,
        project: ProjectId,
        job_id: Uuid,
        input: &Value,
    ) -> Result<WorkflowRunView, AppError> {
        let run_id = input
            .get("run_id")
            .and_then(Value::as_str)
            .and_then(|v| Uuid::parse_str(v).ok())
            .ok_or_else(|| AppError::Validation("run_id がありません".into()))?;
        let mut tx = self.store().begin_scoped(project).await?;
        let run = self
            .store()
            .workflow_run(&mut tx, project.0, run_id)
            .await?
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        let def = self
            .store()
            .workflow_def(&mut tx, project.0, run.workflow_def_id)
            .await?
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        let definition: WorkflowDefinition = serde_json::from_value(def.definition.clone())
            .map_err(|error| AppError::Validation(error.to_string()))?;
        let approvals = self.store().list_approvals(&mut tx, project.0, 50).await?;

        // capability ノードの実行主体は**起動した人間**。workflow は代行であり、
        // 誰の権限で動くかを曖昧にしない（旧 run は requested_by が NULL なので
        // 身元が要る能力は CAPABILITY_UNSUPPORTED で止まる）。
        let requester_auth = run
            .requested_by
            .as_deref()
            .and_then(|value| value.parse::<UserId>().ok())
            .map(Authenticated::for_job);

        let mut node = definition
            .nodes
            .iter()
            .find(|node| node.kind == "start")
            .cloned()
            .ok_or_else(|| AppError::Validation("start ノードがありません".into()))?;
        let mut status = "SUCCEEDED".to_owned();
        let mut cursor = 0usize;
        loop {
            cursor += 1;
            if cursor > definition.nodes.len() * 2 {
                status = "FAILED".to_owned();
                break;
            }
            self.store()
                .update_workflow_run(&mut tx, project.0, run_id, "RUNNING", Some(&node.id), None)
                .await?;
            match node.kind.as_str() {
                "start" => {
                    self.store()
                        .insert_node_run(&mut tx, project.0, run_id, &node.id, "PASSED", None, None)
                        .await?;
                }
                "capability" => {
                    let capability_name = node.capability.clone().unwrap_or_default();
                    let capability = Capability::parse(&capability_name)
                        .ok_or_else(|| AppError::Validation("未知の capability".into()))?;
                    let result = self
                        .execute_capability(
                            requester_auth.as_ref(),
                            project,
                            capability,
                            &run.input,
                        )
                        .await;
                    match result {
                        Ok(output) => {
                            self.store()
                                .insert_node_run(
                                    &mut tx,
                                    project.0,
                                    run_id,
                                    &node.id,
                                    "PASSED",
                                    Some(&output),
                                    None,
                                )
                                .await?;
                        }
                        Err(error) => {
                            self.store()
                                .insert_node_run(
                                    &mut tx,
                                    project.0,
                                    run_id,
                                    &node.id,
                                    "FAILED",
                                    None,
                                    Some(&json!({"detail": error.to_string()})),
                                )
                                .await?;
                            status = "FAILED".to_owned();
                            break;
                        }
                    }
                }
                "approval" => {
                    let action = node.action.clone().unwrap_or_else(|| node.id.clone());
                    let existing = approvals
                        .iter()
                        .filter(|row| row.workflow_run_id == Some(run_id) && row.action == action)
                        .max_by_key(|row| row.created_at);
                    match existing.map(|row| row.status.as_str()) {
                        Some("APPROVED") => {
                            self.store()
                                .insert_node_run(
                                    &mut tx, project.0, run_id, &node.id, "PASSED", None, None,
                                )
                                .await?;
                        }
                        Some("REJECTED") => {
                            self.store()
                                .insert_node_run(
                                    &mut tx,
                                    project.0,
                                    run_id,
                                    &node.id,
                                    "FAILED",
                                    None,
                                    Some(&json!({"code": "APPROVAL_REJECTED"})),
                                )
                                .await?;
                            status = "FAILED".to_owned();
                            break;
                        }
                        _ => {
                            let approval_id =
                                stable_uuid(project, &["approval", &run_id.to_string(), &action]);
                            let allowed = self
                                .store()
                                .approval(&mut tx, project.0, approval_id)
                                .await?;
                            if allowed.is_none() {
                                self.store()
                                    .insert_approval(
                                        &mut tx,
                                        project.0,
                                        approval_id,
                                        None,
                                        Some(run_id),
                                        &action,
                                        &json!({"workflow": def.code, "node": node.id}),
                                        &format!("workflow:{run_id}"),
                                    )
                                    .await?;
                            }
                            self.store()
                                .insert_node_run(
                                    &mut tx, project.0, run_id, &node.id, "PENDING", None, None,
                                )
                                .await?;
                            self.store()
                                .update_workflow_run(
                                    &mut tx,
                                    project.0,
                                    run_id,
                                    "WAITING_APPROVAL",
                                    Some(&node.id),
                                    None,
                                )
                                .await?;
                            let view = self
                                .workflow_view_in(&mut tx, project, run_id)
                                .await?
                                .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
                            store::commit(tx).await?;
                            return Ok(view);
                        }
                    }
                }
                "end" => {
                    self.store()
                        .insert_node_run(&mut tx, project.0, run_id, &node.id, "PASSED", None, None)
                        .await?;
                    break;
                }
                other => {
                    self.store()
                        .insert_node_run(
                            &mut tx,
                            project.0,
                            run_id,
                            &node.id,
                            "FAILED",
                            None,
                            Some(&json!({"code": "UNKNOWN_NODE_KIND", "kind": other})),
                        )
                        .await?;
                    status = "FAILED".to_owned();
                    break;
                }
            }
            let Some(next) = definition
                .edges
                .iter()
                .find(|edge| edge.from == node.id)
                .and_then(|edge| definition.nodes.iter().find(|n| n.id == edge.to))
            else {
                break;
            };
            node = next.clone();
        }

        self.store()
            .update_workflow_run(
                &mut tx,
                project.0,
                run_id,
                &status,
                Some(&node.id),
                Some(&json!({"status": status})),
            )
            .await?;
        self.store()
            .append_audit(
                &mut tx,
                &store::AuditDraft {
                    project_id: Some(project.0),
                    actor_type: "SYSTEM".into(),
                    actor_id: job_id.to_string(),
                    action: "ai.workflow_run.finish".into(),
                    target_type: Some("ai.workflow_run".into()),
                    target_id: Some(run_id.to_string()),
                    input_digest: None,
                    result: status.clone(),
                    detail: json!({"workflow": def.code}),
                    trace_id: None,
                },
            )
            .await?;
        let view = self
            .workflow_view_in(&mut tx, project, run_id)
            .await?
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        store::commit(tx).await?;
        Ok(view)
    }

    // ── 承認 ───────────────────────────────────────────────
}
