//! リソース枠管理サービス（ResourceManager：同時ロード数・簡易メモリ予算・実測連携・安全な num_ctx 自動割当）

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::sync::RwLock;

use crate::adapter::llama_cpp::{LlamaCppManagedAdapter, RamCachedModelInfo};
use crate::boundary::llm::{LlmBackend, LoadedModelInfo};
use crate::config::{ModelProfile, SupervisorConfig};
use crate::error::SupervisorResult;
use crate::service::backend_router::BackendRouter;
use crate::service::event_publisher::{AlertLevel, EventPublisher, SupervisorEvent};

/// VRAM 容量の取得元区分
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemorySource {
    /// `nvidia-smi` 等による実測値
    Measured,
    /// 設定ファイル・環境変数によるフォールバック値
    Configured,
    /// 取得不能
    Unknown,
}

/// VRAM / RAM ロード戦略（3 モード切替）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VramLoadStrategy {
    /// 単一ロード（省メモリ・既定）
    Single,
    /// VRAM 複数モデル同時ロード（Ollama / LM Studio 向け）
    VramMulti,
    /// RAM スワップ高速切替（実行中 1 モデルを GPU 最大載せ＋待機モデルを RAM ページキャッシュへ事前ウォームアップ）
    RamSwap,
}

impl VramLoadStrategy {
    pub fn from_str_opt(s: Option<&str>) -> Option<Self> {
        match s.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("single") => Some(Self::Single),
            Some("vram_multi") => Some(Self::VramMulti),
            Some("ram_swap") => Some(Self::RamSwap),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::VramMulti => "vram_multi",
            Self::RamSwap => "ram_swap",
        }
    }
}

/// RAM スワップ予算の決定モード
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RamSwapBudgetMode {
    /// 空き RAM 安全予算を自動算出
    Auto,
    /// 自動算出値にオフセット（±GiB）を加減算
    AutoOffset,
    /// 固定容量（GiB）を指定
    Fixed,
}

impl RamSwapBudgetMode {
    /// 文字列からモードを解析する
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim() {
            "auto" => Some(Self::Auto),
            "auto_offset" => Some(Self::AutoOffset),
            "fixed" => Some(Self::Fixed),
            _ => None,
        }
    }

    /// 永続化・API 表示用の文字列表現を返す
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::AutoOffset => "auto_offset",
            Self::Fixed => "fixed",
        }
    }
}

/// RAM スワップ予算のフォールバック上限（RAM 情報取得失敗時のみ使用: 16 GiB）
pub const DEFAULT_RAM_SWAP_FALLBACK_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// RAM スワップ予算の OS 安全マージン最小値（8 GiB）
pub const RAM_SWAP_MIN_SAFETY_MARGIN_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// RAM スワップ予算のオフセット最小・最大（GiB）
pub const RAM_SWAP_OFFSET_MIN_GB: i64 = -64;
pub const RAM_SWAP_OFFSET_MAX_GB: i64 = 64;

/// 物理 RAM 情報から RAM スワップの安全予算（バイト）を算出する共通関数
///
/// - `auto`: `(ram_free + ram_cached) - max(8 GiB, total × 20%)`
/// - `auto_offset`: `auto` 算出値 + `offset_gb × 1 GiB`（`0..=total - safety_margin` でクランプ）
/// - `fixed`: `fixed_gb × 1 GiB`（未指定時は `auto` と同じ）
pub fn compute_ram_swap_budget_bytes(
    mode: RamSwapBudgetMode,
    offset_gb: i64,
    fixed_gb: Option<u64>,
    ram_total_bytes: Option<u64>,
    ram_free_bytes: Option<u64>,
    ram_cached_bytes: u64,
) -> u64 {
    let gib = 1024u64 * 1024 * 1024;
    if mode == RamSwapBudgetMode::Fixed {
        if let Some(gb) = fixed_gb {
            return gb.saturating_mul(gib);
        }
    }

    let (Some(total), Some(free)) = (ram_total_bytes, ram_free_bytes) else {
        // RAM 情報取得失敗時の安全なフォールバック
        return match mode {
            RamSwapBudgetMode::AutoOffset => {
                let base_i128 = DEFAULT_RAM_SWAP_FALLBACK_BYTES as i128;
                let off_i128 = (offset_gb.clamp(RAM_SWAP_OFFSET_MIN_GB, RAM_SWAP_OFFSET_MAX_GB) as i128)
                    .saturating_mul(gib as i128);
                base_i128.saturating_add(off_i128).max(0) as u64
            }
            _ => DEFAULT_RAM_SWAP_FALLBACK_BYTES,
        };
    };

    let safety_margin = (total / 5).max(RAM_SWAP_MIN_SAFETY_MARGIN_BYTES);
    let max_usable = total.saturating_sub(safety_margin);
    let base = free
        .saturating_add(ram_cached_bytes)
        .saturating_sub(safety_margin)
        .min(max_usable);

    match mode {
        RamSwapBudgetMode::Auto | RamSwapBudgetMode::Fixed => base,
        RamSwapBudgetMode::AutoOffset => {
            let clamped_off = offset_gb.clamp(RAM_SWAP_OFFSET_MIN_GB, RAM_SWAP_OFFSET_MAX_GB);
            let adj = (base as i128).saturating_add((clamped_off as i128).saturating_mul(gib as i128));
            adj.clamp(0, max_usable as i128) as u64
        }
    }
}

/// VRAM / RAM ロード戦略の動的設定（UI オプション・永続化対象）
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ResourceLoadOptions {
    /// ロード戦略（後方互換用サマリ: `single` / `vram_multi` / `ram_swap`）
    pub strategy: VramLoadStrategy,
    /// 複数モデル同時ロードを許可するか（独立フラグ・RAM スワップと併用可能）
    pub allow_multi_model_load: bool,
    /// 同時ロード上限個数（None = オート / Some(2..=8) = 個数指定）
    pub max_loaded_models: Option<usize>,
    /// RAM スワップ高速切替を有効化するか（独立フラグ・複数ロードと併用可能）
    pub enable_ram_swap: bool,
    /// RAM スワップ予算モード（`"auto"` / `"auto_offset"` / `"fixed"`）
    pub ram_swap_budget_mode: String,
    /// RAM スワップ予算オフセット（`auto_offset` 時の `-64..=64` GiB）
    pub ram_swap_budget_offset_gb: i64,
    /// RAM スワップ時のウォームキャッシュ予算上限（GiB、`fixed` 時のみ有効）
    pub ram_swap_budget_gb: Option<u64>,
    /// RAM スワップ有効時に議会参加モデルを事前 RAM ウォームアップするか（既定 true）
    pub council_ram_warmup: bool,
}

/// UI / 監視 API へ返すリソーススナップショット
#[derive(Debug, Clone, Serialize)]
pub struct ResourceSnapshot {
    /// VRAM 総量（バイト）
    pub vram_total_bytes: Option<u64>,
    /// VRAM 空き容量（バイト）
    pub vram_free_bytes: Option<u64>,
    /// VRAM 値の取得元（measured / configured / unknown）
    pub vram_source: MemorySource,
    /// ロード済みモデルの重み推定占有量（バイト）
    pub vram_model_weights_bytes: u64,
    /// ロード済みモデルの KV キャッシュ推定占有量（バイト）
    pub vram_kv_cache_bytes: u64,
    /// OS・他アプリ等のその他 VRAM 使用量（バイト）
    pub vram_other_bytes: u64,
    /// VRAM 操作状態（"idle" / "loading" / "unloading"）
    pub vram_activity: String,
    /// メインメモリオフロード許可フラグ
    pub allow_ram_offload: bool,
    /// オフロード時の利用可能 RAM 予算（バイト、無効時は None）
    pub ram_offload_budget_bytes: Option<u64>,
    /// VRAM / RAM ロード戦略
    pub load_strategy: VramLoadStrategy,
    /// 複数モデル同時ロード許可フラグ
    pub allow_multi_model_load: bool,
    /// 同時ロード上限個数（None = オート）
    pub max_loaded_models: Option<usize>,
    /// 推論同時実行数上限（ロード数とは独立）
    pub max_concurrent_inferences: usize,
    /// 現在バックエンドにロード中のモデル一覧（`/api/ps` 等）
    pub loaded_models: Vec<LoadedModelInfo>,
    /// スーパーバイザー側で記録した最終使用モデル（照会非対応バックエンド用）
    pub last_used_model: Option<String>,
    /// OS 物理 RAM 総量（バイト・実測可能時）
    pub ram_total_bytes: Option<u64>,
    /// OS 物理 RAM 空き容量（バイト・実測可能時）
    pub ram_free_bytes: Option<u64>,
    /// OS キャッシュ済み（SystemCache / スタンバイ合計、バイト・実測可能時）
    pub ram_os_cache_bytes: Option<u64>,
    /// スーパーバイザーが RAM キャッシュ常駐しているモデル合計（バイト）
    pub ram_cached_bytes: u64,
    /// RAM キャッシュ常駐中のモデル一覧
    pub ram_cached_models: Vec<RamCachedModelInfo>,
    /// RAM キャッシュ操作状態（`"idle"` / `"warming"` / `"unloading"`）
    pub ram_activity: String,
    /// リアルタイム・データフロー方向
    /// (`"idle"` / `"ssd_to_ram"` / `"ram_to_vram"` / `"ssd_to_vram"` / `"vram_to_ram"` / `"vram_release"`)
    pub data_flow: String,
}

/// 推論実行前のメモリ予算・コンテキスト長割当計画
#[derive(Debug, Clone)]
pub struct AllocationPlan {
    /// 自動調整後の安全な `num_ctx`
    pub effective_num_ctx: u64,
    /// 見積もり必要メモリ（バイト、モデルサイズ＋KV概算＋安全マージン）
    #[allow(dead_code)]
    pub estimated_required_bytes: u64,
    /// 割当時に参照した利用可能予算（バイト）
    #[allow(dead_code)]
    pub available_budget_bytes: Option<u64>,
    /// 既存ロード済みモデルからの切替が発生するか
    #[allow(dead_code)]
    pub will_switch_model: bool,
    /// コンテキスト長縮小や予算超過の警告メッセージ（ある場合）
    pub warning: Option<String>,
}

/// バックエンドごとの利用可能モデル一覧（UI ドロップダウン用）
#[derive(Debug, Clone, Serialize)]
pub struct BackendModelsGroup {
    pub backend: String,
    /// バックエンドへ接続・利用可能か（UI プルダウンの絞り込み用）
    pub available: bool,
    pub models: Vec<String>,
}

/// リソース枠管理サービス
#[derive(Clone)]
pub struct ResourceManager {
    config: SupervisorConfig,
    backend: Arc<dyn LlmBackend>,
    router: Option<Arc<BackendRouter>>,
    llama_cpp: Option<Arc<LlamaCppManagedAdapter>>,
    publisher: EventPublisher,
    last_used_model: Arc<RwLock<Option<String>>>,
    /// モデルごとの最終使用時刻（同時ロード超過時の LRU 退避候補選定用）
    model_last_used_at: Arc<RwLock<HashMap<String, Instant>>>,
    cached_loaded_models: Arc<RwLock<Vec<LoadedModelInfo>>>,
    cached_snapshot: Arc<RwLock<Option<ResourceSnapshot>>>,
    /// バックエンド別モデル一覧の TTL キャッシュ（未起動バックエンドの毎回タイムアウト待ちを回避）
    cached_backend_models: Arc<RwLock<Option<(Instant, Vec<BackendModelsGroup>)>>>,
    activity: Arc<RwLock<String>>,
    /// 実測差分（モデル増加・減少）から自動検知した一時的な VRAM 操作状態（有効期限付き）
    transient_activity: Arc<RwLock<Option<(String, Instant)>>>,
    /// 同時ロード許可・上限個数の動的設定
    load_options: Arc<RwLock<ResourceLoadOptions>>,
    /// 既定コンテキスト長（動的設定、既定 8192）
    default_num_ctx: Arc<std::sync::atomic::AtomicU64>,
    /// 入力ベース自動コンテキスト拡張を有効化するか（縮小再起動なし、既定 true）
    auto_ctx_expand: Arc<std::sync::atomic::AtomicBool>,
    /// バックエンド到達不能アラートの重複抑止フラグ
    backend_unreachable_alerted: Arc<std::sync::atomic::AtomicBool>,
}

impl ResourceManager {
    /// `ResourceManager` を生成する（単一バックエンド・テスト用）
    #[cfg(test)]
    pub fn new(
        config: SupervisorConfig,
        backend: Arc<dyn LlmBackend>,
        publisher: EventPublisher,
    ) -> Self {
        let init_multi = config.allow_multi_model_load;
        let init_default_ctx = config.default_num_ctx;
        Self {
            config,
            backend,
            router: None,
            llama_cpp: None,
            publisher,
            last_used_model: Arc::new(RwLock::new(None)),
            model_last_used_at: Arc::new(RwLock::new(HashMap::new())),
            cached_loaded_models: Arc::new(RwLock::new(Vec::new())),
            cached_snapshot: Arc::new(RwLock::new(None)),
            cached_backend_models: Arc::new(RwLock::new(None)),
            activity: Arc::new(RwLock::new("idle".to_string())),
            transient_activity: Arc::new(RwLock::new(None)),
            load_options: Arc::new(RwLock::new(ResourceLoadOptions {
                strategy: if init_multi {
                    VramLoadStrategy::VramMulti
                } else {
                    VramLoadStrategy::Single
                },
                allow_multi_model_load: init_multi,
                max_loaded_models: None,
                enable_ram_swap: false,
                ram_swap_budget_mode: "auto".to_string(),
                ram_swap_budget_offset_gb: 0,
                ram_swap_budget_gb: None,
                council_ram_warmup: true,
            })),
            default_num_ctx: Arc::new(std::sync::atomic::AtomicU64::new(init_default_ctx)),
            auto_ctx_expand: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            backend_unreachable_alerted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// `BackendRouter` 連携付きの `ResourceManager` を生成する
    pub fn with_router(
        config: SupervisorConfig,
        router: Arc<BackendRouter>,
        publisher: EventPublisher,
    ) -> Self {
        let backend: Arc<dyn LlmBackend> = router.clone();
        let init_multi = config.allow_multi_model_load;
        let init_default_ctx = config.default_num_ctx;
        Self {
            config,
            backend,
            router: Some(router),
            llama_cpp: None,
            publisher,
            last_used_model: Arc::new(RwLock::new(None)),
            model_last_used_at: Arc::new(RwLock::new(HashMap::new())),
            cached_loaded_models: Arc::new(RwLock::new(Vec::new())),
            cached_snapshot: Arc::new(RwLock::new(None)),
            cached_backend_models: Arc::new(RwLock::new(None)),
            activity: Arc::new(RwLock::new("idle".to_string())),
            transient_activity: Arc::new(RwLock::new(None)),
            load_options: Arc::new(RwLock::new(ResourceLoadOptions {
                strategy: if init_multi {
                    VramLoadStrategy::VramMulti
                } else {
                    VramLoadStrategy::Single
                },
                allow_multi_model_load: init_multi,
                max_loaded_models: None,
                enable_ram_swap: false,
                ram_swap_budget_mode: "auto".to_string(),
                ram_swap_budget_offset_gb: 0,
                ram_swap_budget_gb: None,
                council_ram_warmup: true,
            })),
            default_num_ctx: Arc::new(std::sync::atomic::AtomicU64::new(init_default_ctx)),
            auto_ctx_expand: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            backend_unreachable_alerted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// 既定コンテキスト長と入力ベース自動拡張設定を取得する
    pub fn get_ctx_options(&self) -> (u64, bool) {
        (
            self.default_num_ctx
                .load(std::sync::atomic::Ordering::Relaxed),
            self.auto_ctx_expand
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// 既定コンテキスト長と入力ベース自動拡張設定を更新する
    pub fn set_ctx_options(
        &self,
        default_num_ctx: Option<u64>,
        auto_ctx_expand: Option<bool>,
    ) -> SupervisorResult<(u64, bool)> {
        if let Some(ctx) = default_num_ctx {
            if !(1024..=262_144).contains(&ctx) {
                return Err(crate::error::SupervisorError::Validation(
                    "既定コンテキスト長 (default_num_ctx) は 1024〜262144 を指定してください"
                        .to_string(),
                ));
            }
            self.default_num_ctx
                .store(ctx, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(exp) = auto_ctx_expand {
            self.auto_ctx_expand
                .store(exp, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(self.get_ctx_options())
    }

    /// 指定モデルが現在ロード済みであればそのコンテキスト長を返す（縮小再起動の防止用）
    pub async fn loaded_context_length_for(&self, model: &str) -> Option<u64> {
        let stripped = model
            .split_once(':')
            .and_then(|(prefix, rest)| {
                if matches!(prefix, "ollama" | "llama-cpp" | "lm-studio") {
                    Some(rest)
                } else {
                    None
                }
            })
            .unwrap_or(model);
        let cached = self.cached_loaded_models.read().await;
        cached
            .iter()
            .find(|m| m.name == model || m.name == stripped)
            .and_then(|m| m.context_length)
            .filter(|&c| c > 0)
    }

    /// `LlamaCppManagedAdapter` を連携する（RAM キャッシュ常駐状態の可視化・操作用）
    pub fn with_llama_cpp(mut self, llama_cpp: Arc<LlamaCppManagedAdapter>) -> Self {
        self.llama_cpp = Some(llama_cpp);
        self
    }

    /// 現在の VRAM 同時ロード設定を取得する
    pub async fn get_load_options(&self) -> ResourceLoadOptions {
        self.load_options.read().await.clone()
    }

    /// RAM スワップ予算のモード・オフセットを更新する（`set_load_options` と独立して利用可能）
    pub async fn set_ram_swap_budget_mode(
        &self,
        mode: Option<RamSwapBudgetMode>,
        offset_gb: Option<i64>,
    ) -> SupervisorResult<ResourceLoadOptions> {
        if let Some(off) = offset_gb {
            if !(RAM_SWAP_OFFSET_MIN_GB..=RAM_SWAP_OFFSET_MAX_GB).contains(&off) {
                return Err(crate::error::SupervisorError::Validation(format!(
                    "RAM スワップ予算オフセットは {RAM_SWAP_OFFSET_MIN_GB}〜{RAM_SWAP_OFFSET_MAX_GB} GiB の範囲で指定してください"
                )));
            }
        }
        let mut guard = self.load_options.write().await;
        if let Some(m) = mode {
            guard.ram_swap_budget_mode = m.as_str().to_string();
            if m != RamSwapBudgetMode::Fixed {
                guard.ram_swap_budget_gb = None;
            }
        }
        if let Some(off) = offset_gb {
            guard.ram_swap_budget_offset_gb = off;
        }
        Ok(guard.clone())
    }

    /// VRAM / RAM ロード設定を更新する（`allow_multi_model_load` と `enable_ram_swap` は独立して併用可能）
    #[allow(clippy::too_many_arguments)]
    pub async fn set_load_options(
        &self,
        strategy: Option<VramLoadStrategy>,
        allow_multi_model_load: Option<bool>,
        max_loaded_models: Option<Option<usize>>,
        enable_ram_swap: Option<bool>,
        ram_swap_budget_gb: Option<Option<u64>>,
        council_ram_warmup: Option<bool>,
    ) -> SupervisorResult<ResourceLoadOptions> {
        if let Some(Some(n)) = max_loaded_models {
            if !(2..=8).contains(&n) {
                return Err(crate::error::SupervisorError::Validation(
                    "同時ロード上限個数は 2〜8 の範囲で指定してください".to_string(),
                ));
            }
        }
        if let Some(Some(gb)) = ram_swap_budget_gb {
            if !(2..=512).contains(&gb) {
                return Err(crate::error::SupervisorError::Validation(
                    "RAM スワップ予算は 2〜512 GiB の範囲で指定してください".to_string(),
                ));
            }
        }
        let mut guard = self.load_options.write().await;
        // 独立フラグ指定があれば優先適用し、旧 strategy 指定のみの場合も後方互換で反映
        if let Some(v) = allow_multi_model_load {
            guard.allow_multi_model_load = v;
        }
        if let Some(rs) = enable_ram_swap {
            guard.enable_ram_swap = rs;
        }
        if allow_multi_model_load.is_none() && enable_ram_swap.is_none() {
            if let Some(st) = strategy {
                guard.allow_multi_model_load = st == VramLoadStrategy::VramMulti;
                guard.enable_ram_swap = st == VramLoadStrategy::RamSwap;
            }
        }
        guard.strategy = if guard.allow_multi_model_load {
            VramLoadStrategy::VramMulti
        } else if guard.enable_ram_swap {
            VramLoadStrategy::RamSwap
        } else {
            VramLoadStrategy::Single
        };
        if let Some(m) = max_loaded_models {
            guard.max_loaded_models = m;
        }
        if let Some(gb) = ram_swap_budget_gb {
            guard.ram_swap_budget_gb = gb;
            if gb.is_some() {
                guard.ram_swap_budget_mode = "fixed".to_string();
            } else if guard.ram_swap_budget_mode == "fixed" {
                guard.ram_swap_budget_mode = "auto".to_string();
            }
        }
        if let Some(w) = council_ram_warmup {
            guard.council_ram_warmup = w;
        }
        Ok(guard.clone())
    }

    /// 新モデルのロード前に同時ロード上限個数を確認し、超過する場合は LRU モデルを 1 件自動退避する
    pub async fn ensure_capacity_for_model(&self, target_model: &str) {
        let opts = self.get_load_options().await;
        if !opts.allow_multi_model_load {
            return;
        }
        let Some(limit) = opts.max_loaded_models else {
            return;
        };
        if self.is_model_loaded(target_model).await {
            return;
        }
        let loaded_count = self.cached_loaded_models.read().await.len();
        if loaded_count >= limit {
            if let Some(victim) = self.select_lru_eviction_candidate(target_model).await {
                let _ = self.backend.unload_model(&victim).await;
            }
        }
    }

    /// 外部サービス（`InferenceRunner` 等）から VRAM 操作状態（`"loading"` / `"unloading"` / `"idle"`）を更新・即時配信する
    pub async fn set_activity(&self, state: &str) {
        self.publish_activity(state).await;
    }

    /// 指定モデルが直近の実測キャッシュ上で VRAM へロード済みか返す
    pub async fn is_model_loaded(&self, model: &str) -> bool {
        let cached = self.cached_loaded_models.read().await;
        cached.iter().any(|m| {
            m.name == model
                || model.ends_with(&format!(":{}", m.name))
                || m.name.ends_with(&format!(":{model}"))
        })
    }

    async fn publish_activity(&self, state: &str) {
        *self.activity.write().await = state.to_string();
        // nvidia-smi / /api/ps 取得を待たず、直近スナップショットの activity を即座に配信する
        let immediate = self.cached_snapshot.read().await.clone().map(|mut snap| {
            snap.vram_activity = state.to_string();
            snap
        });
        if let Some(snap) = immediate {
            if let Ok(val) = serde_json::to_value(&snap) {
                self.publisher.publish(SupervisorEvent::resource_status(val));
            }
            return;
        }
        let snap = self.refresh_snapshot().await;
        if let Ok(val) = serde_json::to_value(&snap) {
            self.publisher.publish(SupervisorEvent::resource_status(val));
        }
    }

    /// 最終使用モデルを記録する（照会非対応バックエンドでの調停補助および LRU 退避用）
    pub async fn record_used_model(&self, model: &str) {
        *self.last_used_model.write().await = Some(model.to_string());
        self.model_last_used_at
            .write()
            .await
            .insert(model.to_string(), Instant::now());
    }

    /// 複数モデルロード時に LRU（最も長く未使用）の退避候補モデル名を返す
    ///
    /// `exclude_model` に一致するモデル（今回使用予定のモデル等）は除外する。
    #[allow(dead_code)]
    pub async fn select_lru_eviction_candidate(&self, exclude_model: &str) -> Option<String> {
        let loaded = self.cached_loaded_models.read().await.clone();
        let last_used = self.model_last_used_at.read().await;
        loaded
            .iter()
            .filter(|m| {
                m.name != exclude_model
                    && !exclude_model.ends_with(&format!(":{}", m.name))
                    && !m.name.ends_with(&format!(":{exclude_model}"))
            })
            .min_by_key(|m| last_used.get(&m.name).copied())
            .map(|m| m.name.clone())
    }

    /// 現在ロード済みとみなす全モデル名を返す（実測優先、未取得時は最終使用モデル）
    pub async fn current_loaded_models(&self) -> Vec<String> {
        let cached = self.cached_loaded_models.read().await;
        if !cached.is_empty() {
            return cached.iter().map(|m| m.name.clone()).collect();
        }
        drop(cached);
        self.last_used_model.read().await.clone().into_iter().collect()
    }

    /// 実測値（`/api/ps` および `nvidia-smi`）を再取得して最新スナップショットを返す
    pub async fn refresh_snapshot(&self) -> ResourceSnapshot {
        let prev_loaded = self.cached_loaded_models.read().await.clone();
        // 照会完了後のバックエンド切替と競合しないよう、照会前に対象名を確定する
        let queried_backend = self
            .router
            .as_ref()
            .map(|r| r.active_backend())
            .unwrap_or_else(|| "backend".to_string());
        let mut loaded_models = match self.backend.list_loaded_models().await {
            Ok(list) => {
                // 到達復帰時はアラート重複抑止フラグをクリアする
                self.backend_unreachable_alerted
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                list
            }
            Err(e) => {
                // 初回異常時のみシステムエラーアラートを配信し、毎ポーリングの連打を抑止する
                if !self
                    .backend_unreachable_alerted
                    .swap(true, std::sync::atomic::Ordering::Relaxed)
                {
                    self.publisher.publish_system_alert(
                        AlertLevel::Error,
                        "backend_unreachable",
                        &queried_backend,
                        format!("backend_unreachable: バックエンド（{queried_backend}）のロード状態照会に失敗しました: {e}"),
                    );
                }
                prev_loaded.clone()
            }
        };

        let (vram_total_bytes, vram_free_bytes, vram_source) =
            if let Some((total, free)) = query_nvidia_smi_vram().await {
                (Some(total), Some(free), MemorySource::Measured)
            } else if let Some(cfg_vram) = self.config.vram_budget_bytes {
                let used: u64 = loaded_models.iter().map(|m| m.size_vram_bytes).sum();
                (
                    Some(cfg_vram),
                    Some(cfg_vram.saturating_sub(used)),
                    MemorySource::Configured,
                )
            } else {
                (None, None, MemorySource::Unknown)
            };

        // llama.cpp / LM Studio 向け: stderr 実測と nvidia-smi プロセス別実測をハイブリッド統合する
        if !loaded_models.is_empty() {
            let llama_pid = if let Some(ref llama) = self.llama_cpp {
                llama.managed_server_pid().await
            } else {
                None
            };
            let has_zero_vram = loaded_models.iter().any(|m| m.size_vram_bytes == 0);
            let has_measured_kv = loaded_models.iter().any(|m| m.kv_cache_bytes.is_some());
            // Ollama のように API が直接 size_vram を返す場合はそのまま尊重し、
            // llama.cpp（管理 PID あり or KV実測あり）または size_vram=0 混在時のみプロセス実測と融合する
            let needs_reconcile = llama_pid.is_some() || has_measured_kv || has_zero_vram;
            if needs_reconcile {
                let proc_vram_bytes = if vram_source == MemorySource::Measured {
                    query_nvidia_smi_process_vram(
                        llama_pid,
                        &["llama-server", "lm studio", "lm-studio", "lms"],
                    )
                    .await
                } else {
                    None
                };
                let vram_used_bytes = match (vram_total_bytes, vram_free_bytes) {
                    (Some(t), Some(f)) => Some(t.saturating_sub(f)),
                    _ => None,
                };
                reconcile_loaded_models_vram(
                    &mut loaded_models,
                    proc_vram_bytes,
                    vram_used_bytes,
                );
            }
        }

        *self.cached_loaded_models.write().await = loaded_models.clone();

        // 実測差分による自動ロード・自動アンロード（追い出し含む）の検知
        if let Some(detected) = detect_loaded_transition(&prev_loaded, &loaded_models) {
            let until = Instant::now() + Duration::from_millis(2500);
            *self.transient_activity.write().await = Some((detected.to_string(), until));
        }

        let ram_offload_budget_bytes = if self.config.allow_ram_offload {
            self.config.ram_total_bytes.map(|total| {
                compute_ram_offload_budget(
                    total,
                    self.config.os_reserved_ram_bytes,
                    self.config.browser_reserved_ram_bytes,
                )
            })
        } else {
            None
        };

        let last_used_model = self.last_used_model.read().await.clone();
        let explicit_activity = self.activity.read().await.clone();
        let router_is_loading = self
            .llama_cpp
            .as_ref()
            .map(|l| l.is_router_loading())
            .unwrap_or(false);
        let vram_activity = if explicit_activity != "idle" {
            explicit_activity
        } else if router_is_loading {
            "loading".to_string()
        } else {
            let mut trans = self.transient_activity.write().await;
            match trans.as_ref() {
                Some((state, until)) if Instant::now() < *until => state.clone(),
                Some(_) => {
                    *trans = None;
                    "idle".to_string()
                }
                None => "idle".to_string(),
            }
        };
        let (vram_model_weights_bytes, vram_kv_cache_bytes, vram_other_bytes) =
            compute_vram_breakdown(&self.config, &loaded_models, vram_total_bytes, vram_free_bytes);

        let load_opts = self.get_load_options().await;
        let (ram_total_bytes, ram_free_bytes) = query_system_ram_bytes()
            .map(|(t, f)| (Some(t), Some(f)))
            .unwrap_or((self.config.ram_total_bytes, None));
        let ram_os_cache_bytes = query_system_os_cache_bytes();
        let (ram_cached_models, ram_activity) = if let Some(ref llama) = self.llama_cpp {
            (
                llama.list_ram_cached_models().await,
                llama.current_ram_activity().await,
            )
        } else {
            (Vec::new(), "idle".to_string())
        };
        let ram_cached_bytes: u64 = ram_cached_models.iter().map(|m| m.size_bytes).sum();
        let data_flow = if ram_activity == "warming" {
            "ssd_to_ram".to_string()
        } else if vram_activity == "loading" {
            if !ram_cached_models.is_empty() && load_opts.enable_ram_swap {
                "ram_to_vram".to_string()
            } else {
                "ssd_to_vram".to_string()
            }
        } else if vram_activity == "unloading" {
            if load_opts.enable_ram_swap && !ram_cached_models.is_empty() {
                "vram_to_ram".to_string()
            } else {
                "vram_release".to_string()
            }
        } else {
            "idle".to_string()
        };
        let snap = ResourceSnapshot {
            vram_total_bytes,
            vram_free_bytes,
            vram_source,
            vram_model_weights_bytes,
            vram_kv_cache_bytes,
            vram_other_bytes,
            vram_activity,
            allow_ram_offload: self.config.allow_ram_offload,
            ram_offload_budget_bytes,
            load_strategy: load_opts.strategy,
            allow_multi_model_load: load_opts.allow_multi_model_load,
            max_loaded_models: load_opts.max_loaded_models,
            max_concurrent_inferences: self.config.max_concurrent_inferences,
            loaded_models,
            last_used_model,
            ram_total_bytes,
            ram_free_bytes,
            ram_os_cache_bytes,
            ram_cached_bytes,
            ram_cached_models,
            ram_activity,
            data_flow,
        };
        *self.cached_snapshot.write().await = Some(snap.clone());
        snap
    }

    /// 指定モデル・希望コンテキスト長に対する安全な割当計画を算出する
    pub async fn plan_allocation(&self, model: &str, requested_ctx: u64) -> AllocationPlan {
        let snap = self.refresh_snapshot().await;
        let already_loaded = snap.loaded_models.iter().any(|m| m.name == model);
        let will_switch_model = !snap.loaded_models.is_empty() && !already_loaded;

        // 予算の算出（単一モデル基本なら総 VRAM、複数同時ロード許可かつ未ロードなら空きベース）
        let base_vram_budget = if snap.allow_multi_model_load && !already_loaded {
            snap.vram_free_bytes.or(snap.vram_total_bytes)
        } else {
            snap.vram_total_bytes
        };

        let available_budget = match (base_vram_budget, snap.ram_offload_budget_bytes) {
            (Some(v), Some(r)) => Some(v.saturating_add(r)),
            (Some(v), None) => Some(v),
            (None, Some(r)) => Some(r),
            (None, None) => None,
        };

        let Some(profile) = self.config.profile_for_model(model) else {
            return AllocationPlan {
                effective_num_ctx: requested_ctx,
                estimated_required_bytes: 0,
                available_budget_bytes: available_budget,
                will_switch_model,
                warning: None,
            };
        };

        let slots = self.config.max_concurrent_inferences.max(1) as u64;
        let Some(budget) = available_budget else {
            let est = estimate_model_memory_bytes(
                profile,
                requested_ctx,
                slots,
                self.config.memory_safety_margin_ratio,
            );
            return AllocationPlan {
                effective_num_ctx: requested_ctx,
                estimated_required_bytes: est,
                available_budget_bytes: None,
                will_switch_model,
                warning: None,
            };
        };

        let (safe_ctx, est_bytes, shrunk_warning) = select_safe_num_ctx(
            profile,
            requested_ctx,
            budget,
            slots,
            self.config.memory_safety_margin_ratio,
        );

        AllocationPlan {
            effective_num_ctx: safe_ctx,
            estimated_required_bytes: est_bytes,
            available_budget_bytes: Some(budget),
            will_switch_model,
            warning: shrunk_warning,
        }
    }

    /// 直近のキャッシュ済みリソーススナップショットを即時返す（未取得時のみ `refresh_snapshot` を実行）
    pub async fn latest_or_refresh_snapshot(&self) -> ResourceSnapshot {
        if let Some(snap) = self.cached_snapshot.read().await.clone() {
            return snap;
        }
        self.refresh_snapshot().await
    }

    /// モデル一覧の TTL キャッシュを明示破棄する（同期実行・フォルダ変更・手動更新時用）
    pub async fn invalidate_models_cache(&self) {
        *self.cached_backend_models.write().await = None;
    }

    /// バックエンドごとの利用可能モデル一覧を返す（TTL 20 秒キャッシュ利用・期限切れ時は並列再取得）
    pub async fn list_models_by_backend(&self) -> Vec<BackendModelsGroup> {
        const MODELS_CACHE_TTL: Duration = Duration::from_secs(20);
        if let Some((fetched_at, groups)) = self.cached_backend_models.read().await.as_ref() {
            if fetched_at.elapsed() < MODELS_CACHE_TTL {
                return groups.clone();
            }
        }
        self.list_models_by_backend_fresh().await
    }

    /// バックエンドごとの利用可能モデル一覧をキャッシュを使わず強制並列再取得し、キャッシュを更新して返す
    pub async fn list_models_by_backend_fresh(&self) -> Vec<BackendModelsGroup> {
        let mut by_backend: std::collections::BTreeMap<String, (bool, Vec<String>)> =
            std::collections::BTreeMap::new();

        // 1. 登録済み全バックエンドから接続可否と実モデル一覧を並列取得
        if let Some(ref router) = self.router {
            for (b_name, available, models) in router.list_available_models_by_backend().await {
                let entry = by_backend.entry(b_name).or_insert((false, Vec::new()));
                if available {
                    entry.0 = true;
                }
                for m in models {
                    if !entry.1.contains(&m) {
                        entry.1.push(m);
                    }
                }
            }
        } else {
            let (avail, live_ollama) = match self.backend.list_available_models().await {
                Ok(list) => (true, list),
                Err(_) => (false, Vec::new()),
            };
            let ollama_entry = by_backend
                .entry("ollama".to_string())
                .or_insert((avail, Vec::new()));
            for m in live_ollama {
                if !ollama_entry.1.contains(&m) {
                    ollama_entry.1.push(m);
                }
            }
        }

        // 2. 設定ファイル上のモデルプロファイルをバックエンドごとにマージ（available 状態は変更しない）
        for p in &self.config.model_profiles {
            let entry = by_backend
                .entry(p.backend.clone())
                .or_insert((false, Vec::new()));
            if !entry.1.contains(&p.model_id) {
                entry.1.push(p.model_id.clone());
            }
        }

        let groups: Vec<BackendModelsGroup> = by_backend
            .into_iter()
            .map(|(backend, (available, models))| BackendModelsGroup {
                backend,
                available,
                models,
            })
            .collect();
        *self.cached_backend_models.write().await = Some((Instant::now(), groups.clone()));
        groups
    }

    /// 指定モデルを事前ロード（VRAM 読み込み）し、リソーススナップショットを更新・配信する
    pub async fn preload_model(&self, model: &str) -> SupervisorResult<ResourceSnapshot> {
        self.ensure_capacity_for_model(model).await;
        self.publish_activity("loading").await;
        let res = self.backend.preload_model(model).await;
        *self.activity.write().await = "idle".to_string();
        res?;
        self.record_used_model(model).await;
        let snap = self.refresh_snapshot().await;
        if let Ok(val) = serde_json::to_value(&snap) {
            self.publisher.publish(SupervisorEvent::resource_status(val));
        }
        Ok(snap)
    }

    /// 指定モデルを強制アンロードし、リソーススナップショットを更新・配信する
    pub async fn force_unload_model(&self, model: &str) -> SupervisorResult<ResourceSnapshot> {
        self.publish_activity("unloading").await;
        let res = self.backend.unload_model(model).await;
        *self.activity.write().await = "idle".to_string();
        res?;
        let snap = self.refresh_snapshot().await;
        if let Ok(val) = serde_json::to_value(&snap) {
            self.publisher.publish(SupervisorEvent::resource_status(val));
        }
        Ok(snap)
    }

    /// 現在ロード中の全モデルを一括アンロードして VRAM を開放する
    pub async fn unload_all_models(&self) -> SupervisorResult<(Vec<String>, ResourceSnapshot)> {
        self.publish_activity("unloading").await;
        let loaded = self.backend.list_loaded_models().await.unwrap_or_default();
        let mut unloaded = Vec::new();
        let mut last_err = None;
        for m in loaded {
            match self.backend.unload_model(&m.name).await {
                Ok(()) => unloaded.push(m.name),
                Err(e) => {
                    last_err = Some(e);
                    break;
                }
            }
        }
        *self.activity.write().await = "idle".to_string();
        if let Some(e) = last_err {
            let snap = self.refresh_snapshot().await;
            if let Ok(val) = serde_json::to_value(&snap) {
                self.publisher.publish(SupervisorEvent::resource_status(val));
            }
            return Err(e);
        }
        let snap = self.refresh_snapshot().await;
        if let Ok(val) = serde_json::to_value(&snap) {
            self.publisher.publish(SupervisorEvent::resource_status(val));
        }
        Ok((unloaded, snap))
    }
}

/// ロード済みモデルの VRAM 内訳（モデル重み・KV キャッシュ推計・その他）を算出する
pub fn compute_vram_breakdown(
    config: &SupervisorConfig,
    loaded_models: &[LoadedModelInfo],
    vram_total_bytes: Option<u64>,
    vram_free_bytes: Option<u64>,
) -> (u64, u64, u64) {
    let slots = config.max_concurrent_inferences.max(1) as u64;
    let mut total_weights = 0u64;
    let mut total_kv = 0u64;

    for m in loaded_models {
        let est_kv = if let Some(measured_kv) = m.kv_cache_bytes {
            // llama-server stderr 等から取得した KV バッファ実測値を優先採用
            measured_kv.min(m.size_vram_bytes)
        } else {
            let profile = config.profile_for_model(&m.name);
            let num_layers = profile.and_then(|p| p.num_layers).unwrap_or(32);
            let num_kv_heads = profile.and_then(|p| p.num_kv_heads).unwrap_or(4);
            let head_dim = profile.and_then(|p| p.head_dim).unwrap_or(128);
            let kv_bytes = profile.and_then(|p| p.kv_bytes_per_elem).unwrap_or(2);
            let ctx = m
                .context_length
                .unwrap_or_else(|| config.num_ctx_for_model(&m.name));
            estimate_kv_cache_bytes(num_layers, num_kv_heads, head_dim, ctx, slots, kv_bytes)
                .min(m.size_vram_bytes)
        };
        let weights = m.size_vram_bytes.saturating_sub(est_kv);
        total_kv = total_kv.saturating_add(est_kv);
        total_weights = total_weights.saturating_add(weights);
    }

    let vram_used = match (vram_total_bytes, vram_free_bytes) {
        (Some(total), Some(free)) => total.saturating_sub(free),
        _ => total_weights.saturating_add(total_kv),
    };
    let other = vram_used.saturating_sub(total_weights.saturating_add(total_kv));
    (total_weights, total_kv, other)
}

/// GQA 対応の簡易 KV キャッシュサイズ見積もり（バイト）
///
/// 計算式: `2 (K+V) * num_layers * num_kv_heads * head_dim * num_ctx * slots * kv_bytes_per_elem`
pub fn estimate_kv_cache_bytes(
    num_layers: u64,
    num_kv_heads: u64,
    head_dim: u64,
    num_ctx: u64,
    slots: u64,
    kv_bytes_per_elem: u64,
) -> u64 {
    2u64.saturating_mul(num_layers)
        .saturating_mul(num_kv_heads)
        .saturating_mul(head_dim)
        .saturating_mul(num_ctx)
        .saturating_mul(slots)
        .saturating_mul(kv_bytes_per_elem)
}

/// `モデルサイズ + 簡易KVキャッシュ概算 + 初期安全マージン` を算出する
pub fn estimate_model_memory_bytes(
    profile: &ModelProfile,
    num_ctx: u64,
    slots: u64,
    safety_margin_ratio: f64,
) -> u64 {
    let model_size = profile.size_bytes.unwrap_or(2_500_000_000);
    let kv = estimate_kv_cache_bytes(
        profile.num_layers.unwrap_or(32),
        profile.num_kv_heads.unwrap_or(4),
        profile.head_dim.unwrap_or(128),
        num_ctx,
        slots.max(1),
        profile.kv_bytes_per_elem.unwrap_or(2),
    );
    let base = model_size.saturating_add(kv);
    let margin = ((base as f64) * safety_margin_ratio.max(0.0)) as u64;
    base.saturating_add(margin)
}

/// メインメモリオフロード時の利用可能 RAM 予算を算出する
///
/// 計算式: `搭載メインメモリ − OS予約分（固定値） − ブラウザ等予約分（ユーザー手動設定）`
pub fn compute_ram_offload_budget(
    ram_total_bytes: u64,
    os_reserved_bytes: u64,
    browser_reserved_bytes: u64,
) -> u64 {
    ram_total_bytes
        .saturating_sub(os_reserved_bytes)
        .saturating_sub(browser_reserved_bytes)
}

/// 利用可能予算内に収まる安全な `num_ctx` を自動選定する
pub fn select_safe_num_ctx(
    profile: &ModelProfile,
    requested_ctx: u64,
    available_budget_bytes: u64,
    slots: u64,
    safety_margin_ratio: f64,
) -> (u64, u64, Option<String>) {
    let min_ctx = profile.min_num_ctx.unwrap_or(1024);
    let max_ctx = profile.max_num_ctx.unwrap_or(32768);
    let target = requested_ctx.clamp(min_ctx, max_ctx);

    let mut candidates = vec![target, 16384, 8192, 4096, 2048, min_ctx];
    candidates.retain(|&c| c <= target && c >= min_ctx);
    candidates.sort_unstable_by(|a, b| b.cmp(a));
    candidates.dedup();

    for cand in candidates {
        let est = estimate_model_memory_bytes(profile, cand, slots, safety_margin_ratio);
        if est <= available_budget_bytes {
            let warn = if cand < target {
                Some(format!(
                    "メモリ予算（{} MiB）に合わせて num_ctx を {} から {} へ自動縮小しました",
                    available_budget_bytes / (1024 * 1024),
                    target,
                    cand
                ))
            } else {
                None
            };
            return (cand, est, warn);
        }
    }

    let est_min = estimate_model_memory_bytes(profile, min_ctx, slots, safety_margin_ratio);
    let warn = Some(format!(
        "最小 num_ctx（{}）でも見積もりメモリ（{} MiB）が予算（{} MiB）を超過しています",
        min_ctx,
        est_min / (1024 * 1024),
        available_budget_bytes / (1024 * 1024)
    ));
    (min_ctx, est_min, warn)
}

/// Windows API (`GlobalMemoryStatusEx`) で OS 物理 RAM の `(総量, 空き)` バイトを 0.01ms で取得する
pub(crate) fn query_system_ram_bytes() -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct MemoryStatusEx {
            dw_length: u32,
            dw_memory_load: u32,
            ull_total_phys: u64,
            ull_avail_phys: u64,
            ull_total_page_file: u64,
            ull_avail_page_file: u64,
            ull_total_virtual: u64,
            ull_avail_virtual: u64,
            ull_avail_extended_virtual: u64,
        }
        extern "system" {
            fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
        }
        let mut status = MemoryStatusEx {
            dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
            dw_memory_load: 0,
            ull_total_phys: 0,
            ull_avail_phys: 0,
            ull_total_page_file: 0,
            ull_avail_page_file: 0,
            ull_total_virtual: 0,
            ull_avail_virtual: 0,
            ull_avail_extended_virtual: 0,
        };
        // SAFETY: Windows 標準 API へ初期化済みかつ正しいサイズの構造体ポインタを渡すのみ
        let ok = unsafe { GlobalMemoryStatusEx(&mut status as *mut MemoryStatusEx) };
        if ok != 0 && status.ull_total_phys > 0 {
            return Some((status.ull_total_phys, status.ull_avail_phys));
        }
        None
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Windows API (`K32GetPerformanceInfo`) で OS キャッシュ済み（SystemCache）バイトを 0.01ms で取得する
pub(crate) fn query_system_os_cache_bytes() -> Option<u64> {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct PerformanceInformation {
            cb: u32,
            commit_total: usize,
            commit_limit: usize,
            commit_peak: usize,
            physical_total: usize,
            physical_available: usize,
            system_cache: usize,
            kernel_total: usize,
            kernel_paged: usize,
            kernel_nonpaged: usize,
            page_size: usize,
            handle_count: u32,
            process_count: u32,
            thread_count: u32,
        }
        extern "system" {
            fn K32GetPerformanceInfo(
                p_performance_information: *mut PerformanceInformation,
                cb: u32,
            ) -> i32;
        }
        let cb = std::mem::size_of::<PerformanceInformation>() as u32;
        let mut info = PerformanceInformation {
            cb,
            commit_total: 0,
            commit_limit: 0,
            commit_peak: 0,
            physical_total: 0,
            physical_available: 0,
            system_cache: 0,
            kernel_total: 0,
            kernel_paged: 0,
            kernel_nonpaged: 0,
            page_size: 0,
            handle_count: 0,
            process_count: 0,
            thread_count: 0,
        };
        // SAFETY: Windows 標準 kernel32 API へ初期化済みかつ正しいサイズの構造体ポインタを渡すのみ
        let ok = unsafe { K32GetPerformanceInfo(&mut info as *mut PerformanceInformation, cb) };
        if ok != 0 && info.page_size > 0 {
            return Some((info.system_cache as u64).saturating_mul(info.page_size as u64));
        }
        None
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// `nvidia-smi` から GPU VRAM 総量・空き容量（バイト）を取得する（未搭載・失敗時は None）
pub(crate) async fn query_nvidia_smi_vram() -> Option<(u64, u64)> {
    let fut = Command::new("nvidia-smi")
        .args([
            "--query-gpu=memory.total,memory.free",
            "--format=csv,noheader,nounits",
        ])
        .output();

    let output = tokio::time::timeout(Duration::from_secs(2), fut)
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let first_line = stdout.lines().next()?.trim();
    let mut parts = first_line.split(',');
    let total_mb = parts.next()?.trim().parse::<u64>().ok()?;
    let free_mb = parts.next()?.trim().parse::<u64>().ok()?;
    Some((
        total_mb.saturating_mul(1024 * 1024),
        free_mb.saturating_mul(1024 * 1024),
    ))
}

/// `nvidia-smi --query-compute-apps=pid,process_name,used_memory` の出力から対象プロセスの VRAM 使用量（バイト）を抽出する
///
/// - `target_pid` が一致する行があれば最優先でその値を返す。
/// - 一致しない場合は `process_keywords`（小文字部分一致）に該当する行を合算する。
/// - Windows WDDM 等で `[N/A]` や `[Insufficient Permissions]` が返る行は安全にスキップする。
pub fn parse_nvidia_smi_compute_apps(
    stdout: &str,
    target_pid: Option<u32>,
    process_keywords: &[&str],
) -> Option<u64> {
    let mut pid_match_bytes: Option<u64> = None;
    let mut keyword_sum_bytes: u64 = 0;
    let mut keyword_matched = false;

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut cols = line.split(',');
        let pid_str = cols.next()?.trim();
        let name_str = cols.next().unwrap_or("").trim();
        let mem_str = cols.next().unwrap_or("").trim();

        // `[N/A]` / `[Not Supported]` 等は数値パースできないためスキップ
        let mem_token = mem_str.split_whitespace().next().unwrap_or("");
        let Ok(mem_mib) = mem_token.parse::<u64>() else {
            continue;
        };
        if mem_mib == 0 {
            continue;
        }
        let mem_bytes = mem_mib.saturating_mul(1024 * 1024);

        if let (Some(want_pid), Ok(row_pid)) = (target_pid, pid_str.parse::<u32>()) {
            if row_pid == want_pid {
                pid_match_bytes = Some(pid_match_bytes.unwrap_or(0).saturating_add(mem_bytes));
            }
        }

        let name_lower = name_str.to_ascii_lowercase();
        if process_keywords
            .iter()
            .any(|kw| !kw.is_empty() && name_lower.contains(&kw.to_ascii_lowercase()))
        {
            keyword_sum_bytes = keyword_sum_bytes.saturating_add(mem_bytes);
            keyword_matched = true;
        }
    }

    if let Some(bytes) = pid_match_bytes {
        return Some(bytes);
    }
    if keyword_matched {
        return Some(keyword_sum_bytes);
    }
    None
}

/// `nvidia-smi` から LLM バックエンドプロセス（`llama-server` / `LM Studio` 等）の実測 VRAM 使用量（バイト）を取得する
pub(crate) async fn query_nvidia_smi_process_vram(
    target_pid: Option<u32>,
    process_keywords: &[&str],
) -> Option<u64> {
    let fut = Command::new("nvidia-smi")
        .args([
            "--query-compute-apps=pid,process_name,used_memory",
            "--format=csv,noheader,nounits",
        ])
        .output();

    let output = tokio::time::timeout(Duration::from_secs(2), fut)
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_nvidia_smi_compute_apps(&stdout, target_pid, process_keywords)
}

/// `stderr` 実測値と `nvidia-smi` プロセス別実測値をハイブリッド融合して各モデルの `size_vram_bytes` を整える
///
/// - **ケース A（`stderr` 実測あり ＋ `nvidia-smi` プロセス実測あり）**:
///   `nvidia-smi` の総プロセス VRAM を `stderr` 実測比で各モデルへ按分する（`kv_cache_bytes` は実測値を維持）。
/// - **ケース B（`stderr` 実測なし ＋ `nvidia-smi` プロセス実測あり）**:
///   `size_bytes` 比（未取得時は均等）で `nvidia-smi` プロセス実測を按分する。
/// - **ケース C（`nvidia-smi` なし ＋ `stderr` 実測あり）**:
///   `stderr` 実測値をそのまま採用し、GPU 全体使用量 `vram_used_bytes` を上限にクリップする。
pub fn reconcile_loaded_models_vram(
    loaded_models: &mut [LoadedModelInfo],
    proc_vram_bytes: Option<u64>,
    vram_used_bytes: Option<u64>,
) {
    if loaded_models.is_empty() {
        return;
    }

    let stderr_total: u64 = loaded_models
        .iter()
        .map(|m| m.size_vram_bytes)
        .fold(0u64, u64::saturating_add);

    if let Some(mut target_total) = proc_vram_bytes {
        if let Some(used) = vram_used_bytes {
            target_total = target_total.min(used);
        }
        if target_total == 0 {
            return;
        }
        // 重み付け基準: stderr 実測があればそれを最優先、なければ GGUF ファイルサイズ、それも無ければ均等
        let weights: Vec<u128> = if stderr_total > 0 {
            loaded_models
                .iter()
                .map(|m| (m.size_vram_bytes as u128).max(1))
                .collect()
        } else {
            let size_sum: u128 = loaded_models.iter().map(|m| m.size_bytes as u128).sum();
            if size_sum > 0 {
                loaded_models
                    .iter()
                    .map(|m| (m.size_bytes as u128).max(1))
                    .collect()
            } else {
                vec![1u128; loaded_models.len()]
            }
        };
        let weight_sum: u128 = weights.iter().copied().sum::<u128>().max(1);
        let mut allocated: u64 = 0;
        let last_idx = loaded_models.len().saturating_sub(1);
        for (idx, m) in loaded_models.iter_mut().enumerate() {
            let share = if idx == last_idx {
                target_total.saturating_sub(allocated)
            } else {
                let s = ((target_total as u128).saturating_mul(weights[idx]) / weight_sum) as u64;
                allocated = allocated.saturating_add(s);
                s
            };
            m.size_vram_bytes = share;
            if let Some(kv) = m.kv_cache_bytes {
                m.kv_cache_bytes = Some(kv.min(share));
            }
        }
        return;
    }

    // ケース C: nvidia-smi プロセス実測が取れない場合（Windows WDDM [N/A] 等）は stderr 実測値を上限クリップして使用
    if stderr_total > 0 {
        if let Some(used) = vram_used_bytes {
            if stderr_total > used && used > 0 {
                let mut allocated: u64 = 0;
                let last_idx = loaded_models.len().saturating_sub(1);
                for (idx, m) in loaded_models.iter_mut().enumerate() {
                    let share = if idx == last_idx {
                        used.saturating_sub(allocated)
                    } else {
                        let s = ((used as u128).saturating_mul(m.size_vram_bytes as u128)
                            / (stderr_total as u128)) as u64;
                        allocated = allocated.saturating_add(s);
                        s
                    };
                    m.size_vram_bytes = share;
                    if let Some(kv) = m.kv_cache_bytes {
                        m.kv_cache_bytes = Some(kv.min(share));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_profile() -> ModelProfile {
        ModelProfile {
            model_id: "qwen2.5-coder:7b".to_string(),
            backend: "ollama".to_string(),
            default_num_ctx: 8192,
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
        }
    }

    #[test]
    fn gqa対応kvキャッシュ見積もりが正確に算出されること() {
        // 2 * 28 * 4 * 128 * 4096 * 1 * 2 = 234,881,024 bytes (~224 MiB)
        let kv = estimate_kv_cache_bytes(28, 4, 128, 4096, 1, 2);
        assert_eq!(kv, 234_881_024);
    }

    #[test]
    fn 予算不足時に安全なnum_ctxへ自動縮小されること() {
        let p = sample_profile();
        // 予算 6.0 GiB: 16384 (~6.47 GiB with 15% margin) は超過、8192 (~5.94 GiB) は収まる
        let budget = 6_000_000_000;
        let (ctx, est, warn) = select_safe_num_ctx(&p, 16384, budget, 1, 0.15);
        assert_eq!(ctx, 8192);
        assert!(est <= budget);
        assert!(warn.is_some());
    }

    #[test]
    fn ramオフロード予算からosとブラウザ予約分が差し引かれること() {
        let total = 32 * 1024 * 1024 * 1024u64;
        let os = 2 * 1024 * 1024 * 1024u64;
        let browser = 4 * 1024 * 1024 * 1024u64;
        assert_eq!(
            compute_ram_offload_budget(total, os, browser),
            26 * 1024 * 1024 * 1024u64
        );
    }

    #[test]
    fn vram内訳がモデル重みとkvキャッシュとその他に正しく分離されること() {
        let cfg = SupervisorConfig::default();
        let loaded = vec![LoadedModelInfo {
            name: "qwen3.5:4b".to_string(),
            size_bytes: 4_000_000_000,
            size_vram_bytes: 4_000_000_000,
            kv_cache_bytes: None,
            context_length: Some(8192),
        }];
        // 総 VRAM 12 GB、空き 7 GB -> 実使用 5 GB（モデル+KV = 4 GB、その他 = 1 GB）
        let (weights, kv, other) =
            compute_vram_breakdown(&cfg, &loaded, Some(12_000_000_000), Some(7_000_000_000));
        assert!(kv > 0);
        assert_eq!(weights + kv, 4_000_000_000);
        assert_eq!(other, 1_000_000_000);
    }

    #[test]
    fn モデル一覧の実測差分から自動ロードと自動アンロードを検知できること() {
        let m_a = LoadedModelInfo {
            name: "model-a".to_string(),
            size_bytes: 2_000_000_000,
            size_vram_bytes: 2_000_000_000,
            kv_cache_bytes: None,
            context_length: Some(4096),
        };
        let m_b = LoadedModelInfo {
            name: "model-b".to_string(),
            size_bytes: 4_000_000_000,
            size_vram_bytes: 4_000_000_000,
            kv_cache_bytes: None,
            context_length: Some(8192),
        };
        assert_eq!(detect_loaded_transition(&[], &[m_a.clone()]), Some("loading"));
        assert_eq!(detect_loaded_transition(&[m_a.clone()], &[]), Some("unloading"));
        assert_eq!(
            detect_loaded_transition(&[m_b.clone()], &[m_a.clone()]),
            Some("unloading")
        );
        assert_eq!(
            detect_loaded_transition(&[m_a.clone()], &[m_b]),
            Some("loading")
        );
        assert_eq!(detect_loaded_transition(&[m_a.clone()], &[m_a]), None);
    }

    #[tokio::test]
    async fn 複数モデルロード時にlruで最も古いモデルが退避候補に選ばれること() {
        let cfg = SupervisorConfig::default();
        let backend: Arc<dyn LlmBackend> =
            Arc::new(crate::adapter::ollama::OllamaAdapter::new("http://127.0.0.1:1"));
        let rm = ResourceManager::new(cfg, backend, EventPublisher::new(16));
        *rm.cached_loaded_models.write().await = vec![
            LoadedModelInfo {
                name: "model-old".to_string(),
                size_bytes: 1_000,
                size_vram_bytes: 1_000,
                kv_cache_bytes: None,
                context_length: Some(4096),
            },
            LoadedModelInfo {
                name: "model-mid".to_string(),
                size_bytes: 1_000,
                size_vram_bytes: 1_000,
                kv_cache_bytes: None,
                context_length: Some(4096),
            },
            LoadedModelInfo {
                name: "model-new".to_string(),
                size_bytes: 1_000,
                size_vram_bytes: 1_000,
                kv_cache_bytes: None,
                context_length: Some(4096),
            },
        ];
        let now = Instant::now();
        {
            let mut map = rm.model_last_used_at.write().await;
            map.insert("model-old".to_string(), now - Duration::from_secs(300));
            map.insert("model-mid".to_string(), now - Duration::from_secs(60));
            map.insert("model-new".to_string(), now);
        }
        assert_eq!(
            rm.select_lru_eviction_candidate("model-new").await.as_deref(),
            Some("model-old")
        );
        assert_eq!(
            rm.select_lru_eviction_candidate("model-old").await.as_deref(),
            Some("model-mid")
        );

        // 同時ロード設定・RAM スワップ独立併用およびバリデーション（2..=8 正常、1・9 はエラー）
        assert!(rm
            .set_load_options(None, Some(true), Some(Some(1)), None, None, None)
            .await
            .is_err());
        assert!(rm
            .set_load_options(None, Some(true), Some(Some(9)), None, None, None)
            .await
            .is_err());
        let both_opts = rm
            .set_load_options(None, Some(true), Some(Some(3)), Some(true), Some(Some(16)), Some(true))
            .await
            .unwrap();
        assert!(both_opts.allow_multi_model_load);
        assert!(both_opts.enable_ram_swap);
        assert_eq!(both_opts.max_loaded_models, Some(3));
        assert_eq!(both_opts.ram_swap_budget_gb, Some(16));
        assert_eq!(both_opts.ram_swap_budget_mode, "fixed");

        // オフセット範囲バリデーション（-64..=64 正常、範囲外エラー）
        assert!(rm
            .set_ram_swap_budget_mode(Some(RamSwapBudgetMode::AutoOffset), Some(-65))
            .await
            .is_err());
        assert!(rm
            .set_ram_swap_budget_mode(Some(RamSwapBudgetMode::AutoOffset), Some(65))
            .await
            .is_err());
        let off_opts = rm
            .set_ram_swap_budget_mode(Some(RamSwapBudgetMode::AutoOffset), Some(-4))
            .await
            .unwrap();
        assert_eq!(off_opts.ram_swap_budget_mode, "auto_offset");
        assert_eq!(off_opts.ram_swap_budget_offset_gb, -4);
        assert_eq!(off_opts.ram_swap_budget_gb, None);
    }

    #[test]
    fn ramスワップ予算の自動と自動オフセットと固定算出が正しいこと() {
        let gib = 1024u64 * 1024 * 1024;
        // 64 GiB 総量・36 GiB 空き・10 GiB キャッシュ済み → safety = max(8, 12.8) = 12.8 GiB
        let total = 64 * gib;
        let free = 36 * gib;
        let cached = 10 * gib;
        let safety = (total / 5).max(8 * gib);
        let auto_b = compute_ram_swap_budget_bytes(
            RamSwapBudgetMode::Auto,
            0,
            None,
            Some(total),
            Some(free),
            cached,
        );
        assert_eq!(auto_b, free + cached - safety);

        // 負オフセット（-4 GiB）
        let minus = compute_ram_swap_budget_bytes(
            RamSwapBudgetMode::AutoOffset,
            -4,
            None,
            Some(total),
            Some(free),
            cached,
        );
        assert_eq!(minus, auto_b - 4 * gib);

        // 正オフセット超過時は total - safety でクランプ
        let plus_clamp = compute_ram_swap_budget_bytes(
            RamSwapBudgetMode::AutoOffset,
            40,
            None,
            Some(total),
            Some(free),
            cached,
        );
        assert_eq!(plus_clamp, total - safety);

        // 負オフセット過大時は 0 でクランプ
        let zero_clamp = compute_ram_swap_budget_bytes(
            RamSwapBudgetMode::AutoOffset,
            -64,
            None,
            Some(total),
            Some(free),
            cached,
        );
        assert_eq!(zero_clamp, 0);

        // 固定モードは指定値そのまま
        let fixed = compute_ram_swap_budget_bytes(
            RamSwapBudgetMode::Fixed,
            -4,
            Some(24),
            Some(total),
            Some(free),
            cached,
        );
        assert_eq!(fixed, 24 * gib);

        // RAM 取得不可時のフォールバックは 16 GiB
        let fb = compute_ram_swap_budget_bytes(
            RamSwapBudgetMode::Auto,
            0,
            None,
            None,
            None,
            0,
        );
        assert_eq!(fb, 16 * gib);
    }

    #[test]
    fn nvidia_smiプロセス別出力からpid優先かつna行を安全スキップできること() {
        let sample = "\
1880, [Insufficient Permissions], [N/A]\n\
12345, J:\\llamacpp\\llama-server.exe, 4820\n\
22222, C:\\Other\\app.exe, 512\n";
        // PID 一致を最優先
        assert_eq!(
            parse_nvidia_smi_compute_apps(sample, Some(12345), &["llama-server"]),
            Some(4820 * 1024 * 1024)
        );
        // PID 未指定でもプロセス名キーワードで抽出できる
        assert_eq!(
            parse_nvidia_smi_compute_apps(sample, None, &["llama-server"]),
            Some(4820 * 1024 * 1024)
        );
        // 全行 [N/A] の場合は None
        let na_only = "1880, [Insufficient Permissions], [N/A]\n4656, [Insufficient Permissions], [N/A]\n";
        assert_eq!(
            parse_nvidia_smi_compute_apps(na_only, Some(1880), &["llama-server"]),
            None
        );
    }

    #[test]
    fn stderr実測とnvidia_smiプロセス実測のハイブリッド融合とkv実測優先が正しく動作すること() {
        let cfg = SupervisorConfig::default();

        // ケース A: stderr 実測あり + nvidia-smi プロセス実測あり（複数モデル按分）
        let mut models_a = vec![
            LoadedModelInfo {
                name: "model-a".to_string(),
                size_bytes: 4_000_000_000,
                size_vram_bytes: 3_000_000_000,
                kv_cache_bytes: Some(200_000_000),
                context_length: Some(8192),
            },
            LoadedModelInfo {
                name: "model-b".to_string(),
                size_bytes: 2_000_000_000,
                size_vram_bytes: 1_000_000_000,
                kv_cache_bytes: Some(100_000_000),
                context_length: Some(8192),
            },
        ];
        // nvidia-smi 実測プロセス VRAM が 4.8 GB（CUDAコンテキスト込み）
        reconcile_loaded_models_vram(&mut models_a, Some(4_800_000_000), Some(6_000_000_000));
        assert_eq!(models_a[0].size_vram_bytes, 3_600_000_000);
        assert_eq!(models_a[1].size_vram_bytes, 1_200_000_000);
        assert_eq!(models_a[0].kv_cache_bytes, Some(200_000_000));
        assert_eq!(models_a[1].kv_cache_bytes, Some(100_000_000));

        // compute_vram_breakdown が KV 実測値（合計 300MB）を推計より優先すること
        let (weights, kv, other) = compute_vram_breakdown(
            &cfg,
            &models_a,
            Some(8_000_000_000),
            Some(2_000_000_000),
        );
        assert_eq!(kv, 300_000_000);
        assert_eq!(weights, 4_500_000_000);
        assert_eq!(other, 1_200_000_000);

        // ケース B: stderr なし（外部起動/LM Studio）+ nvidia-smi プロセス実測あり -> size_bytes 比按分
        let mut models_b = vec![
            LoadedModelInfo {
                name: "ext-1".to_string(),
                size_bytes: 3_000_000_000,
                size_vram_bytes: 0,
                kv_cache_bytes: None,
                context_length: Some(4096),
            },
            LoadedModelInfo {
                name: "ext-2".to_string(),
                size_bytes: 1_000_000_000,
                size_vram_bytes: 0,
                kv_cache_bytes: None,
                context_length: Some(4096),
            },
        ];
        reconcile_loaded_models_vram(&mut models_b, Some(4_000_000_000), Some(5_000_000_000));
        assert_eq!(models_b[0].size_vram_bytes, 3_000_000_000);
        assert_eq!(models_b[1].size_vram_bytes, 1_000_000_000);

        // ケース C: nvidia-smi なし（WDDM [N/A] 等）+ stderr 実測あり -> 上限クリップのみ
        let mut models_c = vec![LoadedModelInfo {
            name: "wddm-1".to_string(),
            size_bytes: 4_000_000_000,
            size_vram_bytes: 5_000_000_000,
            kv_cache_bytes: Some(256_000_000),
            context_length: Some(8192),
        }];
        reconcile_loaded_models_vram(&mut models_c, None, Some(4_500_000_000));
        assert_eq!(models_c[0].size_vram_bytes, 4_500_000_000);
        assert_eq!(models_c[0].kv_cache_bytes, Some(256_000_000));
    }
}

/// 前回と今回のロード済みモデル一覧の差分から `"loading"` / `"unloading"` を検知する
fn detect_loaded_transition(
    prev: &[LoadedModelInfo],
    curr: &[LoadedModelInfo],
) -> Option<&'static str> {
    const THRESHOLD_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB
    let prev_vram: u64 = prev.iter().map(|m| m.size_vram_bytes).sum();
    let curr_vram: u64 = curr.iter().map(|m| m.size_vram_bytes).sum();

    if curr_vram > prev_vram.saturating_add(THRESHOLD_BYTES) || curr.len() > prev.len() {
        return Some("loading");
    }
    if prev_vram > curr_vram.saturating_add(THRESHOLD_BYTES) || curr.len() < prev.len() {
        return Some("unloading");
    }
    // モデル数は同じだが載っているモデル名が入れ替わった場合もロード発生とみなす
    let prev_names: Vec<&str> = prev.iter().map(|m| m.name.as_str()).collect();
    let curr_names: Vec<&str> = curr.iter().map(|m| m.name.as_str()).collect();
    if prev_names != curr_names {
        return Some("loading");
    }
    None
}
