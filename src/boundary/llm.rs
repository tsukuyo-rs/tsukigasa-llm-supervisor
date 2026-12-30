//! LLMバックエンド境界トレイト定義（Tool Calling 対応）

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, watch};

use crate::error::SupervisorResult;

/// LLM に渡す会話メッセージ
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    /// ロール（"system" / "user" / "assistant" / "tool"）
    pub role: String,
    /// テキスト本文
    #[serde(default)]
    pub content: String,
    /// assistant が発行したツール呼び出し一覧
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCallRequest>>,
    /// tool ロール時の呼び出し元識別子
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// tool ロール時のツール名
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

/// LLM が要求したツール呼び出し
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRequest {
    /// 呼び出し識別子（バックエンド非返却時はスーパーバイザー側で採番）
    pub id: String,
    /// 公開ツール名（または内部ツール名）
    pub name: String,
    /// JSON 引数オブジェクト
    pub arguments: Value,
}

/// LLM へ渡すツール定義（OpenAI / Ollama 互換の function 形式）
#[derive(Debug, Clone, Serialize)]
pub struct LlmToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// バックエンドへ送信する `think` 制御パラメータ（対応モデルのみ付与）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThinkSetting {
    /// ブール制御（例: Ollama `think: true / false`）
    Bool(bool),
    /// 段階制御（例: `"low"` / `"medium"` / `"high"`）
    Level(String),
}

/// 推論リクエストパラメータ
#[derive(Debug, Clone)]
pub struct InferenceRequest {
    /// 使用するモデル名
    pub model: String,
    /// 会話履歴（system / user / assistant / tool）
    pub messages: Vec<ChatMessage>,
    /// 利用可能なツール定義一覧（空ならツールなし）
    pub tools: Vec<LlmToolSpec>,
    /// 最大出力トークン数（任意）
    pub max_tokens: Option<u32>,
    /// コンテキスト長指定（任意）
    pub num_ctx: Option<u64>,
    /// 対応モデル向けの `think` 制御値（非対応時は None）
    pub think_setting: Option<ThinkSetting>,
}

/// ストリーミング受信中のイベント
#[derive(Debug, Clone)]
pub enum StreamChunk {
    /// 生成テキストの差分チャンク
    TextDelta(String),
    /// 思考過程の差分チャンク（対応バックエンド・モデルのみ）
    ThinkingDelta(String),
    /// LLM が要求したツール呼び出し（アダプタ層のSSEパース互換用に保持）
    #[allow(dead_code)]
    ToolCalls(Vec<ToolCallRequest>),
    /// ストリーム完了時の最終メタ情報
    Done {
        /// バックエンドから取得できた場合の入力トークン数
        input_tokens: Option<u64>,
        /// バックエンドから取得できた場合の出力トークン数
        output_tokens: Option<u64>,
        /// 思考トークン数（取得可能時のみ）
        thinking_tokens: Option<u64>,
        /// 終了理由（例: "stop", "length", "tool_calls"）
        done_reason: Option<String>,
    },
}

/// chat_stream の終了結果（正常完了かキャンセル停止確認か）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamFinish {
    /// バックエンドから完了を受け取った
    Completed,
    /// キャンセル要求により推論ストリームを停止・クローズした
    Cancelled,
}

/// バックエンド上で現在ロードされているモデルの実測情報
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadedModelInfo {
    /// モデル識別子（例: "qwen2.5-coder:3b"）
    pub name: String,
    /// 総メモリ使用量（バイト）
    pub size_bytes: u64,
    /// VRAM 使用量（バイト）
    pub size_vram_bytes: u64,
    /// KV キャッシュ実測使用量（バイト、llama-server stderr 等から取得可能時）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_cache_bytes: Option<u64>,
    /// ロード時のコンテキスト長（取得可能時）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
}

/// バックエンドから実測検出したモデルのメタデータ（量子化・MoE・アクティブパラメータ・思考対応）
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DetectedModelMeta {
    /// 量子化形式（例: `"Q4_K_M"`, `"Q2_0"`）
    pub quantization_level: Option<String>,
    /// MoE（Mixture of Experts）モデルかどうか（`expert_count > 0` 等）
    pub is_moe: Option<bool>,
    /// アクティブパラメータ表記（例: `"A3B"`, `"A1B"`）
    pub active_params: Option<String>,
    /// 自動検出した思考対応モード（`"none"` / `"bool"` / `"level"`）
    pub detected_think_mode: Option<String>,
    /// 事前検出した非互換・対応外理由（例: GGUF メタデータ配列長不一致）
    pub incompatible_reason: Option<String>,
    /// モデルの学習時最大コンテキスト長（GGUF `*.context_length` 等から自動検出）
    pub max_context_length: Option<u64>,
}

/// LLMバックエンドの抽象境界トレイト
#[async_trait]
pub trait LlmBackend: Send + Sync {
    /// バックエンドが実行中推論のキャンセル（ストリーム中断等）に対応しているか
    fn supports_cancel(&self) -> bool;

    /// ストリーミング推論を実行し、受信チャンクをチャネルへ送信する
    async fn chat_stream(
        &self,
        request: InferenceRequest,
        tx: mpsc::Sender<StreamChunk>,
        cancel_rx: watch::Receiver<bool>,
    ) -> SupervisorResult<StreamFinish>;

    /// バックエンド上で現在ロード中のモデル一覧を取得する（非対応時は空配列）
    async fn list_loaded_models(&self) -> SupervisorResult<Vec<LoadedModelInfo>> {
        Ok(Vec::new())
    }

    /// バックエンドで利用可能なモデル一覧を取得する（非対応時は空配列）
    async fn list_available_models(&self) -> SupervisorResult<Vec<String>> {
        Ok(Vec::new())
    }

    /// 指定モデルの事前ロード（VRAM 読み込み）を要求する（非対応時は何もしない）
    async fn preload_model(&self, _model: &str) -> SupervisorResult<()> {
        Ok(())
    }

    /// 指定モデルの強制アンロードを要求する（非対応時は何もしない）
    async fn unload_model(&self, _model: &str) -> SupervisorResult<()> {
        Ok(())
    }

    /// 指定モデルの思考制御（`think`）対応可否をバックエンドへ照会する（非対応時は `None`）
    async fn detect_thinking_capability(&self, _model: &str) -> Option<bool> {
        None
    }

    /// 指定モデルの量子化形式・MoE・アクティブパラメータをバックエンドへ照会する（非対応時は既定値）
    async fn detect_model_metadata(&self, _model: &str) -> DetectedModelMeta {
        DetectedModelMeta::default()
    }
}
