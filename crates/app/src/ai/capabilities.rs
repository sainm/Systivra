//! MCP・ワークフロー・Agent から共用する能力実行の入口。
use std::collections::BTreeMap;

use domain::ProjectId;
use runtime::Capability;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{App, AppError, Authenticated};

impl App {
    pub(super) async fn execute_capability(
        &self,
        auth: Option<&Authenticated>,
        project: ProjectId,
        capability: Capability,
        arguments: &Value,
    ) -> Result<Value, AppError> {
        match capability {
            Capability::GraphNeighbor => {
                let mut tx = self.store().begin_scoped(project).await?;
                let result = if let Some(entity_id) = arguments
                    .get("entity_id")
                    .and_then(Value::as_str)
                    .and_then(|value| Uuid::parse_str(value).ok())
                {
                    let neighbors = self
                        .store()
                        .graph_neighbors(&mut tx, project.0, entity_id, &[], 50)
                        .await?;
                    json!(neighbors
                        .iter()
                        .map(|neighbor| json!({
                            "entity_id": neighbor.entity.id,
                            "entity_type": neighbor.entity.entity_type,
                            "name": neighbor.entity.name,
                            "natural_key": neighbor.entity.natural_key,
                            "direction": neighbor.direction,
                            "rel_type": neighbor.rel_type,
                            "depth": neighbor.depth,
                        }))
                        .collect::<Vec<_>>())
                } else {
                    let query = arguments
                        .get("query")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if query.is_empty() {
                        return Err(AppError::Validation("entity_id か query が必要です".into()));
                    }
                    let entities = self
                        .store()
                        .graph_search_entities(&mut tx, project.0, query, None, 20)
                        .await?;
                    json!(entities
                        .iter()
                        .map(|entity| json!({
                            "entity_id": entity.id,
                            "entity_type": entity.entity_type,
                            "name": entity.name,
                            "natural_key": entity.natural_key,
                        }))
                        .collect::<Vec<_>>())
                };
                store::commit(tx).await?;
                Ok(result)
            }
            Capability::GraphPath => {
                let from = arguments
                    .get("from_id")
                    .and_then(Value::as_str)
                    .and_then(|value| Uuid::parse_str(value).ok())
                    .ok_or_else(|| AppError::Validation("from_id が必要です".into()))?;
                let to = arguments
                    .get("to_id")
                    .and_then(Value::as_str)
                    .and_then(|value| Uuid::parse_str(value).ok())
                    .ok_or_else(|| AppError::Validation("to_id が必要です".into()))?;
                let depth = arguments
                    .get("max_depth")
                    .and_then(Value::as_i64)
                    .unwrap_or(3)
                    .clamp(1, 6) as i32;
                let mut tx = self.store().begin_scoped(project).await?;
                let path = self
                    .store()
                    .graph_path(&mut tx, project.0, from, to, depth)
                    .await?;
                store::commit(tx).await?;
                Ok(match path {
                    Some(path) => json!({
                        "found": true,
                        "nodes": path
                            .nodes
                            .iter()
                            .map(|node| json!({
                                "entity_id": node.id,
                                "name": node.name,
                                "entity_type": node.entity_type,
                            }))
                            .collect::<Vec<_>>(),
                        "relations": path.rel_types,
                    }),
                    None => json!({"found": false}),
                })
            }
            Capability::CodeGetSymbol => {
                let query = arguments
                    .get("query")
                    .or_else(|| arguments.get("fqn"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if query.is_empty() {
                    return Err(AppError::Validation("query が必要です".into()));
                }
                let revision = arguments
                    .get("revision_id")
                    .and_then(Value::as_str)
                    .and_then(|value| Uuid::parse_str(value).ok());
                let limit = arguments
                    .get("limit")
                    .and_then(Value::as_i64)
                    .unwrap_or(20)
                    .clamp(1, 50);
                let mut tx = self.store().begin_scoped(project).await?;
                let symbols = self
                    .store()
                    .list_code_symbols(&mut tx, project.0, revision, query, limit)
                    .await?;
                store::commit(tx).await?;
                Ok(json!(symbols
                    .iter()
                    .map(|symbol| json!({
                        "symbol_id": symbol.id,
                        "file_id": symbol.file_id,
                        "kind": symbol.kind,
                        "fqn": symbol.fqn,
                        "signature": symbol.signature,
                        "line_start": symbol.line_start,
                        "line_end": symbol.line_end,
                    }))
                    .collect::<Vec<_>>()))
            }
            Capability::KnowledgeGetEvidence => {
                let evidence_id = arguments
                    .get("evidence_id")
                    .and_then(Value::as_str)
                    .and_then(|value| Uuid::parse_str(value).ok())
                    .ok_or_else(|| AppError::Validation("evidence_id が必要です".into()))?;
                let mut tx = self.store().begin_scoped(project).await?;
                let found = self
                    .store()
                    .find_evidence(&mut tx, project.0, evidence_id)
                    .await?;
                store::commit(tx).await?;
                Ok(match found {
                    Some(row) => json!({
                        "found": true,
                        "evidence_id": row.id,
                        "quote": row.quote,
                        "locator": row.locator,
                        "resolution": row.resolution,
                        "document_title": row.document_title,
                    }),
                    None => json!({"found": false}),
                })
            }
            Capability::KnowledgeSearch => {
                let Some(auth) = auth else {
                    return Err(AppError::CapabilityUnsupported(
                        "knowledge.search はリクエスト主体が必要です".into(),
                    ));
                };
                let query = arguments
                    .get("query")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if query.is_empty() {
                    return Err(AppError::Validation("query が必要です".into()));
                }
                let top_k = arguments
                    .get("top_k")
                    .and_then(Value::as_i64)
                    .unwrap_or(10)
                    .clamp(1, 50);
                let request: contracts::RetrievalRequest = serde_json::from_value(json!({
                    "query": query,
                    "top_k": top_k,
                    "rerank": false,
                    "filters": {"revision_id": arguments.get("revision_id")},
                    "document_ids": arguments.get("document_ids").cloned().unwrap_or_else(|| json!([])),
                }))
                .map_err(|error| AppError::Validation(error.to_string()))?;
                let (retrieval, mut legacy) = self
                    .retrieval_query_with_search_response(auth, project, request)
                    .await?;
                // 既存 MCP/Agent の results 形式を維持する。`retrieval` の採用結果と
                // 順序を使い、初召回由来の revision メタデータは元の検索から引き継ぐ。
                let metadata = legacy
                    .results
                    .into_iter()
                    .map(|hit| (hit.chunk_id.0, hit))
                    .collect::<BTreeMap<_, _>>();
                let sources = retrieval
                    .sources
                    .iter()
                    .map(|source| ((source.id.0, source.revision_id.0), source))
                    .collect::<BTreeMap<_, _>>();
                legacy.results = retrieval
                    .chunks
                    .iter()
                    .map(|chunk| {
                        let seed = metadata.get(&chunk.chunk_id.0);
                        let source = sources.get(&(chunk.document_id.0, chunk.revision_id.0));
                        let document = seed.map(|hit| hit.document.clone()).unwrap_or_else(|| {
                            contracts::SearchDocumentRef {
                                id: chunk.document_id,
                                title: source.map(|doc| doc.title.clone()).unwrap_or_default(),
                                doc_type: source
                                    .and_then(|doc| contracts::DocType::parse(&doc.doc_type))
                                    .unwrap_or(contracts::DocType::Other),
                            }
                        });
                        contracts::SearchResult {
                            chunk_id: chunk.chunk_id,
                            document,
                            revision: contracts::SearchRevisionRef {
                                id: chunk.revision_id,
                                source_revision: seed
                                    .and_then(|hit| hit.revision.source_revision.clone()),
                            },
                            locator: chunk.locator.clone(),
                            quote: chunk.quote.clone(),
                            score: chunk.score,
                            rerank_score: seed.and_then(|hit| hit.rerank_score),
                            sources: chunk.recall_sources.clone(),
                            evidence_id: chunk.evidence_id,
                        }
                    })
                    .collect();
                legacy.degraded = retrieval.degraded;
                legacy.total_candidates = retrieval.stats.candidates;
                legacy.latency_ms = retrieval.stats.latency_ms;
                let mut value = serde_json::to_value(legacy).unwrap_or(Value::Null);
                value["retrieval_id"] = json!(retrieval.retrieval_id);
                value["selected_strategy"] = json!(retrieval.selected_strategy);
                Ok(value)
            }
            Capability::ImpactAnalyze => {
                let Some(auth) = auth else {
                    return Err(AppError::CapabilityUnsupported(
                        "impact.analyze はリクエスト主体が必要です".into(),
                    ));
                };
                let entity_ids: Vec<Uuid> = arguments
                    .get("entity_ids")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| {
                                item.as_str().and_then(|value| Uuid::parse_str(value).ok())
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if entity_ids.is_empty() {
                    return Err(AppError::Validation("entity_ids が必要です".into()));
                }
                let accepted = self
                    .enqueue_impact_assessment(
                        auth,
                        project,
                        contracts::CreateImpactAssessmentRequest {
                            seed: contracts::ImpactSeedRequest {
                                kind: "ENTITY".to_owned(),
                                entity_ids,
                                base_revision_id: None,
                                head_revision_id: None,
                                paths: Vec::new(),
                                diff_unified: None,
                            },
                            options: Default::default(),
                        },
                        None,
                    )
                    .await?;
                Ok(json!({
                    "impact_id": accepted.impact_id,
                    "job_id": accepted.job_id,
                    "status": accepted.status,
                }))
            }
            Capability::TestPlanGenerate | Capability::TestCaseGenerate => {
                let Some(auth) = auth else {
                    return Err(AppError::CapabilityUnsupported(
                        "test.plan_generate はリクエスト主体が必要です".into(),
                    ));
                };
                let impact_id = arguments
                    .get("impact_id")
                    .and_then(Value::as_str)
                    .and_then(|value| Uuid::parse_str(value).ok());
                let plan_id = arguments
                    .get("plan_id")
                    .and_then(Value::as_str)
                    .and_then(|value| Uuid::parse_str(value).ok());
                // 計画の新規作成と追記は別の操作。取り違えると
                // 「同じ計画に積んでいるつもりで毎回新しい計画ができる」。
                if capability == Capability::TestPlanGenerate {
                    if plan_id.is_some() {
                        return Err(AppError::Validation(
                            "test.plan_generate は新しい計画を作ります。既存計画への追記は test.case_generate です"
                                .into(),
                        ));
                    }
                    if impact_id.is_none() {
                        return Err(AppError::Validation("impact_id が必要です".into()));
                    }
                } else if plan_id.is_none() {
                    return Err(AppError::Validation(
                        "test.case_generate には追記先の plan_id が必要です".into(),
                    ));
                }
                let response = self
                    .derive_test_plan(
                        auth,
                        project,
                        contracts::DeriveTestPlanRequest {
                            impact_id,
                            plan_id,
                            name: None,
                            max_drafts: Some(20),
                            rule_ids: None,
                            base_path: None,
                        },
                        None,
                    )
                    .await?;
                Ok(serde_json::to_value(response).unwrap_or(Value::Null))
            }
            Capability::ProjectList => Ok(json!({
                "projects": [{"project_id": project.0}]
            })),
            Capability::CoverageGet => {
                let mut tx = self.store().begin_scoped(project).await?;
                let snapshot = self
                    .store()
                    .latest_coverage_snapshot(&mut tx, project.0)
                    .await?;
                store::commit(tx).await?;
                Ok(match snapshot {
                    Some(row) => json!({
                        "test_run_id": row.test_run_id,
                        "computed_at": row.computed_at,
                        "detail": row.detail,
                    }),
                    None => json!({"detail": null, "degraded": ["coverage_not_computed"]}),
                })
            }
            Capability::ImpactGetReport => {
                let Some(id) = arguments
                    .get("impact_id")
                    .and_then(Value::as_str)
                    .and_then(|v| Uuid::parse_str(v).ok())
                else {
                    return Err(AppError::Validation("impact_id が必要です".into()));
                };
                let mut tx = self.store().begin_scoped(project).await?;
                let draft = self
                    .store()
                    .impact_assessment(&mut tx, project.0, id)
                    .await?;
                store::commit(tx).await?;
                Ok(match draft {
                    Some(row) => json!({"impact_id": row.id, "report": row.report}),
                    None => json!({"report": null, "degraded": ["impact_not_found"]}),
                })
            }
            Capability::TestRunExecute => {
                // 破壊的操作。MCP の `tools/call` は 423 で止めるが、Workflow の
                // 承認ノード通過後はここに来る。引数は run.input をそのまま使う。
                let Some(auth) = auth else {
                    return Err(AppError::CapabilityUnsupported(
                        "test.run.execute はリクエスト主体が必要です".into(),
                    ));
                };
                let request: contracts::CreateTestRunRequest =
                    serde_json::from_value(arguments.clone()).map_err(|error| {
                        AppError::Validation(format!(
                        "test.run.execute の引数が不正です（name / environment が必要）: {error}"
                    ))
                    })?;
                let response = self.create_test_run(auth, project, request, None).await?;
                Ok(serde_json::to_value(response).unwrap_or(Value::Null))
            }
        }
    }
}
