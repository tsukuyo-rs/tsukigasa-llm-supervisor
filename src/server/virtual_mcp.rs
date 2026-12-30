//! 仮想MCP窓口（Streamable HTTP / JSON-RPC 2.0）

use axum::{
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::config::SupervisorConfig;
use crate::server::security::{validate_host_header, validate_origin_header};
use crate::service::capability::CapabilityRegistry;
use crate::service::council::{ConveneOutcome, CouncilInput, CouncilParticipant, CouncilService};
use crate::service::event_publisher::{EventPublisher, SupervisorEvent};
use crate::service::job_manager::{CancelOutcome, ConnectionRoute, JobManager};
use crate::service::resource_manager::ResourceManager;
use crate::service::runner::{InferenceRunner, RunJobInput};

/// 仮想MCP窓口の共有状態
#[derive(Clone)]
pub struct VirtualMcpState {
    pub config: SupervisorConfig,
    pub runner: InferenceRunner,
    pub job_manager: JobManager,
    pub publisher: EventPublisher,
    pub resource_manager: ResourceManager,
    pub capability: CapabilityRegistry,
    pub council: CouncilService,
}

/// JSON-RPC 2.0 リクエスト
#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

/// JSON-RPC 2.0 レスポンス
#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

/// JSON-RPC エラーオブジェクト
#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i64,
    message: String,
}

/// `initialize` のプロトコルバージョンをネゴシエーションする
///
/// 既定は Streamable HTTP 正式版の `2025-03-26`。
/// クライアントが `2024-11-05` を明示した場合のみ互換応答として `2024-11-05` を返す。
fn negotiate_protocol_version(params: &Value) -> &'static str {
    match params.get("protocolVersion").and_then(|v| v.as_str()) {
        Some("2024-11-05") => "2024-11-05",
        _ => "2025-03-26",
    }
}

/// 仮想MCP窓口用のルーターを構築する
pub fn router(state: VirtualMcpState) -> Router {
    Router::new()
        .route("/mcp", post(handle_mcp_post))
        .with_state(state)
}

/// Streamable HTTP `POST /mcp` ハンドラ
async fn handle_mcp_post(
    State(state): State<VirtualMcpState>,
    headers: HeaderMap,
    Json(req): Json<JsonRpcRequest>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.config.mcp_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.config.allowed_origins) {
        return status.into_response();
    }

    // 通知（id なし）の場合は 202 Accepted を返す
    let Some(id) = req.id else {
        return StatusCode::ACCEPTED.into_response();
    };

    let session_id = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    let mut issued_session_header: Option<String> = None;

    let response = match req.method.as_str() {
        "initialize" => {
            issued_session_header = Some(session_id.clone());
            let negotiated = negotiate_protocol_version(&req.params);
            JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(json!({
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "tsukigasa-llm-supervisor",
                        "version": "0.1.0"
                    }
                })),
                error: None,
            }
        }
        "tools/list" => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(tools_list_payload()),
            error: None,
        },
        "tools/call" => handle_tool_call(&state, &session_id, id, req.params).await,
        other => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code: -32601,
                message: format!("未対応のメソッドです: {other}"),
            }),
        },
    };

    let mut res = Json(response).into_response();
    if let Some(sid) = issued_session_header {
        if let Ok(hv) = HeaderValue::from_str(&sid) {
            res.headers_mut().insert("mcp-session-id", hv);
        }
    }
    res
}

/// `tools/list` が返すツール定義（推論ジョブ窓口の標準4ツールのみ）
fn tools_list_payload() -> Value {
    let tools = vec![
            json!({
                "name": "submit_job",
                "description": "ローカルLLMへ推論ジョブ（mode='infer'）または複数モデル議会（mode='council'）を投入し、即座に working_id を返却します。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "mode": {
                            "type": "string",
                            "enum": ["infer", "council"],
                            "description": "実行モード（省略時は 'infer'）"
                        },
                        "caller": {
                            "type": "string",
                            "description": "呼び出し元エージェントの識別名"
                        },
                        "model": {
                            "type": "string",
                            "description": "使用するモデル名（mode='infer' 時）"
                        },
                        "depth": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 7,
                            "description": "思考深度（1〜7の7段階）"
                        },
                        "prompt": {
                            "type": "string",
                            "description": "推論させるプロンプト（mode='infer' 時）"
                        },
                        "max_tokens": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "最大出力トークン数（任意）"
                        },
                        "num_ctx": {
                            "type": "integer",
                            "minimum": 512,
                            "description": "コンテキスト長の上書き指定（任意。未指定時は既定値＋入力長に応じた自動拡張、モデル最大長で自動クランプ）"
                        },
                        "continue_from": {
                            "type": "string",
                            "description": "truncated 状態となった既存ジョブの working_id（任意）"
                        },
                        "idempotency_key": {
                            "type": "string",
                            "description": "再送時の二重投入を防ぐ任意の冪等キー（同一キー再送時は既存 working_id を返却）"
                        },
                        "topic": {
                            "type": "string",
                            "description": "議会の議題（mode='council' 時必須）"
                        },
                        "participants": {
                            "type": "array",
                            "description": "議会参加モデル一覧 [{model, role, depth}]（mode='council' 時2件以上必須）"
                        },
                        "max_rounds": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 10,
                            "description": "議会の最大ラウンド数（既定 2）"
                        },
                        "chair_model": {
                            "type": "string",
                            "description": "議長モデル（任意）"
                        },
                        "summarizer_model": {
                            "type": "string",
                            "description": "ローリング圧縮担当モデル（任意）"
                        },
                        "allow_serial": {
                            "type": "boolean",
                            "description": "同時読み込み不可時に直列切替実行を許可するか（既定 false）"
                        },
                        "num_ctx": {
                            "type": "integer",
                            "minimum": 512,
                            "description": "議会各ターンで使用するコンテキスト長（任意。未指定時は既定値＋入力自動拡張、モデル最大長で自動クランプ）"
                        },
                        "serial_time_budget_secs": {
                            "type": "integer",
                            "description": "直列実行時の総時間予算（秒、既定 600）"
                        }
                    }
                }
            }),
            json!({
                "name": "get_job_status",
                "description": "working_id を指定してジョブの現在状態と、完了時の結合済み結果・result_state を取得します。議会ジョブ時は include_turns=true で各ターンログも取得できます。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "working_id": {
                            "type": "string",
                            "description": "submit_job で発行された working_id"
                        },
                        "include_turns": {
                            "type": "boolean",
                            "description": "議会ジョブ時に各ターンログを含めるか（既定 false）"
                        }
                    },
                    "required": ["working_id"]
                }
            }),
            json!({
                "name": "cancel_job",
                "description": "working_id を指定して待機中または実行中ジョブのキャンセルを要求します（所有一致ジョブのみ対象）。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "working_id": {
                            "type": "string",
                            "description": "キャンセル対象の working_id"
                        },
                        "caller": {
                            "type": "string",
                            "description": "呼び出し元識別名（再接続等でセッションが変わった場合の所有確認用）"
                        }
                    },
                    "required": ["working_id"]
                }
            }),
            json!({
                "name": "list_models",
                "description": "利用可能なモデル一覧と Capability（設定ベース・確認済み/未確認の区分付き）を参照します。",
                "inputSchema": {
                    "type": "object",
                    "properties": {}
                }
            }),
    ];
    json!({ "tools": tools })
}

/// `tools/call` のディスパッチ処理
async fn handle_tool_call(
    state: &VirtualMcpState,
    session_id: &str,
    id: Value,
    params: Value,
) -> JsonRpcResponse {
    let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));

    match tool_name {
        "submit_job" => {
            let mode = args
                .get("mode")
                .and_then(|v| v.as_str())
                .unwrap_or("infer");
            let caller = args
                .get("caller")
                .and_then(|v| v.as_str())
                .unwrap_or("anonymous-agent")
                .to_string();

            if mode == "council" {
                let topic = args
                    .get("topic")
                    .or_else(|| args.get("prompt"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let participants_val = args
                    .get("participants")
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                let participants: Vec<CouncilParticipant> =
                    match serde_json::from_value(participants_val) {
                        Ok(list) => list,
                        Err(e) => {
                            return mcp_tool_error(id, format!("participants の形式が不正です: {e}"));
                        }
                    };
                let max_rounds = args
                    .get("max_rounds")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u32::try_from(n).ok())
                    .unwrap_or(2);
                let chair_model = args
                    .get("chair_model")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(ToString::to_string);
                let summarizer_model = args
                    .get("summarizer_model")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(ToString::to_string);
                let allow_serial = args
                    .get("allow_serial")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let serial_time_budget_secs = args
                    .get("serial_time_budget_secs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(600);
                let num_ctx = args.get("num_ctx").and_then(|v| v.as_u64());

                match state
                    .council
                    .convene(CouncilInput {
                        caller,
                        route: ConnectionRoute::Mcp,
                        session_id: session_id.to_string(),
                        topic,
                        participants,
                        max_rounds,
                        chair_model,
                        summarizer_model,
                        allow_serial,
                        serial_time_budget_secs,
                        num_ctx,
                    })
                    .await
                {
                    Ok(ConveneOutcome::Started {
                        working_id,
                        serial_mode,
                        estimated_switches,
                    }) => mcp_tool_ok(
                        id,
                        json!({
                            "working_id": working_id,
                            "mode": "council",
                            "status": "queued",
                            "serial_mode": serial_mode,
                            "estimated_switches": estimated_switches
                        }),
                    ),
                    Ok(ConveneOutcome::SerialFallbackRequired {
                        estimated_switches,
                        message,
                    }) => mcp_tool_error(
                        id,
                        format!(
                            "serial_fallback_required (estimated_switches={estimated_switches}): {message}"
                        ),
                    ),
                    Err(e) => mcp_tool_error(id, e.to_string()),
                }
            } else {
                let model = args
                    .get("model")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&state.config.default_model)
                    .to_string();
                let depth_u64 = args.get("depth").and_then(|v| v.as_u64()).unwrap_or(3);
                let depth = u8::try_from(depth_u64).unwrap_or(0);
                let prompt = args
                    .get("prompt")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let max_tokens = args
                    .get("max_tokens")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u32::try_from(n).ok());
                let num_ctx = args.get("num_ctx").and_then(|v| v.as_u64());
                let continue_from = args
                    .get("continue_from")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.to_string());
                let idempotency_key = args
                    .get("idempotency_key")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string());

                if let Some(ref key) = idempotency_key {
                    if let Some(existing_id) = state
                        .job_manager
                        .lookup_idempotency_key(ConnectionRoute::Mcp, key)
                        .await
                    {
                        return mcp_tool_ok(
                            id,
                            json!({
                                "working_id": existing_id,
                                "status": "queued",
                                "deduplicated": true
                            }),
                        );
                    }
                }

                if prompt.trim().is_empty() && continue_from.is_none() {
                    return mcp_tool_error(id, "prompt は必須です".to_string());
                }

                match state
                    .runner
                    .submit_and_spawn(RunJobInput {
                        caller,
                        route: ConnectionRoute::Mcp,
                        session_id: session_id.to_string(),
                        model,
                        depth,
                        prompt,
                        max_tokens,
                        num_ctx,
                        continue_from,
                        auto_continue: false,
                        history: Vec::new(),
                    })
                    .await
                {
                    Ok(working_id) => {
                        if let Some(ref key) = idempotency_key {
                            state
                                .job_manager
                                .record_idempotency_key(ConnectionRoute::Mcp, key, &working_id)
                                .await;
                        }
                        mcp_tool_ok(
                            id,
                            json!({
                                "working_id": working_id,
                                "status": "queued"
                            }),
                        )
                    }
                    Err(e) => mcp_tool_error(id, e.to_string()),
                }
            }
        }
        "get_job_status" => {
            let Some(working_id) = args.get("working_id").and_then(|v| v.as_str()) else {
                return mcp_tool_error(id, "working_id は必須です".to_string());
            };
            let include_turns = args
                .get("include_turns")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if let Some(report) = state.council.get_report(working_id, include_turns).await {
                return mcp_tool_ok(id, json!(report));
            }
            match state.job_manager.get_job(working_id).await {
                Ok(job) => mcp_tool_ok(id, json!(job)),
                Err(e) => {
                    if state.job_manager.is_purged_expired(working_id).await {
                        mcp_tool_error(
                            id,
                            format!(
                                "expired: ジョブ '{working_id}' は保持期限切れのため破棄されました"
                            ),
                        )
                    } else {
                        mcp_tool_error(id, format!("not_found: {e}"))
                    }
                }
            }
        }
        "cancel_job" => {
            let Some(working_id) = args.get("working_id").and_then(|v| v.as_str()) else {
                return mcp_tool_error(id, "working_id は必須です".to_string());
            };
            let caller = args
                .get("caller")
                .and_then(|v| v.as_str())
                .unwrap_or("anonymous-agent");
            let supports_cancel = state.runner.backend_supports_cancel();

            match state
                .job_manager
                .request_cancel(
                    working_id,
                    ConnectionRoute::Mcp,
                    session_id,
                    caller,
                    supports_cancel,
                )
                .await
            {
                Ok((outcome, job)) => {
                    let ev_type = match outcome {
                        CancelOutcome::ImmediateCancelled => "cancelled",
                        CancelOutcome::CancelRequested => "cancel_requested",
                        CancelOutcome::UnknownStopAttempted => "unknown_stop_attempted",
                    };
                    state.publisher.publish(SupervisorEvent::basic(
                        ev_type,
                        &job.working_id,
                        job.status,
                        &job.model,
                        job.depth,
                    ));
                    mcp_tool_ok(
                        id,
                        json!({
                            "working_id": job.working_id,
                            "status": job.status,
                            "outcome": outcome,
                            "backend_stop": job.backend_stop
                        }),
                    )
                }
                Err(e) => mcp_tool_error(id, e.to_string()),
            }
        }
        "list_models" => {
            let snap = state.resource_manager.refresh_snapshot().await;
            let groups = state.resource_manager.list_models_by_backend().await;
            let models = state
                .capability
                .build_list_models_payload(&snap.loaded_models, &groups);
            mcp_tool_ok(id, json!({ "models": models }))
        }
        other => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code: -32602,
                message: format!("未知のツールです: {other}"),
            }),
        },
    }
}

/// MCP ツール成功レスポンスを組み立てる
fn mcp_tool_ok(id: Value, payload: Value) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: Some(json!({
            "content": [
                {
                    "type": "text",
                    "text": payload.to_string()
                }
            ],
            "isError": false
        })),
        error: None,
    }
}

/// MCP ツールエラーレスポンスを組み立てる
fn mcp_tool_error(id: Value, message: String) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: Some(json!({
            "content": [
                {
                    "type": "text",
                    "text": json!({ "error": message }).to_string()
                }
            ],
            "isError": true
        })),
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_プロトコルバージョンは既定2025_03_26で2024_11_05互換になること() {
        assert_eq!(negotiate_protocol_version(&json!({})), "2025-03-26");
        assert_eq!(
            negotiate_protocol_version(&json!({ "protocolVersion": "2025-03-26" })),
            "2025-03-26"
        );
        assert_eq!(
            negotiate_protocol_version(&json!({ "protocolVersion": "2025-06-18" })),
            "2025-03-26"
        );
        assert_eq!(
            negotiate_protocol_version(&json!({ "protocolVersion": "2024-11-05" })),
            "2024-11-05"
        );
    }
}
