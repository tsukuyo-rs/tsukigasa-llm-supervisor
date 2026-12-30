//! ジョブジャーナル（永続化境界）トレイト定義

use serde::{Deserialize, Serialize};

use crate::error::SupervisorResult;

/// ジャーナルに記録するイベント種別（プロンプト・結果本文・チャンクは記録しない）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalEventType {
    /// ジョブ受領（応答返却前に fsync）
    Submitted,
    /// 準備開始
    Preparing,
    /// 推論開始
    Started,
    /// 正常完了
    Completed,
    /// 上限到達による打ち切り
    Truncated,
    /// 失敗
    Failed,
    /// キャンセル要求受付
    CancelRequested,
    /// キャンセル停止確認完了
    Cancelled,
    /// 正常シャットダウン等による中断確定
    Interrupted,
    /// 異常終了後の復旧確定（unknown）
    RecoveredUnknown,
    /// スーパーバイザーの正常シャットダウン完了記録
    Shutdown,
}

/// 追記専用 JSONL ジャーナルの 1 行レコード
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalEvent {
    /// イベント発生時刻（UNIXエポック秒）
    pub timestamp_secs: u64,
    /// イベント種別
    pub event_type: JournalEventType,
    /// ジョブID（`shutdown` イベント時は None）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub working_id: Option<String>,
    /// 親ジョブID（議会ターン時等）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// 実行モード（"infer" / "council"）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// 接続経路（"ui" / "mcp"）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    /// モデル名
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 思考深度
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depth: Option<u8>,
    /// 状態文字列
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// 入力トークン数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// 出力トークン数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    /// エラーコードまたは簡易理由
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

/// ジョブジャーナルの境界トレイト
pub trait JobJournal: Send + Sync {
    /// イベントを追記し、`fsync`（`sync_all`）で永続化する
    fn append(&self, event: &JournalEvent) -> SupervisorResult<()>;

    /// 既存の全イベントを読み出す（存在しない場合は空ベクタ）
    fn load_all(&self) -> SupervisorResult<Vec<JournalEvent>>;

    /// ジャーナル内容を空に初期化する
    fn clear(&self) -> SupervisorResult<()>;
}
