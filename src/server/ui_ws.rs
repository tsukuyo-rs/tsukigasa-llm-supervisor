//! UI・監視ソフト向け WebSocket ＋ ローカル HTTP 窓口

use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, State,
    },
    http::{header, HeaderMap, StatusCode, Uri},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{watch, RwLock};
use uuid::Uuid;

use crate::adapter::llama_cpp::{probe_llama_cpp_paths, LlamaCppManagedAdapter};
use crate::adapter::storage::settings::{PersistedSettings, UserSettingsStore};
use crate::boundary::llm::LlmBackend;
use crate::error::SupervisorError;
use crate::server::security::{validate_host_header, validate_origin_header};
use crate::service::arbiter::Arbiter;
use crate::service::backend_router::BackendRouter;
use crate::service::capability::{CapabilityRegistry, DisplayNameMode, ThinkMode};
use crate::service::council::{ConveneOutcome, CouncilInput, CouncilParticipant, CouncilService};
use crate::service::event_publisher::{EventPublisher, SupervisorEvent};
use crate::service::job_manager::{CancelOutcome, ConnectionRoute, JobManager};
use crate::service::model_sync::{resolve_ollama_models_dir, sync_ollama_to_shared_with_names};
use crate::service::resource_manager::{ResourceManager, VramLoadStrategy};
use crate::service::runner::{InferenceRunner, RunJobInput};

/// UI / WebSocket 窓口の共有状態
#[derive(Clone)]
pub struct UiWsState {
    pub ui_port: u16,
    pub allowed_origins: Vec<String>,
    pub default_model: String,
    pub publisher: EventPublisher,
    pub job_manager: JobManager,
    pub runner: InferenceRunner,
    pub arbiter: Arbiter,
    pub resource_manager: ResourceManager,
    pub council: CouncilService,
    pub backend_supports_cancel: bool,
    pub backend: Arc<dyn LlmBackend>,
    pub backend_router: Arc<BackendRouter>,
    pub llama_cpp: Arc<LlamaCppManagedAdapter>,
    pub capability: CapabilityRegistry,
    pub settings_store: Arc<UserSettingsStore>,
    pub shared_models_dir: Arc<RwLock<Option<String>>>,
    pub ollama_models_dir: Arc<RwLock<Option<String>>>,
    pub shutdown_tx: watch::Sender<bool>,
}

/// 現在の手動設定一式を `UserSettingsStore`（所有者限定 JSON）へ永続化する
async fn persist_current_settings(state: &UiWsState) {
    let (manual_display_names, display_name_modes, manual_think_modes, manual_active_params) =
        state.capability.export_manual_settings();
    let log_opts = state.job_manager.get_log_options();
    let arb = state.arbiter.get_options().await;
    let lim = state.runner.get_limits().await;
    let retry_opts = state.runner.get_retry_options().await;
    let shared_models_dir = state.shared_models_dir.read().await.clone();
    let ollama_models_dir = state.ollama_models_dir.read().await.clone();
    let llama_cfg = state.llama_cpp.get_config().await;
    let load_opts = state.resource_manager.get_load_options().await;
    let model_kv_cache_caps = state.capability.export_kv_cache_caps();
    let backend_quant_settings = state.capability.export_backend_quant_settings();
    let model_quant_caps = state.capability.export_model_quant_caps();

    let (default_num_ctx, auto_ctx_expand) = state.resource_manager.get_ctx_options();
    let snap = PersistedSettings {
        v: 1,
        active_backend: Some(state.backend_router.active_backend()),
        manual_display_names,
        display_name_modes,
        manual_think_modes,
        manual_active_params,
        record_transcript: Some(log_opts.record_transcript),
        privacy_mask_record: Some(log_opts.privacy_mask_record),
        privacy_mask_export: Some(log_opts.privacy_mask_export),
        max_log_file_mb: Some(log_opts.max_log_file_mb),
        rescue_wait_ui_secs: Some(arb.rescue_wait_ui_secs),
        rescue_wait_agent_secs: Some(arb.rescue_wait_agent_secs),
        rescue_max_deferrals: Some(arb.rescue_max_deferrals),
        max_same_model_streak: Some(arb.max_same_model_streak),
        max_job_exec_secs: Some(lim.max_job_exec_secs),
        max_job_output_kib: Some(lim.max_job_output_kib),
        shared_models_dir,
        ollama_models_dir,
        llama_server_path: llama_cfg.binary_path,
        llama_cpp_dll_dir: llama_cfg.dll_dir,
        llama_cpp_port: Some(llama_cfg.port),
        llama_cpp_ngl: Some(llama_cfg.n_gpu_layers),
        allow_multi_model_load: Some(load_opts.allow_multi_model_load),
        max_loaded_models_mode: Some(
            if load_opts.max_loaded_models.is_some() {
                "fixed"
            } else {
                "auto"
            }
            .to_string(),
        ),
        max_loaded_models: load_opts.max_loaded_models,
        load_strategy: Some(load_opts.strategy.as_str().to_string()),
        enable_ram_swap: Some(load_opts.enable_ram_swap),
        ram_swap_budget_mode: Some(load_opts.ram_swap_budget_mode.clone()),
        ram_swap_budget_offset_gb: Some(load_opts.ram_swap_budget_offset_gb),
        ram_swap_budget_gb: load_opts.ram_swap_budget_gb,
        council_ram_warmup: Some(load_opts.council_ram_warmup),
        llama_offload_mode: Some(llama_cfg.offload_mode),
        llama_flash_attn: Some(llama_cfg.flash_attn),
        llama_moe_cache_mode: Some(llama_cfg.moe_cache_mode),
        llama_moe_cache_mib: llama_cfg.moe_cache_mib,
        default_num_ctx: Some(default_num_ctx),
        auto_ctx_expand: Some(auto_ctx_expand),
        llama_threads: llama_cfg.threads,
        kv_cache_type: Some(llama_cfg.kv_cache_type),
        model_kv_cache_caps,
        backend_quant_settings,
        model_quant_caps,
        experimental_auto_retry_on_low_entropy: Some(
            retry_opts.experimental_auto_retry_on_low_entropy,
        ),
        experimental_auto_retry_max: Some(retry_opts.experimental_auto_retry_max),
    };
    if let Err(e) = state.settings_store.save(&snap) {
        eprintln!("[WARN] 手動設定の永続化保存に失敗しました: {e}");
    }
}

/// UI / WebSocket 窓口用のルーターを構築する
pub fn router(state: UiWsState) -> Router {
    Router::new()
        .route("/", get(handle_index))
        .route("/health", get(handle_health))
        .route("/api/shutdown", post(handle_shutdown))
        .route("/api/jobs", get(handle_list_jobs).post(handle_submit_ui_job))
        .route("/api/jobs/:working_id", get(handle_get_job))
        .route("/api/jobs/:working_id/cancel", post(handle_cancel_job))
        .route("/api/jobs/:working_id/retry", post(handle_retry_job))
        .route("/api/alerts", get(handle_get_alerts))
        .route("/api/council", post(handle_convene_council))
        .route("/api/council/:working_id", get(handle_get_council))
        .route("/api/queue", get(handle_get_queue))
        .route("/api/queue/:working_id/priority", post(handle_update_priority))
        .route("/api/resources", get(handle_get_resources))
        .route("/api/models", get(handle_list_models_by_backend))
        .route("/api/models/capabilities", get(handle_list_model_capabilities))
        .route("/api/models/think_mode", post(handle_set_model_think_mode))
        .route("/api/models/display_name", post(handle_set_model_display_name))
        .route("/api/models/active_params", post(handle_set_model_active_params))
        .route("/api/models/detect_think", post(handle_detect_model_think))
        .route("/api/models/preload", post(handle_preload_model))
        .route("/api/models/unload", post(handle_unload_model))
        .route("/api/models/unload_all", post(handle_unload_all_models))
        .route("/api/models/ram_preload", post(handle_ram_preload_model))
        .route("/api/models/ram_unload", post(handle_ram_unload_model))
        .route("/api/models/ram_unload_all", post(handle_ram_unload_all_models))
        .route("/api/models/sync", post(handle_sync_models))
        .route("/api/models/import_gguf", post(handle_import_gguf))
        .route("/api/system/pick_folder", post(handle_pick_folder))
        .route("/api/system/pick_file", post(handle_pick_file))
        .route("/api/system/probe_llama_cpp", post(handle_probe_llama_cpp))
        .route("/api/options", get(handle_get_options).post(handle_set_options))
        .route("/api/logs/export", get(handle_export_logs))
        .route("/api/logs/reset", post(handle_reset_logs))
        .route("/ws", get(handle_ws_upgrade))
        .with_state(state)
}

/// 本体内蔵ブラウザ監視 UI（HTML）を配信する
async fn handle_index(State(state): State<UiWsState>, headers: HeaderMap) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        Html(include_str!(concat!(env!("OUT_DIR"), "/index.html"))),
    )
        .into_response()
}

/// ヘルスチェック
async fn handle_health(State(state): State<UiWsState>, headers: HeaderMap) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    let version_info = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "profile": env!("SUPERVISOR_BUILD_PROFILE"),
        "git_commit": env!("SUPERVISOR_GIT_COMMIT"),
        "api_version": 1
    });
    Json(json!({ "status": "ok", "v": 1, "version_info": version_info })).into_response()
}

/// クエリ文字列に `refresh=1` / `refresh=true` / `force=1` が含まれるか判定する
fn has_refresh_query(uri: &axum::http::Uri) -> bool {
    let Some(q) = uri.query() else {
        return false;
    };
    q.split('&').any(|pair| {
        if let Some((k, v)) = pair.split_once('=') {
            matches!(k, "refresh" | "force")
                && matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes")
        } else {
            false
        }
    })
}

/// モデル別 Capability 一覧（ロード状態・思考対応・判定区分）取得
async fn handle_list_model_capabilities(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }
    let force = has_refresh_query(&uri);
    let snap = if force {
        state.resource_manager.refresh_snapshot().await
    } else {
        state.resource_manager.latest_or_refresh_snapshot().await
    };
    let groups = if force {
        state.resource_manager.list_models_by_backend_fresh().await
    } else {
        state.resource_manager.list_models_by_backend().await
    };
    // llama-cpp の共有 .gguf はキャッシュ済みメタデータから即時反映（未変更時はディスク I/O なし）
    for g in &groups {
        if g.backend == "llama-cpp" {
            for m in &g.models {
                let target = format!("llama-cpp:{m}");
                let meta = state.backend.detect_model_metadata(&target).await;
                state.capability.record_detected_metadata(&target, &meta);
            }
        }
    }
    let models = state
        .capability
        .build_list_models_payload(&snap.loaded_models, &groups);
    Json(json!({ "v": 1, "models": models })).into_response()
}

/// 個別モデルの思考制御（`think_mode`）手動上書き・解除
#[derive(Debug, Deserialize)]
struct SetThinkModeBody {
    model: String,
    think_mode: String,
}

async fn handle_set_model_think_mode(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Json(body): Json<SetThinkModeBody>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    let mode_opt = match body.think_mode.trim().to_ascii_lowercase().as_str() {
        "auto" => None,
        "none" => Some(ThinkMode::None),
        "bool" => Some(ThinkMode::Bool),
        "level" => Some(ThinkMode::Level),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "think_mode は auto / none / bool / level を指定してください" })),
            )
                .into_response();
        }
    };
    state
        .capability
        .set_manual_think_mode(&body.model, mode_opt);
    persist_current_settings(&state).await;
    Json(json!({
        "v": 1,
        "model": body.model,
        "think_mode": body.think_mode
    }))
    .into_response()
}

/// UI オプションから個別モデルの表示名モード（自動 / デフォルト / 手動）を設定する
#[derive(Debug, Deserialize)]
struct SetDisplayNameBody {
    model: String,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
}

async fn handle_set_model_display_name(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Json(body): Json<SetDisplayNameBody>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }
    if body.model.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "model は必須です" })),
        )
            .into_response();
    }
    let normalized = body
        .display_name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mode = if let Some(ref m_str) = body.mode {
        match DisplayNameMode::from_str_opt(Some(m_str.as_str())) {
            Some(m) => m,
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "mode は auto / default / manual のいずれかを指定してください" })),
                )
                    .into_response();
            }
        }
    } else if normalized.is_some() {
        DisplayNameMode::Manual
    } else {
        DisplayNameMode::Auto
    };
    let (value, source) = state
        .capability
        .set_display_name(&body.model, mode, normalized);
    persist_current_settings(&state).await;
    Json(json!({
        "v": 1,
        "model": body.model,
        "display_name": value,
        "source": source
    }))
    .into_response()
}

/// UI オプションから個別モデルの MoE アクティブパラメータを手動設定する（空文字または null で自動検出へ復帰）
#[derive(Debug, Deserialize)]
struct SetActiveParamsBody {
    model: String,
    #[serde(default)]
    active_params: Option<String>,
}

async fn handle_set_model_active_params(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Json(body): Json<SetActiveParamsBody>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }
    if body.model.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "model は必須です" })),
        )
            .into_response();
    }
    let (active_params, source) = state
        .capability
        .set_manual_active_params(&body.model, body.active_params);
    persist_current_settings(&state).await;
    Json(json!({
        "v": 1,
        "model": body.model,
        "active_params": active_params,
        "source": source
    }))
    .into_response()
}

/// バックエンド境界経由でのモデル思考対応再検出（Ollama は `/api/show`）
#[derive(Debug, Deserialize)]
struct DetectThinkBody {
    #[serde(default)]
    backend: Option<String>,
    model: String,
}

async fn handle_detect_model_think(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Json(body): Json<DetectThinkBody>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    let target = match body.backend.filter(|s| !s.trim().is_empty()) {
        Some(b) if !body.model.starts_with(&format!("{b}:")) => format!("{b}:{}", body.model),
        _ => body.model.clone(),
    };
    state.capability.clear_detected_think_mode(&target);
    let meta = state.backend.detect_model_metadata(&target).await;
    state.capability.record_detected_metadata(&target, &meta);
    let (detected, mode_str) = if let Some(ref tm) = meta.detected_think_mode {
        (Some(tm != "none"), tm.as_str())
    } else {
        let det = state.backend.detect_thinking_capability(&target).await;
        let m = match det {
            Some(true) => {
                state
                    .capability
                    .record_detected_think_mode(&target, ThinkMode::Bool);
                "bool"
            }
            Some(false) => {
                state
                    .capability
                    .record_detected_think_mode(&target, ThinkMode::None);
                "none"
            }
            None => "unknown",
        };
        (det, m)
    };
    Json(json!({
        "v": 1,
        "model": body.model,
        "detected": detected,
        "think_mode": mode_str,
        "quantization": meta.quantization_level,
        "is_moe": meta.is_moe,
        "active_params": meta.active_params
    }))
    .into_response()
}

/// ログ記録・プライバシー保護・調停飢餓管理オプション取得
async fn handle_get_options(State(state): State<UiWsState>, headers: HeaderMap) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }
    let options = state.job_manager.get_log_options();
    let arbiter = state.arbiter.get_options().await;
    let limits = state.runner.get_limits().await;
    let retry_options = state.runner.get_retry_options().await;
    let active_backend = state.backend_router.active_backend();
    let registered_backends = state.backend_router.registered_backends();
    let shared_models_dir = state.shared_models_dir.read().await.clone();
    let ollama_models_dir = state.ollama_models_dir.read().await.clone();
    let ollama_detected_dir =
        resolve_ollama_models_dir(ollama_models_dir.as_deref()).map(|p| p.display().to_string());
    let ollama_detected = ollama_detected_dir.is_some();
    let llama_cfg = state.llama_cpp.get_config().await;
    let llama_running = state.llama_cpp.running_model().await;
    let (llama_detected_path, llama_detected_dll_dir) = probe_llama_cpp_paths(
        llama_cfg.binary_path.as_deref(),
        llama_cfg.dll_dir.as_deref(),
    );
    let resource_load = state.resource_manager.get_load_options().await;
    let ram_swap_effective_budget_bytes = state.llama_cpp.effective_ram_swap_budget_bytes().await;
    let mut resource_load_json = serde_json::to_value(&resource_load).unwrap_or_else(|_| json!({}));
    if let Some(obj) = resource_load_json.as_object_mut() {
        obj.insert(
            "ram_swap_effective_budget_gb".to_string(),
            json!((ram_swap_effective_budget_bytes as f64 / (1024.0 * 1024.0 * 1024.0) * 10.0).round() / 10.0),
        );
    }
    let backend_quant_catalog = crate::service::capability::backend_quant_catalog();
    let backend_quant_settings = state.capability.export_backend_quant_settings();
    let version_info = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "profile": env!("SUPERVISOR_BUILD_PROFILE"),
        "git_commit": env!("SUPERVISOR_GIT_COMMIT"),
        "api_version": 1
    });
    Json(json!({
        "v": 1,
        "version_info": version_info,
        "options": options,
        "arbiter": arbiter,
        "limits": limits,
        "retry_options": retry_options,
        "resource_load": resource_load_json,
        "active_backend": active_backend,
        "registered_backends": registered_backends,
        "shared_models_dir": shared_models_dir,
        "ollama_models_dir": ollama_models_dir,
        "ollama_detected": ollama_detected,
        "ollama_detected_dir": ollama_detected_dir,
        "llama_server_path": llama_cfg.binary_path,
        "llama_server_detected_path": llama_detected_path,
        "llama_cpp_dll_dir": llama_cfg.dll_dir,
        "llama_cpp_detected_dll_dir": llama_detected_dll_dir,
        "llama_cpp_port": llama_cfg.port,
        "llama_cpp_ngl": llama_cfg.n_gpu_layers,
        "llama_offload_mode": llama_cfg.offload_mode,
        "llama_flash_attn": llama_cfg.flash_attn,
        "llama_moe_cache_mode": llama_cfg.moe_cache_mode,
        "llama_moe_cache_mib": llama_cfg.moe_cache_mib,
        "default_num_ctx": state.resource_manager.get_ctx_options().0,
        "auto_ctx_expand": state.resource_manager.get_ctx_options().1,
        "llama_threads": llama_cfg.threads,
        "kv_cache_type": llama_cfg.kv_cache_type,
        "backend_quant_catalog": backend_quant_catalog,
        "backend_quant_settings": backend_quant_settings,
        "llama_cpp_running_model": llama_running
    }))
    .into_response()
}

/// ログ記録・プライバシー保護・調停飢餓管理・実行上限・バックエンド選択オプション更新
#[derive(Debug, Deserialize)]
struct SetOptionsBody {
    #[serde(default)]
    record_transcript: Option<bool>,
    #[serde(default)]
    privacy_mask_record: Option<bool>,
    #[serde(default)]
    privacy_mask_export: Option<bool>,
    #[serde(default)]
    max_log_file_mb: Option<u64>,
    #[serde(default)]
    rescue_wait_ui_secs: Option<u64>,
    #[serde(default)]
    rescue_wait_agent_secs: Option<u64>,
    #[serde(default)]
    rescue_max_deferrals: Option<usize>,
    #[serde(default)]
    max_same_model_streak: Option<usize>,
    #[serde(default)]
    max_job_exec_secs: Option<u64>,
    #[serde(default)]
    max_job_output_kib: Option<usize>,
    #[serde(default)]
    active_backend: Option<String>,
    #[serde(default)]
    shared_models_dir: Option<String>,
    #[serde(default)]
    ollama_models_dir: Option<String>,
    #[serde(default)]
    llama_server_path: Option<String>,
    #[serde(default)]
    llama_cpp_dll_dir: Option<String>,
    #[serde(default)]
    llama_cpp_port: Option<u16>,
    #[serde(default)]
    llama_cpp_ngl: Option<u32>,
    #[serde(default)]
    allow_multi_model_load: Option<bool>,
    #[serde(default)]
    enable_ram_swap: Option<bool>,
    #[serde(default)]
    load_strategy: Option<String>,
    #[serde(default)]
    max_loaded_models_mode: Option<String>,
    #[serde(default)]
    max_loaded_models: Option<usize>,
    #[serde(default)]
    ram_swap_budget_mode: Option<String>,
    #[serde(default)]
    ram_swap_budget_offset_gb: Option<i64>,
    #[serde(default)]
    ram_swap_budget_gb: Option<u64>,
    #[serde(default)]
    council_ram_warmup: Option<bool>,
    #[serde(default)]
    llama_offload_mode: Option<String>,
    #[serde(default)]
    llama_flash_attn: Option<bool>,
    #[serde(default)]
    llama_moe_cache_mode: Option<String>,
    #[serde(default)]
    llama_moe_cache_mib: Option<u32>,
    #[serde(default)]
    default_num_ctx: Option<u64>,
    #[serde(default)]
    auto_ctx_expand: Option<bool>,
    /// `llama.cpp` CPU スレッド数（0 で自動へ戻す、1..=128 で手動指定）
    #[serde(default)]
    llama_threads: Option<u32>,
    #[serde(default)]
    kv_cache_type: Option<String>,
    /// バックエンド別・項目別の量子化設定更新（`backend -> item_key -> value`）
    #[serde(default)]
    backend_quant_settings: Option<std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>>,
    /// [実験的] 低エントロピー検知時に自動でリトライするか
    #[serde(default)]
    experimental_auto_retry_on_low_entropy: Option<bool>,
    /// [実験的] 低エントロピー自動リトライの最大回数（1〜3）
    #[serde(default)]
    experimental_auto_retry_max: Option<u32>,
}

async fn handle_set_options(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Json(body): Json<SetOptionsBody>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }
    if let Some(ref ab) = body.active_backend {
        if let Err(e) = state.backend_router.set_active_backend(ab) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }
    let arbiter = match state
        .arbiter
        .set_options(
            body.rescue_wait_ui_secs,
            body.rescue_wait_agent_secs,
            body.rescue_max_deferrals,
            body.max_same_model_streak,
        )
        .await
    {
        Ok(a) => a,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    if let Some(mb) = body.max_log_file_mb {
        if let Err(e) = state.job_manager.set_max_log_file_mb(mb) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }
    let limits = match state
        .runner
        .set_limits(body.max_job_exec_secs, body.max_job_output_kib)
        .await
    {
        Ok(l) => l,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    let retry_options = match state
        .runner
        .set_retry_options(
            body.experimental_auto_retry_on_low_entropy,
            body.experimental_auto_retry_max,
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    let shared_dir_update = body.shared_models_dir.as_ref().map(|sd| {
        let norm = sd.trim().to_string();
        if norm.is_empty() {
            None
        } else {
            Some(norm)
        }
    });
    let llama_bin_update = body.llama_server_path.as_ref().map(|bp| {
        let norm = bp.trim().to_string();
        if norm.is_empty() {
            None
        } else {
            Some(norm)
        }
    });
    let llama_dll_update = body.llama_cpp_dll_dir.as_ref().map(|dd| {
        let norm = dd.trim().to_string();
        if norm.is_empty() {
            None
        } else {
            Some(norm)
        }
    });
    // バックエンド別・項目別の量子化設定を検証して CapabilityRegistry へ反映
    let mut llama_kv_k_update: Option<String> = None;
    let mut llama_kv_v_update: Option<String> = None;
    if let Some(ref bq_map) = body.backend_quant_settings {
        for (backend_name, items) in bq_map {
            for (item_key, value) in items {
                match state
                    .capability
                    .set_backend_quant_setting(backend_name, item_key, value)
                {
                    Ok(norm) => {
                        if backend_name.eq_ignore_ascii_case("llama-cpp") {
                            if item_key.eq_ignore_ascii_case("kv_cache_k") {
                                llama_kv_k_update = Some(norm);
                            } else if item_key.eq_ignore_ascii_case("kv_cache_v") {
                                llama_kv_v_update = Some(norm);
                            }
                        }
                    }
                    Err(e) => {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "error": e.to_string() })),
                        )
                            .into_response();
                    }
                }
            }
        }
    }
    if let Some(ref legacy_kv) = body.kv_cache_type {
        if llama_kv_k_update.is_none() {
            let _ = state
                .capability
                .set_backend_quant_setting("llama-cpp", "kv_cache_k", legacy_kv);
        }
        if llama_kv_v_update.is_none() {
            let _ = state
                .capability
                .set_backend_quant_setting("llama-cpp", "kv_cache_v", legacy_kv);
        }
    }

    let mut llama_cfg = match state
        .llama_cpp
        .update_config(
            llama_bin_update,
            llama_dll_update,
            body.llama_cpp_port,
            body.llama_cpp_ngl,
            shared_dir_update.clone(),
            body.llama_offload_mode,
            body.llama_flash_attn,
            body.kv_cache_type,
            llama_kv_k_update,
            llama_kv_v_update,
        )
        .await
    {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    if body.llama_moe_cache_mode.is_some() || body.llama_moe_cache_mib.is_some() {
        match state
            .llama_cpp
            .update_moe_cache(body.llama_moe_cache_mode, body.llama_moe_cache_mib)
            .await
        {
            Ok(c) => llama_cfg = c,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response();
            }
        }
    }
    if body.default_num_ctx.is_some() || body.auto_ctx_expand.is_some() {
        if let Err(e) = state
            .resource_manager
            .set_ctx_options(body.default_num_ctx, body.auto_ctx_expand)
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }
    if body.default_num_ctx.is_some() || body.llama_threads.is_some() {
        let th_update = body
            .llama_threads
            .map(|n| if n == 0 { None } else { Some(n) });
        match state
            .llama_cpp
            .update_ctx_and_threads(body.default_num_ctx, th_update)
            .await
        {
            Ok(c) => llama_cfg = c,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response();
            }
        }
    }
    if let Some(sd) = shared_dir_update {
        *state.shared_models_dir.write().await = sd;
    }
    if let Some(od) = body.ollama_models_dir {
        let norm = od.trim().to_string();
        *state.ollama_models_dir.write().await = if norm.is_empty() { None } else { Some(norm) };
    }
    let strategy_update = match body.load_strategy.as_deref() {
        Some(s) => match VramLoadStrategy::from_str_opt(Some(s)) {
            Some(st) => Some(st),
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("load_strategy は single / vram_multi / ram_swap を指定してください: {s}") })),
                )
                    .into_response();
            }
        },
        None => None,
    };
    let max_loaded_update = match body.max_loaded_models_mode.as_deref() {
        Some("auto") => Some(None),
        Some("fixed") => Some(body.max_loaded_models),
        Some(other) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("max_loaded_models_mode は auto / fixed を指定してください: {other}") })),
            )
                .into_response();
        }
        None => body.max_loaded_models.map(Some),
    };
    let (ram_budget_mode_update, ram_budget_update) = match body.ram_swap_budget_mode.as_deref() {
        Some("auto") => (
            Some(crate::service::resource_manager::RamSwapBudgetMode::Auto),
            Some(None),
        ),
        Some("auto_offset") => (
            Some(crate::service::resource_manager::RamSwapBudgetMode::AutoOffset),
            Some(None),
        ),
        Some("fixed") => (
            Some(crate::service::resource_manager::RamSwapBudgetMode::Fixed),
            Some(body.ram_swap_budget_gb),
        ),
        Some(other) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("ram_swap_budget_mode は auto / auto_offset / fixed を指定してください: {other}") })),
            )
                .into_response();
        }
        None => (None, body.ram_swap_budget_gb.map(Some)),
    };
    if strategy_update.is_some()
        || body.allow_multi_model_load.is_some()
        || body.enable_ram_swap.is_some()
        || max_loaded_update.is_some()
        || ram_budget_update.is_some()
        || body.council_ram_warmup.is_some()
    {
        if let Err(e) = state
            .resource_manager
            .set_load_options(
                strategy_update,
                body.allow_multi_model_load,
                max_loaded_update,
                body.enable_ram_swap,
                ram_budget_update,
                body.council_ram_warmup,
            )
            .await
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }
    if ram_budget_mode_update.is_some() || body.ram_swap_budget_offset_gb.is_some() {
        if let Err(e) = state
            .resource_manager
            .set_ram_swap_budget_mode(ram_budget_mode_update, body.ram_swap_budget_offset_gb)
            .await
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }
    let options = state.job_manager.set_log_options(
        body.record_transcript,
        body.privacy_mask_record,
        body.privacy_mask_export,
    );
    persist_current_settings(&state).await;
    // 設定変更時はモデル一覧キャッシュを即時無効化する
    state.resource_manager.invalidate_models_cache().await;

    let active_backend = state.backend_router.active_backend();
    let registered_backends = state.backend_router.registered_backends();
    let shared_models_dir = state.shared_models_dir.read().await.clone();
    let ollama_models_dir = state.ollama_models_dir.read().await.clone();
    let ollama_detected_dir =
        resolve_ollama_models_dir(ollama_models_dir.as_deref()).map(|p| p.display().to_string());
    let ollama_detected = ollama_detected_dir.is_some();
    let llama_running = state.llama_cpp.running_model().await;
    let (llama_detected_path, llama_detected_dll_dir) = probe_llama_cpp_paths(
        llama_cfg.binary_path.as_deref(),
        llama_cfg.dll_dir.as_deref(),
    );
    let resource_load = state.resource_manager.get_load_options().await;
    // Router モードの --models-max を VRAM 複数ロード設定に同期する
    let next_models_max = if resource_load.allow_multi_model_load {
        resource_load.max_loaded_models.unwrap_or(2).clamp(1, 8)
    } else {
        1
    };
    state.llama_cpp.set_models_max(next_models_max).await;
    state
        .llama_cpp
        .set_ram_swap_options(
            resource_load.enable_ram_swap,
            &resource_load.ram_swap_budget_mode,
            resource_load.ram_swap_budget_offset_gb,
            resource_load.ram_swap_budget_gb,
        )
        .await;
    let ram_swap_effective_budget_bytes = state.llama_cpp.effective_ram_swap_budget_bytes().await;
    let mut resource_load_json = serde_json::to_value(&resource_load).unwrap_or_else(|_| json!({}));
    if let Some(obj) = resource_load_json.as_object_mut() {
        obj.insert(
            "ram_swap_effective_budget_gb".to_string(),
            json!((ram_swap_effective_budget_bytes as f64 / (1024.0 * 1024.0 * 1024.0) * 10.0).round() / 10.0),
        );
    }
    let backend_quant_catalog = crate::service::capability::backend_quant_catalog();
    let backend_quant_settings = state.capability.export_backend_quant_settings();
    let version_info = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "profile": env!("SUPERVISOR_BUILD_PROFILE"),
        "git_commit": env!("SUPERVISOR_GIT_COMMIT"),
        "api_version": 1
    });
    Json(json!({
        "v": 1,
        "version_info": version_info,
        "options": options,
        "arbiter": arbiter,
        "limits": limits,
        "retry_options": retry_options,
        "resource_load": resource_load_json,
        "active_backend": active_backend,
        "registered_backends": registered_backends,
        "shared_models_dir": shared_models_dir,
        "ollama_models_dir": ollama_models_dir,
        "ollama_detected": ollama_detected,
        "ollama_detected_dir": ollama_detected_dir,
        "llama_server_path": llama_cfg.binary_path,
        "llama_server_detected_path": llama_detected_path,
        "llama_cpp_dll_dir": llama_cfg.dll_dir,
        "llama_cpp_detected_dll_dir": llama_detected_dll_dir,
        "llama_cpp_port": llama_cfg.port,
        "llama_cpp_ngl": llama_cfg.n_gpu_layers,
        "llama_offload_mode": llama_cfg.offload_mode,
        "llama_flash_attn": llama_cfg.flash_attn,
        "llama_moe_cache_mode": llama_cfg.moe_cache_mode,
        "llama_moe_cache_mib": llama_cfg.moe_cache_mib,
        "default_num_ctx": state.resource_manager.get_ctx_options().0,
        "auto_ctx_expand": state.resource_manager.get_ctx_options().1,
        "llama_threads": llama_cfg.threads,
        "kv_cache_type": llama_cfg.kv_cache_type,
        "backend_quant_catalog": backend_quant_catalog,
        "backend_quant_settings": backend_quant_settings,
        "llama_cpp_running_model": llama_running
    }))
    .into_response()
}

/// Ollama → 共有フォルダへのハードリンクモデル同期（ドライラン対応）
#[derive(Debug, Deserialize)]
struct SyncModelsBody {
    #[serde(default)]
    shared_models_dir: Option<String>,
    #[serde(default)]
    ollama_models_dir: Option<String>,
    #[serde(default)]
    dry_run: bool,
}

async fn handle_sync_models(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Json(body): Json<SyncModelsBody>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    let shared_dir = body
        .shared_models_dir
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            state
                .shared_models_dir
                .try_read()
                .ok()
                .and_then(|g| g.clone())
                .filter(|s| !s.trim().is_empty())
        });
    if shared_dir.is_none() && !body.dry_run {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "共有モデルフォルダ（shared_models_dir）を設定または指定してください" })),
        )
            .into_response();
    }
    let ollama_dir = body
        .ollama_models_dir
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            // 同期時に未指定なら保存済みの上書き設定を使用
            state.ollama_models_dir.try_read().ok().and_then(|g| g.clone())
        });

    let shared_path = shared_dir.as_ref().map(PathBuf::from);
    let resolver = |model_id: &str| state.capability.resolve_display_name(model_id).0;
    match sync_ollama_to_shared_with_names(
        ollama_dir.as_deref(),
        shared_path.as_deref(),
        body.dry_run,
        Some(&resolver),
    ) {
        Ok(report) => {
            // 実同期成功時は共有フォルダ設定も最新化して即座に llama-cpp から認識できるようにする
            if !body.dry_run {
                if let Some(ref sd) = shared_dir {
                    *state.shared_models_dir.write().await = Some(sd.clone());
                    let _ = state
                        .llama_cpp
                        .update_config(None, None, None, None, Some(Some(sd.clone())), None, None, None, None, None)
                        .await;
                    persist_current_settings(&state).await;
                }
                state.resource_manager.invalidate_models_cache().await;
            }
            Json(json!({ "v": 1, "report": report })).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// OS ネイティブのフォルダ選択ダイアログを表示し、選択された絶対パスを返す
#[derive(Debug, Deserialize)]
struct PickFolderBody {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    initial_dir: Option<String>,
}

async fn handle_pick_folder(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Json(body): Json<PickFolderBody>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    #[cfg(windows)]
    {
        let title = body
            .title
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "フォルダを選択してください".to_string());
        let initial_dir = body
            .initial_dir
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && std::path::Path::new(s).is_dir())
            .unwrap_or_default();

        // 文字列は環境変数経由で渡し、PowerShell インジェクションを完全に防ぐ
        let ps_script = r#"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Add-Type -AssemblyName System.Windows.Forms
$dlg = New-Object System.Windows.Forms.FolderBrowserDialog
$dlg.Description = $env:SUPERVISOR_PICK_TITLE
$dlg.ShowNewFolderButton = $true
if ($env:SUPERVISOR_PICK_INIT -and (Test-Path -LiteralPath $env:SUPERVISOR_PICK_INIT)) {
    $dlg.SelectedPath = $env:SUPERVISOR_PICK_INIT
}
$owner = New-Object System.Windows.Forms.Form
$owner.TopMost = $true
$owner.StartPosition = [System.Windows.Forms.FormStartPosition]::CenterScreen
$owner.Width = 0
$owner.Height = 0
$result = $dlg.ShowDialog($owner)
$owner.Dispose()
if ($result -eq [System.Windows.Forms.DialogResult]::OK) {
    Write-Output $dlg.SelectedPath
}
"#;
        let output = tokio::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-STA",
                "-Command",
                ps_script,
            ])
            .env("SUPERVISOR_PICK_TITLE", title)
            .env("SUPERVISOR_PICK_INIT", initial_dir)
            .output()
            .await;

        match output {
            Ok(out) if out.status.success() => {
                let selected = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if selected.is_empty() {
                    Json(json!({ "v": 1, "cancelled": true, "path": null })).into_response()
                } else {
                    Json(json!({ "v": 1, "cancelled": false, "path": selected })).into_response()
                }
            }
            Ok(out) => {
                let err_msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("フォルダ選択ダイアログの起動に失敗しました: {err_msg}") })),
                )
                    .into_response()
            }
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("PowerShell 起動に失敗しました: {e}") })),
            )
                .into_response(),
        }
    }

    #[cfg(not(windows))]
    {
        let _ = body;
        (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({ "error": "この OS ではフォルダ選択ダイアログ API に未対応です。パスを直接入力してください。" })),
        )
            .into_response()
    }
}

/// OS ネイティブのファイル選択ダイアログを表示し、選択された実行ファイル等の絶対パスを返す
#[derive(Debug, Deserialize)]
struct PickFileBody {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    initial_dir: Option<String>,
    #[serde(default)]
    filter: Option<String>,
}

async fn handle_pick_file(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Json(body): Json<PickFileBody>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    #[cfg(windows)]
    {
        let title = body
            .title
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "ファイルを選択してください".to_string());
        let initial_dir = body
            .initial_dir
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .and_then(|s| {
                let p = std::path::Path::new(&s);
                if p.is_dir() {
                    Some(s)
                } else {
                    p.parent()
                        .filter(|pr| pr.is_dir())
                        .map(|pr| pr.display().to_string())
                }
            })
            .unwrap_or_default();
        let filter = body
            .filter
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "実行ファイル (*.exe)|*.exe|すべてのファイル (*.*)|*.*".to_string());

        let ps_script = r#"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Add-Type -AssemblyName System.Windows.Forms
$dlg = New-Object System.Windows.Forms.OpenFileDialog
$dlg.Title = $env:SUPERVISOR_PICK_TITLE
$dlg.Filter = $env:SUPERVISOR_PICK_FILTER
if ($env:SUPERVISOR_PICK_INIT -and (Test-Path -LiteralPath $env:SUPERVISOR_PICK_INIT)) {
    $dlg.InitialDirectory = $env:SUPERVISOR_PICK_INIT
}
$owner = New-Object System.Windows.Forms.Form
$owner.TopMost = $true
$owner.StartPosition = [System.Windows.Forms.FormStartPosition]::CenterScreen
$owner.Width = 0
$owner.Height = 0
$result = $dlg.ShowDialog($owner)
$owner.Dispose()
if ($result -eq [System.Windows.Forms.DialogResult]::OK) {
    Write-Output $dlg.FileName
}
"#;
        let output = tokio::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", ps_script])
            .env("SUPERVISOR_PICK_TITLE", title)
            .env("SUPERVISOR_PICK_INIT", initial_dir)
            .env("SUPERVISOR_PICK_FILTER", filter)
            .output()
            .await;

        match output {
            Ok(out) if out.status.success() => {
                let selected = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if selected.is_empty() {
                    Json(json!({ "v": 1, "cancelled": true, "path": null })).into_response()
                } else {
                    Json(json!({ "v": 1, "cancelled": false, "path": selected })).into_response()
                }
            }
            Ok(out) => {
                let err_msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("ファイル選択ダイアログの起動に失敗しました: {err_msg}") })),
                )
                    .into_response()
            }
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("PowerShell 起動に失敗しました: {e}") })),
            )
                .into_response(),
        }
    }

    #[cfg(not(windows))]
    {
        let _ = body;
        (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({ "error": "この OS ではファイル選択ダイアログ API に未対応です。パスを直接入力してください。" })),
        )
            .into_response()
    }
}

/// 選択したフォルダ配下から `llama-server` と `cudart` DLL フォルダを即時プローブ検出する
#[derive(Debug, Deserialize)]
struct ProbeLlamaBody {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    dll_dir: Option<String>,
}

async fn handle_probe_llama_cpp(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Json(body): Json<ProbeLlamaBody>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    let (binary_path, dll_dir) =
        probe_llama_cpp_paths(body.path.as_deref(), body.dll_dir.as_deref());
    let detected = binary_path.is_some();
    Json(json!({
        "v": 1,
        "detected": detected,
        "binary_path": binary_path,
        "dll_dir": dll_dir
    }))
    .into_response()
}

/// ログエクスポート（`?scope=journal|transcript&privacy=true|false&format=jsonl|csv`）
async fn handle_export_logs(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    let mut scope = "journal".to_string();
    let mut privacy = state.job_manager.get_log_options().privacy_mask_export;
    let mut format = "jsonl".to_string();
    if let Some(q) = uri.query() {
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "scope" {
                    scope = v.to_string();
                } else if k == "privacy" {
                    privacy = matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
                } else if k == "format" {
                    format = v.to_ascii_lowercase();
                }
            }
        }
    }

    match state.job_manager.export_log_jsonl(&scope, privacy).await {
        Ok(content) => {
            let is_csv = format == "csv";
            let ext = if is_csv { "csv" } else { "jsonl" };
            let base = if scope == "transcript" {
                if privacy {
                    "transcript_masked"
                } else {
                    "transcript"
                }
            } else if privacy {
                "journal_masked"
            } else {
                "journal"
            };
            let filename = format!("{base}.{ext}");
            let disposition = format!("attachment; filename=\"{filename}\"");
            let (content_type, body) = if is_csv {
                (
                    "text/csv; charset=utf-8".to_string(),
                    crate::service::job_manager::jsonl_to_safe_csv(&content),
                )
            } else {
                ("application/x-ndjson; charset=utf-8".to_string(), content)
            };
            (
                [
                    (header::CONTENT_TYPE, content_type),
                    (header::CONTENT_DISPOSITION, disposition),
                ],
                body,
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// UI 窓口からの個別ログ・ジョブ履歴リセット要求
#[derive(Debug, Deserialize)]
struct ResetLogsBody {
    scope: String,
}

async fn handle_reset_logs(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Json(body): Json<ResetLogsBody>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    match body.scope.as_str() {
        "jobs" => match state.job_manager.clear_completed_jobs().await {
            Ok(removed) => Json(json!({ "v": 1, "scope": "jobs", "removed": removed })).into_response(),
            Err(e) => (
                StatusCode::CONFLICT,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response(),
        },
        "journal" => match state.job_manager.clear_journal().await {
            Ok(()) => Json(json!({ "v": 1, "scope": "journal", "cleared": true })).into_response(),
            Err(e) => (
                StatusCode::CONFLICT,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response(),
        },
        "transcript" => match state.job_manager.clear_transcript().await {
            Ok(()) => Json(json!({ "v": 1, "scope": "transcript", "cleared": true })).into_response(),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response(),
        },
        _ => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "scope は 'jobs' / 'journal' / 'transcript' のいずれかを指定してください" })),
        )
            .into_response(),
    }
}

/// UI 窓口からの安全シャットダウン要求（Ctrl+C と同等のクリーン終了）
async fn handle_shutdown(State(state): State<UiWsState>, headers: HeaderMap) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }
    let _ = state.shutdown_tx.send(true);
    Json(json!({ "v": 1, "status": "shutting_down" })).into_response()
}

/// UI チャットから渡される過去会話の 1 ターン
#[derive(Debug, Deserialize)]
struct UiHistoryTurn {
    role: String,
    content: String,
}

/// UI 窓口経由での推論ジョブ投入（`ConnectionRoute::Ui` として高優先度調停）
#[derive(Debug, Deserialize)]
struct UiSubmitJobBody {
    #[serde(default)]
    caller: Option<String>,
    #[serde(default)]
    backend: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    depth: Option<u8>,
    prompt: String,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    num_ctx: Option<u64>,
    #[serde(default)]
    continue_from: Option<String>,
    #[serde(default)]
    auto_continue: bool,
    #[serde(default)]
    idempotency_key: Option<String>,
    /// 直前までの会話履歴（`user` / `assistant` ターンのみ有効・最新最大 40 件）
    #[serde(default)]
    history: Vec<UiHistoryTurn>,
}

async fn handle_submit_ui_job(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Json(body): Json<UiSubmitJobBody>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    let idem_key = body
        .idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    if let Some(ref key) = idem_key {
        if let Some(existing_id) = state
            .job_manager
            .lookup_idempotency_key(ConnectionRoute::Ui, key)
            .await
        {
            return Json(json!({
                "v": 1,
                "working_id": existing_id,
                "status": "queued",
                "deduplicated": true
            }))
            .into_response();
        }
    }

    let raw_model = body
        .model
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| state.default_model.clone());
    let model = match body.backend.filter(|s| !s.trim().is_empty()) {
        Some(b) if !raw_model.starts_with(&format!("{b}:")) => format!("{b}:{raw_model}"),
        _ => raw_model,
    };
    let caller = body
        .caller
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "ui-user".to_string());
    let depth = body.depth.unwrap_or(3);
    let session_id = headers
        .get("x-ui-session-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    let filtered_history: Vec<crate::boundary::llm::ChatMessage> = body
        .history
        .into_iter()
        .filter(|h| (h.role == "user" || h.role == "assistant") && !h.content.trim().is_empty())
        .map(|h| crate::boundary::llm::ChatMessage {
            role: h.role,
            content: h.content,
            tool_calls: None,
            tool_call_id: None,
            tool_name: None,
        })
        .collect();
    let history_skip = filtered_history.len().saturating_sub(40);
    let history = filtered_history.into_iter().skip(history_skip).collect();

    match state
        .runner
        .submit_and_spawn(RunJobInput {
            caller,
            route: ConnectionRoute::Ui,
            session_id,
            model,
            depth,
            prompt: body.prompt,
            max_tokens: body.max_tokens,
            num_ctx: body.num_ctx,
            continue_from: body.continue_from,
            auto_continue: body.auto_continue,
            history,
        })
        .await
    {
        Ok(working_id) => {
            if let Some(ref key) = idem_key {
                state
                    .job_manager
                    .record_idempotency_key(ConnectionRoute::Ui, key, &working_id)
                    .await;
            }
            Json(json!({
                "v": 1,
                "working_id": working_id,
                "status": "queued"
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// UI 窓口からの議会（Council）招集
#[derive(Debug, Deserialize)]
struct UiConveneCouncilBody {
    #[serde(default)]
    caller: Option<String>,
    topic: String,
    participants: Vec<CouncilParticipant>,
    #[serde(default = "default_max_rounds")]
    max_rounds: u32,
    #[serde(default)]
    chair_model: Option<String>,
    #[serde(default)]
    summarizer_model: Option<String>,
    #[serde(default)]
    allow_serial: bool,
    #[serde(default = "default_serial_budget")]
    serial_time_budget_secs: u64,
    #[serde(default)]
    num_ctx: Option<u64>,
}

fn default_max_rounds() -> u32 {
    2
}

fn default_serial_budget() -> u64 {
    600
}

async fn handle_convene_council(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Json(body): Json<UiConveneCouncilBody>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    let caller = body
        .caller
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "ui-council".to_string());
    let session_id = headers
        .get("x-ui-session-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    match state
        .council
        .convene(CouncilInput {
            caller,
            route: ConnectionRoute::Ui,
            session_id,
            topic: body.topic,
            participants: body.participants,
            max_rounds: body.max_rounds,
            chair_model: body.chair_model,
            summarizer_model: body.summarizer_model,
            allow_serial: body.allow_serial,
            serial_time_budget_secs: body.serial_time_budget_secs,
            num_ctx: body.num_ctx,
        })
        .await
    {
        Ok(ConveneOutcome::Started {
            working_id,
            serial_mode,
            estimated_switches,
        }) => Json(json!({
            "v": 1,
            "working_id": working_id,
            "status": "queued",
            "serial_mode": serial_mode,
            "estimated_switches": estimated_switches
        }))
        .into_response(),
        Ok(ConveneOutcome::SerialFallbackRequired {
            estimated_switches,
            message,
        }) => (
            StatusCode::CONFLICT,
            Json(json!({
                "v": 1,
                "code": "serial_fallback_required",
                "estimated_switches": estimated_switches,
                "error": message
            })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// 議会レポート取得（`?include_turns=true` で各ターンログも返却）
async fn handle_get_council(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    uri: Uri,
    Path(working_id): Path<String>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    let include_turns = uri
        .query()
        .map(|q| {
            q.split('&')
                .any(|kv| kv == "include_turns=true" || kv == "include_turns=1")
        })
        .unwrap_or(false);

    match state.council.get_report(&working_id, include_turns).await {
        Some(report) => Json(json!({ "v": 1, "report": report })).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "not_found", "working_id": working_id })),
        )
            .into_response(),
    }
}

/// 調停キュー・実行中スロット状態取得
async fn handle_get_queue(State(state): State<UiWsState>, headers: HeaderMap) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    let loaded = state.resource_manager.current_loaded_models().await;
    let queue = state.arbiter.list_queue_snapshot(&loaded).await;
    Json(json!({ "v": 1, "queue": queue })).into_response()
}

/// 待機ジョブの優先度ブースト変更
#[derive(Debug, Deserialize)]
struct UpdatePriorityBody {
    priority_boost: i32,
}

async fn handle_update_priority(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Path(working_id): Path<String>,
    Json(body): Json<UpdatePriorityBody>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    match state
        .arbiter
        .update_priority(&working_id, body.priority_boost)
        .await
    {
        Ok(()) => Json(json!({
            "v": 1,
            "working_id": working_id,
            "priority_boost": body.priority_boost.clamp(-5, 10)
        }))
        .into_response(),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": e.to_string(), "working_id": working_id })),
        )
            .into_response(),
    }
}

/// リソース・メモリ予算・ロード中モデルスナップショット取得
async fn handle_get_resources(State(state): State<UiWsState>, headers: HeaderMap) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    let resources = state.resource_manager.refresh_snapshot().await;
    Json(json!({ "v": 1, "resources": resources })).into_response()
}

/// バックエンドごとの利用可能モデル一覧取得（UI ドロップダウン用）
async fn handle_list_models_by_backend(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    let backends = if has_refresh_query(&uri) {
        state.resource_manager.list_models_by_backend_fresh().await
    } else {
        state.resource_manager.list_models_by_backend().await
    };
    Json(json!({ "v": 1, "backends": backends })).into_response()
}

/// 指定モデルの事前ロード（VRAM 読み込み）
#[derive(Debug, Deserialize)]
struct ModelActionBody {
    model: String,
    /// `true` の場合、VRAM アンロードと同時に RAM スワップキャッシュからも即時解放する
    #[serde(default)]
    also_unload_ram: bool,
}

/// クエリ文字列から `mode=<val>` を抽出する（`axum::extract::Query` フィーチャ不要）
fn parse_unload_mode_from_uri(uri: &Uri) -> &str {
    uri.query()
        .and_then(|q| {
            q.split('&').find_map(|pair| {
                let mut kv = pair.splitn(2, '=');
                if kv.next() == Some("mode") {
                    kv.next()
                } else {
                    None
                }
            })
        })
        .unwrap_or("vram_only")
}

#[derive(Debug, Deserialize)]
struct ImportGgufBody {
    source_path: String,
    #[serde(default)]
    register_ollama: bool,
}

/// GGUF ファイル名の安全性検証（パストラバーサル・拡張子チェック）
fn validate_gguf_filename(raw_name: &str) -> Result<String, String> {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return Err("ファイル名が空です".to_string());
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains(':')
        || trimmed.contains('\0')
    {
        return Err("ファイル名に不正な文字が含まれています".to_string());
    }
    if !trimmed.to_ascii_lowercase().ends_with(".gguf") || trimmed.len() <= 5 {
        return Err("拡張子が .gguf のファイルを選択してください".to_string());
    }
    Ok(trimmed.to_string())
}

/// GGUF のファイル名（拡張子なし）から Ollama 登録用の安全なモデル名を正規化する
fn normalize_ollama_model_name(stem: &str) -> String {
    let mut out = String::with_capacity(stem.len());
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('-');
        }
    }
    let cleaned = out.trim_matches(['-', '.', '_']).to_string();
    if cleaned.is_empty() {
        "imported-gguf".to_string()
    } else {
        cleaned
    }
}

/// 選択した GGUF ファイルを共有モデルフォルダへ登録する（任意で Ollama にも登録）
async fn handle_import_gguf(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Json(body): Json<ImportGgufBody>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    let src = std::path::PathBuf::from(body.source_path.trim());
    if !src.is_file() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "指定された GGUF ファイルが見つかりません" })),
        )
            .into_response();
    }
    let raw_file_name = match src.file_name().and_then(|n| n.to_str()) {
        Some(n) => n,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "GGUF ファイル名を取得できませんでした" })),
            )
                .into_response();
        }
    };
    let file_name = match validate_gguf_filename(raw_file_name) {
        Ok(n) => n,
        Err(msg) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
        }
    };
    let src_size = match std::fs::metadata(&src) {
        Ok(m) if m.len() > 0 => m.len(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "GGUF ファイルのサイズが 0 または読取不能です" })),
            )
                .into_response();
        }
    };

    let shared_dir = state
        .shared_models_dir
        .read()
        .await
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "data/models".to_string());
    let dest_dir = std::path::PathBuf::from(&shared_dir).join("custom");
    if let Err(e) = std::fs::create_dir_all(&dest_dir) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("配置先フォルダの作成に失敗しました: {e}") })),
        )
            .into_response();
    }
    let dest = dest_dir.join(&file_name);

    // 同一ファイルへの上書きでなければハードリンク（同一ボリューム）→ コピー（異ボリューム）で配置
    let same_path = std::fs::canonicalize(&src)
        .ok()
        .zip(std::fs::canonicalize(&dest).ok())
        .map(|(a, b)| a == b)
        .unwrap_or(false);
    let transfer_mode = if same_path {
        "already_in_place".to_string()
    } else {
        let src_clone = src.clone();
        let dest_clone = dest.clone();
        match tokio::task::spawn_blocking(move || -> Result<&'static str, String> {
            if dest_clone.exists() {
                let _ = std::fs::remove_file(&dest_clone);
            }
            if std::fs::hard_link(&src_clone, &dest_clone).is_ok() {
                return Ok("hardlink");
            }
            std::fs::copy(&src_clone, &dest_clone)
                .map_err(|e| format!("GGUF ファイルのコピーに失敗しました: {e}"))?;
            Ok("copy")
        })
        .await
        {
            Ok(Ok(mode)) => mode.to_string(),
            Ok(Err(msg)) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": msg })),
                )
                    .into_response();
            }
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("GGUF 配置タスクが中断されました: {e}") })),
                )
                    .into_response();
            }
        }
    };

    let model_stem = file_name
        .get(..file_name.len().saturating_sub(5))
        .unwrap_or(&file_name)
        .to_string();

    // 共有フォルダ設定を最新化し、モデル一覧キャッシュを破棄
    *state.shared_models_dir.write().await = Some(shared_dir.clone());
    let _ = state
        .llama_cpp
        .update_config(
            None,
            None,
            None,
            None,
            Some(Some(shared_dir)),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    persist_current_settings(&state).await;
    state.resource_manager.invalidate_models_cache().await;

    // 任意の Ollama 登録（`ollama create <name> -f <temp Modelfile>`）
    let mut ollama_registered: Option<String> = None;
    let mut ollama_warning: Option<String> = None;
    if body.register_ollama {
        let ollama_name = normalize_ollama_model_name(&model_stem);
        let modelfile_path = std::env::temp_dir().join(format!(
            "supervisor_modelfile_{}.txt",
            uuid::Uuid::new_v4()
        ));
        let dest_abs = std::fs::canonicalize(&dest).unwrap_or_else(|_| dest.clone());
        let from_path = dest_abs.display().to_string();
        let clean_from = from_path.strip_prefix(r"\\?\").unwrap_or(&from_path);
        let mf_body = format!("FROM \"{}\"\n", clean_from.replace('"', "\\\""));
        if let Err(e) = std::fs::write(&modelfile_path, mf_body) {
            ollama_warning = Some(format!("一時 Modelfile 作成失敗: {e}"));
        } else {
            let mf_str = modelfile_path.display().to_string();
            let fut = tokio::process::Command::new("ollama")
                .args(["create", &ollama_name, "-f", &mf_str])
                .output();
            match tokio::time::timeout(std::time::Duration::from_secs(120), fut).await {
                Ok(Ok(out)) if out.status.success() => {
                    ollama_registered = Some(ollama_name);
                    state.resource_manager.invalidate_models_cache().await;
                }
                Ok(Ok(out)) => {
                    let err_txt = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    ollama_warning = Some(format!(
                        "ollama create 失敗: {}",
                        if err_txt.is_empty() {
                            format!("status {}", out.status)
                        } else {
                            err_txt
                        }
                    ));
                }
                Ok(Err(e)) => {
                    ollama_warning = Some(format!("ollama コマンド起動失敗: {e}"));
                }
                Err(_) => {
                    ollama_warning = Some("ollama create がタイムアウトしました (120秒)".to_string());
                }
            }
            let _ = std::fs::remove_file(&modelfile_path);
        }
    }

    Json(json!({
        "v": 1,
        "model": model_stem,
        "dest_path": dest.display().to_string(),
        "size_bytes": src_size,
        "transfer_mode": transfer_mode,
        "ollama_registered": ollama_registered,
        "ollama_warning": ollama_warning
    }))
    .into_response()
}

async fn handle_preload_model(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Json(body): Json<ModelActionBody>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    if body.model.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "model は必須です" })),
        )
            .into_response();
    }

    match state.resource_manager.preload_model(&body.model).await {
        Ok(resources) => Json(json!({
            "v": 1,
            "preloaded": body.model,
            "resources": resources
        }))
        .into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// 指定モデルを RAM キャッシュへ事前並列読み込みする（llama.cpp 共有 GGUF 対象）
async fn handle_ram_preload_model(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Json(body): Json<ModelActionBody>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }
    if body.model.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "model は必須です" })),
        )
            .into_response();
    }
    match state.llama_cpp.preload_model_to_ram(&body.model).await {
        Ok(info) => {
            let resources = state.resource_manager.refresh_snapshot().await;
            if let Ok(val) = serde_json::to_value(&resources) {
                state
                    .publisher
                    .publish(SupervisorEvent::resource_status(val));
            }
            Json(json!({
                "v": 1,
                "ram_preloaded": info,
                "resources": resources
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// 指定モデルの RAM キャッシュ常駐を個別解放する
async fn handle_ram_unload_model(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Json(body): Json<ModelActionBody>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }
    if body.model.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "model は必須です" })),
        )
            .into_response();
    }
    let removed = state.llama_cpp.unload_model_from_ram(&body.model).await;
    let resources = state.resource_manager.refresh_snapshot().await;
    if let Ok(val) = serde_json::to_value(&resources) {
        state
            .publisher
            .publish(SupervisorEvent::resource_status(val));
    }
    Json(json!({
        "v": 1,
        "ram_unloaded": body.model,
        "removed": removed,
        "resources": resources
    }))
    .into_response()
}

/// 全モデルの RAM キャッシュ常駐を一括解放する
async fn handle_ram_unload_all_models(
    State(state): State<UiWsState>,
    headers: HeaderMap,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }
    let count = state.llama_cpp.unload_all_models_from_ram().await;
    let resources = state.resource_manager.refresh_snapshot().await;
    if let Ok(val) = serde_json::to_value(&resources) {
        state
            .publisher
            .publish(SupervisorEvent::resource_status(val));
    }
    Json(json!({
        "v": 1,
        "ram_unloaded_count": count,
        "resources": resources
    }))
    .into_response()
}

/// 指定モデルの強制アンロード
async fn handle_unload_model(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Json(body): Json<ModelActionBody>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    if body.model.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "model は必須です" })),
        )
            .into_response();
    }

    match state.resource_manager.force_unload_model(&body.model).await {
        Ok(mut resources) => {
            let mut ram_removed = false;
            if body.also_unload_ram {
                ram_removed = state.llama_cpp.unload_model_from_ram(&body.model).await;
                resources = state.resource_manager.refresh_snapshot().await;
                if let Ok(val) = serde_json::to_value(&resources) {
                    state
                        .publisher
                        .publish(SupervisorEvent::resource_status(val));
                }
            }
            Json(json!({
                "v": 1,
                "unloaded": body.model,
                "ram_unloaded": ram_removed,
                "resources": resources
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// ロード中の全モデルを一括アンロード（解放モード: `all` / `vram_only` / `ram_only`）
async fn handle_unload_all_models(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    let mode = parse_unload_mode_from_uri(&uri);
    match mode {
        "ram_only" => {
            let count = state.llama_cpp.unload_all_models_from_ram().await;
            let resources = state.resource_manager.refresh_snapshot().await;
            if let Ok(val) = serde_json::to_value(&resources) {
                state
                    .publisher
                    .publish(SupervisorEvent::resource_status(val));
            }
            Json(json!({
                "v": 1,
                "mode": mode,
                "unloaded": Vec::<String>::new(),
                "ram_unloaded_count": count,
                "resources": resources
            }))
            .into_response()
        }
        "all" => match state.resource_manager.unload_all_models().await {
            Ok((unloaded, _)) => {
                let ram_count = state.llama_cpp.unload_all_models_from_ram().await;
                let resources = state.resource_manager.refresh_snapshot().await;
                if let Ok(val) = serde_json::to_value(&resources) {
                    state
                        .publisher
                        .publish(SupervisorEvent::resource_status(val));
                }
                Json(json!({
                    "v": 1,
                    "mode": mode,
                    "unloaded": unloaded,
                    "ram_unloaded_count": ram_count,
                    "resources": resources
                }))
                .into_response()
            }
            Err(e) => (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response(),
        },
        _ => match state.resource_manager.unload_all_models().await {
            Ok((unloaded, resources)) => Json(json!({
                "v": 1,
                "mode": "vram_only",
                "unloaded": unloaded,
                "resources": resources
            }))
            .into_response(),
            Err(e) => (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response(),
        },
    }
}

/// 全ジョブのスナップショット取得（再接続時の状態回収用）
async fn handle_list_jobs(State(state): State<UiWsState>, headers: HeaderMap) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    let jobs = state.job_manager.list_snapshot().await;
    Json(json!({ "v": 1, "jobs": jobs })).into_response()
}

/// 単一ジョブの状態・結果取得（再接続時の回収用）
async fn handle_get_job(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Path(working_id): Path<String>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    match state.job_manager.get_job(&working_id).await {
        Ok(job) => Json(json!({ "v": 1, "job": job })).into_response(),
        Err(_) => {
            if state.job_manager.is_purged_expired(&working_id).await {
                (
                    StatusCode::GONE,
                    Json(json!({ "error": "expired", "working_id": working_id })),
                )
                    .into_response()
            } else {
                (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "not_found", "working_id": working_id })),
                )
                    .into_response()
            }
        }
    }
}

/// アラート履歴の差分取得（`GET /api/alerts?since_seq=<n>`）
async fn handle_get_alerts(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }
    let since_seq = uri
        .query()
        .and_then(|q| {
            q.split('&').find_map(|pair| {
                let (k, v) = pair.split_once('=')?;
                if k == "since_seq" {
                    v.parse::<u64>().ok()
                } else {
                    None
                }
            })
        })
        .unwrap_or(0);
    let (latest_seq, alerts) = state.publisher.alerts_since(since_seq);
    Json(json!({
        "v": 1,
        "latest_seq": latest_seq,
        "alerts": alerts,
    }))
    .into_response()
}

/// UI 窓口からの手動リトライ要求（元ジョブの設定・プロンプトで新規ジョブを再投入）
async fn handle_retry_job(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Path(working_id): Path<String>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    let seed = match state.job_manager.prepare_retry_seed(&working_id).await {
        Ok(s) => s,
        Err(SupervisorError::JobNotFound(id)) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("ジョブが見つかりません: {id}") })),
            )
                .into_response();
        }
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };

    let input = RunJobInput {
        caller: seed.caller,
        route: ConnectionRoute::Ui,
        session_id: seed.session_id,
        model: seed.model.clone(),
        depth: seed.depth,
        prompt: seed.prompt,
        max_tokens: None,
        num_ctx: None,
        continue_from: None,
        auto_continue: false,
        history: Vec::new(),
    };
    match state.runner.submit_and_spawn(input).await {
        Ok(new_id) => Json(json!({
            "v": 1,
            "retried_from": working_id,
            "working_id": new_id,
            "model": seed.model,
            "depth": seed.depth,
            "status": "queued",
        }))
        .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// UI 窓口からのキャンセル要求
async fn handle_cancel_job(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    Path(working_id): Path<String>,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    match state
        .job_manager
        .request_cancel(
            &working_id,
            ConnectionRoute::Ui,
            "ui",
            "ui",
            state.backend_supports_cancel,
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
            Json(json!({
                "v": 1,
                "working_id": job.working_id,
                "status": job.status,
                "outcome": outcome,
                "backend_stop": job.backend_stop
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string(), "working_id": working_id })),
        )
            .into_response(),
    }
}

/// WebSocket 接続ハンドラ
async fn handle_ws_upgrade(
    State(state): State<UiWsState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(status) = validate_host_header(&headers, state.ui_port) {
        return status.into_response();
    }
    if let Err(status) = validate_origin_header(&headers, &state.allowed_origins) {
        return status.into_response();
    }

    ws.on_upgrade(move |socket| serve_ws(socket, state))
}

/// WebSocket 接続中のイベント配信ループ
async fn serve_ws(mut socket: WebSocket, state: UiWsState) {
    let snapshot = state.job_manager.list_snapshot().await;
    let init_msg = json!({
        "v": 1,
        "event_type": "snapshot",
        "jobs": snapshot
    });
    if socket
        .send(Message::Text(init_msg.to_string()))
        .await
        .is_err()
    {
        return;
    }

    let mut rx = state.publisher.subscribe();

    loop {
        tokio::select! {
            recv_res = rx.recv() => {
                match recv_res {
                    Ok(event) => {
                        let Ok(json_text) = serde_json::to_string(&event) else {
                            continue;
                        };
                        if socket.send(Message::Text(json_text)).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        eprintln!("[WARN] WebSocketクライアントの受信遅延により一部イベントをスキップしました skipped={skipped}");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        break;
                    }
                }
            }
            ws_msg = socket.recv() => {
                match ws_msg {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ggufファイル名検証とollamaモデル名正規化が安全に機能すること() {
        assert_eq!(
            validate_gguf_filename("Qwen3.5-4B-Q4_K_M.gguf").unwrap(),
            "Qwen3.5-4B-Q4_K_M.gguf"
        );
        assert!(validate_gguf_filename("../evil.gguf").is_err());
        assert!(validate_gguf_filename("sub/model.gguf").is_err());
        assert!(validate_gguf_filename("not_gguf.bin").is_err());
        assert!(validate_gguf_filename(".gguf").is_err());

        assert_eq!(
            normalize_ollama_model_name("Qwen3.5-4B-Q4_K_M"),
            "qwen3.5-4b-q4_k_m"
        );
        assert_eq!(
            normalize_ollama_model_name("My Model (v1)"),
            "my-model--v1"
        );
    }
}
