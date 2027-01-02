//! 設定構造体および初期デフォルト値（付録A準拠）

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::{SupervisorError, SupervisorResult};

/// モデルプロファイル設定
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelProfile {
    /// モデル識別子（例: "qwen2.5-coder:7b"）
    pub model_id: String,
    /// バックエンド種別（例: "ollama"）
    pub backend: String,
    /// 既定のコンテキスト長（num_ctx）
    pub default_num_ctx: u64,
    /// Tool Calling 対応可否（未確認時は None）
    pub supports_tools: Option<bool>,
    /// 推論同時実行数（Ollama は基本 1）
    pub max_concurrent_inferences: Option<u32>,
    /// think 制御形式（"none" / "bool" / "level"）
    pub think_mode: Option<String>,
    /// モデル重みの概算サイズ（バイト、未設定時はフォールバック）
    #[serde(default)]
    pub size_bytes: Option<u64>,
    /// Transformer 層数（GQA KV 見積もり用）
    #[serde(default)]
    pub num_layers: Option<u64>,
    /// KV ヘッド数（GQA KV 見積もり用、隠れ次元で代用しない）
    #[serde(default)]
    pub num_kv_heads: Option<u64>,
    /// 1ヘッドあたりの次元数
    #[serde(default)]
    pub head_dim: Option<u64>,
    /// KV キャッシュの1要素あたりバイト数（FP16 = 2, Q8 = 1 等）
    #[serde(default)]
    pub kv_bytes_per_elem: Option<u64>,
    /// 自動割当時の最小コンテキスト長
    #[serde(default)]
    pub min_num_ctx: Option<u64>,
    /// 自動割当時の最大コンテキスト長
    #[serde(default)]
    pub max_num_ctx: Option<u64>,
}

/// スーパーバイザー全体の設定
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    /// 仮想MCP窓口（Streamable HTTP）の待受ポート
    // TODO: 要変更 - 実際の運用ポート仕様に合わせて調整すること
    pub mcp_port: u16,

    /// UI・監視向け WebSocket / HTTP 窓口の待受ポート
    // TODO: 要変更 - 実際の運用ポート仕様に合わせて調整すること
    pub ui_port: u16,

    /// Ollama ベースURL
    // TODO: 要変更 - 実際のOllama接続先に合わせて変更すること
    pub ollama_base_url: String,

    /// llama.cpp (`llama-server`) ベース URL（任意、外部起動済みサーバー接続用）
    pub llama_cpp_base_url: Option<String>,

    /// llama.cpp (`llama-server`) API キー（任意）
    pub llama_cpp_api_key: Option<String>,

    /// llama.cpp (`llama-server.exe`) 自動起動用の実行ファイルパス（任意）
    pub llama_server_path: Option<String>,

    /// llama.cpp 追加 DLL フォルダ（任意：別解凍した `cudart` フォルダ等）
    pub llama_cpp_dll_dir: Option<String>,

    /// llama.cpp 自動起動時の待受ポート（既定: 8080）
    pub llama_cpp_port: u16,

    /// llama.cpp 自動起動時の GPU レイヤー数 `-ngl`（既定: 99）
    pub llama_cpp_ngl: u32,

    /// LM Studio ベース URL（任意、設定時のみ登録）
    pub lm_studio_base_url: Option<String>,

    /// LM Studio API キー（任意）
    pub lm_studio_api_key: Option<String>,

    /// OpenAI 互換バックエンドのベース URL（任意、Linux/WSL2 互換枠・設定時のみ有効化）
    pub openai_compat_base_url: Option<String>,

    /// OpenAI 互換バックエンドの API キー（任意）
    pub openai_compat_api_key: Option<String>,

    /// OpenAI 互換バックエンドの識別名（既定: "openai-compat"）
    pub openai_compat_name: String,

    /// 環境変数で明示指定されたアクティブバックエンド名（未指定時は永続化設定 → "ollama"）
    pub active_backend: Option<String>,

    /// 手動設定の永続化 JSON ファイルパス（既定: data/settings.json）
    pub settings_path: PathBuf,

    /// 共有モデルディレクトリ（任意、Ollama ハードリンク同期先）
    pub shared_models_dir: Option<String>,

    /// Ollama モデルルートディレクトリ上書き（任意、未指定時は OLLAMA_MODELS → ~/.ollama/models）
    pub ollama_models_dir: Option<String>,

    /// UI 経路 Auto-Continue の最大自動継続回数（既定: 3）
    pub ui_max_auto_continue: u32,

    /// 思考継続時間の上限警告しきい値（秒、既定: 600）
    pub thinking_max_secs: u64,

    /// 議会（Council）の1ターンあたりタイムアウト（秒、既定: 120）
    pub council_turn_timeout_secs: u64,

    /// モデル未指定時に使用するデフォルトモデル
    // TODO: 要変更 - 実際の環境に合わせて変更すること
    pub default_model: String,

    /// プロファイル未登録モデルに対する既定のコンテキスト長（既定: 8192）
    pub default_num_ctx: u64,

    /// ブラウザ接続時に許可する Origin リスト
    pub allowed_origins: Vec<String>,

    /// WebSocket ブロードキャストチャネルのバッファ容量
    pub event_channel_capacity: usize,

    /// ジョブジャーナル（追記専用 JSONL）の保存パス
    pub journal_path: PathBuf,

    /// 詳細トランスクリプト（プロンプト・思考・回答・診断メタデータ）の記録有無（既定: false）
    pub record_transcript: bool,

    /// 詳細トランスクリプト（追記専用 JSONL）の保存パス
    pub transcript_path: PathBuf,

    /// 記録時のプライバシー保護（シークレット系パターンを `[REDACTED]` 化、既定: true）
    pub privacy_mask_record: bool,

    /// 出力（ダウンロード）時のプライバシー保護（本文除外＋シークレット系マスク、既定: true）
    pub privacy_mask_export: bool,

    /// 完了結果の保持期間（秒、既定: 3600 = 1時間）
    pub result_ttl_secs: u64,

    /// 完了結果の最大保持件数（既定: 100）
    pub max_stored_results: usize,

    /// 1件あたりの結果サイズ上限（バイト、既定: 16 MiB）
    pub max_result_bytes_per_job: usize,

    /// 合計結果サイズ上限（バイト、既定: 256 MiB）
    pub max_total_result_bytes: usize,

    /// 結果破棄後の墓標（ID・最終状態・時刻）保持期間（秒、既定: 86400 = 24時間）
    pub tombstone_ttl_secs: u64,

    /// `continue_from` の最大継続回数（既定: 5回）
    pub max_continue_count: u32,

    /// 入力トークン概算の安全率（例: 0.90）
    pub input_token_safety_ratio: f64,

    /// 推論同時実行数上限（基本: 1、非プリエンプティブ原則）
    pub max_concurrent_inferences: usize,

    /// UI 待機予約の「多い／少ない」境界（既定: 3件以上で「多い」）
    pub ui_queue_busy_threshold: usize,

    /// エイジング開始待機時間（UI 経路、秒、既定: 60）
    pub aging_start_ui_secs: u64,

    /// エイジング開始待機時間（エージェント経路、秒、既定: 180）
    pub aging_start_agent_secs: u64,

    /// エイジング 1 段階上昇間隔（秒、既定: 30）
    pub aging_step_secs: u64,

    /// 飢餓救済の対象となる待ち時間（UI 経路、秒、既定: 180）
    pub rescue_wait_ui_secs: u64,

    /// 飢餓救済の対象となる待ち時間（エージェント経路、秒、既定: 300）
    pub rescue_wait_agent_secs: u64,

    /// 先頭救済対象が確定してから開始する最大件数上限（既定: 10 件以内）
    pub rescue_max_deferrals: usize,

    /// 同点タイブレーク時の同一モデル連続処理上限（既定: 5 件）
    pub max_same_model_streak: usize,

    /// キュー待機タイムアウト（秒、既定: 300）
    pub queue_wait_timeout_secs: u64,

    /// 複数モデル同時ロードを許可するか（既定: false = 単一モデル基本）
    pub allow_multi_model_load: bool,

    /// メインメモリ（RAM）オフロードを許可するか（既定: false = VRAM 内完結）
    pub allow_ram_offload: bool,

    /// VRAM 予算フォールバック値（バイト、nvidia-smi 未取得時用）
    pub vram_budget_bytes: Option<u64>,

    /// 搭載メインメモリ容量フォールバック値（バイト）
    pub ram_total_bytes: Option<u64>,

    /// オフロード時の OS 予約メモリ（バイト、既定: 2 GiB）
    pub os_reserved_ram_bytes: u64,

    /// オフロード時のブラウザ等予約メモリ（バイト、既定: 1 GiB、ユーザー手動設定可）
    pub browser_reserved_ram_bytes: u64,

    /// 簡易メモリ見積もりの安全マージン率（既定: 0.15 = 15%）
    pub memory_safety_margin_ratio: f64,

    /// スタール警告（ロード・prefill 中の無通信秒数、既定: 180）
    pub stall_prefill_warn_secs: u64,

    /// スタール警告（生成開始後の無通信秒数、既定: 30）
    pub stall_gen_warn_secs: u64,

    /// スタールエラー候補（生成開始後の無通信秒数、既定: 90）
    pub stall_gen_error_secs: u64,

    /// 低速警告しきい値（tokens/s、既定: 2.0）
    pub slow_tps_threshold: f64,

    /// 低速警告の発火継続時間（秒、既定: 30）
    pub slow_tps_duration_secs: u64,

    /// ログ・トランスクリプト1ファイルあたりのサイズ上限（バイト、既定: 16 MiB）
    pub max_log_file_bytes: u64,

    /// 1 ジョブの最大実行時間上限（秒、既定: 600 秒）
    pub max_job_exec_secs: u64,

    /// 1 ジョブの最大出力サイズ上限（バイト、既定: 2 MiB）
    pub max_job_output_bytes: usize,

    /// エントロピー低下検知のスライディングウィンドウ文字数（既定: 512）
    pub entropy_window_chars: usize,

    /// エントロピー低下検知を開始する最小サンプル文字数（既定: 256）
    pub entropy_min_sample_chars: usize,

    /// 文字レベル Shannon エントロピー警告しきい値（bits/char、既定: 1.5）
    pub entropy_warn_threshold: f64,

    /// エントロピー低下検知を評価する間隔文字数（既定: 64）
    pub entropy_check_interval_chars: usize,

    /// 短周期パターン連続反復で警告する回数しきい値（既定: 6）
    pub entropy_repeat_warn_count: usize,

    /// [実験的] 低エントロピー検知時に自動でリトライするか（既定: false）
    pub experimental_auto_retry_on_low_entropy: bool,

    /// [実験的] 低エントロピー自動リトライの最大回数（1〜3、既定: 1）
    pub experimental_auto_retry_max: u32,

    /// 設定済みモデルプロファイル一覧
    pub model_profiles: Vec<ModelProfile>,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            mcp_port: 18080,
            ui_port: 18081,
            ollama_base_url: "http://127.0.0.1:11434".to_string(),
            llama_cpp_base_url: None,
            llama_cpp_api_key: None,
            llama_server_path: None,
            llama_cpp_dll_dir: None,
            llama_cpp_port: 8080,
            llama_cpp_ngl: 99,
            lm_studio_base_url: None,
            lm_studio_api_key: None,
            openai_compat_base_url: None,
            openai_compat_api_key: None,
            openai_compat_name: "openai-compat".to_string(),
            active_backend: None,
            settings_path: PathBuf::from("data/settings.json"),
            shared_models_dir: None,
            ollama_models_dir: None,
            ui_max_auto_continue: 3,
            thinking_max_secs: 600,
            council_turn_timeout_secs: 120,
            default_model: "qwen2.5-coder:7b".to_string(),
            default_num_ctx: 8192,
            allowed_origins: Self::default_allowed_origins_for_port(18081),
            event_channel_capacity: 1024,
            journal_path: PathBuf::from("data/jobs/journal.jsonl"),
            record_transcript: false,
            transcript_path: PathBuf::from("data/jobs/transcript.jsonl"),
            privacy_mask_record: true,
            privacy_mask_export: true,
            result_ttl_secs: 3600,
            max_stored_results: 100,
            max_result_bytes_per_job: 16 * 1024 * 1024,
            max_total_result_bytes: 256 * 1024 * 1024,
            tombstone_ttl_secs: 86400,
            max_continue_count: 5,
            input_token_safety_ratio: 0.90,
            max_concurrent_inferences: 1,
            ui_queue_busy_threshold: 3,
            aging_start_ui_secs: 60,
            aging_start_agent_secs: 180,
            aging_step_secs: 30,
            rescue_wait_ui_secs: 180,
            rescue_wait_agent_secs: 300,
            rescue_max_deferrals: 10,
            max_same_model_streak: 5,
            queue_wait_timeout_secs: 300,
            allow_multi_model_load: false,
            allow_ram_offload: false,
            vram_budget_bytes: None,
            ram_total_bytes: None,
            os_reserved_ram_bytes: 2 * 1024 * 1024 * 1024,
            browser_reserved_ram_bytes: 1024 * 1024 * 1024,
            memory_safety_margin_ratio: 0.15,
            stall_prefill_warn_secs: 180,
            stall_gen_warn_secs: 30,
            stall_gen_error_secs: 90,
            slow_tps_threshold: 2.0,
            slow_tps_duration_secs: 30,
            max_log_file_bytes: 16 * 1024 * 1024,
            max_job_exec_secs: 600,
            max_job_output_bytes: 2 * 1024 * 1024,
            entropy_window_chars: 512,
            entropy_min_sample_chars: 256,
            entropy_warn_threshold: 1.5,
            entropy_check_interval_chars: 64,
            entropy_repeat_warn_count: 6,
            experimental_auto_retry_on_low_entropy: false,
            experimental_auto_retry_max: 1,
            model_profiles: vec![
                ModelProfile {
                    model_id: "qwen2.5-coder:7b".to_string(),
                    backend: "ollama".to_string(),
                    default_num_ctx: 4096,
                    supports_tools: Some(true),
                    max_concurrent_inferences: Some(1),
                    think_mode: Some("none".to_string()),
                    size_bytes: Some(4_700_000_000),
                    num_layers: Some(28),
                    num_kv_heads: Some(4),
                    head_dim: Some(128),
                    kv_bytes_per_elem: Some(2),
                    min_num_ctx: Some(2048),
                    max_num_ctx: Some(32768),
                },
                ModelProfile {
                    model_id: "qwen2.5-coder:3b".to_string(),
                    backend: "ollama".to_string(),
                    default_num_ctx: 4096,
                    supports_tools: Some(true),
                    max_concurrent_inferences: Some(1),
                    think_mode: Some("none".to_string()),
                    size_bytes: Some(2_200_000_000),
                    num_layers: Some(36),
                    num_kv_heads: Some(2),
                    head_dim: Some(128),
                    kv_bytes_per_elem: Some(2),
                    min_num_ctx: Some(2048),
                    max_num_ctx: Some(32768),
                },
            ],
        }
    }
}

impl SupervisorConfig {
    /// 環境変数から設定を読み込み、妥当性を検証する
    pub fn from_env() -> SupervisorResult<Self> {
        let mut cfg = Self::default();

        if let Ok(port_str) = std::env::var("SUPERVISOR_MCP_PORT") {
            cfg.mcp_port = port_str.parse::<u16>().map_err(|e| {
                SupervisorError::Validation(format!("SUPERVISOR_MCP_PORT が不正です: {e}"))
            })?;
        }
        if let Ok(port_str) = std::env::var("SUPERVISOR_UI_PORT") {
            cfg.ui_port = port_str.parse::<u16>().map_err(|e| {
                SupervisorError::Validation(format!("SUPERVISOR_UI_PORT が不正です: {e}"))
            })?;
        }
        if let Ok(url) = std::env::var("OLLAMA_BASE_URL") {
            if url.trim().is_empty() {
                return Err(SupervisorError::Validation(
                    "OLLAMA_BASE_URL は空にできません".to_string(),
                ));
            }
            cfg.ollama_base_url = url.trim_end_matches('/').to_string();
        }
        if let Ok(url) = std::env::var("LLAMA_CPP_BASE_URL") {
            if !url.trim().is_empty() {
                cfg.llama_cpp_base_url = Some(url.trim().trim_end_matches('/').to_string());
            }
        }
        if let Ok(key) = std::env::var("LLAMA_CPP_API_KEY") {
            if !key.trim().is_empty() {
                cfg.llama_cpp_api_key = Some(key.trim().to_string());
            }
        }
        if let Ok(bin) = std::env::var("LLAMA_SERVER_PATH") {
            if !bin.trim().is_empty() {
                cfg.llama_server_path = Some(bin.trim().to_string());
            }
        }
        if let Ok(dd) = std::env::var("LLAMA_CPP_DLL_DIR") {
            if !dd.trim().is_empty() {
                cfg.llama_cpp_dll_dir = Some(dd.trim().to_string());
            }
        }
        if let Ok(p) = std::env::var("LLAMA_CPP_PORT") {
            if !p.trim().is_empty() {
                let parsed = p.parse::<u16>().map_err(|e| {
                    SupervisorError::Validation(format!("LLAMA_CPP_PORT が不正です: {e}"))
                })?;
                if parsed < 1024 {
                    return Err(SupervisorError::Validation(
                        "LLAMA_CPP_PORT は 1024 以上を指定してください".to_string(),
                    ));
                }
                cfg.llama_cpp_port = parsed;
            }
        }
        if let Ok(ngl) = std::env::var("LLAMA_CPP_NGL") {
            if !ngl.trim().is_empty() {
                let parsed = ngl.parse::<u32>().map_err(|e| {
                    SupervisorError::Validation(format!("LLAMA_CPP_NGL が不正です: {e}"))
                })?;
                cfg.llama_cpp_ngl = parsed.min(999);
            }
        }
        if let Ok(url) = std::env::var("LM_STUDIO_BASE_URL") {
            if !url.trim().is_empty() {
                cfg.lm_studio_base_url = Some(url.trim().trim_end_matches('/').to_string());
            }
        }
        if let Ok(key) = std::env::var("LM_STUDIO_API_KEY") {
            if !key.trim().is_empty() {
                cfg.lm_studio_api_key = Some(key.trim().to_string());
            }
        }
        if let Ok(url) = std::env::var("OPENAI_COMPAT_BASE_URL") {
            if !url.trim().is_empty() {
                cfg.openai_compat_base_url = Some(url.trim().trim_end_matches('/').to_string());
            }
        }
        if let Ok(key) = std::env::var("OPENAI_COMPAT_API_KEY") {
            if !key.trim().is_empty() {
                cfg.openai_compat_api_key = Some(key.trim().to_string());
            }
        }
        if let Ok(name) = std::env::var("OPENAI_COMPAT_NAME") {
            if !name.trim().is_empty() {
                cfg.openai_compat_name = name.trim().to_string();
            }
        }
        if let Ok(ab) = std::env::var("SUPERVISOR_ACTIVE_BACKEND") {
            if !ab.trim().is_empty() {
                cfg.active_backend = Some(ab.trim().to_string());
            }
        }
        if let Ok(spath) = std::env::var("SUPERVISOR_SETTINGS_PATH") {
            if !spath.trim().is_empty() {
                cfg.settings_path = PathBuf::from(spath.trim());
            }
        }
        if let Ok(sdir) = std::env::var("SUPERVISOR_SHARED_MODELS_DIR") {
            if !sdir.trim().is_empty() {
                cfg.shared_models_dir = Some(sdir.trim().to_string());
            }
        }
        if let Ok(odir) = std::env::var("OLLAMA_MODELS") {
            if !odir.trim().is_empty() {
                cfg.ollama_models_dir = Some(odir.trim().to_string());
            }
        }
        if let Ok(model) = std::env::var("DEFAULT_LLM_MODEL") {
            if !model.trim().is_empty() {
                cfg.default_model = model;
            }
        }
        if let Ok(v) = std::env::var("SUPERVISOR_DEFAULT_NUM_CTX") {
            if !v.trim().is_empty() {
                let parsed = v.parse::<u64>().map_err(|e| {
                    SupervisorError::Validation(format!("SUPERVISOR_DEFAULT_NUM_CTX が不正です: {e}"))
                })?;
                if parsed < 512 {
                    return Err(SupervisorError::Validation(
                        "SUPERVISOR_DEFAULT_NUM_CTX は 512 以上を指定してください".to_string(),
                    ));
                }
                cfg.default_num_ctx = parsed;
            }
        }
        if let Ok(jpath) = std::env::var("SUPERVISOR_JOURNAL_PATH") {
            if !jpath.trim().is_empty() {
                cfg.journal_path = PathBuf::from(jpath);
            }
        }
        if let Ok(tpath) = std::env::var("SUPERVISOR_TRANSCRIPT_PATH") {
            if !tpath.trim().is_empty() {
                cfg.transcript_path = PathBuf::from(tpath);
            }
        }
        if let Ok(v) = std::env::var("SUPERVISOR_RECORD_TRANSCRIPT") {
            cfg.record_transcript = matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes");
        }
        if let Ok(v) = std::env::var("SUPERVISOR_PRIVACY_MASK_RECORD") {
            cfg.privacy_mask_record = !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no");
        }
        if let Ok(v) = std::env::var("SUPERVISOR_PRIVACY_MASK_EXPORT") {
            cfg.privacy_mask_export = !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no");
        }
        if let Ok(v) = std::env::var("SUPERVISOR_MAX_CONCURRENT_INFERENCES") {
            let parsed = v.parse::<usize>().map_err(|e| {
                SupervisorError::Validation(format!("SUPERVISOR_MAX_CONCURRENT_INFERENCES が不正です: {e}"))
            })?;
            if parsed == 0 {
                return Err(SupervisorError::Validation(
                    "SUPERVISOR_MAX_CONCURRENT_INFERENCES は 1 以上を指定してください".to_string(),
                ));
            }
            cfg.max_concurrent_inferences = parsed;
        }
        if let Ok(v) = std::env::var("SUPERVISOR_ALLOW_MULTI_MODEL_LOAD") {
            cfg.allow_multi_model_load = matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes");
        }
        if let Ok(v) = std::env::var("SUPERVISOR_ALLOW_RAM_OFFLOAD") {
            cfg.allow_ram_offload = matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes");
        }
        if let Ok(v) = std::env::var("SUPERVISOR_VRAM_BUDGET_MB") {
            if !v.trim().is_empty() {
                let mb = v.parse::<u64>().map_err(|e| {
                    SupervisorError::Validation(format!("SUPERVISOR_VRAM_BUDGET_MB が不正です: {e}"))
                })?;
                cfg.vram_budget_bytes = Some(mb.saturating_mul(1024 * 1024));
            }
        }
        if let Ok(v) = std::env::var("SUPERVISOR_RAM_TOTAL_MB") {
            if !v.trim().is_empty() {
                let mb = v.parse::<u64>().map_err(|e| {
                    SupervisorError::Validation(format!("SUPERVISOR_RAM_TOTAL_MB が不正です: {e}"))
                })?;
                cfg.ram_total_bytes = Some(mb.saturating_mul(1024 * 1024));
            }
        }
        if let Ok(v) = std::env::var("SUPERVISOR_BROWSER_RESERVED_RAM_MB") {
            if !v.trim().is_empty() {
                let mb = v.parse::<u64>().map_err(|e| {
                    SupervisorError::Validation(format!("SUPERVISOR_BROWSER_RESERVED_RAM_MB が不正です: {e}"))
                })?;
                cfg.browser_reserved_ram_bytes = mb.saturating_mul(1024 * 1024);
            }
        }
        if let Ok(v) = std::env::var("SUPERVISOR_MAX_LOG_FILE_BYTES") {
            if !v.trim().is_empty() {
                let b = v.parse::<u64>().map_err(|e| {
                    SupervisorError::Validation(format!("SUPERVISOR_MAX_LOG_FILE_BYTES が不正です: {e}"))
                })?;
                if b < 1024 {
                    return Err(SupervisorError::Validation(
                        "SUPERVISOR_MAX_LOG_FILE_BYTES は 1024 以上を指定してください".to_string(),
                    ));
                }
                cfg.max_log_file_bytes = b;
            }
        }
        if let Ok(v) = std::env::var("SUPERVISOR_MAX_JOB_EXEC_SECS") {
            if !v.trim().is_empty() {
                let s = v.parse::<u64>().map_err(|e| {
                    SupervisorError::Validation(format!("SUPERVISOR_MAX_JOB_EXEC_SECS が不正です: {e}"))
                })?;
                if !(30..=7200).contains(&s) {
                    return Err(SupervisorError::Validation(
                        "SUPERVISOR_MAX_JOB_EXEC_SECS は 30〜7200 秒を指定してください".to_string(),
                    ));
                }
                cfg.max_job_exec_secs = s;
            }
        }
        if let Ok(v) = std::env::var("SUPERVISOR_MAX_JOB_OUTPUT_BYTES") {
            if !v.trim().is_empty() {
                let b = v.parse::<usize>().map_err(|e| {
                    SupervisorError::Validation(format!("SUPERVISOR_MAX_JOB_OUTPUT_BYTES が不正です: {e}"))
                })?;
                if !(64 * 1024..=16 * 1024 * 1024).contains(&b) {
                    return Err(SupervisorError::Validation(
                        "SUPERVISOR_MAX_JOB_OUTPUT_BYTES は 64 KiB〜16 MiB を指定してください".to_string(),
                    ));
                }
                cfg.max_job_output_bytes = b;
            }
        }

        if cfg.mcp_port == cfg.ui_port {
            return Err(SupervisorError::Validation(
                "MCPポートとUIポートは別々のポートを指定してください".to_string(),
            ));
        }

        cfg.allowed_origins = Self::default_allowed_origins_for_port(cfg.ui_port);

        Ok(cfg)
    }

    /// UI ポートに対応する既定の許可 Origin リストを生成する
    fn default_allowed_origins_for_port(port: u16) -> Vec<String> {
        vec![
            format!("http://localhost:{port}"),
            format!("http://127.0.0.1:{port}"),
        ]
    }

    /// 指定モデルの `default_num_ctx` を取得する（未登録時は `self.default_num_ctx`）
    pub fn num_ctx_for_model(&self, model: &str) -> u64 {
        self.profile_for_model(model)
            .map(|p| p.default_num_ctx)
            .unwrap_or(self.default_num_ctx)
    }

    /// 指定モデルのプロファイルを取得する
    pub fn profile_for_model(&self, model: &str) -> Option<&ModelProfile> {
        self.model_profiles.iter().find(|p| p.model_id == model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 未登録モデルのnum_ctxはdefault_num_ctxが既定値8192で返ること() {
        let mut cfg = SupervisorConfig::default();
        assert_eq!(cfg.num_ctx_for_model("ollama:qwen3.5:4b"), 8192);
        cfg.default_num_ctx = 16384;
        assert_eq!(cfg.num_ctx_for_model("ollama:qwen3.5:4b"), 16384);
    }

    #[test]
    fn uiポートに応じた許可originが生成されること() {
        assert_eq!(
            SupervisorConfig::default_allowed_origins_for_port(18081),
            vec!["http://localhost:18081", "http://127.0.0.1:18081"]
        );
        assert_eq!(
            SupervisorConfig::default_allowed_origins_for_port(19081),
            vec!["http://localhost:19081", "http://127.0.0.1:19081"]
        );
    }
}
