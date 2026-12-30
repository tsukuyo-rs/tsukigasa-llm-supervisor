//! イベント配信サービス（WebSocket Pub/Sub 用）

use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast;

use crate::service::job_manager::{JobStatus, TruncatedConfidence, TruncatedReason};

/// WebSocket 等へ配信する共通イベント（v: 1）
#[derive(Debug, Clone, Serialize)]
pub struct SupervisorEvent {
    /// プロトコルバージョン
    pub v: u8,
    /// イベント種別（queued / preparing / running / chunk / thinking / completed / truncated / cancel_requested / cancelled / failed / warning / queue_updated / resource_status / council 等）
    pub event_type: String,
    /// 対象ジョブの working_id（全体状態イベント時は空文字）
    pub working_id: String,
    /// 現在のジョブステータス
    pub status: JobStatus,
    /// 使用モデル名
    pub model: String,
    /// 思考深度（1〜7）
    pub depth: u8,
    /// 生成テキスト差分（chunk イベント時）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<String>,
    /// 思考過程テキスト差分（thinking イベント時・対応バックエンドのみ）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_delta: Option<String>,
    /// 初回トークンまでの待ち時間（ms）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    /// 生成速度（tokens/s）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_per_sec: Option<f64>,
    /// 累計出力トークン数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    /// 累計入力トークン数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// 経過時間（ms）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// truncated 原因
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated_reason: Option<TruncatedReason>,
    /// truncated 原因確度
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated_reason_confidence: Option<TruncatedConfidence>,
    /// 警告メッセージ
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// エラーメッセージ
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 構造化ペイロード（queue_updated / resource_status 等）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
}

impl SupervisorEvent {
    /// 基本情報のみ埋めたジョブイベントを生成する
    pub fn basic(
        event_type: impl Into<String>,
        working_id: impl Into<String>,
        status: JobStatus,
        model: impl Into<String>,
        depth: u8,
    ) -> Self {
        Self {
            v: 1,
            event_type: event_type.into(),
            working_id: working_id.into(),
            status,
            model: model.into(),
            depth,
            delta: None,
            thinking_delta: None,
            ttft_ms: None,
            tokens_per_sec: None,
            output_tokens: None,
            input_tokens: None,
            elapsed_ms: None,
            truncated_reason: None,
            truncated_reason_confidence: None,
            warning: None,
            error: None,
            payload: None,
        }
    }

    /// 調停キュー更新イベントを生成する
    pub fn queue_updated(payload: Value) -> Self {
        let mut ev = Self::basic("queue_updated", "", JobStatus::Queued, "", 0);
        ev.payload = Some(payload);
        ev
    }

    /// リソース状態更新イベントを生成する
    pub fn resource_status(payload: Value) -> Self {
        let mut ev = Self::basic("resource_status", "", JobStatus::Running, "", 0);
        ev.payload = Some(payload);
        ev
    }

    /// 議会（Council）進行イベントを生成する
    pub fn council(working_id: impl Into<String>, payload: Value) -> Self {
        let mut ev = Self::basic("council", working_id, JobStatus::Running, "council", 0);
        ev.payload = Some(payload);
        ev
    }
}

/// ブロードキャストチャネルをラップするイベント配信器
#[derive(Debug, Clone)]
pub struct EventPublisher {
    tx: broadcast::Sender<SupervisorEvent>,
}

impl EventPublisher {
    /// 指定されたバッファ容量で配信器を生成する
    pub fn new(capacity: usize) -> Self {
        let (tx, _rx) = broadcast::channel(capacity.max(16));
        Self { tx }
    }

    /// 新規購読者向け受信チャネルを取得する
    pub fn subscribe(&self) -> broadcast::Receiver<SupervisorEvent> {
        self.tx.subscribe()
    }

    /// イベントを全購読者へ配信する（購読者が 0 人でもエラーにしない）
    pub fn publish(&self, event: SupervisorEvent) {
        let _ = self.tx.send(event);
    }

    /// 現在の購読者数（接続中の `/ws` クライアント数等）を返す
    pub fn receiver_count(&self) -> usize {
        self.tx.receiver_count()
    }
}
