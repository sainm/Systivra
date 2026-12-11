//! MCP サーバー登録・発見とツール呼び出し。
use super::*;

impl App {
    pub async fn register_mcp_server(
        &self,
        auth: &Authenticated,
        project: ProjectId,
        request: RegisterMcpServerRequest,
        trace: Option<String>,
    ) -> Result<McpServerView, AppError> {
        self.require_provider_manage(auth, project).await?;
        if request.name.trim().is_empty() {
            return Err(AppError::Validation("name は必須です".into()));
        }
        if !matches!(request.transport.as_str(), "stdio" | "http") {
            return Err(AppError::Validation("transport が不正です".into()));
        }
        crate::mcp_client::validate_config(&request.transport, &request.config)
            .map_err(|error| AppError::Validation(error.to_string()))?;
        let id = stable_uuid(project, &["mcp", &request.name]);
        let mut tx = self.store().begin_scoped(project).await?;
        self.store()
            .upsert_mcp_server(
                &mut tx,
                project.0,
                id,
                &request.name,
                &request.transport,
                &request.config,
            )
            .await?;
        self.store()
            .append_audit(
                &mut tx,
                &store::AuditDraft {
                    project_id: Some(project.0),
                    actor_type: "USER".into(),
                    actor_id: auth.user_id.to_string(),
                    action: "ai.mcp.register".into(),
                    target_type: Some("ai.mcp_server".into()),
                    target_id: Some(id.to_string()),
                    input_digest: None,
                    result: "OK".into(),
                    detail: json!({"name": request.name, "transport": request.transport}),
                    trace_id: trace,
                },
            )
            .await?;
        store::commit(tx).await?;
        let mut tx = self.store().begin_scoped(project).await?;
        let servers = self.store().list_mcp_servers(&mut tx, project.0).await?;
        store::commit(tx).await?;
        servers
            .iter()
            .find(|row| row.id == id)
            .map(Self::mcp_view)
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))
    }

    fn mcp_view(row: &store::McpServerRow) -> McpServerView {
        let mut tools: Vec<McpToolView> =
            serde_json::from_value(row.tools.clone()).unwrap_or_default();
        for tool in &mut tools {
            tool.server = Some(row.name.clone());
        }
        McpServerView {
            id: row.id,
            name: row.name.clone(),
            transport: row.transport.clone(),
            enabled: row.enabled,
            schema_hash: row.schema_hash.clone(),
            health_status: row.health_status.clone(),
            health_detail: row.health_detail.clone(),
            tool_count: tools.len() as i64,
            tools,
            last_discovery_at: row.last_discovery_at,
        }
    }

    pub async fn list_mcp_servers(
        &self,
        auth: &Authenticated,
        project: ProjectId,
    ) -> Result<McpServerListResponse, AppError> {
        self.require_provider_manage(auth, project).await?;
        let mut tx = self.store().begin_scoped(project).await?;
        let rows = self.store().list_mcp_servers(&mut tx, project.0).await?;
        store::commit(tx).await?;
        Ok(McpServerListResponse {
            items: rows.iter().map(Self::mcp_view).collect(),
        })
    }

    /// 外部 Server へ接続し、Tool 定義と `schema_hash` を記録する。
    /// Schema が変わった場合は旧 Tool を保持し、明示的な再登録まで DEGRADED を維持する。
    pub async fn discover_mcp_server(
        &self,
        auth: &Authenticated,
        project: ProjectId,
        name: &str,
    ) -> Result<McpServerView, AppError> {
        self.require_provider_manage(auth, project).await?;
        let mut tx = self.store().begin_scoped(project).await?;
        let server = self
            .store()
            .list_mcp_servers(&mut tx, project.0)
            .await?
            .into_iter()
            .find(|row| row.name == name)
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        store::commit(tx).await?;
        match crate::mcp_client::discover(&server.transport, &server.config).await {
            Ok(tools) => {
                let hash = crate::mcp_client::tools_schema_hash(&tools);
                let changed = server
                    .schema_hash
                    .as_deref()
                    .is_some_and(|previous| previous != hash);
                let still_degraded = server.health_status == "DEGRADED"
                    && server.health_detail.as_deref() == Some("MCP_SCHEMA_CHANGED")
                    && server.schema_hash.as_deref() == Some(hash.as_str());
                let health = if changed || still_degraded {
                    "DEGRADED"
                } else {
                    "UP"
                };
                let detail = if changed || still_degraded {
                    Some("MCP_SCHEMA_CHANGED")
                } else {
                    None
                };
                let tools_value = serde_json::to_value(&tools)
                    .map_err(|error| AppError::Validation(error.to_string()))?;
                let accepted_tools = if changed || still_degraded {
                    None
                } else {
                    Some(&tools_value)
                };
                let mut tx = self.store().begin_scoped(project).await?;
                self.store()
                    .update_mcp_discovery(
                        &mut tx,
                        project.0,
                        name,
                        &hash,
                        health,
                        detail,
                        accepted_tools,
                    )
                    .await?;
                self.append_mcp_audit(
                    &mut tx,
                    &auth.user_id.to_string(),
                    project,
                    "ai.mcp.discover",
                    name,
                    health,
                    json!({
                        "schema_hash": hash,
                        "schema_changed": changed || still_degraded,
                        "tool_count": tools.len(),
                    }),
                )
                .await?;
                store::commit(tx).await?;
            }
            Err(error) => {
                let health = error.health_status();
                let detail = truncate(&error.to_string(), 500);
                let mut tx = self.store().begin_scoped(project).await?;
                self.store()
                    .update_mcp_health(&mut tx, project.0, name, health, Some(&detail))
                    .await?;
                self.append_mcp_audit(
                    &mut tx,
                    &auth.user_id.to_string(),
                    project,
                    "ai.mcp.discover",
                    name,
                    health,
                    json!({"detail": detail}),
                )
                .await?;
                store::commit(tx).await?;
            }
        }
        let mut tx = self.store().begin_scoped(project).await?;
        let rows = self.store().list_mcp_servers(&mut tx, project.0).await?;
        store::commit(tx).await?;
        rows.iter()
            .find(|row| row.name == name)
            .map(Self::mcp_view)
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn append_mcp_audit(
        &self,
        tx: &mut store::Tx<'_>,
        actor_id: &str,
        project: ProjectId,
        action: &str,
        name: &str,
        result: &str,
        detail: Value,
    ) -> Result<(), AppError> {
        self.append_mcp_audit_traced(tx, actor_id, project, action, name, result, detail, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn append_mcp_audit_traced(
        &self,
        tx: &mut store::Tx<'_>,
        actor_id: &str,
        project: ProjectId,
        action: &str,
        name: &str,
        result: &str,
        detail: Value,
        trace: Option<String>,
    ) -> Result<(), AppError> {
        self.store()
            .append_audit(
                tx,
                &store::AuditDraft {
                    project_id: Some(project.0),
                    actor_type: "USER".into(),
                    actor_id: actor_id.to_owned(),
                    action: action.to_owned(),
                    target_type: Some("ai.mcp_server".into()),
                    target_id: Some(name.to_owned()),
                    input_digest: None,
                    result: result.to_owned(),
                    detail,
                    trace_id: trace,
                },
            )
            .await?;
        Ok(())
    }

    pub fn tools(&self) -> McpToolsResponse {
        McpToolsResponse {
            tools: mcp_tools(),
            schema_hash: mcp_schema_hash(),
        }
    }

    /// MCP `tools/call`。文字列 capability を必ず列挙型へ変換してから権限を見る。
    /// 文字列 capability を列挙型へ変換し、Gateway の許可判定だけを行う。
    /// 承認必須ツールは「実行前に」ここで弾くために公開している。
    pub async fn authorize_tool(
        &self,
        auth: &Authenticated,
        project: ProjectId,
        capability_name: &str,
    ) -> Result<Capability, AppError> {
        let capability = Capability::parse(capability_name).ok_or(AppError::Conflict(
            contracts::ErrorCode::CapabilityUnsupported,
        ))?;
        let role = self
            .role_in(auth.user_id, project)
            .await?
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        runtime::CapabilityGateway::new()
            .authorize(
                &runtime::Principal {
                    user_id: auth.user_id,
                    project,
                    role,
                    agent_capabilities: None,
                },
                capability,
            )
            .map_err(|error| AppError::Forbidden(error.to_string()))?;
        Ok(capability)
    }

    pub async fn call_tool(
        &self,
        auth: &Authenticated,
        project: ProjectId,
        capability_name: &str,
        arguments: &Value,
    ) -> Result<Value, AppError> {
        let capability = self.authorize_tool(auth, project, capability_name).await?;
        self.execute_capability(Some(auth), project, capability, arguments)
            .await
    }
}
