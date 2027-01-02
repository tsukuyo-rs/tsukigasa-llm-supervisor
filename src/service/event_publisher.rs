//! イベント配信サービス（WebSocket Pub/Sub ＋ 有界アラート履歴バッファ）

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast;

use crate::service::job_manager::{JobStatus, TruncatedConfidence, TruncatedReason};

/// アラート履歴の最大保持件数（常駐メモリ有界化）
pub const MAX_ALERT_HISTORY: usize = 100;

/// アラートの重要度種別（UI トースト・Windows トレイ通知の出し分け用）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertLevel {
    /// 警告（Windows `NIIF_WARNING`）
    Warning,
    /// エラー（Windows `NIIF_ERROR`）
    Error,
}

impl AlertLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// 配信・履歴保持するアラートレコード（`GET /api/alerts` 返却用）
#[derive(Debug, Clone, Serialize)]
pub struct AlertRecord {
    /// 単調増加シーケンス番号（ポーリング差分取得用）
    pub seq: u64,
    /// 発生時刻（UNIX エポックミリ秒）
    pub timestamp_ms: u64,
    /// 重要度種別（`warning` / `error`）
    pub level: AlertLevel,
    /// 分類コード（例: `low_entropy_warning`, `stall_error_candidate`, `backend_unreachable`, `failed`）
    pub category: String,
    /// 対象ジョブ ID（バックエンド全体通知時は空文字）
    pub working_id: String,
    /// 対象モデル名またはバックエンド名
    pub model: String,
    /// 通知本文
    pub message: String,
    /// UI 上でリトライボタンをスタンバイ表示すべきか
    pub retryable: bool,
}

#[derive(Debug, Default)]
struct AlertBuffer {
    next_seq: u64,
    records: VecDeque<AlertRecord>,
}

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

/// 警告・エラーメッセージから `(level, category, retryable)` を判定する
fn classify_alert_from_event(ev: &SupervisorEvent) -> Option<(AlertLevel, String, String, bool)> {
    match ev.event_type.as_str() {
        "warning" => {
            let msg = ev.warning.clone()?;
            let category = msg
                .split(':')
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("warning")
                .to_string();
            let (level, retryable) = if category == "stall_error_candidate" {
                (AlertLevel::Error, true)
            } else if category == "low_entropy_warning" {
                (AlertLevel::Warning, true)
            } else {
                (AlertLevel::Warning, false)
            };
            Some((level, category, msg, retryable))
        }
        "failed" => {
            let msg = ev
                .error
                .clone()
                .unwrap_or_else(|| "ジョブが異常終了しました".to_string());
            let category = msg
                .split(':')
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("failed")
                .to_string();
            Some((AlertLevel::Error, category, msg, true))
        }
        _ => None,
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// ブロードキャストチャネル＋有界アラート履歴をラップするイベント配信器
#[derive(Debug, Clone)]
pub struct EventPublisher {
    tx: broadcast::Sender<SupervisorEvent>,
    alerts: Arc<Mutex<AlertBuffer>>,
}

impl EventPublisher {
    /// 指定されたバッファ容量で配信器を生成する
    pub fn new(capacity: usize) -> Self {
        let (tx, _rx) = broadcast::channel(capacity.max(16));
        Self {
            tx,
            alerts: Arc::new(Mutex::new(AlertBuffer::default())),
        }
    }

    /// 新規購読者向け受信チャネルを取得する
    pub fn subscribe(&self) -> broadcast::Receiver<SupervisorEvent> {
        self.tx.subscribe()
    }

    /// イベントを全購読者へ配信する（警告・エラーはアラート履歴へも自動記録）
    pub fn publish(&self, event: SupervisorEvent) {
        if let Some((level, category, message, retryable)) = classify_alert_from_event(&event) {
            self.record_alert(
                level,
                category,
                event.working_id.clone(),
                event.model.clone(),
                message,
                retryable,
            );
        }
        let _ = self.tx.send(event);
    }

    /// バックエンド全体向けのアラートを直接記録し、WebSocket 購読者へも配信する
    pub fn publish_system_alert(
        &self,
        level: AlertLevel,
        category: impl Into<String>,
        target: impl Into<String>,
        message: impl Into<String>,
    ) -> AlertRecord {
        let cat = category.into();
        let tgt = target.into();
        let msg = message.into();
        let rec = self.record_alert(level, cat.clone(), String::new(), tgt.clone(), msg.clone(), false);
        let mut ev = match level {
            AlertLevel::Warning => {
                let mut e = SupervisorEvent::basic("warning", "", JobStatus::Running, tgt, 0);
                e.warning = Some(msg);
                e
            }
            AlertLevel::Error => {
                let mut e = SupervisorEvent::basic("failed", "", JobStatus::Failed, tgt, 0);
                e.error = Some(msg);
                e
            }
        };
        ev.payload = Some(serde_json::json!({
            "alert_seq": rec.seq,
            "level": level.as_str(),
            "category": cat,
            "system_alert": true,
        }));
        let _ = self.tx.send(ev);
        rec
    }

    fn record_alert(
        &self,
        level: AlertLevel,
        category: String,
        working_id: String,
        model: String,
        message: String,
        retryable: bool,
    ) -> AlertRecord {
        let mut guard = match self.alerts.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.next_seq = guard.next_seq.saturating_add(1);
        let rec = AlertRecord {
            seq: guard.next_seq,
            timestamp_ms: now_epoch_ms(),
            level,
            category,
            working_id,
            model,
            message,
            retryable,
        };
        if guard.records.len() >= MAX_ALERT_HISTORY {
            guard.records.pop_front();
        }
        guard.records.push_back(rec.clone());
        rec
    }

    /// `since_seq` より新しいアラート一覧と最新シーケンス番号を返す
    pub fn alerts_since(&self, since_seq: u64) -> (u64, Vec<AlertRecord>) {
        let guard = match self.alerts.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let list = guard
            .records
            .iter()
            .filter(|r| r.seq > since_seq)
            .cloned()
            .collect();
        (guard.next_seq, list)
    }

    /// 現在の購読者数（接続中の `/ws` クライアント数等）を返す
    pub fn receiver_count(&self) -> usize {
        self.tx.receiver_count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn アラートバッファが有界で種別とリトライ可否が正しく判定されること() {
        let pub_ = EventPublisher::new(16);

        let mut w_low = SupervisorEvent::basic("warning", "job-1", JobStatus::Running, "m1", 3);
        w_low.warning = Some("low_entropy_warning: 出力の反復を検知しました".to_string());
        pub_.publish(w_low);

        let mut w_stall_err =
            SupervisorEvent::basic("warning", "job-2", JobStatus::Running, "m1", 3);
        w_stall_err.warning = Some("stall_error_candidate: 無通信が90秒に達しました".to_string());
        pub_.publish(w_stall_err);

        let mut fail_ev = SupervisorEvent::basic("failed", "job-3", JobStatus::Failed, "m1", 3);
        fail_ev.error = Some("backend_error: 接続失敗".to_string());
        pub_.publish(fail_ev);

        let (latest, list) = pub_.alerts_since(0);
        assert_eq!(latest, 3);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].level, AlertLevel::Warning);
        assert!(list[0].retryable);
        assert_eq!(list[1].level, AlertLevel::Error);
        assert!(list[1].retryable);
        assert_eq!(list[2].level, AlertLevel::Error);
        assert!(list[2].retryable);

        // since_seq 差分フィルタ
        let (_, diff) = pub_.alerts_since(2);
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].working_id, "job-3");

        // 上限超過時の古い順破棄
        for i in 0..(MAX_ALERT_HISTORY + 10) {
            pub_.publish_system_alert(
                AlertLevel::Warning,
                "test_warn",
                "sys",
                format!("msg-{i}"),
            );
        }
        let (latest2, all) = pub_.alerts_since(0);
        assert_eq!(all.len(), MAX_ALERT_HISTORY);
        assert_eq!(all.last().unwrap().seq, latest2);
    }
}
