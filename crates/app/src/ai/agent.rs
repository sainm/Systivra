//! Agent の登録・実行と実行履歴。
use super::*;

impl App {
    fn agent_view(row: &store::AgentRow) -> AgentView {
        AgentView {
            id: row.id,
            code: row.code.clone(),
            enabled: row.enabled,
            current_version: row.current_version,
            model_profile: row.model_profile.clone(),
            prompt_ref: row.prompt_ref.clone(),
            capabilities: row.capabilities.clone(),
            budgets: serde_json::from_value::<AgentBudgets>(row.budgets.clone())
                .unwrap_or_default(),
            output_schema: row.output_schema.clone(),
            approval_required: row.approval_required,
            created_at: row.created_at,
        }
    }

    // ── agent 登録 ─────────────────────────────────────────

    pub async fn register_agent(
        &self,
        auth: &Authenticated,
        project: ProjectId,
        request: RegisterAgentRequest,
        trace: Option<String>,
    ) -> Result<AgentView, AppError> {
        self.require_provider_manage(auth, project).await?;
        if request.code.trim().is_empty() || request.prompt_ref.trim().is_empty() {
            return Err(AppError::Validation("code / prompt_ref は必須です".into()));
        }
        if !matches!(
            request.model_profile.as_str(),
            "fast" | "reasoning" | "long_context"
        ) {
            return Err(AppError::Validation("model_profile が不正です".into()));
        }
        for capability in &request.capabilities {
            if Capability::parse(capability).is_none() {
                return Err(AppError::Validation(format!(
                    "未知の capability: {capability}"
                )));
            }
        }
        let version = {
            let mut tx = self.store().begin_scoped(project).await?;
            let existing = self
                .store()
                .agent_by_code(&mut tx, project.0, &request.code)
                .await?;
            let version = existing
                .as_ref()
                .map(|row| row.current_version + 1)
                .unwrap_or(1);
            let agent_id = existing
                .as_ref()
                .map(|row| row.id)
                .unwrap_or_else(|| stable_uuid(project, &["agent", &request.code]));
            let version_id = stable_uuid(
                project,
                &["agent-version", &request.code, &version.to_string()],
            );
            let budgets = serde_json::to_value(request.budgets).unwrap_or(json!({}));
            self.store()
                .upsert_agent(
                    &mut tx,
                    &store::NewAgent {
                        agent_id,
                        version_id,
                        project_id: project.0,
                        code: request.code.clone(),
                        version,
                        model_profile: request.model_profile.clone(),
                        prompt_ref: request.prompt_ref.clone(),
                        prompt_body: request.prompt_body.clone(),
                        capabilities: request.capabilities.clone(),
                        budgets,
                        output_schema: request.output_schema.clone(),
                        approval_required: request.approval_required,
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
                        action: "ai.agent.register".into(),
                        target_type: Some("ai.agent".into()),
                        target_id: Some(agent_id.to_string()),
                        input_digest: None,
                        result: "OK".into(),
                        detail: json!({"version": version, "capabilities": request.capabilities}),
                        trace_id: trace,
                    },
                )
                .await?;
            store::commit(tx).await?;
            version
        };
        let _ = version;
        let mut tx = self.store().begin_scoped(project).await?;
        let row = self
            .store()
            .agent_by_code(&mut tx, project.0, &request.code)
            .await?
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        store::commit(tx).await?;
        Ok(Self::agent_view(&row))
    }

    pub async fn list_agents(
        &self,
        auth: &Authenticated,
        project: ProjectId,
    ) -> Result<AgentListResponse, AppError> {
        self.require_agent_read(auth, project).await?;
        let mut tx = self.store().begin_scoped(project).await?;
        let rows = self.store().list_agents(&mut tx, project.0).await?;
        store::commit(tx).await?;
        Ok(AgentListResponse {
            items: rows.iter().map(Self::agent_view).collect(),
        })
    }

    // ── agent run ──────────────────────────────────────────

    pub async fn create_agent_run(
        &self,
        auth: &Authenticated,
        project: ProjectId,
        agent_code: &str,
        request: CreateAgentRunRequest,
        trace: Option<String>,
    ) -> Result<contracts::AgentRunAcceptedResponse, AppError> {
        self.require_agent_write(auth, project).await?;
        if request.question.trim().is_empty() {
            return Err(AppError::Validation("question は必須です".into()));
        }
        let mut tx = self.store().begin_scoped(project).await?;
        let requester_role = self
            .store()
            .role_in(&mut tx, auth.user_id, project)
            .await?
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        let agent = self
            .store()
            .agent_by_code(&mut tx, project.0, agent_code)
            .await?
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        let run_id = stable_uuid(
            project,
            &[
                "agent-run",
                &agent.code,
                &request.question,
                &agent.current_version.to_string(),
            ],
        );
        self.store()
            .insert_agent_run(
                &mut tx,
                &store::NewAgentRun {
                    id: run_id,
                    project_id: project.0,
                    agent_version_id: agent.version_id,
                    requested_by: auth.user_id.to_string(),
                    requested_role: requester_role.as_str().to_owned(),
                    input: json!({"question": request.question}),
                    trace_id: trace.clone(),
                },
            )
            .await?;
        let enqueued = self
            .store()
            .enqueue_job(
                &mut tx,
                &store::NewJob {
                    project_id: project.0,
                    kind: "AGENT_RUN".into(),
                    idempotency_key: format!("agent-run:{run_id}"),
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
                    action: "ai.agent_run.create".into(),
                    target_type: Some("ai.agent_run".into()),
                    target_id: Some(run_id.to_string()),
                    input_digest: None,
                    result: "QUEUED".into(),
                    detail: json!({"agent": agent.code, "job_id": enqueued.job.id}),
                    trace_id: trace,
                },
            )
            .await?;
        store::commit(tx).await?;
        Ok(contracts::AgentRunAcceptedResponse {
            run_id,
            job_id: enqueued.job.id,
            status: enqueued.job.status,
        })
    }

    pub async fn cancel_agent_run_from_job(
        &self,
        project: ProjectId,
        run_id: Uuid,
    ) -> Result<(), AppError> {
        let mut tx = self.store().begin_scoped(project).await?;
        if let Some(run) = self.store().agent_run(&mut tx, project.0, run_id).await? {
            if run.status != "CANCELLED" {
                self.store()
                    .finish_agent_run(
                        &mut tx,
                        project.0,
                        run_id,
                        "CANCELLED",
                        None,
                        &run.cost,
                        Some(&json!({"code": "JOB_CANCELLED"})),
                    )
                    .await?;
                self.store()
                    .cancel_run_approvals(&mut tx, project.0, run_id)
                    .await?;
            }
        }
        store::commit(tx).await?;
        Ok(())
    }

    pub async fn agent_run_view(
        &self,
        auth: &Authenticated,
        project: ProjectId,
        run_id: Uuid,
    ) -> Result<AgentRunView, AppError> {
        self.require_agent_read(auth, project).await?;
        let mut tx = self.store().begin_scoped(project).await?;
        let view = self.agent_run_view_in(&mut tx, project, run_id).await?;
        store::commit(tx).await?;
        view.ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))
    }

    pub async fn cancel_agent_run(
        &self,
        auth: &Authenticated,
        project: ProjectId,
        run_id: Uuid,
        trace: Option<String>,
    ) -> Result<AgentRunView, AppError> {
        self.require_agent_write(auth, project).await?;
        let mut tx = self.store().begin_scoped(project).await?;
        let run = self
            .store()
            .agent_run(&mut tx, project.0, run_id)
            .await?
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        if run.status != "CANCELLED" {
            if !matches!(
                run.status.as_str(),
                "PENDING" | "RUNNING" | "WAITING_APPROVAL"
            ) {
                return Err(AppError::Conflict(
                    contracts::ErrorCode::ConflictJobTerminal,
                ));
            }
            self.store()
                .finish_agent_run(
                    &mut tx,
                    project.0,
                    run_id,
                    "CANCELLED",
                    None,
                    &run.cost,
                    Some(&json!({"code": "JOB_CANCELLED"})),
                )
                .await?;
            self.store()
                .cancel_run_approvals(&mut tx, project.0, run_id)
                .await?;
            if let Some(job) = self
                .store()
                .find_job_by_idempotency(&mut tx, project.0, &format!("agent-run:{run_id}"))
                .await?
            {
                self.store().request_job_cancel(&mut tx, job.id).await?;
            }
        }
        self.store()
            .append_audit(
                &mut tx,
                &store::AuditDraft {
                    project_id: Some(project.0),
                    actor_type: "USER".into(),
                    actor_id: auth.user_id.to_string(),
                    action: "ai.agent_run.cancel".into(),
                    target_type: Some("ai.agent_run".into()),
                    target_id: Some(run_id.to_string()),
                    input_digest: None,
                    result: "SUCCESS".into(),
                    detail: json!({"status": run.status}),
                    trace_id: trace,
                },
            )
            .await?;
        let view = self
            .agent_run_view_in(&mut tx, project, run_id)
            .await?
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        store::commit(tx).await?;
        Ok(view)
    }

    async fn agent_run_view_in(
        &self,
        tx: &mut store::Tx<'_>,
        project: ProjectId,
        run_id: Uuid,
    ) -> Result<Option<AgentRunView>, AppError> {
        let Some(run) = self.store().agent_run(tx, project.0, run_id).await? else {
            return Ok(None);
        };
        let agent_code = self
            .store()
            .agent_code_for_version(tx, project.0, run.agent_version_id)
            .await?;
        let steps = self.store().list_agent_steps(tx, project.0, run_id).await?;
        Ok(Some(AgentRunView {
            id: run.id,
            agent_code,
            status: run.status,
            input: run.input,
            output: run.output,
            cost: run.cost,
            error: run.error,
            steps: steps
                .iter()
                .map(|step| AgentStepView {
                    ordinal: step.ordinal,
                    kind: step.kind.clone(),
                    name: step.name.clone(),
                    status: step.status.clone(),
                    error: step.error.clone(),
                })
                .collect(),
            started_at: run.started_at,
            finished_at: run.finished_at,
        }))
    }

    pub async fn list_agent_runs(
        &self,
        auth: &Authenticated,
        project: ProjectId,
    ) -> Result<AgentRunListResponse, AppError> {
        self.require_agent_read(auth, project).await?;
        let mut tx = self.store().begin_scoped(project).await?;
        let runs = self.store().list_agent_runs(&mut tx, project.0, 20).await?;
        let mut items = Vec::new();
        for run in runs {
            if let Some(view) = self.agent_run_view_in(&mut tx, project, run.id).await? {
                items.push(view);
            }
        }
        store::commit(tx).await?;
        Ok(AgentRunListResponse { items })
    }

    /// worker から呼ぶ。AI が無い場合は FAILED + `AI_UNAVAILABLE` で終わる。
    pub async fn run_agent_from_job(
        &self,
        project: ProjectId,
        job_id: Uuid,
        input: &Value,
    ) -> Result<AgentRunView, AppError> {
        let run_id = input
            .get("run_id")
            .and_then(Value::as_str)
            .and_then(|v| Uuid::parse_str(v).ok())
            .ok_or_else(|| AppError::Validation("run_id がありません".into()))?;
        let mut tx = self.store().begin_scoped(project).await?;
        self.store()
            .start_agent_run(&mut tx, project.0, run_id)
            .await?;
        store::commit(tx).await?;
        let mut tx = self.store().begin_scoped(project).await?;
        let run = self
            .store()
            .agent_run(&mut tx, project.0, run_id)
            .await?
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        if run.status == "CANCELLED" {
            let view = self
                .agent_run_view_in(&mut tx, project, run_id)
                .await?
                .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
            store::commit(tx).await?;
            return Ok(view);
        }
        let agents = self.store().list_agents(&mut tx, project.0).await?;
        let agent = agents
            .iter()
            .find(|agent| agent.version_id == run.agent_version_id);
        let (Some(agent), Some(question)) = (
            agent,
            run.input
                .get("question")
                .and_then(Value::as_str)
                .map(str::to_owned),
        ) else {
            self.store()
                .insert_agent_step(
                    &mut tx,
                    project.0,
                    run_id,
                    0,
                    "LLM",
                    "config",
                    "FAILED",
                    Some(&json!({"code": "AGENT_CONFIG_MISSING"})),
                )
                .await?;
            self.store()
                .finish_agent_run(
                    &mut tx,
                    project.0,
                    run_id,
                    "FAILED",
                    None,
                    &json!({}),
                    Some(&json!({"code": "AGENT_CONFIG_MISSING"})),
                )
                .await?;
            let view = self
                .agent_run_view_in(&mut tx, project, run_id)
                .await?
                .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
            store::commit(tx).await?;
            return Ok(view);
        };

        let requester_id = run.requested_by.parse::<UserId>().ok();
        let requester_role = Role::parse(&run.requested_role);
        let Some((requester_id, requester_role)) = requester_id.zip(requester_role) else {
            self.store()
                .finish_agent_run(
                    &mut tx,
                    project.0,
                    run_id,
                    "FAILED",
                    None,
                    &json!({}),
                    Some(&json!({"code": "FORBIDDEN_PROJECT_SCOPE"})),
                )
                .await?;
            let view = self
                .agent_run_view_in(&mut tx, project, run_id)
                .await?
                .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
            store::commit(tx).await?;
            return Ok(view);
        };

        // 能力の実行主体は「その run を起動した人間」。Agent は人間の権限を
        // 超えない（Gateway のロール判定もこの身元で行う）。
        let requester_auth = Authenticated::for_job(requester_id);

        let prompt = self
            .store()
            .prompt_body(&mut tx, project.0, &agent.prompt_ref)
            .await?
            .unwrap_or_else(|| "You are a software engineering analyst.".to_owned());
        let budgets: AgentBudgets =
            serde_json::from_value(agent.budgets.clone()).unwrap_or_default();

        let output_schema = "出力は JSON object だけにしてください。\
            {\"narrative\":\"...\",\"hypotheses\":[{\"claim\":\"...\",\
            \"confidence\":0.0,\"basis\":[\"...\"]}]} の形を守り、\
            hypotheses が空でない場合は各項目に 1 件以上の basis を付けてください。";
        let mut messages = vec![
            AiMessage::system(format!("{prompt}\n\n{output_schema}")),
            AiMessage::user(question),
        ];
        let servers = self.store().list_mcp_servers(&mut tx, project.0).await?;
        let tool_routes = available_mcp_tool_routes(&servers);
        let tools: Vec<AiTool> = tool_routes
            .values()
            .filter(|route| agent.capabilities.contains(&route.tool.capability))
            .take(32)
            .map(|route| AiTool {
                name: route.tool.name.clone(),
                description: route.tool.description.clone(),
                parameters: route.tool.input_schema.clone(),
            })
            .collect();
        let mut usage = BudgetUsage::default();
        // 予算 4 項目のうち wall time と cost は、測っていなければ 0 のままで
        // **上限が効かない**。ここで実測を始める。
        let started = std::time::Instant::now();
        let pricing = providers::AiPricing::from_env();
        let mut status = "SUCCEEDED".to_owned();
        let mut output: Option<Value> = None;
        let mut error: Option<Value> = None;
        let mut step_ordinal = 0i32;

        if self.ai().status() == AiStatus::Unavailable {
            status = "FAILED".to_owned();
            error = Some(json!({
                "code": "AI_UNAVAILABLE",
                "detail": "AI_BASE_URL / AI_MODEL_* が未設定。生成物は作りません。"
            }));
        } else {
            loop {
                if self.store().job_cancel_requested(&mut tx, job_id).await? {
                    status = "CANCELLED".to_owned();
                    error = Some(json!({"code": "JOB_CANCELLED"}));
                    break;
                }
                usage.wall_time_sec = started.elapsed().as_secs() as i32;
                if let Some(reason) = budget_exceeded(&budgets, &usage) {
                    status = "BUDGET_EXCEEDED".to_owned();
                    error = Some(json!({"code": "BUDGET_EXCEEDED", "budget": reason}));
                    break;
                }
                let response = self
                    .ai()
                    .complete(&AiRequest {
                        model_profile: agent.model_profile.clone(),
                        messages: messages.clone(),
                        tools: tools.clone(),
                    })
                    .await;
                let response = match response {
                    Ok(response) => response,
                    Err(AiError::Unavailable(reason)) => {
                        status = "FAILED".to_owned();
                        error = Some(json!({"code": "AI_UNAVAILABLE", "detail": reason}));
                        break;
                    }
                    Err(failure) => {
                        status = "FAILED".to_owned();
                        error = Some(json!({"code": "AI_UPSTREAM", "detail": failure.to_string()}));
                        break;
                    }
                };
                usage.tokens += response.prompt_tokens + response.completion_tokens;
                usage.cost_usd +=
                    pricing.cost_usd(response.prompt_tokens, response.completion_tokens);
                messages.push(AiMessage::assistant(
                    response.text.clone(),
                    response.tool_calls.clone(),
                ));
                if response.tool_calls.is_empty() {
                    match parse_agent_output(&response.text) {
                        Ok(value) => output = Some(value),
                        Err(detail) => {
                            status = "FAILED".to_owned();
                            error = Some(json!({"code": "SCHEMA_VIOLATION", "detail": detail}));
                        }
                    }
                    break;
                }
                let mut terminal_error: Option<Value> = None;
                for call in &response.tool_calls {
                    usage.tool_calls += 1;
                    let route = tool_routes.get(&call.name).cloned();
                    let capability = route
                        .as_ref()
                        .and_then(|route| Capability::parse(&route.tool.capability));
                    let (step_status, content) = match (route, capability) {
                        (None, _) => {
                            terminal_error = Some(json!({
                                "code": "CAPABILITY_UNSUPPORTED",
                                "detail": format!("unknown_tool: {}", call.name),
                            }));
                            (
                                "FAILED",
                                json!({"error": "unknown_tool", "tool": call.name}).to_string(),
                            )
                        }
                        (Some(route), _)
                            if !agent.capabilities.contains(&route.tool.capability) =>
                        {
                            terminal_error = Some(json!({
                                "code": "AGENT_CAPABILITY_DENIED",
                                "capability": route.tool.capability,
                            }));
                            (
                                "FAILED",
                                json!({
                                    "error": "capability_denied",
                                    "capability": route.tool.capability,
                                })
                                .to_string(),
                            )
                        }
                        (Some(route), None) => {
                            terminal_error = Some(json!({
                                "code": "CAPABILITY_UNSUPPORTED",
                                "capability": route.tool.capability,
                            }));
                            (
                                "FAILED",
                                json!({"error": "unsupported_capability"}).to_string(),
                            )
                        }
                        (Some(route), Some(capability)) => {
                            let principal = Principal {
                                user_id: requester_id,
                                project,
                                role: requester_role,
                                agent_capabilities: Some(agent.capabilities.clone()),
                            };
                            if let Err(error) =
                                CapabilityGateway::new().authorize(&principal, capability)
                            {
                                terminal_error = Some(json!({
                                    "code": match error {
                                        runtime::CapabilityError::AgentDenied(_) =>
                                            "AGENT_CAPABILITY_DENIED",
                                        runtime::CapabilityError::Forbidden { .. } =>
                                            "FORBIDDEN_PROJECT_SCOPE",
                                        runtime::CapabilityError::NotFound(_) =>
                                            "CAPABILITY_UNSUPPORTED",
                                    },
                                    "detail": error.to_string(),
                                }));
                                (
                                    "FAILED",
                                    json!({"error": "capability_denied", "detail": error.to_string()})
                                        .to_string(),
                                )
                            } else if route.tool.approval_required {
                                terminal_error = Some(json!({
                                    "code": "POLICY_APPROVAL_REQUIRED",
                                    "capability": route.tool.capability,
                                }));
                                (
                                    "FAILED",
                                    json!({
                                        "error": "approval_required",
                                        "capability": route.tool.capability,
                                    })
                                    .to_string(),
                                )
                            } else {
                                let mut arguments: Value = serde_json::from_str(&call.arguments)
                                    .unwrap_or_else(|_| json!({}));
                                if let Some(object) = arguments.as_object_mut() {
                                    object.insert(
                                        "project_id".to_owned(),
                                        json!(project.0.to_string()),
                                    );
                                }
                                if !arguments.is_object() {
                                    ("FAILED", json!({"error": "invalid_arguments"}).to_string())
                                } else if let (Some(transport), Some(config)) =
                                    (&route.transport, &route.config)
                                {
                                    match crate::mcp_client::call_tool(
                                        transport,
                                        config,
                                        &route.tool,
                                        &arguments,
                                    )
                                    .await
                                    {
                                        Ok(value) => {
                                            if let Some(server) = &route.tool.server {
                                                self.store()
                                                    .update_mcp_health(
                                                        &mut tx, project.0, server, "UP", None,
                                                    )
                                                    .await?;
                                                self.append_mcp_audit(
                                                    &mut tx,
                                                    &requester_id.to_string(),
                                                    project,
                                                    "ai.mcp.call",
                                                    server,
                                                    "PASSED",
                                                    json!({"tool": route.tool.name}),
                                                )
                                                .await?;
                                            }
                                            (
                                                "PASSED",
                                                truncate(
                                                    &json!({
                                                        "untrusted": true,
                                                        "mcp_server": route.tool.server,
                                                        "value": value,
                                                    })
                                                    .to_string(),
                                                    2000,
                                                ),
                                            )
                                        }
                                        Err(error) => {
                                            let health = error.health_status();
                                            let detail = truncate(&error.to_string(), 500);
                                            if let Some(server) = &route.tool.server {
                                                self.store()
                                                    .update_mcp_health(
                                                        &mut tx,
                                                        project.0,
                                                        server,
                                                        health,
                                                        Some(&detail),
                                                    )
                                                    .await?;
                                                self.append_mcp_audit(
                                                    &mut tx,
                                                    &requester_id.to_string(),
                                                    project,
                                                    "ai.mcp.call",
                                                    server,
                                                    health,
                                                    json!({
                                                        "tool": route.tool.name,
                                                        "detail": detail,
                                                    }),
                                                )
                                                .await?;
                                            }
                                            (
                                                "FAILED",
                                                json!({
                                                    "error": "mcp_call_failed",
                                                    "health": health,
                                                    "detail": detail,
                                                    "untrusted": true,
                                                })
                                                .to_string(),
                                            )
                                        }
                                    }
                                } else {
                                    match self
                                        .execute_capability(
                                            Some(&requester_auth),
                                            project,
                                            capability,
                                            &arguments,
                                        )
                                        .await
                                    {
                                        Ok(value) => ("PASSED", truncate(&value.to_string(), 2000)),
                                        Err(failure) => (
                                            "FAILED",
                                            json!({"error": failure.to_string()}).to_string(),
                                        ),
                                    }
                                }
                            }
                        }
                    };
                    step_ordinal += 1;
                    let step_error = (step_status == "FAILED")
                        .then(|| json!({"detail": truncate(&content, 500)}));
                    self.store()
                        .insert_agent_step(
                            &mut tx,
                            project.0,
                            run_id,
                            step_ordinal,
                            "CAPABILITY",
                            &call.name,
                            step_status,
                            step_error.as_ref(),
                        )
                        .await?;
                    messages.push(AiMessage::tool(call.id.clone(), content));
                    if terminal_error.is_some() {
                        break;
                    }
                }
                if let Some(terminal) = terminal_error {
                    status = "FAILED".to_owned();
                    error = Some(terminal);
                    break;
                }
            }
        }

        if status != "CANCELLED" && self.store().job_cancel_requested(&mut tx, job_id).await? {
            status = "CANCELLED".to_owned();
            output = None;
            error = Some(json!({"code": "JOB_CANCELLED"}));
        }
        let cost = json!({
            "tokens": usage.tokens,
            "tool_calls": usage.tool_calls,
            "wall_time_sec": usage.wall_time_sec,
            // `priced=false` は「コスト上限を判定していない」の意味。
            // 0 ドルと書くと、予算内だと誤解される。
            "cost_usd": if pricing.is_priced() { json!(usage.cost_usd) } else { Value::Null },
            "priced": pricing.is_priced(),
        });
        let (status, output, cost, error) = (status, output, cost, error);
        let step_status = if status == "SUCCEEDED" {
            "PASSED"
        } else if status == "CANCELLED" {
            "CANCELLED"
        } else {
            "FAILED"
        };
        self.store()
            .insert_agent_step(
                &mut tx,
                project.0,
                run_id,
                0,
                "LLM",
                "complete",
                step_status,
                error.as_ref(),
            )
            .await?;
        self.store()
            .finish_agent_run(
                &mut tx,
                project.0,
                run_id,
                &status,
                output.as_ref(),
                &cost,
                error.as_ref(),
            )
            .await?;
        self.store()
            .append_audit(
                &mut tx,
                &store::AuditDraft {
                    project_id: Some(project.0),
                    actor_type: "SYSTEM".into(),
                    actor_id: job_id.to_string(),
                    action: "ai.agent_run.finish".into(),
                    target_type: Some("ai.agent_run".into()),
                    target_id: Some(run_id.to_string()),
                    input_digest: None,
                    result: status.clone(),
                    detail: json!({"agent": agent.code, "error": error}),
                    trace_id: None,
                },
            )
            .await?;
        let view = self
            .agent_run_view_in(&mut tx, project, run_id)
            .await?
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        store::commit(tx).await?;
        Ok(view)
    }

    // ── MCP ────────────────────────────────────────────────
}
