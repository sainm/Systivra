//! Phase 7: Agent Runtime / MCP / Workflow のユースケース。
//!
//! 境界:
//!   - AI が未設定なら **生成物を作らない**。run は FAILED + `AI_UNAVAILABLE`。
//!   - 能力は文字列で受ける境界（MCP）で必ず `Capability::parse` を通す。
//!   - 予算超過は決定論的に止める（`runtime::budget_exceeded`）。
//!   - Workflow の承認ノードは run を `WAITING_APPROVAL` で止め、人間の判断を待つ。

mod agent;
mod approvals;
mod capabilities;
mod mcp;
mod workflow;

use std::collections::{BTreeMap, BTreeSet};

use contracts::{
    AgentBudgets, AgentListResponse, AgentRunListResponse, AgentRunView, AgentStepView, AgentView,
    AiOverviewResponse, ApprovalListResponse, ApprovalView, CreateAgentRunRequest,
    CreateWorkflowRequest, CreateWorkflowRunRequest, DecideApprovalRequest, McpServerListResponse,
    McpServerView, McpToolView, McpToolsResponse, NodeRunView, RegisterAgentRequest,
    RegisterMcpServerRequest, WorkflowDefinition, WorkflowDetailResponse, WorkflowListResponse,
    WorkflowRunView, WorkflowView,
};
use domain::{Permission, ProjectId, Role, UserId};
use providers::{AiError, AiMessage, AiRequest, AiStatus, AiTool};
use runtime::{budget_exceeded, BudgetUsage, Capability, CapabilityGateway, Principal};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{App, AppError, Authenticated};

fn stable_uuid(project: ProjectId, parts: &[&str]) -> Uuid {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0u8]);
    }
    Uuid::new_v5(&project.0, &hasher.finalize()[..16])
}

/// 承認済みの許可証を使える時間。承認した人が見た内容と、実行される内容が
/// 同じであることを担保するため、無期限にはしない。
const MCP_APPROVAL_WINDOW_SECS: i64 = 600;

fn mcp_approval_action(tool_name: &str) -> String {
    format!("mcp.call:{tool_name}")
}

/// 承認対象の同定に使う payload。**引数まで含める**ので、
/// 承認した内容と違う引数の呼び出しには許可証が効かない。
fn mcp_approval_payload(tool_name: &str, capability: &str, arguments: &Value) -> Value {
    json!({
        "tool": tool_name,
        "capability": capability,
        "arguments": arguments,
    })
}

/// 対外公開する 12 ツール。`04-コアエンジン` §4.9。
/// **業務能力で組織し、テーブルや内部関数は公開しない。**
pub fn mcp_tools() -> Vec<McpToolView> {
    let tool =
        |name: &str, capability: &str, description: &str, side: &str, approval: bool| McpToolView {
            name: name.to_owned(),
            capability: capability.to_owned(),
            description: description.to_owned(),
            input_schema: json!({"type": "object"}),
            output_schema: json!({}),
            timeout_ms: crate::mcp_client::DEFAULT_MCP_TIMEOUT_MS,
            side_effects: side.to_owned(),
            approval_required: approval,
            server: None,
        };
    vec![
        tool(
            "knowledge_search",
            "knowledge.search",
            "設計書・仕様書を検索し、locator 付き証拠を返す",
            "read",
            false,
        ),
        tool(
            "knowledge_get_evidence",
            "knowledge.get_evidence",
            "証拠原文と文脈",
            "read",
            false,
        ),
        tool("graph_query", "graph.neighbor", "実体と隣接", "read", false),
        tool(
            "graph_trace_path",
            "graph.path",
            "2 実体間の経路",
            "read",
            false,
        ),
        tool(
            "code_get_symbol",
            "code.get_symbol",
            "シンボル定義と参照",
            "read",
            false,
        ),
        tool(
            "impact_analyze",
            "impact.analyze",
            "影響分析（非同期。job_id）",
            "read",
            false,
        ),
        tool(
            "impact_get_report",
            "impact.get_report",
            "影響レポート取得",
            "read",
            false,
        ),
        // 草稿生成は承認不要（04 §4.7「人間との境界」）。正式資産化は
        // `test/cases/{cid}/approve` の人手操作で行う。ここを true にすると
        // 草稿すら作れなくなり、境界が逆転する。
        tool(
            "test_plan_generate",
            "test.plan_generate",
            "テスト計画の草稿（DRAFT。実行は承認後）",
            "write",
            false,
        ),
        tool(
            "test_case_generate",
            "test.case_generate",
            "テストケースの草稿（DRAFT。実行は承認後）",
            "write",
            false,
        ),
        tool(
            "test_run_execute",
            "test.run_execute",
            "テスト実行（承認必須）",
            "destructive",
            true,
        ),
        tool(
            "coverage_get",
            "coverage.get",
            "被覆スナップショット",
            "read",
            false,
        ),
        tool(
            "project_list",
            "project.list",
            "アクセス可能なプロジェクト",
            "read",
            false,
        ),
    ]
    .into_iter()
    .map(|mut tool| {
        tool.input_schema = match tool.name.as_str() {
            "graph_query" => json!({
                "type": "object",
                "properties": {
                    "entity_id": {"type": "string", "description": "起点の実体 ID"},
                    "query": {"type": "string", "description": "実体名の部分一致"}
                },
                "anyOf": [{"required": ["entity_id"]}, {"required": ["query"]}]
            }),
            "graph_trace_path" => json!({
                "type": "object",
                "properties": {
                    "from_id": {"type": "string"},
                    "to_id": {"type": "string"},
                    "max_depth": {"type": "integer", "minimum": 1, "maximum": 6}
                },
                "required": ["from_id", "to_id"]
            }),
            "code_get_symbol" => json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "FQN または単純名"},
                    "revision_id": {"type": "string"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 50}
                },
                "required": ["query"]
            }),
            "knowledge_search" => json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "top_k": {"type": "integer", "minimum": 1, "maximum": 50},
                    "revision_id": {"type": "string", "format": "uuid", "description": "対象を固定改版に限定"},
                    "document_ids": {"type": "array", "items": {"type": "string", "format": "uuid"}}
                },
                "required": ["query"]
            }),
            "impact_analyze" => json!({
                "type": "object",
                "properties": {
                    "entity_ids": {"type": "array", "items": {"type": "string"}, "minItems": 1}
                },
                "required": ["entity_ids"]
            }),
            "test_plan_generate" => json!({
                "type": "object",
                "properties": {"impact_id": {"type": "string"}},
                "required": ["impact_id"]
            }),
            "test_case_generate" => json!({
                "type": "object",
                "description": "既存の計画へケースを追記する（計画は新規作成しない）",
                "properties": {
                    "plan_id": {"type": "string"},
                    "impact_id": {"type": "string"}
                },
                "required": ["plan_id"]
            }),
            "knowledge_get_evidence" => json!({
                "type": "object",
                "properties": {"evidence_id": {"type": "string"}},
                "required": ["evidence_id"]
            }),
            _ => tool.input_schema,
        };
        tool
    })
    .collect()
}

/// ツール記述の安定ハッシュ。Server 差し替え検出に使う。
pub fn mcp_schema_hash() -> String {
    crate::mcp_client::tools_schema_hash(&mcp_tools())
}

#[derive(Debug, Clone)]
struct McpToolRoute {
    tool: McpToolView,
    transport: Option<String>,
    config: Option<Value>,
}

fn available_mcp_tool_routes(servers: &[store::McpServerRow]) -> BTreeMap<String, McpToolRoute> {
    let mut routes = BTreeMap::new();
    for server in servers
        .iter()
        .filter(|server| server.enabled && server.health_status == "UP")
    {
        let Ok(mut tools) = serde_json::from_value::<Vec<McpToolView>>(server.tools.clone()) else {
            continue;
        };
        for tool in &mut tools {
            tool.server = Some(server.name.clone());
        }
        for tool in tools {
            routes
                .entry(tool.name.clone())
                .or_insert_with(|| McpToolRoute {
                    tool,
                    transport: Some(server.transport.clone()),
                    config: Some(server.config.clone()),
                });
        }
    }
    for tool in mcp_tools() {
        routes.entry(tool.name.clone()).or_insert(McpToolRoute {
            tool,
            transport: None,
            config: None,
        });
    }
    routes
}

impl App {
    async fn require_agent_write(
        &self,
        auth: &Authenticated,
        project: ProjectId,
    ) -> Result<(), AppError> {
        let role = self
            .role_in(auth.user_id, project)
            .await?
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        if !Permission::AgentRun.access_for(role).can_write() {
            return Err(AppError::Forbidden("agent:write がありません".into()));
        }
        Ok(())
    }

    async fn require_agent_read(
        &self,
        auth: &Authenticated,
        project: ProjectId,
    ) -> Result<(), AppError> {
        let role = self
            .role_in(auth.user_id, project)
            .await?
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        if !Permission::AgentRun.access_for(role).can_read() {
            return Err(AppError::Forbidden("agent:read がありません".into()));
        }
        Ok(())
    }

    async fn require_provider_manage(
        &self,
        auth: &Authenticated,
        project: ProjectId,
    ) -> Result<(), AppError> {
        let role = self
            .role_in(auth.user_id, project)
            .await?
            .ok_or(AppError::NotFound(contracts::ErrorCode::NotFound))?;
        if !Permission::ProviderManage.access_for(role).can_write() {
            return Err(AppError::Forbidden("platform:admin がありません".into()));
        }
        Ok(())
    }

    pub async fn ai_overview(
        &self,
        auth: &Authenticated,
        project: ProjectId,
    ) -> Result<AiOverviewResponse, AppError> {
        self.require_agent_read(auth, project).await?;
        let agents = self.list_agents(auth, project).await?.items;
        let mcp_servers = self.list_mcp_servers(auth, project).await?.items;
        let workflows = self.list_workflows(auth, project).await?.items;
        let workflow_runs = self.list_workflow_runs(auth, project).await?.items;
        let approvals = self.list_approvals(auth, project).await?.items;
        let agent_runs = self.list_agent_runs(auth, project).await?.items;
        let configured = matches!(self.ai().status(), AiStatus::Configured);
        // Workflow エディタは SVG で実装済み。以前の `workflow_editor_not_implemented`
        // は実装後に消し忘れていた（画面に「未実装」と出ていた）。
        let mut degraded: Vec<String> = Vec::new();
        if !mcp_servers.is_empty()
            && !mcp_servers
                .iter()
                .any(|server| server.enabled && server.health_status == "UP")
        {
            degraded.push("external_mcp_not_connected".to_owned());
        }
        if !configured {
            degraded.push("ai_unavailable".to_owned());
        }
        Ok(AiOverviewResponse {
            agents,
            mcp_servers,
            workflows,
            workflow_runs,
            approvals,
            agent_runs,
            ai_status: if configured {
                "configured"
            } else {
                "unavailable"
            }
            .to_owned(),
            model_profile_map: json!({
                "fast": std::env::var("AI_MODEL_FAST").ok(),
                "reasoning": std::env::var("AI_MODEL_REASONING").ok(),
                "long_context": std::env::var("AI_MODEL_LONG_CONTEXT").ok(),
            }),
            degraded,
        })
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        let mut out: String = text.chars().take(max).collect();
        out.push_str("...(truncated)");
        out
    }
}

fn approval_view(row: &store::ApprovalRow) -> ApprovalView {
    ApprovalView {
        id: row.id,
        action: row.action.clone(),
        status: row.status.clone(),
        payload: row.payload.clone(),
        requested_by: row.requested_by.clone(),
        decided_by: row.decided_by.clone(),
        comment: row.comment.clone(),
        created_at: row.created_at,
        decided_at: row.decided_at,
        workflow_run_id: row.workflow_run_id,
        consumed_at: row.consumed_at,
    }
}

/// `start` から到達でき、かつ途中に `approval` ノードを 1 つ以上含む node の集合。
///
/// 「承認ノードが定義のどこかに在る」では足りない。start からその node への
/// **経路上**に無ければ、承認されないまま実行されうる。状態を
/// `(node, 承認済みか)` に広げて到達可能性を判定する（定義は小さい）。
fn approval_preceded(definition: &WorkflowDefinition) -> BTreeSet<String> {
    let mut next: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for edge in &definition.edges {
        next.entry(edge.from.as_str())
            .or_default()
            .push(edge.to.as_str());
    }
    let kind_of: BTreeMap<&str, &str> = definition
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), node.kind.as_str()))
        .collect();
    let mut out = BTreeSet::new();
    let mut seen: BTreeSet<(String, bool)> = BTreeSet::new();
    let Some(start) = definition.nodes.iter().find(|node| node.kind == "start") else {
        return out;
    };
    let mut stack = vec![(start.id.clone(), false)];
    while let Some((id, approved)) = stack.pop() {
        if !seen.insert((id.clone(), approved)) {
            continue;
        }
        if approved {
            out.insert(id.clone());
        }
        let Some(targets) = next.get(id.as_str()) else {
            continue;
        };
        for target in targets {
            let next_approved = approved || kind_of.get(target).copied() == Some("approval");
            stack.push(((*target).to_owned(), next_approved));
        }
    }
    out
}

fn validate_workflow(definition: &WorkflowDefinition) -> Result<(), AppError> {
    if definition.nodes.is_empty() {
        return Err(AppError::Validation("nodes が空です".into()));
    }
    let mut ids = BTreeMap::new();
    for node in &definition.nodes {
        if ids.insert(node.id.clone(), node.kind.clone()).is_some() {
            return Err(AppError::Validation(format!("重複 node id: {}", node.id)));
        }
        if !matches!(
            node.kind.as_str(),
            "start" | "capability" | "approval" | "end"
        ) {
            return Err(AppError::Validation(format!(
                "未知の node kind: {}",
                node.kind
            )));
        }
    }
    let start_ids: Vec<&String> = ids
        .iter()
        .filter(|(_, kind)| kind.as_str() == "start")
        .map(|(id, _)| id)
        .collect();
    if start_ids.is_empty() || !ids.values().any(|kind| kind == "end") {
        return Err(AppError::Validation("start と end の両方が必要です".into()));
    }
    if start_ids.len() > 1 {
        // 開始点が複数あると、どの経路で動いたのか実行後に説明できない。
        return Err(AppError::Validation(format!(
            "start は 1 つだけにしてください（{} 個あります）",
            start_ids.len()
        )));
    }
    for edge in &definition.edges {
        if !ids.contains_key(&edge.from) || !ids.contains_key(&edge.to) {
            return Err(AppError::Validation(format!(
                "edge が未知の node を参照: {} -> {}",
                edge.from, edge.to
            )));
        }
        if edge.from == edge.to {
            return Err(AppError::Validation(format!(
                "自分自身への edge は許可しません: {}",
                edge.from
            )));
        }
    }
    // **到達できない node は実行されない。** 設定として無効なので弾く
    // （実行後に「なぜ動かなかったのか」を追うのが一番高くつく）。
    let mut adjacency: std::collections::BTreeMap<&str, Vec<&str>> =
        std::collections::BTreeMap::new();
    for edge in &definition.edges {
        adjacency
            .entry(edge.from.as_str())
            .or_default()
            .push(edge.to.as_str());
    }
    let start = start_ids[0].as_str();
    let mut seen: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    let mut stack = vec![start];
    while let Some(current) = stack.pop() {
        if !seen.insert(current) {
            continue;
        }
        if let Some(next) = adjacency.get(current) {
            stack.extend(next.iter().copied());
        }
    }
    let unreachable: Vec<&str> = ids
        .keys()
        .map(String::as_str)
        .filter(|id| !seen.contains(id))
        .collect();
    if !unreachable.is_empty() {
        return Err(AppError::Validation(format!(
            "start から到達できない node があります: {}",
            unreachable.join(", ")
        )));
    }
    let reachable_end = ids
        .iter()
        .any(|(id, kind)| kind.as_str() == "end" && seen.contains(id.as_str()));
    if !reachable_end {
        return Err(AppError::Validation(
            "start から到達できる end がありません".into(),
        ));
    }
    Ok(())
}

/// 定義を JSON / YAML で書き出す。**YAML は片方向（書き出しのみ）**。
///
/// 取り込みに YAML パーサを要求しない代わりに、レビューやチケット添付で
/// 読みやすい形を出す。保存は従来どおり JSON（`detail/04`）。
pub fn export_workflow(
    detail: &contracts::WorkflowDetailResponse,
    format: &str,
) -> Result<(String, &'static str, String), AppError> {
    match format {
        "json" => {
            let body = serde_json::to_string_pretty(&json!({
                "code": detail.code,
                "version": detail.version,
                "definition": detail.definition,
            }))
            .map_err(|error| AppError::Validation(error.to_string()))?;
            Ok((
                format!("{body}\n"),
                "application/json; charset=utf-8",
                format!("{}-v{}.json", detail.code, detail.version),
            ))
        }
        "yaml" => Ok((
            yaml_workflow(detail),
            "application/yaml; charset=utf-8",
            format!("{}-v{}.yaml", detail.code, detail.version),
        )),
        other => Err(AppError::Validation(format!(
            "format は json か yaml です: {other}"
        ))),
    }
}

/// YAML の block style で書き出す。文字列は常に二重引用符で囲む
/// （`:` や `#` を含む名前で壊れないようにするため）。
fn yaml_workflow(detail: &contracts::WorkflowDetailResponse) -> String {
    fn quoted(value: &str) -> String {
        let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    }
    fn optional(value: Option<&str>) -> String {
        match value {
            Some(text) => quoted(text),
            None => "null".to_owned(),
        }
    }
    let mut out = String::new();
    out.push_str(&format!("code: {}\n", quoted(&detail.code)));
    out.push_str(&format!("version: {}\n", detail.version));
    out.push_str("nodes:\n");
    for node in &detail.definition.nodes {
        out.push_str(&format!("  - id: {}\n", quoted(&node.id)));
        out.push_str(&format!("    kind: {}\n", quoted(&node.kind)));
        out.push_str(&format!("    name: {}\n", quoted(&node.name)));
        out.push_str(&format!(
            "    capability: {}\n",
            optional(node.capability.as_deref())
        ));
        out.push_str(&format!(
            "    action: {}\n",
            optional(node.action.as_deref())
        ));
        if let Some(x) = node.x.filter(|value| value.is_finite()) {
            out.push_str(&format!("    x: {x}\n"));
        }
        if let Some(y) = node.y.filter(|value| value.is_finite()) {
            out.push_str(&format!("    y: {y}\n"));
        }
    }
    out.push_str("edges:\n");
    for edge in &detail.definition.edges {
        out.push_str(&format!("  - from: {}\n", quoted(&edge.from)));
        out.push_str(&format!("    to: {}\n", quoted(&edge.to)));
    }
    out
}

/// Agent の出力は `narrative` と `hypotheses` だけを受理する。
/// 自由文をそのまま主表へ入れない（`04-コアエンジン` §4.7）。
pub(crate) fn parse_agent_output(text: &str) -> Result<Value, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|error| format!("JSON ではありません: {error}"))?;
    let narrative = value
        .get("narrative")
        .and_then(Value::as_str)
        .ok_or_else(|| "narrative がありません".to_owned())?;
    if narrative.trim().is_empty() {
        return Err("narrative が空です".to_owned());
    }
    let hypotheses = value
        .get("hypotheses")
        .and_then(Value::as_array)
        .ok_or_else(|| "hypotheses が配列ではありません".to_owned())?;
    if hypotheses.len() > 5 {
        return Err("hypotheses は最大 5 件です".to_owned());
    }
    let mut normalized = Vec::with_capacity(hypotheses.len());
    for (index, hypothesis) in hypotheses.iter().enumerate() {
        let claim = hypothesis
            .get("claim")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|claim| !claim.is_empty())
            .ok_or_else(|| format!("hypotheses[{index}].claim がありません"))?;
        let confidence = hypothesis
            .get("confidence")
            .and_then(Value::as_f64)
            .filter(|confidence| confidence.is_finite() && (0.0..=1.0).contains(confidence))
            .ok_or_else(|| format!("hypotheses[{index}].confidence が 0〜1 ではありません"))?;
        let basis_values = hypothesis
            .get("basis")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("hypotheses[{index}].basis が配列ではありません"))?;
        let mut basis = Vec::with_capacity(basis_values.len());
        for (basis_index, value) in basis_values.iter().enumerate() {
            let value = value
                .as_str()
                .ok_or_else(|| {
                    format!("hypotheses[{index}].basis[{basis_index}] が文字列ではありません")
                })?
                .trim();
            if value.is_empty() {
                return Err(format!("hypotheses[{index}].basis[{basis_index}] が空です"));
            }
            basis.push(value.to_owned());
        }
        if basis.is_empty() {
            return Err(format!("hypotheses[{index}].basis が空です"));
        }
        if basis.len() > 8 {
            return Err(format!("hypotheses[{index}].basis は最大 8 件です"));
        }
        normalized.push(json!({
            "claim": claim,
            "confidence": confidence,
            "basis": basis,
            "resolution": "INFERRED",
        }));
    }
    Ok(json!({
        "narrative": narrative.chars().take(800).collect::<String>(),
        "hypotheses": normalized,
        "inferred": true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use contracts::{WorkflowEdge, WorkflowNode};

    fn definition() -> WorkflowDefinition {
        WorkflowDefinition {
            nodes: vec![
                WorkflowNode {
                    id: "start".into(),
                    kind: "start".into(),
                    name: "開始".into(),
                    capability: None,
                    action: None,
                    x: None,
                    y: None,
                },
                WorkflowNode {
                    id: "gate".into(),
                    kind: "approval".into(),
                    name: "実行承認".into(),
                    capability: None,
                    action: Some("test.run_execute".into()),
                    x: None,
                    y: None,
                },
                WorkflowNode {
                    id: "end".into(),
                    kind: "end".into(),
                    name: "終了".into(),
                    capability: None,
                    action: None,
                    x: None,
                    y: None,
                },
            ],
            edges: vec![
                WorkflowEdge {
                    from: "start".into(),
                    to: "gate".into(),
                },
                WorkflowEdge {
                    from: "gate".into(),
                    to: "end".into(),
                },
            ],
        }
    }

    #[test]
    fn workflow_requires_start_and_end() {
        let mut broken = definition();
        broken.nodes.retain(|node| node.kind != "end");
        assert!(validate_workflow(&broken).is_err());
    }

    #[test]
    fn workflow_rejects_unknown_edge_target() {
        let mut broken = definition();
        broken.edges.push(WorkflowEdge {
            from: "gate".into(),
            to: "ghost".into(),
        });
        assert!(validate_workflow(&broken).is_err());
    }

    #[test]
    fn workflow_rejects_multiple_starts() {
        // 開始点が複数あると、どの経路で動いたのか実行後に説明できない。
        let mut broken = definition();
        broken.nodes.push(WorkflowNode {
            id: "start2".into(),
            kind: "start".into(),
            name: "開始2".into(),
            capability: None,
            action: None,
            x: None,
            y: None,
        });
        let error = validate_workflow(&broken).expect_err("2 つ目の start は弾く");
        assert!(format!("{error:?}").contains("start は 1 つだけ"));
    }

    #[test]
    fn workflow_rejects_unreachable_node() {
        // 到達できない node は実行されない。設定として無効なので弾く。
        let mut broken = definition();
        broken.nodes.push(WorkflowNode {
            id: "orphan".into(),
            kind: "capability".into(),
            name: "孤立".into(),
            capability: Some("coverage.get".into()),
            action: None,
            x: None,
            y: None,
        });
        let error = validate_workflow(&broken).expect_err("孤立 node は弾く");
        assert!(format!("{error:?}").contains("到達できない"));
    }

    #[test]
    fn workflow_rejects_self_loop() {
        let mut broken = definition();
        broken.edges.push(WorkflowEdge {
            from: "gate".into(),
            to: "gate".into(),
        });
        assert!(validate_workflow(&broken).is_err());
    }

    #[test]
    fn exports_yaml_with_quoted_values() {
        let detail = contracts::WorkflowDetailResponse {
            id: uuid::Uuid::nil(),
            code: "impact-regression".into(),
            version: 2,
            status: "ACTIVE".into(),
            definition: definition(),
            created_at: chrono::Utc::now(),
        };
        let (body, content_type, filename) = export_workflow(&detail, "yaml").expect("yaml");
        assert!(content_type.contains("yaml"));
        assert_eq!(filename, "impact-regression-v2.yaml");
        assert!(body.starts_with("code: \"impact-regression\"\n"));
        assert!(body.contains("  - id: \"start\"\n    kind: \"start\"\n"));
        assert!(body.contains("edges:\n  - from: \"start\"\n    to: \"gate\"\n"));
        // 括弧やコロンを含む名前でも壊れない（常に引用する）。
        assert!(export_workflow(&detail, "html").is_err());
    }

    #[test]
    fn agent_output_requires_narrative_and_hypotheses() {
        assert!(parse_agent_output("{\"narrative\":\"x\",\"hypotheses\":[]}").is_ok());
        assert!(parse_agent_output("{\"narrative\":\"x\"}").is_err());
        assert!(parse_agent_output("free text").is_err());
        assert!(parse_agent_output(
            "{\"narrative\":\"x\",\"hypotheses\":[{\"claim\":\"c\",\"confidence\":0.5}]}"
        )
        .is_err());
        assert!(
            parse_agent_output(
                "{\"narrative\":\"x\",\"hypotheses\":[{\"claim\":\"c\",\"confidence\":2,\"basis\":[\"code:x\"]}]}"
            )
            .is_err()
        );
        assert!(
            parse_agent_output(
                "{\"narrative\":\"x\",\"hypotheses\":[{\"claim\":\"c\",\"confidence\":0.5,\"basis\":[1]}]}"
            )
            .is_err()
        );
        let parsed = parse_agent_output(
            "{\"narrative\":\"x\",\"hypotheses\":[{\"claim\":\"c\",\"confidence\":0.5,\"basis\":[\"code:x\"],\"resolution\":\"RESOLVED\"}]}",
        )
        .unwrap();
        assert_eq!(parsed["hypotheses"][0]["resolution"], "INFERRED");
        assert_eq!(parsed["inferred"], true);
    }
}
