//! Tsukigasa LLM Supervisor（月暈） エントリポイント（Phase 7）

mod adapter;
mod boundary;
mod bridge;
mod config;
mod error;
mod server;
mod service;
#[cfg(windows)]
mod win_notify;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::net::TcpListener;
use tokio::sync::RwLock;

use crate::adapter::llama_cpp::{LlamaCppManagedAdapter, LlamaCppRuntimeConfig};
use crate::adapter::ollama::OllamaAdapter;
use crate::adapter::openai_compat::{CompatDialect, OpenAiCompatAdapter};
use crate::adapter::storage::journal::JsonlJobJournal;
use crate::adapter::storage::settings::UserSettingsStore;
use crate::boundary::llm::LlmBackend;
use crate::config::SupervisorConfig;
use crate::error::{SupervisorError, SupervisorResult};
use crate::server::ui_ws::{self, UiWsState};
use crate::server::virtual_mcp::{self, VirtualMcpState};
use crate::service::arbiter::Arbiter;
use crate::service::backend_router::BackendRouter;
use crate::service::capability::CapabilityRegistry;
use crate::service::council::CouncilService;
use crate::service::event_publisher::EventPublisher;
use crate::service::job_manager::{JobManager, RetentionPolicy};
use crate::service::model_sync::sync_ollama_to_shared_with_names;
use crate::service::resource_manager::ResourceManager;
use crate::service::runner::InferenceRunner;

#[tokio::main]
async fn main() -> SupervisorResult<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(|s| s.as_str()) == Some("sync-models") {
        let mut shared_dir: Option<String> = None;
        let mut ollama_dir: Option<String> = None;
        let mut dry_run = false;
        let mut i = 2usize;
        while i < args.len() {
            match args[i].as_str() {
                "--shared-dir" => {
                    if let Some(v) = args.get(i + 1) {
                        shared_dir = Some(v.clone());
                        i += 2;
                        continue;
                    }
                }
                "--ollama-dir" => {
                    if let Some(v) = args.get(i + 1) {
                        ollama_dir = Some(v.clone());
                        i += 2;
                        continue;
                    }
                }
                "--dry-run" => {
                    dry_run = true;
                    i += 1;
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
        let shared_path = shared_dir.map(PathBuf::from);
        if shared_path.is_none() && !dry_run {
            return Err(SupervisorError::Validation(
                "使用方法: tsukigasa-llm-supervisor sync-models --shared-dir <共有フォルダ> [--ollama-dir <Ollamaモデルルート>] [--dry-run]"
                    .to_string(),
            ));
        }
        let cfg = SupervisorConfig::from_env().unwrap_or_default();
        let store = UserSettingsStore::new(cfg.settings_path.clone());
        let cap = CapabilityRegistry::new(cfg);
        if let Ok(persisted) = store.load() {
            cap.import_manual_settings(
                &persisted.manual_display_names,
                &persisted.display_name_modes,
                &persisted.manual_think_modes,
                &persisted.manual_active_params,
            );
        }
        let resolver = |model_id: &str| cap.resolve_display_name(model_id).0;
        let report = sync_ollama_to_shared_with_names(
            ollama_dir.as_deref(),
            shared_path.as_deref(),
            dry_run,
            Some(&resolver),
        )?;
        let out = serde_json::to_string_pretty(&report)?;
        println!("{out}");
        return Ok(());
    }
    if args.get(1).map(|s| s.as_str()) == Some("bridge") {
        let mut url = "http://127.0.0.1:18080/mcp".to_string();
        let mut caller: Option<String> = None;
        let mut i = 2usize;
        while i < args.len() {
            match args[i].as_str() {
                "--url" => {
                    if let Some(v) = args.get(i + 1) {
                        url = v.clone();
                        i += 2;
                        continue;
                    }
                }
                "--caller" => {
                    if let Some(v) = args.get(i + 1) {
                        caller = Some(v.clone());
                        i += 2;
                        continue;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        return bridge::run_bridge(url, caller).await;
    }

    let cfg = SupervisorConfig::from_env()?;
    let settings_store = Arc::new(UserSettingsStore::new(cfg.settings_path.clone()));
    let persisted = match settings_store.load() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[WARN] 永続化設定の読み込みに失敗したため既定値で起動します: {e}");
            Default::default()
        }
    };

    let init_shared_dir = persisted
        .shared_models_dir
        .clone()
        .or_else(|| cfg.shared_models_dir.clone());
    let init_ollama_dir = persisted
        .ollama_models_dir
        .clone()
        .or_else(|| cfg.ollama_models_dir.clone());

    let capability = CapabilityRegistry::new(cfg.clone());
    capability.import_manual_settings(
        &persisted.manual_display_names,
        &persisted.display_name_modes,
        &persisted.manual_think_modes,
        &persisted.manual_active_params,
    );
    capability.import_kv_cache_caps(&persisted.model_kv_cache_caps);
    capability.import_backend_quant_settings(
        &persisted.backend_quant_settings,
        persisted.kv_cache_type.as_deref(),
    );
    capability.import_model_quant_caps(&persisted.model_quant_caps, &persisted.model_kv_cache_caps);

    let ollama = Arc::new(OllamaAdapter::new(&cfg.ollama_base_url));
    let mut backend_router = BackendRouter::new("ollama");
    backend_router.register_backend("ollama", ollama);

    // llama.cpp は外部URL接続・自動起動管理の両対応で常時登録する
    let init_kv_k = capability.get_backend_quant_setting("llama-cpp", "kv_cache_k");
    let init_kv_v = capability.get_backend_quant_setting("llama-cpp", "kv_cache_v");
    let init_allow_multi = persisted
        .allow_multi_model_load
        .unwrap_or(cfg.allow_multi_model_load);
    let init_models_max = if init_allow_multi {
        persisted.max_loaded_models.unwrap_or(2).clamp(1, 8)
    } else {
        1
    };
    let llama_cpp = Arc::new(
        LlamaCppManagedAdapter::new(LlamaCppRuntimeConfig {
            external_base_url: cfg.llama_cpp_base_url.clone(),
            api_key: cfg.llama_cpp_api_key.clone(),
            binary_path: persisted
                .llama_server_path
                .clone()
                .or_else(|| cfg.llama_server_path.clone()),
            dll_dir: persisted
                .llama_cpp_dll_dir
                .clone()
                .or_else(|| cfg.llama_cpp_dll_dir.clone()),
            port: persisted.llama_cpp_port.unwrap_or(cfg.llama_cpp_port),
            offload_mode: persisted
                .llama_offload_mode
                .clone()
                .unwrap_or_else(|| "auto".to_string()),
            n_gpu_layers: persisted.llama_cpp_ngl.unwrap_or(cfg.llama_cpp_ngl),
            flash_attn: persisted.llama_flash_attn.unwrap_or(true),
            moe_cache_mode: persisted
                .llama_moe_cache_mode
                .clone()
                .unwrap_or_else(|| "auto".to_string()),
            moe_cache_mib: persisted.llama_moe_cache_mib,
            kv_cache_type: init_kv_k.clone(),
            kv_cache_k: init_kv_k,
            kv_cache_v: init_kv_v,
            models_max: init_models_max,
            enable_ram_swap: persisted.enable_ram_swap.unwrap_or(false),
            ram_swap_budget_mode: persisted
                .ram_swap_budget_mode
                .clone()
                .unwrap_or_else(|| {
                    if persisted.ram_swap_budget_gb.is_some() {
                        "fixed".to_string()
                    } else {
                        "auto".to_string()
                    }
                }),
            ram_swap_budget_offset_gb: persisted.ram_swap_budget_offset_gb.unwrap_or(0),
            ram_swap_budget_bytes: persisted
                .ram_swap_budget_gb
                .map(|gb| gb.saturating_mul(1024 * 1024 * 1024)),
            default_ctx: persisted.default_num_ctx.unwrap_or(cfg.default_num_ctx),
            threads: persisted.llama_threads,
            shared_models_dir: init_shared_dir.clone(),
        })
        .with_capability(capability.clone()),
    );
    backend_router.register_backend("llama-cpp", llama_cpp.clone());
    if let Some(ref llama_url) = cfg.llama_cpp_base_url {
        eprintln!("[INFO] llama.cpp バックエンドを登録しました name=llama-cpp url={llama_url}");
    }
    if let Some(ref lms_url) = cfg.lm_studio_base_url {
        let lms = Arc::new(OpenAiCompatAdapter::with_dialect(
            lms_url.clone(),
            cfg.lm_studio_api_key.clone(),
            CompatDialect::LmStudio,
        ));
        backend_router.register_backend("lm-studio", lms);
        eprintln!("[INFO] LM Studio バックエンドを登録しました name=lm-studio url={lms_url}");
    }
    if let Some(ref compat_url) = cfg.openai_compat_base_url {
        let compat = Arc::new(OpenAiCompatAdapter::new(
            compat_url.clone(),
            cfg.openai_compat_api_key.clone(),
        ));
        backend_router.register_backend(cfg.openai_compat_name.clone(), compat);
        eprintln!(
            "[INFO] OpenAI 互換バックエンドを登録しました name={} url={compat_url}",
            cfg.openai_compat_name
        );
    }
    for p in &cfg.model_profiles {
        backend_router.register_model_hint(p.model_id.clone(), p.backend.clone());
    }
    // アクティブバックエンドの決定（環境変数優先 → 永続化設定 → 既定 "ollama"）
    let desired_backend = cfg
        .active_backend
        .clone()
        .or_else(|| persisted.active_backend.clone());
    if let Some(ref ab) = desired_backend {
        if let Err(e) = backend_router.set_active_backend(ab) {
            eprintln!("[WARN] 指定されたアクティブバックエンドを適用できませんでした（既定を使用）: {e}");
        }
    }
    let router_arc = Arc::new(backend_router);
    let backend: Arc<dyn LlmBackend> = router_arc.clone();
    let journal = Arc::new(JsonlJobJournal::with_max_bytes(
        cfg.journal_path.clone(),
        cfg.max_log_file_bytes,
    )?);
    let journal_max_bytes_handle = journal.max_bytes_handle();

    let policy = RetentionPolicy {
        result_ttl_secs: cfg.result_ttl_secs,
        max_stored_results: cfg.max_stored_results,
        max_result_bytes_per_job: cfg.max_result_bytes_per_job,
        max_total_result_bytes: cfg.max_total_result_bytes,
        tombstone_ttl_secs: cfg.tombstone_ttl_secs,
        max_continue_count: cfg.max_continue_count,
    };

    let job_manager = JobManager::new(journal, policy).with_log_max_bytes(journal_max_bytes_handle);
    job_manager
        .configure_transcript(
            cfg.transcript_path.clone(),
            persisted.record_transcript.unwrap_or(cfg.record_transcript),
            persisted
                .privacy_mask_record
                .unwrap_or(cfg.privacy_mask_record),
            persisted
                .privacy_mask_export
                .unwrap_or(cfg.privacy_mask_export),
        )
        .await;
    if let Some(mb) = persisted.max_log_file_mb {
        if let Err(e) = job_manager.set_max_log_file_mb(mb) {
            eprintln!("[WARN] 永続化された max_log_file_mb の復元をスキップしました: {e}");
        }
    }
    let recovered = job_manager.recover_from_journal().await?;
    if recovered > 0 {
        eprintln!("[INFO] ジャーナルから前回ジョブ状態を復旧しました recovered={recovered}");
    }

    let publisher = EventPublisher::new(cfg.event_channel_capacity);
    let backend_supports_cancel = backend.supports_cancel();

    let arbiter = Arbiter::new(cfg.clone(), publisher.clone());
    if let Err(e) = arbiter
        .set_options(
            persisted.rescue_wait_ui_secs,
            persisted.rescue_wait_agent_secs,
            persisted.rescue_max_deferrals,
            persisted.max_same_model_streak,
        )
        .await
    {
        eprintln!("[WARN] 永続化された調停設定の復元をスキップしました: {e}");
    }
    let resource_manager =
        ResourceManager::with_router(cfg.clone(), router_arc.clone(), publisher.clone())
            .with_llama_cpp(llama_cpp.clone());
    {
        let strategy_opt = crate::service::resource_manager::VramLoadStrategy::from_str_opt(
            persisted.load_strategy.as_deref(),
        );
        let max_loaded_opt = match persisted.max_loaded_models_mode.as_deref() {
            Some("auto") => Some(None),
            Some("fixed") => Some(persisted.max_loaded_models),
            _ => persisted.max_loaded_models.map(Some),
        };
        let ram_budget_mode_opt = match persisted.ram_swap_budget_mode.as_deref() {
            Some("auto") => Some(crate::service::resource_manager::RamSwapBudgetMode::Auto),
            Some("auto_offset") => {
                Some(crate::service::resource_manager::RamSwapBudgetMode::AutoOffset)
            }
            Some("fixed") => Some(crate::service::resource_manager::RamSwapBudgetMode::Fixed),
            _ if persisted.ram_swap_budget_gb.is_some() => {
                Some(crate::service::resource_manager::RamSwapBudgetMode::Fixed)
            }
            _ => None,
        };
        let ram_budget_opt = match ram_budget_mode_opt {
            Some(crate::service::resource_manager::RamSwapBudgetMode::Auto)
            | Some(crate::service::resource_manager::RamSwapBudgetMode::AutoOffset) => Some(None),
            _ => persisted.ram_swap_budget_gb.map(Some),
        };
        if let Err(e) = resource_manager
            .set_load_options(
                strategy_opt,
                persisted.allow_multi_model_load,
                max_loaded_opt,
                persisted.enable_ram_swap,
                ram_budget_opt,
                persisted.council_ram_warmup,
            )
            .await
        {
            eprintln!("[WARN] 永続化された VRAM/RAM ロード戦略の復元をスキップしました: {e}");
        }
        if ram_budget_mode_opt.is_some() || persisted.ram_swap_budget_offset_gb.is_some() {
            if let Err(e) = resource_manager
                .set_ram_swap_budget_mode(ram_budget_mode_opt, persisted.ram_swap_budget_offset_gb)
                .await
            {
                eprintln!("[WARN] 永続化された RAM スワップ予算モードの復元をスキップしました: {e}");
            }
        }
        if let Err(e) = resource_manager.set_ctx_options(
            persisted.default_num_ctx,
            persisted.auto_ctx_expand,
        ) {
            eprintln!("[WARN] 永続化されたコンテキスト長設定の復元をスキップしました: {e}");
        }
    }
    let arbiter_handle = arbiter.spawn_dispatcher(resource_manager.clone());

    let runner = InferenceRunner::new(
        backend.clone(),
        job_manager.clone(),
        publisher.clone(),
        cfg.clone(),
        arbiter.clone(),
        resource_manager.clone(),
    )
    .with_capability(capability.clone());
    if let Err(e) = runner
        .set_limits(persisted.max_job_exec_secs, persisted.max_job_output_kib)
        .await
    {
        eprintln!("[WARN] 永続化されたジョブ上限設定の復元をスキップしました: {e}");
    }
    if let Err(e) = runner
        .set_retry_options(
            persisted.experimental_auto_retry_on_low_entropy,
            persisted.experimental_auto_retry_max,
        )
        .await
    {
        eprintln!("[WARN] 永続化された実験的リトライ設定の復元をスキップしました: {e}");
    }

    let council = CouncilService::new(
        cfg.clone(),
        runner.clone(),
        job_manager.clone(),
        resource_manager.clone(),
        publisher.clone(),
    )
    .with_llama_cpp(llama_cpp.clone());

    let mcp_addr = SocketAddr::from(([127, 0, 0, 1], cfg.mcp_port));
    let ui_addr = SocketAddr::from(([127, 0, 0, 1], cfg.ui_port));

    let mcp_router = virtual_mcp::router(VirtualMcpState {
        config: cfg.clone(),
        runner: runner.clone(),
        job_manager: job_manager.clone(),
        publisher: publisher.clone(),
        resource_manager: resource_manager.clone(),
        capability: capability.clone(),
        council: council.clone(),
    });

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);

    // Windows 環境ではタスクトレイ版と同一実装の通知スレッドを内蔵起動（トレイ稼働中は二重通知を抑止）
    #[cfg(windows)]
    let _cli_notifier = {
        let pub_notify = publisher.clone();
        win_notify::imp::spawn_cli_notifier(move |since_seq| {
            let (latest, recs) = pub_notify.alerts_since(since_seq);
            let mapped = recs
                .into_iter()
                .map(|r| {
                    (
                        r.level == crate::service::event_publisher::AlertLevel::Error,
                        r.message,
                    )
                })
                .collect();
            (latest, mapped)
        })
    };

    // 起動時にバックグラウンドで各モデルの思考対応を自動検出（Ollama のみ /api/show を照会）
    let detect_handle = {
        let rm_clone = resource_manager.clone();
        let backend_clone = backend.clone();
        let cap_clone = capability.clone();
        tokio::spawn(async move {
            let groups = rm_clone.list_models_by_backend().await;
            for g in groups {
                for m in g.models {
                    let target = format!("{}:{}", g.backend, m);
                    if let Some(supports_think) =
                        backend_clone.detect_thinking_capability(&target).await
                    {
                        let mode = if supports_think {
                            crate::service::capability::ThinkMode::Bool
                        } else {
                            crate::service::capability::ThinkMode::None
                        };
                        cap_clone.record_detected_think_mode(&target, mode);
                    }
                    let meta = backend_clone.detect_model_metadata(&target).await;
                    cap_clone.record_detected_metadata(&target, &meta);
                }
            }
        })
    };

    // 適応型 WebSocket Push 配信タスク（購読者がいる時のみ：通常 1000ms / 変化・アクティブ時 250ms）
    let telemetry_handle = {
        let pub_clone = publisher.clone();
        let rm_clone = resource_manager.clone();
        let arb_clone = arbiter.clone();
        tokio::spawn(async move {
            let mut last_res_json = String::new();
            let mut last_queue_json = String::new();
            loop {
                if pub_clone.receiver_count() == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    continue;
                }
                let snap = rm_clone.refresh_snapshot().await;
                let loaded_names: Vec<String> =
                    snap.loaded_models.iter().map(|m| m.name.clone()).collect();
                let q_snap = arb_clone.list_queue_snapshot(&loaded_names).await;

                let mut changed = false;
                if let Ok(val) = serde_json::to_value(&snap) {
                    let s = val.to_string();
                    if s != last_res_json {
                        last_res_json = s;
                        changed = true;
                    }
                    pub_clone.publish(crate::service::event_publisher::SupervisorEvent::resource_status(val));
                }
                if let Ok(val) = serde_json::to_value(&q_snap) {
                    let s = val.to_string();
                    if s != last_queue_json {
                        last_queue_json = s;
                        changed = true;
                    }
                    pub_clone.publish(crate::service::event_publisher::SupervisorEvent::queue_updated(val));
                }

                let busy = snap.vram_activity != "idle" || q_snap.active_slots > 0;
                let next_ms = if busy || changed { 250 } else { 1000 };
                tokio::time::sleep(std::time::Duration::from_millis(next_ms)).await;
            }
        })
    };

    let ui_router = ui_ws::router(UiWsState {
        ui_port: cfg.ui_port,
        allowed_origins: cfg.allowed_origins.clone(),
        default_model: cfg.default_model.clone(),
        publisher,
        job_manager: job_manager.clone(),
        runner,
        arbiter,
        resource_manager,
        council,
        backend_supports_cancel,
        backend,
        backend_router: router_arc.clone(),
        llama_cpp: llama_cpp.clone(),
        capability,
        settings_store,
        shared_models_dir: Arc::new(RwLock::new(init_shared_dir)),
        ollama_models_dir: Arc::new(RwLock::new(init_ollama_dir)),
        shutdown_tx,
    });

    let mcp_listener = TcpListener::bind(mcp_addr)
        .await
        .map_err(|e| SupervisorError::Server(format!("MCP窓口バインド失敗 ({mcp_addr}): {e}")))?;
    let ui_listener = TcpListener::bind(ui_addr)
        .await
        .map_err(|e| SupervisorError::Server(format!("UI窓口バインド失敗 ({ui_addr}): {e}")))?;

    eprintln!(
        "[INFO] Tsukigasa LLM Supervisor（月暈） (Phase 7) を起動しました mcp_url=http://{mcp_addr}/mcp ui_ws_url=ws://{ui_addr}/ws active_backend={} settings={}",
        router_arc.active_backend(),
        cfg.settings_path.display()
    );

    let mcp_srv = async {
        axum::serve(mcp_listener, mcp_router)
            .await
            .map_err(|e| SupervisorError::Server(format!("MCPサーバー異常終了: {e}")))
    };
    let ui_srv = async {
        axum::serve(ui_listener, ui_router)
            .await
            .map_err(|e| SupervisorError::Server(format!("UIサーバー異常終了: {e}")))
    };

    tokio::select! {
        res = async { tokio::try_join!(mcp_srv, ui_srv) } => {
            res?;
        }
        sig = tokio::signal::ctrl_c() => {
            if let Err(e) = sig {
                eprintln!("[WARN] Ctrl+C シグナル待機エラー error={e}");
            } else {
                eprintln!("[INFO] シャットダウンシグナルを受信しました。ジョブ状態を記録します");
            }
            let interrupted = job_manager.shutdown_and_record().await?;
            llama_cpp.shutdown().await;
            arbiter_handle.abort();
            telemetry_handle.abort();
            detect_handle.abort();
            eprintln!("[INFO] 正常シャットダウン記録を完了しました interrupted={interrupted}");
        }
        _ = async {
            while !*shutdown_rx.borrow() {
                if shutdown_rx.changed().await.is_err() {
                    break;
                }
            }
        } => {
            eprintln!("[INFO] UI API (/api/shutdown) から安全終了要求を受信しました");
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            let interrupted = job_manager.shutdown_and_record().await?;
            llama_cpp.shutdown().await;
            arbiter_handle.abort();
            telemetry_handle.abort();
            detect_handle.abort();
            eprintln!("[INFO] 正常シャットダウン記録を完了しました interrupted={interrupted}");
        }
    }

    Ok(())
}
