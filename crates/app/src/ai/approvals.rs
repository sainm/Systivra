//! MCP とワークフローの承認・有効期限・再開。
use super::*;

impl App {
    // ── MCP 承認（1 回の実行への許可証）─────────────────────

    /// 承認必須ツールの呼び出し前に、未消費の承認を**消費して**通す。
    /// `None` は「まだ承認されていない」。呼び出し側は 423 を返して承認を起票する。
    pub async fn take_tool_approval(
        &self,
        auth: &Authenticated,
        project: ProjectId,
        tool_name: &str,
        capability: &str,
        arguments: &Value,
    ) -> Result<Option<Uuid>, AppError> {
        self.require_agent_read(auth, project).await?;
        let action = mcp_approval_action(tool_name);
        let payload = mcp_approval_payload(tool_name, capability, arguments);
        let requester = auth.user_id.to_string();
        let mut tx = self.store().begin_scoped(project).await?;
        let pass = self
            .store()
            .approval_pass(
                &mut tx,
                project.0,
                &action,
                &payload,
                &requester,
                MCP_APPROVAL_WINDOW_SECS,
            )
            .await?;
        let Some(pass) = pass else {
            store::commit(tx).await?;
            return Ok(None);
        };
        // 消費できなければ他が先に使っている。二重実行させない。
        if !self
            .store()
            .consume_approval(&mut tx, project.0, pass.id)
            .await?
        {
            store::commit(tx).await?;
            return Ok(None);
        }
        self.append_mcp_audit(
            &mut tx,
            &requester,
            project,
            "ai.mcp.approval_used",
            tool_name,
            "PASSED",
            json!({"approval_id": pass.id, "decided_by": pass.decided_by}),
        )
        .await?;
        store::commit(tx).await?;
        Ok(Some(pass.id))
    }

    /// 承認を起票する。同じ引数の PENDING があればそれを返す（連打で増やさない）。
    pub async fn request_tool_approval(
        &self,
        auth: &Authenticated,
        project: ProjectId,
        tool_name: &str,
        capability: &str,
        arguments: &Value,
        trace: Option<String>,
    ) -> Result<Uuid, AppError> {
        self.require_agent_read(auth, project).await?;
        let action = mcp_approval_action(tool_name);
        let payload = mcp_approval_payload(tool_name, capability, arguments);
        let requester = auth.user_id.to_string();
        let mut tx = self.store().begin_scoped(project).await?;
        if let Some(existing) = self
            .store()
            .pending_approval(&mut tx, project.0, &action, &payload, &requester)
            .await?
        {
            store::commit(tx).await?;
            return Ok(existing.id);
        }
        // ID にも起票者を混ぜる。別の人が同じ引数を投げたときに
        // `ON CONFLICT DO NOTHING` で相手の承認 ID を返さないようにする。
        let approval_id = stable_uuid(
            project,
            &["mcp-approval", tool_name, &requester, &payload.to_string()],
        );
        self.store()
            .insert_approval(
                &mut tx,
                project.0,
                approval_id,
                None,
                None,
                &action,
                &payload,
                &requester,
            )
            .await?;
        self.append_mcp_audit_traced(
            &mut tx,
            &requester,
            project,
            "ai.mcp.approval_request",
            tool_name,
            "PENDING",
            json!({"approval_id": approval_id, "capability": capability}),
            trace,
        )
        .await?;
        store::commit(tx).await?;
        Ok(approval_id)
    }

    // ── workflow ───────────────────────────────────────────

    pub async fn list_approvals(
        &self,
        auth: &Authenticated,
        project: ProjectId,
    ) -> Result<ApprovalListResponse, AppError> {
        self.require_agent_read(auth, project).await?;
        let mut tx = self.store().begin_scoped(project).await?;
        let rows = self.store().list_approvals(&mut tx, project.0, 50).await?;
        store::commit(tx).await?;
        Ok(ApprovalListResponse {
            items: rows.iter().map(approval_view).collect(),
        })
    }

    /// 期限切れの承認依頼を閉じる。worker がティックごとに呼ぶ。
    pub async fn expire_pending_approvals(&self, ttl_secs: i64) -> Result<u64, AppError> {
        let mut tx = self.store().begin_unscoped().await?;
        let count = self
            .store()
            .expire_pending_approvals(&mut tx, ttl_secs)
            .await?;
        store::commit(tx).await?;
        Ok(count)
    }

    pub async fn decide_approval(
        &self,
        auth: &Authenticated,
        project: ProjectId,
        approval_id: Uuid,
        request: DecideApprovalRequest,
        trace: Option<String>,
    ) -> Result<ApprovalView, AppError> {
        self.require_agent_write(auth, project).await?;
        let status = match request.decision.as_str() {
            "APPROVE" => "APPROVED",
            "REJECT" => "REJECTED",
            _ => return Err(AppError::Validation("decision が不正です".into())),
        };
        let mut tx = self.store().begin_scoped(project).await?;
        let approval = self
            .store()
            .approval(&mut tx, project.0, approval_id)
            .await?
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        let changed = self
            .store()
            .decide_approval(
                &mut tx,
                project.0,
                approval_id,
                status,
                &auth.user_id.to_string(),
                request.comment.as_deref(),
            )
            .await?;
        if !changed {
            return Err(AppError::Conflict(
                contracts::ErrorCode::ConflictRevisionSuperseded,
            ));
        }
        let mut resumed = None;
        if status == "APPROVED" {
            if let Some(run_id) = approval.workflow_run_id {
                let enqueued = self
                    .store()
                    .enqueue_job(
                        &mut tx,
                        &store::NewJob {
                            project_id: project.0,
                            kind: "WORKFLOW_RUN".into(),
                            idempotency_key: format!("workflow-resume:{run_id}:{approval_id}"),
                            input: json!({"run_id": run_id}),
                        },
                    )
                    .await?;
                resumed = Some(enqueued.job.id);
            }
        }
        self.store()
            .append_audit(
                &mut tx,
                &store::AuditDraft {
                    project_id: Some(project.0),
                    actor_type: "USER".into(),
                    actor_id: auth.user_id.to_string(),
                    action: "ai.approval.decide".into(),
                    target_type: Some("ai.approval_request".into()),
                    target_id: Some(approval_id.to_string()),
                    input_digest: None,
                    result: status.to_owned(),
                    detail: json!({"resumed_job_id": resumed}),
                    trace_id: trace,
                },
            )
            .await?;
        let row = self
            .store()
            .approval(&mut tx, project.0, approval_id)
            .await?
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        store::commit(tx).await?;
        Ok(approval_view(&row))
    }

    // ── 一括取得 ───────────────────────────────────────────
}
