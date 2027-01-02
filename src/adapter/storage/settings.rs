//! 手動設定の永続化ストア（所有者限定 JSON・アトミック書き込み）
//!
//! UI オプションから変更した表示名・思考制御・ログ／調停／上限設定・選択中バックエンド・
//! モデル共有フォルダ設定をローカル JSON へ自動保存し、再起動後に復元する。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::adapter::storage::journal::restrict_file_to_owner;
use crate::error::{SupervisorError, SupervisorResult};

/// 永続化するユーザー手動設定
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedSettings {
    /// スキーマバージョン（既定: 1）
    #[serde(default = "default_version")]
    pub v: u32,
    /// 選択中（アクティブ）バックエンド名
    #[serde(default)]
    pub active_backend: Option<String>,
    /// モデル表示名の手動設定（`model_id -> display_name`）
    #[serde(default)]
    pub manual_display_names: BTreeMap<String, String>,
    /// モデルごとの表示名モード（`model_id -> "auto" | "default" | "manual"`）
    #[serde(default)]
    pub display_name_modes: BTreeMap<String, String>,
    /// モデルごとの思考制御手動上書き（`model_id -> "none" | "bool" | "level"`）
    #[serde(default)]
    pub manual_think_modes: BTreeMap<String, String>,
    /// モデルごとの MoE アクティブパラメータ手動設定（`model_id -> "A3B"` 等）
    #[serde(default)]
    pub manual_active_params: BTreeMap<String, String>,
    /// トランスクリプト記録の有効/無効
    #[serde(default)]
    pub record_transcript: Option<bool>,
    /// 記録時プライバシーマスクの有効/無効
    #[serde(default)]
    pub privacy_mask_record: Option<bool>,
    /// 出力時プライバシーマスクの有効/無効
    #[serde(default)]
    pub privacy_mask_export: Option<bool>,
    /// ログファイル上限（MiB）
    #[serde(default)]
    pub max_log_file_mb: Option<u64>,
    /// UI 救済待ち時間（秒）
    #[serde(default)]
    pub rescue_wait_ui_secs: Option<u64>,
    /// エージェント救済待ち時間（秒）
    #[serde(default)]
    pub rescue_wait_agent_secs: Option<u64>,
    /// 救済開始までの最大件数
    #[serde(default)]
    pub rescue_max_deferrals: Option<usize>,
    /// 同点時の同一モデル連続上限
    #[serde(default)]
    pub max_same_model_streak: Option<usize>,
    /// ジョブ最大実行時間上限（秒）
    #[serde(default)]
    pub max_job_exec_secs: Option<u64>,
    /// ジョブ最大出力サイズ上限（KiB）
    #[serde(default)]
    pub max_job_output_kib: Option<usize>,
    /// 共有モデルディレクトリ（Ollama ハードリンク同期先）
    #[serde(default)]
    pub shared_models_dir: Option<String>,
    /// Ollama モデルルート上書き（未指定時は OLLAMA_MODELS → ~/.ollama/models）
    #[serde(default)]
    pub ollama_models_dir: Option<String>,
    /// `llama-server` 実行ファイルパス（自動起動用）
    #[serde(default)]
    pub llama_server_path: Option<String>,
    /// `llama-server` 追加 DLL フォルダ（別解凍 `cudart` 等）
    #[serde(default)]
    pub llama_cpp_dll_dir: Option<String>,
    /// `llama-server` 自動起動ポート
    #[serde(default)]
    pub llama_cpp_port: Option<u16>,
    /// `llama-server` 自動起動 GPU レイヤー数 (`-ngl`)
    #[serde(default)]
    pub llama_cpp_ngl: Option<u32>,
    /// VRAM 複数モデル同時ロード許可フラグ
    #[serde(default)]
    pub allow_multi_model_load: Option<bool>,
    /// 同時ロード上限モード（`"auto"` / `"fixed"`）
    #[serde(default)]
    pub max_loaded_models_mode: Option<String>,
    /// 同時ロード上限個数（`fixed` 時の `2..=8`）
    #[serde(default)]
    pub max_loaded_models: Option<usize>,
    /// VRAM / RAM ロード戦略（後方互換用: `"single"` / `"vram_multi"` / `"ram_swap"`）
    #[serde(default)]
    pub load_strategy: Option<String>,
    /// RAM スワップ高速切替の有効/無効（独立フラグ）
    #[serde(default)]
    pub enable_ram_swap: Option<bool>,
    /// RAM スワップ予算モード（`"auto"` / `"auto_offset"` / `"fixed"`）
    #[serde(default)]
    pub ram_swap_budget_mode: Option<String>,
    /// RAM スワップ予算オフセット（`auto_offset` 時の `-64..=64` GiB）
    #[serde(default)]
    pub ram_swap_budget_offset_gb: Option<i64>,
    /// RAM スワップ時のウォームキャッシュ予算（GiB、`fixed` 時のみ有効）
    #[serde(default)]
    pub ram_swap_budget_gb: Option<u64>,
    /// `ram_swap` 時に議会参加モデルを事前 RAM ウォームアップするか
    #[serde(default)]
    pub council_ram_warmup: Option<bool>,
    /// `llama.cpp` オフロードモード（`"auto"` / `"manual"`）
    #[serde(default)]
    pub llama_offload_mode: Option<String>,
    /// `llama.cpp` Flash Attention 有効化（既定 true）
    #[serde(default)]
    pub llama_flash_attn: Option<bool>,
    /// `llama.cpp` MoE エキスパート VRAM キャッシュ最適化モード（`"auto"` / `"manual"` / `"off"`）
    #[serde(default)]
    pub llama_moe_cache_mode: Option<String>,
    /// `llama.cpp` MoE VRAM キャッシュ手動指定容量（MiB、256..=65536）
    #[serde(default)]
    pub llama_moe_cache_mib: Option<u32>,
    /// 既定コンテキスト長（`default_num_ctx`、未設定時は 8192）
    #[serde(default)]
    pub default_num_ctx: Option<u64>,
    /// 入力トークン量に応じて段階バケットへ自動拡張するか（縮小再起動なし、既定 true）
    #[serde(default)]
    pub auto_ctx_expand: Option<bool>,
    /// `llama.cpp` CPU スレッド数（`-t`、None = 自動）
    #[serde(default)]
    pub llama_threads: Option<u32>,
    /// 共通 KV キャッシュ量子化設定（後方互換用: `"f16"` / `"q8_0"` / `"q4_0"`）
    #[serde(default)]
    pub kv_cache_type: Option<String>,
    /// モデルごとの対応 KV キャッシュ量子化上限（後方互換用）
    #[serde(default)]
    pub model_kv_cache_caps: BTreeMap<String, String>,
    /// バックエンド別・項目別の量子化設定（`backend -> item_key -> quant_value`）
    #[serde(default)]
    pub backend_quant_settings: BTreeMap<String, BTreeMap<String, String>>,
    /// バックエンド別・モデル別・項目別の対応量子化上限（`backend -> model_id -> item_key -> max_supported`）
    #[serde(default)]
    pub model_quant_caps: BTreeMap<String, BTreeMap<String, BTreeMap<String, String>>>,
    /// [実験的] 低エントロピー検知時に自動でリトライするか
    #[serde(default)]
    pub experimental_auto_retry_on_low_entropy: Option<bool>,
    /// [実験的] 低エントロピー自動リトライの最大回数（1..=3）
    #[serde(default)]
    pub experimental_auto_retry_max: Option<u32>,
}

fn default_version() -> u32 {
    1
}

/// ローカル JSON ファイルによる手動設定永続化ストア
pub struct UserSettingsStore {
    path: PathBuf,
    write_lock: Mutex<()>,
}

impl UserSettingsStore {
    /// 指定パスでストアを初期化する
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            write_lock: Mutex::new(()),
        }
    }

    /// 設定ファイルパスを返す
    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 保存済み設定を読み込む（ファイル未存在時は既定値を返す）
    pub fn load(&self) -> SupervisorResult<PersistedSettings> {
        if !self.path.exists() {
            return Ok(PersistedSettings {
                v: 1,
                ..PersistedSettings::default()
            });
        }
        let raw = fs::read_to_string(&self.path).map_err(|e| {
            SupervisorError::Storage(format!(
                "設定ファイル '{}' の読み込みに失敗しました: {e}",
                self.path.display()
            ))
        })?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(PersistedSettings {
                v: 1,
                ..PersistedSettings::default()
            });
        }
        let parsed: PersistedSettings = serde_json::from_str(trimmed).map_err(|e| {
            SupervisorError::Storage(format!(
                "設定ファイル '{}' の JSON 解析に失敗しました: {e}",
                self.path.display()
            ))
        })?;
        Ok(parsed)
    }

    /// 設定を所有者限定権限でアトミックに保存する
    pub fn save(&self, settings: &PersistedSettings) -> SupervisorResult<()> {
        let _guard = self.write_lock.lock().map_err(|_| {
            SupervisorError::Storage("設定ストアのロック取得に失敗しました".to_string())
        })?;
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    SupervisorError::Storage(format!("設定ディレクトリの作成に失敗しました: {e}"))
                })?;
            }
        }
        let mut to_save = settings.clone();
        to_save.v = 1;
        let json_text = serde_json::to_string_pretty(&to_save)?;

        let tmp_path = PathBuf::from(format!("{}.tmp", self.path.display()));
        fs::write(&tmp_path, json_text.as_bytes()).map_err(|e| {
            SupervisorError::Storage(format!("一時設定ファイルの書き込みに失敗しました: {e}"))
        })?;
        restrict_file_to_owner(&tmp_path);

        if fs::rename(&tmp_path, &self.path).is_err() {
            // Windows で既存ファイルへの上書き rename が拒否される場合のフォールバック
            if self.path.exists() {
                let _ = fs::remove_file(&self.path);
            }
            fs::rename(&tmp_path, &self.path).map_err(|e| {
                SupervisorError::Storage(format!("設定ファイルの置換に失敗しました: {e}"))
            })?;
        }
        restrict_file_to_owner(&self.path);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 手動設定のjson保存と再読込で全フィールドが復元されること() {
        let tmp = std::env::temp_dir().join(format!(
            "supervisor_settings_test_{}.json",
            uuid::Uuid::new_v4()
        ));
        let store = UserSettingsStore::new(tmp.clone());

        // 未存在時はデフォルト返却
        let empty = store.load().unwrap();
        assert_eq!(empty.v, 1);
        assert!(empty.active_backend.is_none());

        let mut cfg = PersistedSettings {
            v: 1,
            active_backend: Some("lm-studio".to_string()),
            record_transcript: Some(true),
            privacy_mask_record: Some(true),
            privacy_mask_export: Some(false),
            max_log_file_mb: Some(32),
            rescue_wait_ui_secs: Some(120),
            rescue_wait_agent_secs: Some(240),
            rescue_max_deferrals: Some(8),
            max_same_model_streak: Some(4),
            max_job_exec_secs: Some(450),
            max_job_output_kib: Some(1024),
            shared_models_dir: Some("D:\\llm-models".to_string()),
            ollama_models_dir: Some("D:\\ollama\\models".to_string()),
            ..PersistedSettings::default()
        };
        cfg.manual_display_names
            .insert("qwen3.5:4b".to_string(), "Qwen3.5 日本語".to_string());
        cfg.manual_think_modes
            .insert("qwen3.5:4b".to_string(), "bool".to_string());
        cfg.backend_quant_settings.insert(
            "llama-cpp".to_string(),
            BTreeMap::from([
                ("kv_cache_k".to_string(), "q8_0".to_string()),
                ("kv_cache_v".to_string(), "q4_0".to_string()),
            ]),
        );
        cfg.model_quant_caps.insert(
            "llama-cpp".to_string(),
            BTreeMap::from([(
                "Qwen3.5-4B-Q4_K_M".to_string(),
                BTreeMap::from([("kv_cache_v".to_string(), "f16".to_string())]),
            )]),
        );

        store.save(&cfg).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded, cfg);

        // 2 回目の上書き保存も安全に通ること
        cfg.active_backend = Some("llama-cpp".to_string());
        store.save(&cfg).unwrap();
        let loaded2 = store.load().unwrap();
        assert_eq!(loaded2.active_backend.as_deref(), Some("llama-cpp"));

        let _ = fs::remove_file(&tmp);
    }
}
