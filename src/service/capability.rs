//! Capability Registry および思考深度 `think` 制御合成（設計書 4.4・5.2・5.4 準拠）

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, RwLock};

use serde::Serialize;
use serde_json::{json, Value};

use crate::boundary::llm::{DetectedModelMeta, LoadedModelInfo, ThinkSetting};
use crate::config::SupervisorConfig;
use crate::error::{SupervisorError, SupervisorResult};
use crate::service::resource_manager::BackendModelsGroup;

/// バックエンド内で指定可能な 1 つの量子化項目仕様
#[derive(Debug, Clone, Serialize)]
pub struct QuantItemSpec {
    /// 設定キー（例: `"kv_cache_k"`, `"kv_cache_v"`, `"kv_cache"`）
    pub key: &'static str,
    /// UI 表示用ラベル
    pub label: &'static str,
    /// 既定値
    pub default: &'static str,
    /// このバックエンド・この項目で利用可能な量子化一覧
    pub options: &'static [&'static str],
}

/// バックエンドごとの利用可能量子化カタログ
#[derive(Debug, Clone, Serialize)]
pub struct BackendQuantCatalog {
    /// バックエンド名（`"llama-cpp"` / `"ollama"` / `"lm-studio"`）
    pub backend: &'static str,
    /// 指定可能な量子化項目一覧
    pub items: Vec<QuantItemSpec>,
    /// UI 補足メッセージ
    pub note: &'static str,
}

/// `llama.cpp`（`-ctk` / `-ctv`）で利用可能な KV キャッシュ量子化一覧
pub const LLAMA_CPP_KV_OPTIONS: &[&str] = &[
    "q8_0", "f16", "bf16", "q5_1", "q5_0", "q4_1", "q4_0", "iq4_nl", "f8_e4m3", "f32",
];

/// Ollama（`OLLAMA_KV_CACHE_TYPE`）で利用可能な KV キャッシュ量子化一覧
pub const OLLAMA_KV_OPTIONS: &[&str] = &["q8_0", "f16", "q4_0"];

/// 全バックエンドの利用可能量子化カタログを返す
pub fn backend_quant_catalog() -> Vec<BackendQuantCatalog> {
    vec![
        BackendQuantCatalog {
            backend: "llama-cpp",
            items: vec![
                QuantItemSpec {
                    key: "kv_cache_k",
                    label: "KV キャッシュ K (-ctk)",
                    default: "q8_0",
                    options: LLAMA_CPP_KV_OPTIONS,
                },
                QuantItemSpec {
                    key: "kv_cache_v",
                    label: "KV キャッシュ V (-ctv)",
                    default: "q8_0",
                    options: LLAMA_CPP_KV_OPTIONS,
                },
            ],
            note: "非対応モデルのみ自動的に上位精度（q4→q5→q8_0→f16）へ一時フォールバックし、別モデルでは元の設定を維持します。",
        },
        BackendQuantCatalog {
            backend: "ollama",
            items: vec![QuantItemSpec {
                key: "kv_cache",
                label: "KV キャッシュ (OLLAMA_KV_CACHE_TYPE)",
                default: "q8_0",
                options: OLLAMA_KV_OPTIONS,
            }],
            note: "Ollama へ反映する場合は環境変数 OLLAMA_FLASH_ATTENTION=1 と OLLAMA_KV_CACHE_TYPE=<値> を設定して Ollama を再起動してください。",
        },
        BackendQuantCatalog {
            backend: "lm-studio",
            items: Vec::new(),
            note: "LM Studio の KV キャッシュ量子化は LM Studio アプリ側のモデル設定で管理されます。",
        },
    ]
}

/// 指定バックエンド×項目に対する量子化値を検証・正規化する
pub fn validate_backend_quant_value(
    backend: &str,
    item_key: &str,
    value: &str,
) -> SupervisorResult<String> {
    let b_norm = backend.trim().to_ascii_lowercase();
    let k_norm = item_key.trim().to_ascii_lowercase();
    let v_norm = value.trim().to_ascii_lowercase();
    for cat in backend_quant_catalog() {
        if cat.backend == b_norm {
            for item in cat.items {
                if item.key == k_norm {
                    if item.options.contains(&v_norm.as_str()) {
                        return Ok(v_norm);
                    }
                    return Err(SupervisorError::Validation(format!(
                        "{b_norm}.{k_norm} に '{value}' は指定できません（対応: {}）",
                        item.options.join(", ")
                    )));
                }
            }
            return Err(SupervisorError::Validation(format!(
                "バックエンド '{b_norm}' に量子化項目 '{item_key}' は存在しません"
            )));
        }
    }
    Err(SupervisorError::Validation(format!(
        "未知のバックエンド '{backend}' の量子化設定です"
    )))
}

/// 量子化型の圧縮強度ランクを返す（数値が小さいほど互換性・精度が高い）
pub fn quant_compression_rank(q: &str) -> u8 {
    match q.trim().to_ascii_lowercase().as_str() {
        "f32" | "f16" | "bf16" => 0,
        "q8_0" | "f8_e4m3" => 1,
        "q5_1" | "q5_0" => 2,
        "q4_1" | "q4_0" | "iq4_nl" => 3,
        _ => 1,
    }
}

/// 既定のバックエンド別・項目別量子化マップを生成する
fn default_backend_quant_settings() -> BTreeMap<String, BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for cat in backend_quant_catalog() {
        let mut items = BTreeMap::new();
        for item in cat.items {
            items.insert(item.key.to_string(), item.default.to_string());
        }
        out.insert(cat.backend.to_string(), items);
    }
    out
}

/// モデルが対応する `think` 制御の形式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkMode {
    /// 非対応（`think` 関連パラメータを付与しない）
    None,
    /// ブール制御（Lv.1〜2 オフ / Lv.3〜7 オン）
    Bool,
    /// 段階制御（Lv.1〜2 low / Lv.3〜5 medium / Lv.6〜7 high）
    Level,
}

impl ThinkMode {
    /// 設定文字列から `ThinkMode` を解釈する
    pub fn from_config_str(s: Option<&str>) -> Self {
        match s.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("bool") => Self::Bool,
            Some("level") => Self::Level,
            _ => Self::None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Bool => "bool",
            Self::Level => "level",
        }
    }
}

/// モデル表示名の解決モード（自動 / デフォルト / 手動）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayNameMode {
    /// 自動（検出した量子化形式を付与：例 `qwen3.5:35b:Q4_K_M`）
    Auto,
    /// デフォルト（バックエンドの元のモデル ID をそのまま表示）
    Default,
    /// 手動（ユーザーが入力した任意の表示名）
    Manual,
}

impl DisplayNameMode {
    pub fn from_str_opt(s: Option<&str>) -> Option<Self> {
        match s.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("auto") => Some(Self::Auto),
            Some("default") => Some(Self::Default),
            Some("manual") => Some(Self::Manual),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Default => "default",
            Self::Manual => "manual",
        }
    }
}

/// 7段階思考深度（1〜7）と `ThinkMode` からバックエンド送信用の `ThinkSetting` を合成する
pub fn resolve_think_setting(mode: ThinkMode, depth: u8) -> Option<ThinkSetting> {
    match mode {
        ThinkMode::None => None,
        ThinkMode::Bool => Some(ThinkSetting::Bool(depth >= 3)),
        ThinkMode::Level => {
            let level = match depth {
                1..=2 => "low",
                3..=5 => "medium",
                _ => "high",
            };
            Some(ThinkSetting::Level(level.to_string()))
        }
    }
}

/// モデル能力（Capability）を一元管理するレジストリ
#[derive(Debug, Clone)]
pub struct CapabilityRegistry {
    config: SupervisorConfig,
    /// 実測（Ollama `/api/show` または `ThinkingDelta` 受信）で自動登録した `think_mode`
    detected_think_modes: Arc<RwLock<HashMap<String, ThinkMode>>>,
    /// UI オプションから手動上書きされた `think_mode`（最優先）
    manual_think_modes: Arc<RwLock<HashMap<String, ThinkMode>>>,
    /// UI オプションから手動設定された表示名（`DisplayNameMode::Manual` 時に使用）
    manual_display_names: Arc<RwLock<HashMap<String, String>>>,
    /// モデルごとの表示名モード（未登録時は `DisplayNameMode::Auto`）
    display_name_modes: Arc<RwLock<HashMap<String, DisplayNameMode>>>,
    /// バックエンド実測で検出した量子化形式（例: `"Q4_K_M"`）
    detected_quantizations: Arc<RwLock<HashMap<String, String>>>,
    /// バックエンド実測で検出した MoE 判定（`expert_count > 0`）
    detected_moe: Arc<RwLock<HashMap<String, bool>>>,
    /// バックエンド実測で検出した MoE アクティブパラメータ（例: `"A3B"`）
    detected_active_params: Arc<RwLock<HashMap<String, String>>>,
    /// UI オプションから手動設定された MoE アクティブパラメータ（例: `"A3B"`）
    manual_active_params: Arc<RwLock<HashMap<String, String>>>,
    /// モデルごとの対応 KV キャッシュ量子化上限（後方互換用: `"q8_0"` / `"f16"`）
    model_kv_cache_caps: Arc<RwLock<HashMap<String, String>>>,
    /// バックエンド別・項目別の希望量子化設定（`backend -> item_key -> value`）
    backend_quant_settings: Arc<RwLock<BTreeMap<String, BTreeMap<String, String>>>>,
    /// バックエンド別・モデル別・項目別の対応量子化上限（`backend -> model_id -> item_key -> max_supported`）
    model_quant_caps: Arc<RwLock<BTreeMap<String, BTreeMap<String, BTreeMap<String, String>>>>>,
    /// バックエンド別・モデル別の対応外（非互換）理由（`(backend, model_id) -> reason`）
    model_incompatibilities: Arc<RwLock<BTreeMap<(String, String), String>>>,
    /// バックエンド実測で検出したモデルごとの最大コンテキスト長
    detected_max_ctx: Arc<RwLock<HashMap<String, u64>>>,
}

impl CapabilityRegistry {
    /// 設定ベースで `CapabilityRegistry` を生成する
    pub fn new(config: SupervisorConfig) -> Self {
        Self {
            config,
            detected_think_modes: Arc::new(RwLock::new(HashMap::new())),
            manual_think_modes: Arc::new(RwLock::new(HashMap::new())),
            manual_display_names: Arc::new(RwLock::new(HashMap::new())),
            display_name_modes: Arc::new(RwLock::new(HashMap::new())),
            detected_quantizations: Arc::new(RwLock::new(HashMap::new())),
            detected_moe: Arc::new(RwLock::new(HashMap::new())),
            detected_active_params: Arc::new(RwLock::new(HashMap::new())),
            manual_active_params: Arc::new(RwLock::new(HashMap::new())),
            model_kv_cache_caps: Arc::new(RwLock::new(HashMap::new())),
            backend_quant_settings: Arc::new(RwLock::new(default_backend_quant_settings())),
            model_quant_caps: Arc::new(RwLock::new(BTreeMap::new())),
            model_incompatibilities: Arc::new(RwLock::new(BTreeMap::new())),
            detected_max_ctx: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// モデルごとの自動検出済み最大コンテキスト長を返す（設定プロファイルの `max_num_ctx` より実測を優先）
    pub fn max_context_length_for(&self, model_id: &str) -> Option<u64> {
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        if let Some(ctx) = self
            .detected_max_ctx
            .read()
            .ok()
            .and_then(|g| g.get(stripped).copied())
        {
            return Some(ctx);
        }
        self.config
            .profile_for_model(model_id)
            .and_then(|p| p.max_num_ctx)
    }

    /// バックエンド×モデル単位の対応外（非互換）理由を記録する
    pub fn record_model_incompatibility(&self, backend: &str, model_id: &str, reason: &str) {
        let b_key = backend.trim().to_ascii_lowercase();
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        let r = reason.trim();
        if b_key.is_empty() || stripped.is_empty() || r.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.model_incompatibilities.write() {
            guard.insert((b_key, stripped.to_string()), r.to_string());
        }
    }

    /// バックエンド×モデル単位の対応外（非互換）記録を解除する（ロード成功時等）
    pub fn clear_model_incompatibility(&self, backend: &str, model_id: &str) {
        let b_key = backend.trim().to_ascii_lowercase();
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        if let Ok(mut guard) = self.model_incompatibilities.write() {
            guard.remove(&(b_key, stripped.to_string()));
        }
    }

    /// バックエンド×モデルの対応外理由を取得する
    pub fn incompatibility_for(&self, backend: &str, model_id: &str) -> Option<String> {
        let b_key = backend.trim().to_ascii_lowercase();
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        self.model_incompatibilities
            .read()
            .ok()
            .and_then(|g| g.get(&(b_key, stripped.to_string())).cloned())
    }

    /// バックエンド×モデルの対応 KV キャッシュ量子化サマリ文字列と実測上限有無を返す
    pub fn supported_kvq_summary(&self, backend: &str, model_id: &str) -> (String, bool) {
        let b_key = backend.trim().to_ascii_lowercase();
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        let caps = self
            .model_quant_caps
            .read()
            .ok()
            .and_then(|g| g.get(&b_key).and_then(|m| m.get(stripped)).cloned());
        match b_key.as_str() {
            "llama-cpp" => {
                if let Some(map) = caps {
                    let k = map.get("kv_cache_k").map(String::as_str);
                    let v = map.get("kv_cache_v").map(String::as_str);
                    if k.is_some() || v.is_some() {
                        return (
                            format!(
                                "上限 K:{} / V:{}",
                                k.unwrap_or("全種"),
                                v.unwrap_or("全種")
                            ),
                            true,
                        );
                    }
                }
                ("f16〜iq4_nl (K/V個別)".to_string(), false)
            }
            "ollama" => {
                if let Some(map) = caps {
                    if let Some(kv) = map.get("kv_cache") {
                        return (format!("上限 {kv}"), true);
                    }
                }
                ("f16 / q8_0 / q4_0".to_string(), false)
            }
            _ => ("-".to_string(), false),
        }
    }

    /// バックエンド×項目ごとの量子化設定を検証して更新する
    pub fn set_backend_quant_setting(
        &self,
        backend: &str,
        item_key: &str,
        value: &str,
    ) -> SupervisorResult<String> {
        let norm = validate_backend_quant_value(backend, item_key, value)?;
        let b_key = backend.trim().to_ascii_lowercase();
        let i_key = item_key.trim().to_ascii_lowercase();
        if let Ok(mut guard) = self.backend_quant_settings.write() {
            guard.entry(b_key).or_default().insert(i_key, norm.clone());
        }
        Ok(norm)
    }

    /// バックエンド×項目ごとの現在量子化設定を取得する（未設定時はカタログ既定値）
    pub fn get_backend_quant_setting(&self, backend: &str, item_key: &str) -> String {
        let b_key = backend.trim().to_ascii_lowercase();
        let i_key = item_key.trim().to_ascii_lowercase();
        if let Ok(guard) = self.backend_quant_settings.read() {
            if let Some(v) = guard.get(&b_key).and_then(|m| m.get(&i_key)) {
                return v.clone();
            }
        }
        for cat in backend_quant_catalog() {
            if cat.backend == b_key {
                for item in cat.items {
                    if item.key == i_key {
                        return item.default.to_string();
                    }
                }
            }
        }
        "q8_0".to_string()
    }

    /// 永続化・API 返却用に全バックエンドの項目別量子化設定マップを返す
    pub fn export_backend_quant_settings(&self) -> BTreeMap<String, BTreeMap<String, String>> {
        self.backend_quant_settings
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| default_backend_quant_settings())
    }

    /// 永続化ファイルからバックエンド別・項目別の量子化設定を復元する（旧 `kv_cache_type` からの移行互換含む）
    pub fn import_backend_quant_settings(
        &self,
        settings: &BTreeMap<String, BTreeMap<String, String>>,
        legacy_kv_cache_type: Option<&str>,
    ) {
        if let Some(legacy) = legacy_kv_cache_type {
            let norm = normalize_kv_cache_type(legacy);
            let _ = self.set_backend_quant_setting("llama-cpp", "kv_cache_k", norm);
            let _ = self.set_backend_quant_setting("llama-cpp", "kv_cache_v", norm);
            let _ = self.set_backend_quant_setting("ollama", "kv_cache", norm);
        }
        for (backend, items) in settings {
            for (item_key, value) in items {
                let _ = self.set_backend_quant_setting(backend, item_key, value);
            }
        }
    }

    /// バックエンド×モデル×項目ごとの対応量子化上限を記録する（非対応フォールバック学習用）
    pub fn record_model_quant_cap(
        &self,
        backend: &str,
        model_id: &str,
        item_key: &str,
        max_supported: &str,
    ) {
        let b_key = backend.trim().to_ascii_lowercase();
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        let i_key = item_key.trim().to_ascii_lowercase();
        let Ok(norm) = validate_backend_quant_value(&b_key, &i_key, max_supported) else {
            return;
        };
        if let Ok(mut guard) = self.model_quant_caps.write() {
            guard
                .entry(b_key)
                .or_default()
                .entry(stripped.to_string())
                .or_default()
                .insert(i_key, norm);
        }
    }

    /// バックエンド×モデル×項目ごとの実効量子化値を返す（希望設定は変えず、当該モデルのみ対応上限へフォールバック）
    pub fn effective_quant_for(
        &self,
        backend: &str,
        model_id: &str,
        item_key: &str,
        desired: &str,
    ) -> String {
        let b_key = backend.trim().to_ascii_lowercase();
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        let i_key = item_key.trim().to_ascii_lowercase();
        let desired_norm = validate_backend_quant_value(&b_key, &i_key, desired)
            .unwrap_or_else(|_| self.get_backend_quant_setting(&b_key, &i_key));
        let cap = self
            .model_quant_caps
            .read()
            .ok()
            .and_then(|g| {
                g.get(&b_key)
                    .and_then(|m| m.get(stripped))
                    .and_then(|items| items.get(&i_key))
                    .cloned()
            });
        let Some(cap_str) = cap else {
            return desired_norm;
        };
        if quant_compression_rank(&desired_norm) > quant_compression_rank(&cap_str) {
            cap_str
        } else {
            desired_norm
        }
    }

    /// 永続化用にバックエンド別・モデル別・項目別の量子化上限マップを返す
    pub fn export_model_quant_caps(
        &self,
    ) -> BTreeMap<String, BTreeMap<String, BTreeMap<String, String>>> {
        self.model_quant_caps
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// 永続化ファイルからバックエンド別・モデル別・項目別の量子化上限マップを復元する
    pub fn import_model_quant_caps(
        &self,
        caps: &BTreeMap<String, BTreeMap<String, BTreeMap<String, String>>>,
        legacy_caps: &BTreeMap<String, String>,
    ) {
        for (model_id, cap) in legacy_caps {
            self.record_model_quant_cap("llama-cpp", model_id, "kv_cache_k", cap);
            self.record_model_quant_cap("llama-cpp", model_id, "kv_cache_v", cap);
        }
        for (backend, models) in caps {
            for (model_id, items) in models {
                for (item_key, cap) in items {
                    self.record_model_quant_cap(backend, model_id, item_key, cap);
                }
            }
        }
    }

    /// モデルごとの対応 KV キャッシュ量子化上限を記録する（旧互換テスト用）
    #[cfg(test)]
    pub fn record_model_kv_cache_cap(&self, model_id: &str, max_supported: &str) {
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        let norm = normalize_kv_cache_type(max_supported);
        if let Ok(mut guard) = self.model_kv_cache_caps.write() {
            guard.insert(stripped.to_string(), norm.to_string());
        }
    }

    /// 希望の KV キャッシュ量子化（`f16` / `q8_0` / `q4_0`）に対し、モデルごとの対応上限を反映した実効型を返す（旧互換テスト用）
    ///
    /// グローバル設定自体は書き換えず、このモデル実行時だけ安全な対応型へフォールバックする。
    #[cfg(test)]
    pub fn effective_kv_cache_type(&self, model_id: &str, desired: &str) -> String {
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        let desired_norm = normalize_kv_cache_type(desired);
        let cap = self
            .model_kv_cache_caps
            .read()
            .ok()
            .and_then(|g| g.get(stripped).cloned());
        let Some(cap_str) = cap else {
            return desired_norm.to_string();
        };
        // 圧縮強度: f16(0) < q8_0(1) < q4_0(2)。希望強度がモデル上限を超える場合のみ上限へフォールバック
        if kv_cache_compression_rank(desired_norm) > kv_cache_compression_rank(&cap_str) {
            cap_str
        } else {
            desired_norm.to_string()
        }
    }

    /// 永続化用にモデル別 KV キャッシュ量子化上限マップを返す
    pub fn export_kv_cache_caps(&self) -> BTreeMap<String, String> {
        self.model_kv_cache_caps
            .read()
            .map(|g| g.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default()
    }

    /// 永続化ファイルからモデル別 KV キャッシュ量子化上限マップを復元する
    pub fn import_kv_cache_caps(&self, caps: &BTreeMap<String, String>) {
        if let Ok(mut guard) = self.model_kv_cache_caps.write() {
            for (k, v) in caps {
                if !k.trim().is_empty() {
                    guard.insert(k.clone(), normalize_kv_cache_type(v).to_string());
                }
            }
        }
    }

    /// 永続化用に手動設定（表示名・表示名モード・思考制御・MoE アクティブパラメータ）のスナップショットを返す
    pub fn export_manual_settings(
        &self,
    ) -> (
        BTreeMap<String, String>,
        BTreeMap<String, String>,
        BTreeMap<String, String>,
        BTreeMap<String, String>,
    ) {
        let names = self
            .manual_display_names
            .read()
            .map(|g| g.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        let modes = self
            .display_name_modes
            .read()
            .map(|g| {
                g.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let thinks = self
            .manual_think_modes
            .read()
            .map(|g| {
                g.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let actives = self
            .manual_active_params
            .read()
            .map(|g| g.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        (names, modes, thinks, actives)
    }

    /// 永続化ファイルから手動設定（表示名・表示名モード・思考制御・MoE アクティブパラメータ）を復元する
    pub fn import_manual_settings(
        &self,
        display_names: &BTreeMap<String, String>,
        display_name_modes: &BTreeMap<String, String>,
        think_modes: &BTreeMap<String, String>,
        manual_active_params: &BTreeMap<String, String>,
    ) {
        if let Ok(mut guard) = self.manual_display_names.write() {
            for (k, v) in display_names {
                let trimmed = v.trim();
                if !k.trim().is_empty() && !trimmed.is_empty() {
                    guard.insert(k.clone(), trimmed.to_string());
                }
            }
        }
        if let Ok(mut guard) = self.display_name_modes.write() {
            for (k, v) in display_name_modes {
                if !k.trim().is_empty() {
                    if let Some(m) = DisplayNameMode::from_str_opt(Some(v.as_str())) {
                        guard.insert(k.clone(), m);
                    }
                }
            }
        }
        if let Ok(mut guard) = self.manual_think_modes.write() {
            for (k, v) in think_modes {
                if !k.trim().is_empty() {
                    let mode = ThinkMode::from_config_str(Some(v.as_str()));
                    guard.insert(k.clone(), mode);
                }
            }
        }
        if let Ok(mut guard) = self.manual_active_params.write() {
            for (k, v) in manual_active_params {
                let trimmed = v.trim();
                if !k.trim().is_empty() && !trimmed.is_empty() {
                    guard.insert(k.clone(), normalize_active_param_label(trimmed));
                }
            }
        }
    }

    /// バックエンド実測で検出したメタデータ（量子化・MoE・アクティブパラメータ）を登録する
    pub fn record_detected_metadata(&self, model_id: &str, meta: &DetectedModelMeta) {
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        if let Some(ref q) = meta.quantization_level {
            let trimmed = q.trim();
            if !trimmed.is_empty() {
                if let Ok(mut guard) = self.detected_quantizations.write() {
                    guard.insert(stripped.to_string(), trimmed.to_string());
                }
            }
        }
        if let Some(is_moe) = meta.is_moe {
            if let Ok(mut guard) = self.detected_moe.write() {
                guard.insert(stripped.to_string(), is_moe);
            }
        }
        if let Some(ref ap) = meta.active_params {
            let trimmed = ap.trim();
            if !trimmed.is_empty() {
                if let Ok(mut guard) = self.detected_active_params.write() {
                    guard.insert(stripped.to_string(), normalize_active_param_label(trimmed));
                }
            }
        }
        if let Some(ref tm) = meta.detected_think_mode {
            let parsed = ThinkMode::from_config_str(Some(tm));
            self.record_detected_think_mode(model_id, parsed);
        }
        if let Some(ref reason) = meta.incompatible_reason {
            let backend = detect_backend_prefix(model_id, &self.config.openai_compat_name)
                .unwrap_or("llama-cpp");
            self.record_model_incompatibility(backend, stripped, reason);
        }
        if let Some(max_ctx) = meta.max_context_length {
            if max_ctx > 0 {
                if let Ok(mut guard) = self.detected_max_ctx.write() {
                    guard.insert(stripped.to_string(), max_ctx);
                }
            }
        }
    }

    /// UI オプションから個別モデルの MoE アクティブパラメータを手動設定する（空文字または None で自動検出へ復帰）
    pub fn set_manual_active_params(
        &self,
        model_id: &str,
        active_params: Option<String>,
    ) -> (Option<String>, &'static str) {
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        if let Ok(mut guard) = self.manual_active_params.write() {
            match active_params
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                Some(v) => {
                    guard.insert(stripped.to_string(), normalize_active_param_label(&v));
                }
                None => {
                    guard.remove(stripped);
                }
            }
        }
        self.resolve_active_params(stripped)
    }

    /// 指定モデルの有効な MoE アクティブパラメータとソース（`"manual" | "auto" | "none"`）を返す
    pub fn resolve_active_params(&self, model_id: &str) -> (Option<String>, &'static str) {
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        if let Some(manual) = self
            .manual_active_params
            .read()
            .ok()
            .and_then(|g| g.get(stripped).cloned())
        {
            return (Some(manual), "manual");
        }
        if let Some(auto) = self
            .detected_active_params
            .read()
            .ok()
            .and_then(|g| g.get(stripped).cloned())
        {
            return (Some(auto), "auto");
        }
        (None, "none")
    }

    /// バックエンド実測で検出した量子化形式（例: `"Q4_K_M"`）を登録する
    #[cfg(test)]
    pub fn record_detected_quantization(&self, model_id: &str, quantization: &str) {
        self.record_detected_metadata(
            model_id,
            &DetectedModelMeta {
                quantization_level: Some(quantization.to_string()),
                is_moe: None,
                active_params: None,
                detected_think_mode: None,
                incompatible_reason: None,
                max_context_length: None,
            },
        );
    }

    /// UI オプションから個別モデルの表示名モード（自動 / デフォルト / 手動）を設定する
    pub fn set_display_name(
        &self,
        model_id: &str,
        mode: DisplayNameMode,
        manual_name: Option<String>,
    ) -> (String, &'static str) {
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        match mode {
            DisplayNameMode::Manual => {
                let cleaned = manual_name
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                if let Some(n) = cleaned {
                    if let Ok(mut g) = self.manual_display_names.write() {
                        g.insert(stripped.to_string(), n);
                    }
                    if let Ok(mut mg) = self.display_name_modes.write() {
                        mg.insert(stripped.to_string(), DisplayNameMode::Manual);
                    }
                } else {
                    if let Ok(mut g) = self.manual_display_names.write() {
                        g.remove(stripped);
                    }
                    if let Ok(mut mg) = self.display_name_modes.write() {
                        mg.remove(stripped);
                    }
                }
            }
            DisplayNameMode::Default => {
                if let Ok(mut mg) = self.display_name_modes.write() {
                    mg.insert(stripped.to_string(), DisplayNameMode::Default);
                }
            }
            DisplayNameMode::Auto => {
                if let Ok(mut g) = self.manual_display_names.write() {
                    g.remove(stripped);
                }
                if let Ok(mut mg) = self.display_name_modes.write() {
                    mg.remove(stripped);
                }
            }
        }
        self.resolve_display_name(stripped)
    }

    /// 指定モデルの現在モードに応じた表示名とソース（`"auto" | "default" | "manual"`）を解決する
    pub fn resolve_display_name(&self, model_id: &str) -> (String, &'static str) {
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        let mode = self
            .display_name_modes
            .read()
            .ok()
            .and_then(|g| g.get(stripped).copied())
            .unwrap_or_else(|| {
                if self
                    .manual_display_names
                    .read()
                    .ok()
                    .and_then(|g| g.get(stripped).cloned())
                    .is_some()
                {
                    DisplayNameMode::Manual
                } else {
                    DisplayNameMode::Auto
                }
            });

        match mode {
            DisplayNameMode::Manual => {
                if let Some(manual) = self
                    .manual_display_names
                    .read()
                    .ok()
                    .and_then(|g| g.get(stripped).cloned())
                {
                    return (manual, "manual");
                }
                (stripped.to_string(), "auto")
            }
            DisplayNameMode::Default => (stripped.to_string(), "default"),
            DisplayNameMode::Auto => {
                let q = self
                    .detected_quantizations
                    .read()
                    .ok()
                    .and_then(|g| g.get(stripped).cloned());
                let (active, _) = self.resolve_active_params(stripped);
                (
                    format_auto_display_name(stripped, active.as_deref(), q.as_deref()),
                    "auto",
                )
            }
        }
    }

    /// UI オプションから個別モデルの表示名を手動設定する（後方互換用ラッパ）
    #[cfg(test)]
    pub fn set_manual_display_name(&self, model_id: &str, name: Option<String>) {
        let mode = if name.as_deref().map(str::trim).filter(|s| !s.is_empty()).is_some() {
            DisplayNameMode::Manual
        } else {
            DisplayNameMode::Auto
        };
        let _ = self.set_display_name(model_id, mode, name);
    }

    /// UI オプションから個別モデルの `think_mode` を手動上書きする（`None` で上書き解除）
    pub fn set_manual_think_mode(&self, model_id: &str, mode: Option<ThinkMode>) {
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        if let Ok(mut guard) = self.manual_think_modes.write() {
            match mode {
                Some(m) => {
                    guard.insert(stripped.to_string(), m);
                }
                None => {
                    guard.remove(stripped);
                }
            }
        }
    }

    /// 自動検出キャッシュから指定モデルを削除する（再検出用）
    pub fn clear_detected_think_mode(&self, model_id: &str) {
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        if let Ok(mut guard) = self.detected_think_modes.write() {
            guard.remove(stripped);
        }
    }

    /// 自動検出した `think_mode` を登録する（API 実測結果を正として設定プロファイルより優先する）
    pub fn record_detected_think_mode(&self, model_id: &str, mode: ThinkMode) {
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        if let Ok(mut guard) = self.detected_think_modes.write() {
            guard.insert(stripped.to_string(), mode);
        }
    }

    /// すでに自動検出済み（または設定ファイル／手動で指定済み）かどうかを返す
    pub fn has_known_think_mode(&self, model_id: &str) -> bool {
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        if self
            .manual_think_modes
            .read()
            .map(|g| g.contains_key(stripped))
            .unwrap_or(false)
        {
            return true;
        }
        let explicit = self
            .config
            .profile_for_model(model_id)
            .or_else(|| self.config.profile_for_model(stripped))
            .and_then(|p| p.think_mode.as_ref())
            .is_some();
        if explicit {
            return true;
        }
        self.detected_think_modes
            .read()
            .map(|g| g.contains_key(stripped))
            .unwrap_or(false)
    }

    /// 指定モデル・思考深度に対する `ThinkSetting` を返す（非対応モデルは `None`）
    pub fn think_setting_for(&self, model_id: &str, depth: u8) -> Option<ThinkSetting> {
        let stripped = strip_backend_prefix(model_id, &self.config.openai_compat_name);
        let profile = self
            .config
            .profile_for_model(model_id)
            .or_else(|| self.config.profile_for_model(stripped));
        let mode = if let Some(manual) = self
            .manual_think_modes
            .read()
            .ok()
            .and_then(|g| g.get(stripped).copied())
        {
            manual
        } else if let Some(detected) = self
            .detected_think_modes
            .read()
            .ok()
            .and_then(|g| g.get(stripped).copied())
        {
            detected
        } else if let Some(explicit) = profile.and_then(|p| p.think_mode.as_deref()) {
            ThinkMode::from_config_str(Some(explicit))
        } else {
            ThinkMode::None
        };
        resolve_think_setting(mode, depth)
    }

    /// `list_models` 用の Capability 一覧を生成する（実測ロード状態・確認済み/未確認区分付き）
    pub fn build_list_models_payload(
        &self,
        loaded_models: &[LoadedModelInfo],
        backend_groups: &[BackendModelsGroup],
    ) -> Vec<Value> {
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        let mut out = Vec::new();

        for group in backend_groups {
            for model_id in &group.models {
                if !seen.insert((group.backend.clone(), model_id.clone())) {
                    continue;
                }
                let profile = self.config.profile_for_model(model_id);
                let loaded_info = loaded_models
                    .iter()
                    .find(|m| m.name == *model_id || m.name == format!("{}:{model_id}", group.backend));

                let (num_ctx_val, num_ctx_ver) = if let Some(ctx) = loaded_info.and_then(|l| l.context_length) {
                    (Value::from(ctx), "confirmed")
                } else if let Some(p) = profile {
                    (Value::from(p.default_num_ctx), "configured_unverified")
                } else {
                    (Value::Null, "unverified")
                };

                let (supports_tools_val, supports_tools_ver) = match profile.and_then(|p| p.supports_tools) {
                    Some(b) => (Value::Bool(b), "configured_unverified"),
                    None => (Value::Null, "unverified"),
                };

                let (max_conc_val, max_conc_ver) = match profile.and_then(|p| p.max_concurrent_inferences) {
                    Some(n) => (Value::from(n), "configured_unverified"),
                    None => (Value::Null, "unverified"),
                };

                let (think_mode, think_ver) = if let Some(manual) = self
                    .manual_think_modes
                    .read()
                    .ok()
                    .and_then(|g| g.get(model_id).copied())
                {
                    (manual, "manual_override")
                } else if let Some(detected) = self
                    .detected_think_modes
                    .read()
                    .ok()
                    .and_then(|g| g.get(model_id).copied())
                {
                    (detected, "auto_detected")
                } else if let Some(explicit) =
                    profile.and_then(|p| p.think_mode.as_deref())
                {
                    (
                        ThinkMode::from_config_str(Some(explicit)),
                        "configured_unverified",
                    )
                } else {
                    (ThinkMode::None, "unverified")
                };

                let (load_state_val, load_state_ver) = if loaded_info.is_some() {
                    ("loaded", "confirmed")
                } else if group.backend == "ollama" {
                    ("unloaded", "confirmed")
                } else {
                    ("unknown", "unverified")
                };

                let supports_thinking_val = if think_ver == "unverified" {
                    Value::Null
                } else {
                    Value::Bool(think_mode != ThinkMode::None)
                };

                let (display_name_val, display_name_src) = self.resolve_display_name(model_id);
                let quant_val = self
                    .detected_quantizations
                    .read()
                    .ok()
                    .and_then(|g| g.get(model_id).cloned());
                let is_moe_val = self
                    .detected_moe
                    .read()
                    .ok()
                    .and_then(|g| g.get(model_id).copied());
                let (active_val, active_src) = self.resolve_active_params(model_id);
                let incompat_reason = self.incompatibility_for(&group.backend, model_id);
                let (kvq_summary, kvq_capped) = self.supported_kvq_summary(&group.backend, model_id);
                let max_ctx_val = self.max_context_length_for(model_id);

                out.push(json!({
                    "model_id": model_id,
                    "backend": group.backend,
                    "display_name": {
                        "value": display_name_val,
                        "source": display_name_src
                    },
                    "quantization": {
                        "value": quant_val
                    },
                    "moe": {
                        "is_moe": is_moe_val,
                        "active_params": active_val,
                        "source": active_src
                    },
                    "compatibility": {
                        "supported": incompat_reason.is_none(),
                        "reason": incompat_reason
                    },
                    "supported_kvq": {
                        "summary": kvq_summary,
                        "capped": kvq_capped
                    },
                    "num_ctx": {
                        "value": num_ctx_val,
                        "max_context_length": max_ctx_val,
                        "verification": num_ctx_ver
                    },
                    "supports_tools": {
                        "value": supports_tools_val,
                        "verification": supports_tools_ver
                    },
                    "max_concurrent_inferences": {
                        "value": max_conc_val,
                        "verification": max_conc_ver
                    },
                    "supports_thinking": {
                        "value": supports_thinking_val,
                        "verification": think_ver
                    },
                    "think_mode": {
                        "value": think_mode.as_str(),
                        "verification": think_ver
                    },
                    "load_state": {
                        "value": load_state_val,
                        "verification": load_state_ver
                    }
                }));
            }
        }

        out
    }
}

fn detect_backend_prefix<'a>(model_id: &'a str, openai_name: &'a str) -> Option<&'a str> {
    for (prefix, name) in [
        ("ollama:", "ollama"),
        ("llama-cpp:", "llama-cpp"),
        ("lm-studio:", "lm-studio"),
    ] {
        if model_id.starts_with(prefix) {
            return Some(name);
        }
    }
    let prefix = format!("{openai_name}:");
    if model_id.starts_with(&prefix) {
        return Some(openai_name);
    }
    None
}

fn strip_backend_prefix<'a>(model_id: &'a str, openai_name: &str) -> &'a str {
    for prefix in ["ollama:", "llama-cpp:", "lm-studio:"] {
        if let Some(rest) = model_id.strip_prefix(prefix) {
            return rest;
        }
    }
    let prefix = format!("{openai_name}:");
    if let Some(rest) = model_id.strip_prefix(&prefix) {
        return rest;
    }
    model_id
}

/// KV キャッシュ量子化文字列を正規化する（`f16` / `q8_0` / `q4_0`）
pub fn normalize_kv_cache_type(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "f16" => "f16",
        "q4_0" => "q4_0",
        _ => "q8_0",
    }
}

#[cfg(test)]
fn kv_cache_compression_rank(t: &str) -> u8 {
    match t {
        "f16" => 0,
        "q8_0" => 1,
        "q4_0" => 2,
        _ => 1,
    }
}

/// アクティブパラメータ表記（例: `a3b` -> `A3B`）を大文字正規化する
fn normalize_active_param_label(raw: &str) -> String {
    raw.trim().to_ascii_uppercase()
}

/// 自動表示名モード用の整形
///
/// 1. レジストリ／オーナー接頭辞（`hf.co/.../`）と冗長な `-GGUF` / `_GGUF` / `.gguf` を除去
/// 2. 先頭の ASCII 小文字を大文字化（例: `qwen3.5` -> `Qwen3.5`）
/// 3. パラメータサイズ `b` -> `B`、MoE アクティブ表記 `a<数字>b` -> `A<数字>B` を大文字化
/// 4. 検出または手動設定のアクティブパラメータ（例: `A3B`）を未付与時のみ付与
/// 5. 量子化形式（例: `Q4_K_M`）を大文字正規化／未付与時は末尾付与
pub fn format_auto_display_name(
    model_id: &str,
    active_params: Option<&str>,
    detected_quant: Option<&str>,
) -> String {
    // 1. hf.co/<owner>/... などのスラッシュ接頭辞を除去
    let base = model_id.rsplit('/').next().unwrap_or(model_id);

    // 2. 冗長な -GGUF / _GGUF / .gguf を除去（タグ直前または末尾）
    let cleaned = match base.split_once(':') {
        Some((name, tag)) => format!("{}:{tag}", strip_gguf_suffix_ci(name)),
        None => strip_gguf_suffix_ci(base),
    };

    // 3. 先頭大文字化 + パラメータサイズ b -> B + MoE アクティブ a<数字>B -> A<数字>B
    let mut chars: Vec<char> = cleaned.chars().collect();
    if let Some(first) = chars.first_mut() {
        if first.is_ascii_lowercase() {
            *first = first.to_ascii_uppercase();
        }
    }
    let len = chars.len();
    for i in 0..len {
        if chars[i] == 'b'
            && i > 0
            && chars[i - 1].is_ascii_digit()
            && !chars.get(i + 1).is_some_and(|c| c.is_ascii_alphanumeric())
        {
            chars[i] = 'B';
        }
    }
    // 区切り直後の `a<数字(.数字)>B` の `a` を大文字 `A` にする
    for i in 0..len {
        if chars[i] != 'a' {
            continue;
        }
        if i > 0 && chars[i - 1].is_ascii_alphanumeric() {
            continue;
        }
        let mut j = i + 1;
        let mut has_digit = false;
        let mut has_dot = false;
        while j < len {
            let ch = chars[j];
            if ch.is_ascii_digit() {
                has_digit = true;
                j += 1;
            } else if ch == '.' && has_digit && !has_dot {
                has_dot = true;
                j += 1;
            } else {
                break;
            }
        }
        if has_digit
            && j < len
            && chars[j] == 'B'
            && !chars.get(j + 1).is_some_and(|c| c.is_ascii_alphanumeric())
        {
            chars[i] = 'A';
        }
    }
    let mut normalized: String = chars.into_iter().collect();

    // 4. アクティブパラメータ（例: A3B）の付与（既に含まれていれば二重付与しない）
    if let Some(ap_raw) = active_params.map(str::trim).filter(|s| !s.is_empty()) {
        let ap = normalize_active_param_label(ap_raw);
        let lower_norm = normalized.to_ascii_lowercase();
        let lower_ap = ap.to_ascii_lowercase();
        if !lower_norm.contains(&lower_ap) {
            normalized = format!("{normalized}:{ap}");
        }
    }

    // 5. 量子化形式の正規化・未付与時の末尾付与
    let Some(quant) = detected_quant.map(str::trim).filter(|s| !s.is_empty()) else {
        return normalized;
    };
    let lower_norm = normalized.to_ascii_lowercase();
    let lower_q = quant.to_ascii_lowercase();
    if let Some(pos) = lower_norm.find(&lower_q) {
        let end = pos + lower_q.len();
        if normalized.is_char_boundary(pos) && normalized.is_char_boundary(end) {
            let mut replaced = String::with_capacity(normalized.len());
            replaced.push_str(&normalized[..pos]);
            replaced.push_str(quant);
            replaced.push_str(&normalized[end..]);
            return replaced;
        }
        return normalized;
    }
    format!("{normalized}:{quant}")
}

fn strip_gguf_suffix_ci(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    for suffix in ["-gguf", "_gguf", ".gguf"] {
        if lower.ends_with(suffix) {
            return name[..name.len() - suffix.len()].to_string();
        }
    }
    name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn think_mode3形式の7段階変換が設計書通りであること() {
        assert_eq!(resolve_think_setting(ThinkMode::None, 7), None);

        assert_eq!(
            resolve_think_setting(ThinkMode::Bool, 1),
            Some(ThinkSetting::Bool(false))
        );
        assert_eq!(
            resolve_think_setting(ThinkMode::Bool, 2),
            Some(ThinkSetting::Bool(false))
        );
        assert_eq!(
            resolve_think_setting(ThinkMode::Bool, 3),
            Some(ThinkSetting::Bool(true))
        );
        assert_eq!(
            resolve_think_setting(ThinkMode::Bool, 7),
            Some(ThinkSetting::Bool(true))
        );

        assert_eq!(
            resolve_think_setting(ThinkMode::Level, 2),
            Some(ThinkSetting::Level("low".to_string()))
        );
        assert_eq!(
            resolve_think_setting(ThinkMode::Level, 4),
            Some(ThinkSetting::Level("medium".to_string()))
        );
        assert_eq!(
            resolve_think_setting(ThinkMode::Level, 6),
            Some(ThinkSetting::Level("high".to_string()))
        );
    }

    #[test]
    fn capability_registryが実測ロード状態と未確認区分を正しく構築すること() {
        let cfg = SupervisorConfig::default();
        let reg = CapabilityRegistry::new(cfg);
        let loaded = vec![LoadedModelInfo {
            name: "qwen2.5-coder:3b".to_string(),
            size_bytes: 2_000_000_000,
            size_vram_bytes: 2_000_000_000,
            kv_cache_bytes: None,
            context_length: Some(8192),
        }];
        let groups = vec![
            BackendModelsGroup {
                backend: "ollama".to_string(),
                available: true,
                models: vec!["qwen2.5-coder:3b".to_string()],
            },
            BackendModelsGroup {
                backend: "openai-compat".to_string(),
                available: true,
                models: vec!["llama-3.1-8b".to_string()],
            },
        ];

        let list = reg.build_list_models_payload(&loaded, &groups);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["load_state"]["value"], "loaded");
        assert_eq!(list[0]["load_state"]["verification"], "confirmed");
        assert_eq!(list[0]["num_ctx"]["value"], 8192);
        assert_eq!(list[0]["num_ctx"]["verification"], "confirmed");
        assert_eq!(list[1]["load_state"]["value"], "unknown");
        assert_eq!(list[1]["load_state"]["verification"], "unverified");
    }

    #[test]
    fn 自動登録したthink_modeがlist_modelsとthink_setting_forへ反映されること() {
        let cfg = SupervisorConfig::default();
        let reg = CapabilityRegistry::new(cfg);
        assert!(!reg.has_known_think_mode("ollama:qwen3.5:4b"));
        assert_eq!(reg.think_setting_for("ollama:qwen3.5:4b", 2), None);

        reg.record_detected_think_mode("ollama:qwen3.5:4b", ThinkMode::Bool);
        assert!(reg.has_known_think_mode("ollama:qwen3.5:4b"));
        assert_eq!(
            reg.think_setting_for("ollama:qwen3.5:4b", 2),
            Some(ThinkSetting::Bool(false))
        );
        assert_eq!(
            reg.think_setting_for("ollama:qwen3.5:4b", 4),
            Some(ThinkSetting::Bool(true))
        );

        let groups = vec![BackendModelsGroup {
            backend: "ollama".to_string(),
            available: true,
            models: vec!["qwen3.5:4b".to_string()],
        }];
        let list = reg.build_list_models_payload(&[], &groups);
        assert_eq!(list[0]["think_mode"]["value"], "bool");
        assert_eq!(list[0]["think_mode"]["verification"], "auto_detected");

        // 手動上書きが自動検出より優先されること
        reg.set_manual_think_mode("ollama:qwen3.5:4b", Some(ThinkMode::None));
        assert_eq!(reg.think_setting_for("ollama:qwen3.5:4b", 7), None);
        let list_manual = reg.build_list_models_payload(&[], &groups);
        assert_eq!(list_manual[0]["think_mode"]["value"], "none");
        assert_eq!(list_manual[0]["think_mode"]["verification"], "manual_override");

        // None で解除すると自動検出へ戻ること
        reg.set_manual_think_mode("ollama:qwen3.5:4b", None);
        assert_eq!(
            reg.think_setting_for("ollama:qwen3.5:4b", 4),
            Some(ThinkSetting::Bool(true))
        );
    }

    #[test]
    fn supports_thinkingと表示名の自動手動切替が正しく動作すること() {
        let cfg = SupervisorConfig::default();
        let reg = CapabilityRegistry::new(cfg);
        let groups = vec![BackendModelsGroup {
            backend: "ollama".to_string(),
            available: true,
            models: vec!["qwen3.5:4b".to_string()],
        }];

        // 未確認時は supports_thinking=null、表示名は自動（先頭大文字化＋b -> B）
        let list_initial = reg.build_list_models_payload(&[], &groups);
        assert!(list_initial[0]["supports_thinking"]["value"].is_null());
        assert_eq!(list_initial[0]["supports_thinking"]["verification"], "unverified");
        assert_eq!(list_initial[0]["display_name"]["value"], "Qwen3.5:4B");
        assert_eq!(list_initial[0]["display_name"]["source"], "auto");

        // bool 検出時は supports_thinking=true
        reg.record_detected_think_mode("ollama:qwen3.5:4b", ThinkMode::Bool);
        let list_bool = reg.build_list_models_payload(&[], &groups);
        assert_eq!(list_bool[0]["supports_thinking"]["value"], true);
        assert_eq!(list_bool[0]["supports_thinking"]["verification"], "auto_detected");

        // none 検出時は supports_thinking=false
        reg.record_detected_think_mode("ollama:qwen3.5:4b", ThinkMode::None);
        let list_none = reg.build_list_models_payload(&[], &groups);
        assert_eq!(list_none[0]["supports_thinking"]["value"], false);

        // 表示名を手動設定すると source=manual で返る
        reg.set_manual_display_name("ollama:qwen3.5:4b", Some("  Qwen3.5 日本語テスト  ".to_string()));
        let list_manual = reg.build_list_models_payload(&[], &groups);
        assert_eq!(list_manual[0]["display_name"]["value"], "Qwen3.5 日本語テスト");
        assert_eq!(list_manual[0]["display_name"]["source"], "manual");

        // 空文字／None で自動設定へ戻る
        reg.set_manual_display_name("ollama:qwen3.5:4b", Some("   ".to_string()));
        let list_auto = reg.build_list_models_payload(&[], &groups);
        assert_eq!(list_auto[0]["display_name"]["value"], "Qwen3.5:4B");
        assert_eq!(list_auto[0]["display_name"]["source"], "auto");

        // 量子化＋MoEアクティブ検出時: 自動モードは :A3B:Q4_K_M 付与、デフォルトモードは元の model_id のまま
        reg.record_detected_quantization("ollama:qwen3.5:4b", "Q4_K_M");
        reg.set_manual_active_params("ollama:qwen3.5:4b", Some("a3b".to_string()));
        let list_quant_auto = reg.build_list_models_payload(&[], &groups);
        assert_eq!(
            list_quant_auto[0]["display_name"]["value"],
            "Qwen3.5:4B:A3B:Q4_K_M"
        );
        assert_eq!(list_quant_auto[0]["display_name"]["source"], "auto");
        assert_eq!(list_quant_auto[0]["quantization"]["value"], "Q4_K_M");
        assert_eq!(list_quant_auto[0]["moe"]["active_params"], "A3B");

        reg.set_display_name("ollama:qwen3.5:4b", DisplayNameMode::Default, None);
        let list_default = reg.build_list_models_payload(&[], &groups);
        assert_eq!(list_default[0]["display_name"]["value"], "qwen3.5:4b");
        assert_eq!(list_default[0]["display_name"]["source"], "default");
        assert_eq!(list_default[0]["compatibility"]["supported"], true);
        assert_eq!(
            list_default[0]["supported_kvq"]["summary"],
            "f16 / q8_0 / q4_0"
        );

        // 非互換記録と実測 KVQ 上限がペイロードへ反映され、解除もできること
        reg.record_model_incompatibility("ollama", "qwen3.5:4b", "テスト非互換");
        reg.record_model_quant_cap("ollama", "qwen3.5:4b", "kv_cache", "q8_0");
        let list_inc = reg.build_list_models_payload(&[], &groups);
        assert_eq!(list_inc[0]["compatibility"]["supported"], false);
        assert_eq!(list_inc[0]["compatibility"]["reason"], "テスト非互換");
        assert_eq!(list_inc[0]["supported_kvq"]["summary"], "上限 q8_0");
        assert_eq!(list_inc[0]["supported_kvq"]["capped"], true);

        reg.clear_model_incompatibility("ollama", "qwen3.5:4b");
        let list_cleared = reg.build_list_models_payload(&[], &groups);
        assert_eq!(list_cleared[0]["compatibility"]["supported"], true);

        // hf.co 接頭辞・-GGUF 除去、先頭大文字化、A/B 大文字化、量子化正規化
        assert_eq!(
            format_auto_display_name(
                "hf.co/allenai/OLMoE-1B-7B-0125-Instruct-GGUF:Q4_K_M",
                None,
                Some("Q4_K_M")
            ),
            "OLMoE-1B-7B-0125-Instruct:Q4_K_M"
        );
        assert_eq!(
            format_auto_display_name("lfm2.5-8b-a1b:q4_k_m", Some("A1B"), Some("Q4_K_M")),
            "Lfm2.5-8B-A1B:Q4_K_M"
        );
        assert_eq!(
            format_auto_display_name("ornith-1.5:35b", Some("A3B"), Some("Q4_K_M")),
            "Ornith-1.5:35B:A3B:Q4_K_M"
        );
        assert_eq!(
            format_auto_display_name("bonsai-2:9b", None, Some("Q2_0")),
            "Bonsai-2:9B:Q2_0"
        );

        // モデル別 KV キャッシュ量子化上限フォールバックと他モデルへの非影響（元設定維持）
        assert_eq!(reg.effective_kv_cache_type("llama-cpp:model-a", "q4_0"), "q4_0");
        reg.record_model_kv_cache_cap("llama-cpp:model-a", "q8_0");
        assert_eq!(reg.effective_kv_cache_type("llama-cpp:model-a", "q4_0"), "q8_0");
        assert_eq!(reg.effective_kv_cache_type("llama-cpp:model-a", "f16"), "f16");
        // 別モデルは元の希望設定 q4_0 がそのまま維持されること
        assert_eq!(reg.effective_kv_cache_type("llama-cpp:model-b", "q4_0"), "q4_0");

        // バックエンド別・項目別の独立した量子化設定とフォールバック上限学習
        assert!(reg
            .set_backend_quant_setting("llama-cpp", "kv_cache_k", "q5_0")
            .is_ok());
        assert!(reg
            .set_backend_quant_setting("llama-cpp", "kv_cache_v", "q4_1")
            .is_ok());
        assert!(reg
            .set_backend_quant_setting("ollama", "kv_cache", "q4_0")
            .is_ok());
        // Ollama では q5_0 は非対応のためバリデーションエラーになること
        assert!(reg
            .set_backend_quant_setting("ollama", "kv_cache", "q5_0")
            .is_err());
        assert_eq!(reg.get_backend_quant_setting("llama-cpp", "kv_cache_k"), "q5_0");
        assert_eq!(reg.get_backend_quant_setting("llama-cpp", "kv_cache_v"), "q4_1");
        assert_eq!(reg.get_backend_quant_setting("ollama", "kv_cache"), "q4_0");

        // kv_cache_v のみ上限を学習しても kv_cache_k や他バックエンドには影響しないこと
        reg.record_model_quant_cap("llama-cpp", "model-x", "kv_cache_v", "q8_0");
        assert_eq!(
            reg.effective_quant_for("llama-cpp", "model-x", "kv_cache_v", "q4_1"),
            "q8_0"
        );
        assert_eq!(
            reg.effective_quant_for("llama-cpp", "model-x", "kv_cache_k", "q5_0"),
            "q5_0"
        );
        assert_eq!(
            reg.effective_quant_for("ollama", "model-x", "kv_cache", "q4_0"),
            "q4_0"
        );
    }
}
