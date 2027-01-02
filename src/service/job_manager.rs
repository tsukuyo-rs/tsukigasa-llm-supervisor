//! Phase 1 正式ジョブ管理・状態遷移・TTL/墓標・ジャーナル復旧・continue_from

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::sync::{watch, RwLock};
use uuid::Uuid;

use crate::boundary::storage::{JobJournal, JournalEvent, JournalEventType};
use crate::error::{SupervisorError, SupervisorResult};

/// 呼び出し元の接続経路（優先度・権限の一次判定）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionRoute {
    /// UI・監視向け窓口経由
    Ui,
    /// 仮想MCP窓口経由
    #[default]
    Mcp,
}

impl ConnectionRoute {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ui => "ui",
            Self::Mcp => "mcp",
        }
    }
}

/// ジョブの論理ステータス（Phase 1 全状態）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    /// キュー待機中
    Queued,
    /// 実行準備中
    Preparing,
    /// 推論実行中
    Running,
    /// キャンセル要求受理（停止確認待ち）
    CancelRequested,
    /// 正常完了
    Completed,
    /// 上限到達による途中終了
    Truncated,
    /// 異常終了
    Failed,
    /// 停止確認済みのキャンセル完了
    Cancelled,
    /// 正常シャットダウンまたは未実行確定による中断
    Interrupted,
    /// 異常終了後に実終了状況を確認できない状態（追跡終了）
    Unknown,
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Preparing => "preparing",
            Self::Running => "running",
            Self::CancelRequested => "cancel_requested",
            Self::Completed => "completed",
            Self::Truncated => "truncated",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
            Self::Unknown => "unknown",
        }
    }

    /// 実行中・待機中のアクティブ状態かどうか
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Preparing | Self::Running | Self::CancelRequested
        )
    }
}

/// 結果本文の保持状態
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultState {
    /// 結果本文を保持中（または実行中）
    Available,
    /// TTL または保持件数・サイズ上限により本文を破棄済み（墓標のみ）
    Expired,
    /// 再起動によりインメモリ結果本文が失われた
    LostOnRestart,
    /// 1件あたりのサイズ上限超過により切り詰められた
    Clipped,
}

/// `truncated` になった原因
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TruncatedReason {
    Context,
    MaxTokens,
    ThinkingOnly,
    Unknown,
}

/// `truncated_reason` の確度
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TruncatedConfidence {
    Confirmed,
    Estimated,
    Unknown,
}

/// `unknown` ジョブに対するバックエンド停止試行結果
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum BackendStopState {
    NotAttempted,
    Requested,
    Confirmed,
    Unverified,
}

/// `cancel_job` の実行結果
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelOutcome {
    /// `queued` 等の実行前だったため即時 `cancelled` になった
    ImmediateCancelled,
    /// `preparing` / `running` 中のため `cancel_requested` となり停止確認待ち
    CancelRequested,
    /// `unknown` 状態のまま停止試行のみ記録した
    UnknownStopAttempted,
}

/// `continue_from` で引き継ぐ継続コンテキスト
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ContinueSeed {
    pub model: String,
    pub depth: u8,
    pub combined_prompt: String,
    pub next_continue_count: u32,
    pub continued_from_id: String,
    pub reason_warning: Option<String>,
}

/// UI 手動リトライ（`POST /api/jobs/:working_id/retry`）で引き継ぐ元ジョブ情報
#[derive(Debug, Clone)]
pub struct RetrySeed {
    pub model: String,
    pub depth: u8,
    pub prompt: String,
    pub caller: String,
    pub session_id: String,
}

/// 外部へ返却するジョブ状態ビュー（内部プロンプト等は露出しない）
#[derive(Debug, Clone, Serialize)]
pub struct JobRecord {
    pub working_id: String,
    pub caller: String,
    pub route: ConnectionRoute,
    pub model: String,
    pub depth: u8,
    pub status: JobStatus,
    pub result: Option<String>,
    /// 思考ブロックの全文（インメモリ保持、空または破棄後は None）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    pub result_state: ResultState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated_reason: Option<TruncatedReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated_reason_confidence: Option<TruncatedConfidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend_stop: Option<BackendStopState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continued_from: Option<String>,
    pub continue_count: u32,
    pub ttft_ms: Option<u64>,
    pub tokens_per_sec: Option<f64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub error: Option<String>,
}

/// 内部管理用のジョブエントリ
#[derive(Debug, Clone)]
struct InternalJob {
    record: JobRecord,
    session_id: String,
    original_prompt: Option<String>,
    created_at_secs: u64,
    finished_at_secs: Option<u64>,
    seq: u64,
    tombstone_only: bool,
}

/// 結果保持ポリシー設定
#[derive(Debug, Clone)]
pub struct RetentionPolicy {
    pub result_ttl_secs: u64,
    pub max_stored_results: usize,
    pub max_result_bytes_per_job: usize,
    pub max_total_result_bytes: usize,
    pub tombstone_ttl_secs: u64,
    pub max_continue_count: u32,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            result_ttl_secs: 3600,
            max_stored_results: 100,
            max_result_bytes_per_job: 16 * 1024 * 1024,
            max_total_result_bytes: 256 * 1024 * 1024,
            tombstone_ttl_secs: 86400,
            max_continue_count: 5,
        }
    }
}

/// オプション画面で切り替えるログ記録・プライバシー保護・サイズ上限設定
#[derive(Debug, Clone, Serialize)]
pub struct LogOptions {
    pub record_transcript: bool,
    pub privacy_mask_record: bool,
    pub privacy_mask_export: bool,
    pub max_log_file_mb: u64,
}

/// 詳細トランスクリプト（`transcript.jsonl`）の 1 行レコード
#[derive(Debug, Clone, Serialize)]
pub struct TranscriptEntry {
    pub timestamp_secs: u64,
    pub working_id: String,
    pub route: ConnectionRoute,
    pub caller: String,
    pub model: String,
    pub depth: u8,
    pub status: JobStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated_reason: Option<TruncatedReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated_reason_confidence: Option<TruncatedConfidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_per_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
}

/// 正式ジョブマネージャ（状態遷移・TTL/墓標・ジャーナル・冪等キー統合）
#[derive(Clone)]
pub struct JobManager {
    jobs: Arc<RwLock<HashMap<String, InternalJob>>>,
    cancel_senders: Arc<RwLock<HashMap<String, watch::Sender<bool>>>>,
    journal: Arc<dyn JobJournal>,
    journal_max_bytes: Arc<AtomicU64>,
    policy: RetentionPolicy,
    next_seq: Arc<AtomicU64>,
    record_transcript: Arc<AtomicBool>,
    privacy_mask_record: Arc<AtomicBool>,
    privacy_mask_export: Arc<AtomicBool>,
    transcript_path: Arc<RwLock<PathBuf>>,
    transcript_lock: Arc<std::sync::Mutex<()>>,
    /// 冪等キーキャッシュ（(経路, キー) -> (working_id, 登録時刻秒)）
    idempotency_cache: Arc<RwLock<HashMap<(ConnectionRoute, String), (String, u64)>>>,
    /// 墓標 TTL 超過で本体から完全削除された期限切れ ID（not_found と区別するため有界保持）
    purged_expired_ids: Arc<RwLock<HashMap<String, u64>>>,
}

impl JobManager {
    /// 指定されたジャーナルと保持ポリシーでマネージャを生成する
    pub fn new(journal: Arc<dyn JobJournal>, policy: RetentionPolicy) -> Self {
        Self {
            jobs: Arc::new(RwLock::new(HashMap::new())),
            cancel_senders: Arc::new(RwLock::new(HashMap::new())),
            journal,
            journal_max_bytes: Arc::new(AtomicU64::new(16 * 1024 * 1024)),
            policy,
            next_seq: Arc::new(AtomicU64::new(1)),
            record_transcript: Arc::new(AtomicBool::new(false)),
            privacy_mask_record: Arc::new(AtomicBool::new(true)),
            privacy_mask_export: Arc::new(AtomicBool::new(true)),
            transcript_path: Arc::new(RwLock::new(PathBuf::from("data/jobs/transcript.jsonl"))),
            transcript_lock: Arc::new(std::sync::Mutex::new(())),
            idempotency_cache: Arc::new(RwLock::new(HashMap::new())),
            purged_expired_ids: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// ジャーナルと共有するログサイズ上限ハンドルを差し込む
    pub fn with_log_max_bytes(mut self, handle: Arc<AtomicU64>) -> Self {
        self.journal_max_bytes = handle;
        self
    }

    /// 詳細トランスクリプト（`transcript.jsonl`）のパスと初期プライバシー設定を反映する
    pub async fn configure_transcript(
        &self,
        path: PathBuf,
        record_transcript: bool,
        privacy_mask_record: bool,
        privacy_mask_export: bool,
    ) {
        *self.transcript_path.write().await = path;
        self.record_transcript
            .store(record_transcript, Ordering::Relaxed);
        self.privacy_mask_record
            .store(privacy_mask_record, Ordering::Relaxed);
        self.privacy_mask_export
            .store(privacy_mask_export, Ordering::Relaxed);
    }

    /// 現在のログ記録・プライバシー保護・サイズ上限オプションを返す
    pub fn get_log_options(&self) -> LogOptions {
        let bytes = self.journal_max_bytes.load(Ordering::Relaxed);
        LogOptions {
            record_transcript: self.record_transcript.load(Ordering::Relaxed),
            privacy_mask_record: self.privacy_mask_record.load(Ordering::Relaxed),
            privacy_mask_export: self.privacy_mask_export.load(Ordering::Relaxed),
            max_log_file_mb: (bytes / (1024 * 1024)).max(1),
        }
    }

    /// ログサイズ上限（MiB、1..=512）を検証して更新する
    pub fn set_max_log_file_mb(&self, max_mb: u64) -> SupervisorResult<u64> {
        if !(1..=512).contains(&max_mb) {
            return Err(SupervisorError::Validation(
                "max_log_file_mb は 1〜512 MiB の範囲で指定してください".to_string(),
            ));
        }
        self.journal_max_bytes
            .store(max_mb.saturating_mul(1024 * 1024), Ordering::Relaxed);
        Ok(max_mb)
    }

    /// 冪等キーを照会し、TTL（600 秒）内の既存 `working_id` があれば返す
    pub async fn lookup_idempotency_key(
        &self,
        route: ConnectionRoute,
        key: &str,
    ) -> Option<String> {
        let k = key.trim();
        if k.is_empty() {
            return None;
        }
        let now = now_secs();
        let mut guard = self.idempotency_cache.write().await;
        guard.retain(|_, (_, ts)| now.saturating_sub(*ts) < 600);
        guard.get(&(route, k.to_string())).map(|(wid, _)| wid.clone())
    }

    /// 冪等キーと発行済み `working_id` をキャッシュへ記録する（最大 1024 件）
    pub async fn record_idempotency_key(
        &self,
        route: ConnectionRoute,
        key: &str,
        working_id: &str,
    ) {
        let k = key.trim();
        if k.is_empty() {
            return;
        }
        let now = now_secs();
        let mut guard = self.idempotency_cache.write().await;
        guard.retain(|_, (_, ts)| now.saturating_sub(*ts) < 600);
        if guard.len() >= 1024 {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, (_, ts))| *ts)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            }
        }
        guard.insert((route, k.to_string()), (working_id.to_string(), now));
    }

    /// 指定 ID が墓標 TTL 超過により期限切れ削除された ID かどうかを返す（`not_found` との区別用）
    pub async fn is_purged_expired(&self, working_id: &str) -> bool {
        self.evict_expired().await;
        self.purged_expired_ids.read().await.contains_key(working_id)
    }

    /// テスト用：指定 ID を期限切れ削除済みとして記録する
    #[cfg(test)]
    pub async fn mark_purged_expired_for_test(&self, working_id: &str) {
        self.purged_expired_ids
            .write()
            .await
            .insert(working_id.to_string(), now_secs());
    }

    /// ログ記録・プライバシー保護オプションを実行時に更新する
    pub fn set_log_options(
        &self,
        record_transcript: Option<bool>,
        privacy_mask_record: Option<bool>,
        privacy_mask_export: Option<bool>,
    ) -> LogOptions {
        if let Some(v) = record_transcript {
            self.record_transcript.store(v, Ordering::Relaxed);
        }
        if let Some(v) = privacy_mask_record {
            self.privacy_mask_record.store(v, Ordering::Relaxed);
        }
        if let Some(v) = privacy_mask_export {
            self.privacy_mask_export.store(v, Ordering::Relaxed);
        }
        self.get_log_options()
    }

    /// `record_transcript` が有効な場合のみ、診断メタデータと本文を `transcript.jsonl` へ追記する
    pub async fn append_transcript_if_enabled(&self, working_id: &str) {
        if !self.record_transcript.load(Ordering::Relaxed) {
            return;
        }
        let mask = self.privacy_mask_record.load(Ordering::Relaxed);
        let max_bytes = self.policy.max_result_bytes_per_job;

        let entry_opt = {
            let guard = self.jobs.read().await;
            guard.get(working_id).map(|j| {
                let sanitize = |s: &str| {
                    let clipped = clip_utf8_bytes(s, max_bytes);
                    if mask {
                        redact_sensitive_text(clipped)
                    } else {
                        clipped.to_string()
                    }
                };
                TranscriptEntry {
                    timestamp_secs: now_secs(),
                    working_id: j.record.working_id.clone(),
                    route: j.record.route,
                    caller: j.record.caller.clone(),
                    model: j.record.model.clone(),
                    depth: j.record.depth,
                    status: j.record.status,
                    truncated_reason: j.record.truncated_reason,
                    truncated_reason_confidence: j.record.truncated_reason_confidence,
                    ttft_ms: j.record.ttft_ms,
                    tokens_per_sec: j.record.tokens_per_sec,
                    input_tokens: j.record.input_tokens,
                    output_tokens: j.record.output_tokens,
                    error: j.record.error.as_deref().map(sanitize),
                    prompt: j.original_prompt.as_deref().map(sanitize),
                    thinking: j.record.thinking.as_deref().map(sanitize),
                    result: j.record.result.as_deref().map(sanitize),
                }
            })
        };

        let Some(entry) = entry_opt else {
            return;
        };
        let path = self.transcript_path.read().await.clone();
        let line = match serde_json::to_string(&entry) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("[ERROR] transcript JSON 化失敗 working_id={working_id} error={e}");
                return;
            }
        };

        let _lock = match self.transcript_lock.lock() {
            Ok(g) => g,
            Err(e) => {
                eprintln!("[ERROR] transcript ロック取得失敗 error={e}");
                return;
            }
        };
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(e) = fs::create_dir_all(parent) {
                    eprintln!("[ERROR] transcript ディレクトリ作成失敗 error={e}");
                    return;
                }
            }
        }
        let limit = self.journal_max_bytes.load(Ordering::Relaxed);
        if let Err(e) = crate::adapter::storage::journal::rotate_file_if_needed(&path, limit) {
            eprintln!("[ERROR] transcript ローテーション失敗 error={e}");
        }
        let existed = path.exists();
        match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(mut file) => {
                if !existed {
                    crate::adapter::storage::journal::restrict_file_to_owner(&path);
                }
                if let Err(e) = writeln!(file, "{line}") {
                    eprintln!("[ERROR] transcript 書き込み失敗 error={e}");
                    return;
                }
                if let Err(e) = file.sync_all() {
                    eprintln!("[ERROR] transcript fsync 失敗 error={e}");
                }
            }
            Err(e) => {
                eprintln!("[ERROR] transcript オープン失敗 error={e}");
            }
        }
    }

    /// 詳細トランスクリプトファイル（`transcript.jsonl`）のみを空に初期化する
    pub async fn clear_transcript(&self) -> SupervisorResult<()> {
        let path = self.transcript_path.read().await.clone();
        let _lock = self.transcript_lock.lock().map_err(|e| {
            SupervisorError::Storage(format!("トランスクリプトロック取得失敗: {e}"))
        })?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    SupervisorError::Storage(format!("トランスクリプトディレクトリ作成失敗: {e}"))
                })?;
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .map_err(|e| {
                SupervisorError::Storage(format!("トランスクリプト初期化失敗: {e}"))
            })?;
        file.sync_all().map_err(|e| {
            SupervisorError::Storage(format!("トランスクリプト初期化 fsync 失敗: {e}"))
        })?;
        Ok(())
    }

    /// 指定ログ（`journal` / `transcript`）を JSONL 文字列としてエクスポートする
    pub async fn export_log_jsonl(
        &self,
        scope: &str,
        privacy_mask: bool,
    ) -> SupervisorResult<String> {
        match scope {
            "journal" => {
                let events = self.journal.load_all()?;
                let mut out = String::new();
                for ev in events {
                    let line = serde_json::to_string(&ev)?;
                    let line = if privacy_mask {
                        redact_sensitive_text(&line)
                    } else {
                        line
                    };
                    out.push_str(&line);
                    out.push('\n');
                }
                Ok(out)
            }
            "transcript" => {
                let path = self.transcript_path.read().await.clone();
                let raw = if path.exists() {
                    fs::read_to_string(&path).map_err(|e| {
                        SupervisorError::Storage(format!("トランスクリプト読込失敗: {e}"))
                    })?
                } else {
                    String::new()
                };
                if !privacy_mask {
                    return Ok(raw);
                }
                let mut out = String::new();
                for line in raw.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(mut val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                        if let Some(obj) = val.as_object_mut() {
                            for key in ["prompt", "thinking", "result"] {
                                if obj.contains_key(key) {
                                    obj.insert(
                                        key.to_string(),
                                        serde_json::Value::String("[REDACTED: privacy]".to_string()),
                                    );
                                }
                            }
                            if let Some(err_val) = obj.get_mut("error") {
                                if let Some(s) = err_val.as_str() {
                                    *err_val = serde_json::Value::String(redact_sensitive_text(s));
                                }
                            }
                        }
                        out.push_str(&serde_json::to_string(&val)?);
                    } else {
                        out.push_str(&redact_sensitive_text(trimmed));
                    }
                    out.push('\n');
                }
                Ok(out)
            }
            _ => Err(SupervisorError::Validation(
                "scope は 'journal' または 'transcript' を指定してください".to_string(),
            )),
        }
    }

    /// 起動時にジャーナルを読み込み、未完了ジョブを `interrupted` / `unknown` へ復旧する（自動再実行しない）
    pub async fn recover_from_journal(&self) -> SupervisorResult<usize> {
        let events = self.journal.load_all()?;
        if events.is_empty() {
            return Ok(0);
        }

        let has_shutdown = events
            .iter()
            .any(|e| e.event_type == JournalEventType::Shutdown);
        // 最後の Shutdown より後に発生したイベントがあるかを見るため、イベント単位で追跡する
        #[derive(Default)]
        struct Reconstructed {
            model: String,
            depth: u8,
            route: ConnectionRoute,
            last_status: Option<JobStatus>,
            has_started: bool,
            has_interrupted_before_shutdown: bool,
            created_at: u64,
            finished_at: Option<u64>,
            input_tokens: Option<u64>,
            output_tokens: Option<u64>,
            error: Option<String>,
        }

        let mut map: HashMap<String, Reconstructed> = HashMap::new();
        let mut seen_shutdown_after_last_event: HashMap<String, bool> = HashMap::new();

        for ev in &events {
            if ev.event_type == JournalEventType::Shutdown {
                for flag in seen_shutdown_after_last_event.values_mut() {
                    *flag = true;
                }
                continue;
            }
            let Some(ref wid) = ev.working_id else {
                continue;
            };
            let entry = map.entry(wid.clone()).or_insert_with(|| Reconstructed {
                created_at: ev.timestamp_secs,
                ..Default::default()
            });
            seen_shutdown_after_last_event.insert(wid.clone(), false);

            if let Some(ref m) = ev.model {
                entry.model = m.clone();
            }
            if let Some(d) = ev.depth {
                entry.depth = d;
            }
            if let Some(ref r) = ev.route {
                entry.route = if r == "ui" {
                    ConnectionRoute::Ui
                } else {
                    ConnectionRoute::Mcp
                };
            }
            if let Some(it) = ev.input_tokens {
                entry.input_tokens = Some(it);
            }
            if let Some(ot) = ev.output_tokens {
                entry.output_tokens = Some(ot);
            }
            if let Some(ref err) = ev.error_code {
                entry.error = Some(err.clone());
            }

            match ev.event_type {
                JournalEventType::Submitted => entry.last_status = Some(JobStatus::Queued),
                JournalEventType::Preparing => entry.last_status = Some(JobStatus::Preparing),
                JournalEventType::Started => {
                    entry.has_started = true;
                    entry.last_status = Some(JobStatus::Running);
                }
                JournalEventType::Completed => {
                    entry.last_status = Some(JobStatus::Completed);
                    entry.finished_at = Some(ev.timestamp_secs);
                }
                JournalEventType::Truncated => {
                    entry.last_status = Some(JobStatus::Truncated);
                    entry.finished_at = Some(ev.timestamp_secs);
                }
                JournalEventType::Failed => {
                    entry.last_status = Some(JobStatus::Failed);
                    entry.finished_at = Some(ev.timestamp_secs);
                }
                JournalEventType::CancelRequested => {
                    entry.last_status = Some(JobStatus::CancelRequested);
                }
                JournalEventType::Cancelled => {
                    entry.last_status = Some(JobStatus::Cancelled);
                    entry.finished_at = Some(ev.timestamp_secs);
                }
                JournalEventType::Interrupted => {
                    entry.has_interrupted_before_shutdown = true;
                    entry.last_status = Some(JobStatus::Interrupted);
                    entry.finished_at = Some(ev.timestamp_secs);
                }
                JournalEventType::RecoveredUnknown => {
                    entry.last_status = Some(JobStatus::Unknown);
                    entry.finished_at = Some(ev.timestamp_secs);
                }
                JournalEventType::Shutdown => {}
            }
        }

        let now = now_secs();
        let mut recovered_count = 0usize;
        let mut jobs_guard = self.jobs.write().await;

        for (wid, rec) in map {
            let Some(status) = rec.last_status else {
                continue;
            };
            let clean_shutdown = has_shutdown
                && seen_shutdown_after_last_event
                    .get(&wid)
                    .copied()
                    .unwrap_or(false);

            let (final_status, need_record_unknown) = match status {
                JobStatus::Queued if !rec.has_started => (JobStatus::Interrupted, false),
                JobStatus::Preparing | JobStatus::Running | JobStatus::CancelRequested => {
                    if clean_shutdown && rec.has_interrupted_before_shutdown {
                        (JobStatus::Interrupted, false)
                    } else {
                        (JobStatus::Unknown, true)
                    }
                }
                other => (other, false),
            };

            if need_record_unknown {
                self.journal.append(&JournalEvent {
                    timestamp_secs: now,
                    event_type: JournalEventType::RecoveredUnknown,
                    working_id: Some(wid.clone()),
                    parent_id: None,
                    mode: None,
                    route: Some(rec.route.as_str().to_string()),
                    model: Some(rec.model.clone()),
                    depth: Some(rec.depth),
                    status: Some(JobStatus::Unknown.as_str().to_string()),
                    input_tokens: rec.input_tokens,
                    output_tokens: rec.output_tokens,
                    error_code: Some("abnormal_shutdown".to_string()),
                })?;
            }

            let backend_stop = if final_status == JobStatus::Unknown {
                Some(BackendStopState::NotAttempted)
            } else {
                None
            };

            jobs_guard.insert(
                wid.clone(),
                InternalJob {
                    record: JobRecord {
                        working_id: wid,
                        caller: "recovered".to_string(),
                        route: rec.route,
                        model: rec.model,
                        depth: rec.depth,
                        status: final_status,
                        result: None,
                        thinking: None,
                        result_state: ResultState::LostOnRestart,
                        truncated_reason: None,
                        truncated_reason_confidence: None,
                        backend_stop,
                        continued_from: None,
                        continue_count: 0,
                        ttft_ms: None,
                        tokens_per_sec: None,
                        input_tokens: rec.input_tokens,
                        output_tokens: rec.output_tokens,
                        error: rec.error,
                    },
                    session_id: String::new(),
                    original_prompt: None,
                    created_at_secs: rec.created_at,
                    finished_at_secs: rec.finished_at.or(Some(now)),
                    seq: self.next_seq.fetch_add(1, Ordering::Relaxed),
                    tombstone_only: true,
                },
            );
            recovered_count += 1;
        }

        Ok(recovered_count)
    }

    /// 新規ジョブを登録し、応答返却前に `submitted` をジャーナルへ fsync する
    #[allow(clippy::too_many_arguments)]
    pub async fn create_job(
        &self,
        caller: String,
        route: ConnectionRoute,
        session_id: String,
        model: String,
        depth: u8,
        original_prompt: String,
        continued_from: Option<String>,
        continue_count: u32,
    ) -> SupervisorResult<(String, watch::Receiver<bool>)> {
        self.create_job_with_mode(
            caller,
            route,
            session_id,
            model,
            depth,
            original_prompt,
            continued_from,
            continue_count,
            "infer",
            None,
        )
        .await
    }

    /// モード（`"infer"` / `"council"`）および任意 `parent_id` を指定して新規ジョブを登録する
    #[allow(clippy::too_many_arguments)]
    pub async fn create_job_with_mode(
        &self,
        caller: String,
        route: ConnectionRoute,
        session_id: String,
        model: String,
        depth: u8,
        original_prompt: String,
        continued_from: Option<String>,
        continue_count: u32,
        mode: &str,
        parent_id: Option<String>,
    ) -> SupervisorResult<(String, watch::Receiver<bool>)> {
        let working_id = Uuid::new_v4().to_string();
        let now = now_secs();

        // 受領応答（working_id 返却）より前にジャーナルへ記録・fsync する
        self.journal.append(&JournalEvent {
            timestamp_secs: now,
            event_type: JournalEventType::Submitted,
            working_id: Some(working_id.clone()),
            parent_id,
            mode: Some(mode.to_string()),
            route: Some(route.as_str().to_string()),
            model: Some(model.clone()),
            depth: Some(depth),
            status: Some(JobStatus::Queued.as_str().to_string()),
            input_tokens: None,
            output_tokens: None,
            error_code: None,
        })?;

        let (cancel_tx, cancel_rx) = watch::channel(false);

        let internal = InternalJob {
            record: JobRecord {
                working_id: working_id.clone(),
                caller,
                route,
                model,
                depth,
                status: JobStatus::Queued,
                result: None,
                thinking: None,
                result_state: ResultState::Available,
                truncated_reason: None,
                truncated_reason_confidence: None,
                backend_stop: None,
                continued_from,
                continue_count,
                ttft_ms: None,
                tokens_per_sec: None,
                input_tokens: None,
                output_tokens: None,
                error: None,
            },
            session_id,
            original_prompt: Some(original_prompt),
            created_at_secs: now,
            finished_at_secs: None,
            seq: self.next_seq.fetch_add(1, Ordering::Relaxed),
            tombstone_only: false,
        };

        {
            let mut guard = self.jobs.write().await;
            guard.insert(working_id.clone(), internal);
        }
        {
            let mut cancel_guard = self.cancel_senders.write().await;
            cancel_guard.insert(working_id.clone(), cancel_tx);
        }

        Ok((working_id, cancel_rx))
    }

    /// 手動リトライ用に元ジョブのモデル・深度・プロンプトを取得する
    pub async fn prepare_retry_seed(&self, source_id: &str) -> SupervisorResult<RetrySeed> {
        self.evict_expired().await;
        let guard = self.jobs.read().await;
        let src = guard
            .get(source_id)
            .ok_or_else(|| SupervisorError::JobNotFound(source_id.to_string()))?;
        if src.tombstone_only || src.record.result_state == ResultState::LostOnRestart {
            return Err(SupervisorError::InvalidState(
                "再起動前のジョブまたは保持期限切れのジョブはリトライできません".to_string(),
            ));
        }
        let prompt = src.original_prompt.clone().ok_or_else(|| {
            SupervisorError::InvalidState(
                "元ジョブのプロンプトが保持されていないためリトライできません".to_string(),
            )
        })?;
        Ok(RetrySeed {
            model: src.record.model.clone(),
            depth: src.record.depth,
            prompt,
            caller: src.record.caller.clone(),
            session_id: src.session_id.clone(),
        })
    }

    /// `continue_from` 元ジョブを検証し、継続用シードを構築する
    pub async fn prepare_continue_seed(
        &self,
        source_id: &str,
        route: ConnectionRoute,
        session_id: &str,
        caller: &str,
        additional_prompt: &str,
    ) -> SupervisorResult<ContinueSeed> {
        self.evict_expired().await;

        let guard = self.jobs.read().await;
        let src = guard
            .get(source_id)
            .ok_or_else(|| SupervisorError::JobNotFound(source_id.to_string()))?;

        // 所有判定
        check_ownership(src, route, session_id, caller)?;

        if src.record.status != JobStatus::Truncated {
            return Err(SupervisorError::InvalidState(format!(
                "継続できるのは truncated 状態のジョブのみです（現在: {}）",
                src.record.status.as_str()
            )));
        }

        if src.tombstone_only || src.record.result_state == ResultState::LostOnRestart {
            return Err(SupervisorError::InvalidState(
                "再起動前のジョブまたは結果保持期限切れのジョブは継続できません".to_string(),
            ));
        }

        if src.record.continue_count >= self.policy.max_continue_count {
            return Err(SupervisorError::InvalidState(format!(
                "最大継続回数（{}回）に達しています",
                self.policy.max_continue_count
            )));
        }

        let mut reason_warning = None;
        match src.record.truncated_reason {
            Some(TruncatedReason::ThinkingOnly) => {
                return Err(SupervisorError::InvalidState(
                    "思考のみで上限に到達したジョブは継続できません。max_tokens を引き上げて再投入してください".to_string(),
                ));
            }
            Some(TruncatedReason::Context) => {
                return Err(SupervisorError::InvalidState(
                    "context_exhausted: コンテキスト長上限に到達したため単純継続できません".to_string(),
                ));
            }
            Some(TruncatedReason::Unknown) | None => {
                if src.record.truncated_reason_confidence == Some(TruncatedConfidence::Unknown) {
                    return Err(SupervisorError::InvalidState(
                        "reason_unknown: 打ち切り原因を特定できないため継続を拒否しました".to_string(),
                    ));
                }
            }
            Some(TruncatedReason::MaxTokens) => {
                if src.record.truncated_reason_confidence == Some(TruncatedConfidence::Estimated) {
                    reason_warning = Some("打ち切り原因は推定（estimated）です".to_string());
                }
            }
        }

        let prev_prompt = src.original_prompt.as_deref().unwrap_or("");
        let prev_result = src.record.result.as_deref().unwrap_or("");
        let combined_prompt = format!(
            "{prev_prompt}\n\n[前回の途中出力]\n{prev_result}\n\n[続きの指示]\n{additional_prompt}"
        );

        Ok(ContinueSeed {
            model: src.record.model.clone(),
            depth: src.record.depth,
            combined_prompt,
            next_continue_count: src.record.continue_count.saturating_add(1),
            continued_from_id: source_id.to_string(),
            reason_warning,
        })
    }

    /// `preparing` 状態へ遷移させる（すでに `cancelled` 等なら遷移不可）
    pub async fn mark_preparing(&self, working_id: &str) -> SupervisorResult<()> {
        let mut guard = self.jobs.write().await;
        let job = guard
            .get_mut(working_id)
            .ok_or_else(|| SupervisorError::JobNotFound(working_id.to_string()))?;

        if job.record.status != JobStatus::Queued {
            return Err(SupervisorError::InvalidState(format!(
                "queued 以外から preparing へ遷移できません: {}",
                job.record.status.as_str()
            )));
        }

        job.record.status = JobStatus::Preparing;
        self.journal.append(&JournalEvent {
            timestamp_secs: now_secs(),
            event_type: JournalEventType::Preparing,
            working_id: Some(working_id.to_string()),
            parent_id: None,
            mode: None,
            route: None,
            model: Some(job.record.model.clone()),
            depth: Some(job.record.depth),
            status: Some(JobStatus::Preparing.as_str().to_string()),
            input_tokens: None,
            output_tokens: None,
            error_code: None,
        })?;
        Ok(())
    }

    /// `running` 状態へ遷移させる
    pub async fn mark_running(&self, working_id: &str) -> SupervisorResult<()> {
        let mut guard = self.jobs.write().await;
        let job = guard
            .get_mut(working_id)
            .ok_or_else(|| SupervisorError::JobNotFound(working_id.to_string()))?;

        if job.record.status != JobStatus::Preparing && job.record.status != JobStatus::Queued {
            return Err(SupervisorError::InvalidState(format!(
                "running へ遷移できない状態です: {}",
                job.record.status.as_str()
            )));
        }

        job.record.status = JobStatus::Running;
        self.journal.append(&JournalEvent {
            timestamp_secs: now_secs(),
            event_type: JournalEventType::Started,
            working_id: Some(working_id.to_string()),
            parent_id: None,
            mode: None,
            route: None,
            model: Some(job.record.model.clone()),
            depth: Some(job.record.depth),
            status: Some(JobStatus::Running.as_str().to_string()),
            input_tokens: None,
            output_tokens: None,
            error_code: None,
        })?;
        Ok(())
    }

    /// 推論完了（`Completed` または `Truncated`）を確定させる
    #[allow(clippy::too_many_arguments)]
    pub async fn mark_finished(
        &self,
        working_id: &str,
        mut result: String,
        ttft_ms: Option<u64>,
        tokens_per_sec: Option<f64>,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        truncated_info: Option<(TruncatedReason, TruncatedConfidence)>,
    ) -> SupervisorResult<JobStatus> {
        let now = now_secs();
        let next_status = {
            let mut guard = self.jobs.write().await;
            let job = guard
                .get_mut(working_id)
                .ok_or_else(|| SupervisorError::JobNotFound(working_id.to_string()))?;

            if !matches!(
                job.record.status,
                JobStatus::Preparing | JobStatus::Running | JobStatus::CancelRequested
            ) {
                return Err(SupervisorError::InvalidState(format!(
                    "完了確定できない状態です: {}",
                    job.record.status.as_str()
                )));
            }

            let mut result_state = ResultState::Available;
            if result.len() > self.policy.max_result_bytes_per_job {
                let mut cut = self.policy.max_result_bytes_per_job;
                while cut > 0 && !result.is_char_boundary(cut) {
                    cut -= 1;
                }
                result.truncate(cut);
                result_state = ResultState::Clipped;
            }

            let (status, ev_type) = if let Some((reason, conf)) = truncated_info {
                job.record.truncated_reason = Some(reason);
                job.record.truncated_reason_confidence = Some(conf);
                (JobStatus::Truncated, JournalEventType::Truncated)
            } else {
                (JobStatus::Completed, JournalEventType::Completed)
            };

            job.record.status = status;
            job.record.result = Some(result);
            job.record.result_state = result_state;
            job.record.ttft_ms = ttft_ms;
            job.record.tokens_per_sec = tokens_per_sec;
            job.record.input_tokens = input_tokens;
            job.record.output_tokens = output_tokens;
            job.finished_at_secs = Some(now);

            self.journal.append(&JournalEvent {
                timestamp_secs: now,
                event_type: ev_type,
                working_id: Some(working_id.to_string()),
                parent_id: None,
                mode: None,
                route: None,
                model: Some(job.record.model.clone()),
                depth: Some(job.record.depth),
                status: Some(status.as_str().to_string()),
                input_tokens,
                output_tokens,
                error_code: None,
            })?;

            status
        };

        self.cleanup_cancel_sender(working_id).await;
        self.evict_expired().await;
        Ok(next_status)
    }

    /// 停止確認済みの `Cancelled` へ遷移させる
    pub async fn mark_cancelled(&self, working_id: &str) -> SupervisorResult<()> {
        let now = now_secs();
        {
            let mut guard = self.jobs.write().await;
            let job = guard
                .get_mut(working_id)
                .ok_or_else(|| SupervisorError::JobNotFound(working_id.to_string()))?;

            if !matches!(
                job.record.status,
                JobStatus::Queued | JobStatus::Preparing | JobStatus::Running | JobStatus::CancelRequested
            ) {
                return Err(SupervisorError::InvalidState(format!(
                    "cancelled へ遷移できない状態です: {}",
                    job.record.status.as_str()
                )));
            }

            job.record.status = JobStatus::Cancelled;
            job.finished_at_secs = Some(now);

            self.journal.append(&JournalEvent {
                timestamp_secs: now,
                event_type: JournalEventType::Cancelled,
                working_id: Some(working_id.to_string()),
                parent_id: None,
                mode: None,
                route: None,
                model: Some(job.record.model.clone()),
                depth: Some(job.record.depth),
                status: Some(JobStatus::Cancelled.as_str().to_string()),
                input_tokens: None,
                output_tokens: None,
                error_code: None,
            })?;
        }
        self.cleanup_cancel_sender(working_id).await;
        Ok(())
    }

    /// ジョブを `Failed` 状態へ遷移させる
    pub async fn mark_failed(
        &self,
        working_id: &str,
        err_msg: String,
        error_code: &str,
    ) -> SupervisorResult<()> {
        let now = now_secs();
        {
            let mut guard = self.jobs.write().await;
            let job = guard
                .get_mut(working_id)
                .ok_or_else(|| SupervisorError::JobNotFound(working_id.to_string()))?;

            job.record.status = JobStatus::Failed;
            job.record.error = Some(err_msg);
            job.finished_at_secs = Some(now);

            self.journal.append(&JournalEvent {
                timestamp_secs: now,
                event_type: JournalEventType::Failed,
                working_id: Some(working_id.to_string()),
                parent_id: None,
                mode: None,
                route: None,
                model: Some(job.record.model.clone()),
                depth: Some(job.record.depth),
                status: Some(JobStatus::Failed.as_str().to_string()),
                input_tokens: None,
                output_tokens: None,
                error_code: Some(error_code.to_string()),
            })?;
        }
        self.cleanup_cancel_sender(working_id).await;
        Ok(())
    }

    /// `cancel_job` 要求を処理する（所有チェック＋状態別遷移＋`unknown` 時の `backend_stop` 更新）
    pub async fn request_cancel(
        &self,
        working_id: &str,
        route: ConnectionRoute,
        session_id: &str,
        caller: &str,
        backend_supports_cancel: bool,
    ) -> SupervisorResult<(CancelOutcome, JobRecord)> {
        let now = now_secs();
        let mut guard = self.jobs.write().await;
        let job = guard
            .get_mut(working_id)
            .ok_or_else(|| SupervisorError::JobNotFound(working_id.to_string()))?;

        check_ownership(job, route, session_id, caller)?;

        match job.record.status {
            JobStatus::Queued => {
                job.record.status = JobStatus::Cancelled;
                job.finished_at_secs = Some(now);
                self.journal.append(&JournalEvent {
                    timestamp_secs: now,
                    event_type: JournalEventType::Cancelled,
                    working_id: Some(working_id.to_string()),
                    parent_id: None,
                    mode: None,
                    route: None,
                    model: Some(job.record.model.clone()),
                    depth: Some(job.record.depth),
                    status: Some(JobStatus::Cancelled.as_str().to_string()),
                    input_tokens: None,
                    output_tokens: None,
                    error_code: None,
                })?;
                if let Some(tx) = self.cancel_senders.read().await.get(working_id) {
                    let _ = tx.send(true);
                }
                Ok((CancelOutcome::ImmediateCancelled, job.record.clone()))
            }
            JobStatus::Preparing | JobStatus::Running | JobStatus::CancelRequested => {
                if job.record.status != JobStatus::CancelRequested {
                    job.record.status = JobStatus::CancelRequested;
                    self.journal.append(&JournalEvent {
                        timestamp_secs: now,
                        event_type: JournalEventType::CancelRequested,
                        working_id: Some(working_id.to_string()),
                        parent_id: None,
                        mode: None,
                        route: None,
                        model: Some(job.record.model.clone()),
                        depth: Some(job.record.depth),
                        status: Some(JobStatus::CancelRequested.as_str().to_string()),
                        input_tokens: None,
                        output_tokens: None,
                        error_code: None,
                    })?;
                }
                if backend_supports_cancel {
                    if let Some(tx) = self.cancel_senders.read().await.get(working_id) {
                        let _ = tx.send(true);
                    }
                }
                Ok((CancelOutcome::CancelRequested, job.record.clone()))
            }
            JobStatus::Unknown => {
                // unknown は状態のままとし、backend_stop の試行結果だけを記録する
                job.record.backend_stop = Some(if backend_supports_cancel {
                    BackendStopState::Unverified
                } else {
                    BackendStopState::NotAttempted
                });
                Ok((CancelOutcome::UnknownStopAttempted, job.record.clone()))
            }
            other => Err(SupervisorError::InvalidState(format!(
                "すでに終了しているためキャンセルできません: {}",
                other.as_str()
            ))),
        }
    }

    /// 正常シャットダウン時に全アクティブジョブへ `interrupted` を記録し、末尾に `shutdown` を書き込む
    pub async fn shutdown_and_record(&self) -> SupervisorResult<usize> {
        let now = now_secs();
        let mut interrupted_count = 0usize;
        let mut guard = self.jobs.write().await;

        for (wid, job) in guard.iter_mut() {
            if job.record.status.is_active() {
                job.record.status = JobStatus::Interrupted;
                job.finished_at_secs = Some(now);
                self.journal.append(&JournalEvent {
                    timestamp_secs: now,
                    event_type: JournalEventType::Interrupted,
                    working_id: Some(wid.clone()),
                    parent_id: None,
                    mode: None,
                    route: None,
                    model: Some(job.record.model.clone()),
                    depth: Some(job.record.depth),
                    status: Some(JobStatus::Interrupted.as_str().to_string()),
                    input_tokens: job.record.input_tokens,
                    output_tokens: job.record.output_tokens,
                    error_code: Some("graceful_shutdown".to_string()),
                })?;
                interrupted_count += 1;
            }
        }

        self.journal.append(&JournalEvent {
            timestamp_secs: now,
            event_type: JournalEventType::Shutdown,
            working_id: None,
            parent_id: None,
            mode: None,
            route: None,
            model: None,
            depth: None,
            status: None,
            input_tokens: None,
            output_tokens: None,
            error_code: None,
        })?;

        Ok(interrupted_count)
    }

    /// 指定 working_id のジョブ情報を取得する（UUID 知得により別セッションからも取得可）
    pub async fn get_job(&self, working_id: &str) -> SupervisorResult<JobRecord> {
        self.evict_expired().await;
        let guard = self.jobs.read().await;
        guard
            .get(working_id)
            .map(|j| j.record.clone())
            .ok_or_else(|| SupervisorError::JobNotFound(working_id.to_string()))
    }

    /// 完了・打ち切りジョブに思考テキストを保存する（インメモリ・上限クリップ付き）
    pub async fn set_thinking(&self, working_id: &str, thinking: String) {
        if thinking.is_empty() {
            return;
        }
        let mut guard = self.jobs.write().await;
        if let Some(job) = guard.get_mut(working_id) {
            let max_bytes = self.policy.max_result_bytes_per_job;
            let stored = if thinking.len() > max_bytes {
                let mut end = max_bytes;
                while end > 0 && !thinking.is_char_boundary(end) {
                    end -= 1;
                }
                thinking[..end].to_string()
            } else {
                thinking
            };
            job.record.thinking = Some(stored);
        }
    }

    /// メモリ上の完了・失敗・キャンセル済みジョブ一覧のみをクリアする（実行中ジョブがある場合は拒否）
    pub async fn clear_completed_jobs(&self) -> SupervisorResult<usize> {
        let mut guard = self.jobs.write().await;
        if guard.values().any(|j| j.record.status.is_active()) {
            return Err(SupervisorError::InvalidState(
                "実行中または待機中のジョブがあるため、ジョブ一覧をリセットできません".to_string(),
            ));
        }
        let removed = guard.len();
        guard.clear();
        Ok(removed)
    }

    /// ジャーナルファイル（`journal.jsonl`）のみを空に初期化する（実行中ジョブがある場合は拒否）
    pub async fn clear_journal(&self) -> SupervisorResult<()> {
        let guard = self.jobs.read().await;
        if guard.values().any(|j| j.record.status.is_active()) {
            return Err(SupervisorError::InvalidState(
                "実行中または待機中のジョブがあるため、ジャーナルをリセットできません".to_string(),
            ));
        }
        drop(guard);
        self.journal.clear()
    }

    /// 再接続時スナップショット向けに全ジョブ一覧を登録順（seq 昇順）で返す
    pub async fn list_snapshot(&self) -> Vec<JobRecord> {
        self.evict_expired().await;
        let guard = self.jobs.read().await;
        let mut items: Vec<&InternalJob> = guard.values().collect();
        items.sort_by_key(|j| j.seq);
        items.into_iter().map(|j| j.record.clone()).collect()
    }

    /// 結果 TTL・件数・サイズ上限・墓標 TTL を適用する
    pub async fn evict_expired(&self) {
        let now = now_secs();
        let mut guard = self.jobs.write().await;

        // 1. 結果 TTL 超過の完了結果を墓標化（実行中ジョブは除外）
        for job in guard.values_mut() {
            if job.record.status.is_active() || job.tombstone_only {
                continue;
            }
            if let Some(fin) = job.finished_at_secs {
                if now.saturating_sub(fin) >= self.policy.result_ttl_secs {
                    job.record.result = None;
                    job.record.thinking = None;
                    job.record.result_state = ResultState::Expired;
                    job.original_prompt = None;
                    job.tombstone_only = true;
                }
            }
        }

        // 2. 完了結果の保持件数上限・合計サイズ上限の超過分を古い順に墓標化
        loop {
            let mut stored: Vec<(String, u64, u64, usize)> = guard
                .iter()
                .filter(|(_, j)| !j.record.status.is_active() && !j.tombstone_only)
                .map(|(id, j)| {
                    let sz = j.record.result.as_ref().map(|s| s.len()).unwrap_or(0);
                    let ts = j.finished_at_secs.unwrap_or(j.created_at_secs);
                    (id.clone(), ts, j.seq, sz)
                })
                .collect();

            let total_bytes: usize = stored.iter().map(|(_, _, _, sz)| *sz).sum();
            if stored.len() <= self.policy.max_stored_results
                && total_bytes <= self.policy.max_total_result_bytes
            {
                break;
            }

            stored.sort_by_key(|(_, ts, seq, _)| (*ts, *seq));
            let Some((oldest_id, _, _, _)) = stored.first() else {
                break;
            };
            if let Some(job) = guard.get_mut(oldest_id) {
                job.record.result = None;
                job.record.thinking = None;
                job.record.result_state = ResultState::Expired;
                job.original_prompt = None;
                job.tombstone_only = true;
            } else {
                break;
            }
        }

        // 3. 墓標 TTL を超えた古いエントリを完全削除し、期限切れ ID として記録（not_found と区別）
        let mut newly_purged: Vec<String> = Vec::new();
        guard.retain(|id, j| {
            if j.record.status.is_active() {
                return true;
            }
            let fin = j.finished_at_secs.unwrap_or(j.created_at_secs);
            let keep = now.saturating_sub(fin) < self.policy.tombstone_ttl_secs;
            if !keep {
                newly_purged.push(id.clone());
            }
            keep
        });
        drop(guard);

        if !newly_purged.is_empty() {
            let mut purged = self.purged_expired_ids.write().await;
            for id in newly_purged {
                if purged.len() >= 4096 {
                    if let Some(oldest) = purged
                        .iter()
                        .min_by_key(|(_, ts)| **ts)
                        .map(|(k, _)| k.clone())
                    {
                        purged.remove(&oldest);
                    }
                }
                purged.insert(id, now);
            }
        }
    }

    async fn cleanup_cancel_sender(&self, working_id: &str) {
        let mut cancel_guard = self.cancel_senders.write().await;
        cancel_guard.remove(working_id);
    }
}

/// 所有判定：UI 経路は無認証前提で許可、MCP 経路は同経路かつセッションまたは明示的 caller 一致を要求
fn check_ownership(
    job: &InternalJob,
    route: ConnectionRoute,
    session_id: &str,
    caller: &str,
) -> SupervisorResult<()> {
    if route == ConnectionRoute::Ui {
        return Ok(());
    }
    if job.record.route != route {
        return Err(SupervisorError::Forbidden(
            "異なる接続経路からの操作は許可されていません".to_string(),
        ));
    }
    let session_match = !session_id.is_empty() && job.session_id == session_id;
    let caller_match =
        !caller.is_empty() && caller != "anonymous-agent" && job.record.caller == caller;

    if session_match || caller_match {
        Ok(())
    } else {
        Err(SupervisorError::Forbidden(
            "他セッションのジョブに対する操作は許可されていません".to_string(),
        ))
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::storage::journal::InMemoryJobJournal;

    #[tokio::test]
    async fn 状態遷移とキャンセル要求および停止確認の分離ができること() {
        let journal = Arc::new(InMemoryJobJournal::new());
        let mgr = JobManager::new(journal, RetentionPolicy::default());

        // queued 状態なら即時 cancelled
        let (id1, _) = mgr
            .create_job(
                "agent-a".to_string(),
                ConnectionRoute::Mcp,
                "sess-1".to_string(),
                "m".to_string(),
                3,
                "p".to_string(),
                None,
                0,
            )
            .await
            .expect("create");
        let (outcome1, rec1) = mgr
            .request_cancel(&id1, ConnectionRoute::Mcp, "sess-1", "agent-a", true)
            .await
            .expect("cancel queued");
        assert_eq!(outcome1, CancelOutcome::ImmediateCancelled);
        assert_eq!(rec1.status, JobStatus::Cancelled);

        // running 状態でキャンセル非対応バックエンドなら cancel_requested を維持し完了を許容
        let (id2, _) = mgr
            .create_job(
                "agent-a".to_string(),
                ConnectionRoute::Mcp,
                "sess-1".to_string(),
                "m".to_string(),
                3,
                "p".to_string(),
                None,
                0,
            )
            .await
            .expect("create");
        mgr.mark_preparing(&id2).await.expect("preparing");
        mgr.mark_running(&id2).await.expect("running");
        let (outcome2, rec2) = mgr
            .request_cancel(&id2, ConnectionRoute::Mcp, "sess-1", "agent-a", false)
            .await
            .expect("cancel running");
        assert_eq!(outcome2, CancelOutcome::CancelRequested);
        assert_eq!(rec2.status, JobStatus::CancelRequested);

        let st = mgr
            .mark_finished(&id2, "ok".to_string(), None, None, None, None, None)
            .await
            .expect("finish");
        assert_eq!(st, JobStatus::Completed);
    }

    #[tokio::test]
    async fn ジャーナルからの再起動復旧でinterruptedとunknownを判別できること() {
        let base_ts = now_secs().saturating_sub(100);
        let journal = Arc::new(InMemoryJobJournal::new());
        // 正常シャットダウンされたジョブ1
        journal
            .append(&JournalEvent {
                timestamp_secs: base_ts,
                event_type: JournalEventType::Submitted,
                working_id: Some("w-int".to_string()),
                parent_id: None,
                mode: Some("infer".to_string()),
                route: Some("mcp".to_string()),
                model: Some("m".to_string()),
                depth: Some(3),
                status: Some("queued".to_string()),
                input_tokens: None,
                output_tokens: None,
                error_code: None,
            })
            .expect("append");
        journal
            .append(&JournalEvent {
                timestamp_secs: base_ts + 1,
                event_type: JournalEventType::Started,
                working_id: Some("w-int".to_string()),
                parent_id: None,
                mode: None,
                route: None,
                model: Some("m".to_string()),
                depth: Some(3),
                status: Some("running".to_string()),
                input_tokens: None,
                output_tokens: None,
                error_code: None,
            })
            .expect("append");
        journal
            .append(&JournalEvent {
                timestamp_secs: base_ts + 2,
                event_type: JournalEventType::Interrupted,
                working_id: Some("w-int".to_string()),
                parent_id: None,
                mode: None,
                route: None,
                model: Some("m".to_string()),
                depth: Some(3),
                status: Some("interrupted".to_string()),
                input_tokens: None,
                output_tokens: None,
                error_code: None,
            })
            .expect("append");
        journal
            .append(&JournalEvent {
                timestamp_secs: base_ts + 3,
                event_type: JournalEventType::Shutdown,
                working_id: None,
                parent_id: None,
                mode: None,
                route: None,
                model: None,
                depth: None,
                status: None,
                input_tokens: None,
                output_tokens: None,
                error_code: None,
            })
            .expect("append");

        // 異常終了（shutdownなし）で残ったジョブ2
        journal
            .append(&JournalEvent {
                timestamp_secs: base_ts + 10,
                event_type: JournalEventType::Submitted,
                working_id: Some("w-unk".to_string()),
                parent_id: None,
                mode: Some("infer".to_string()),
                route: Some("mcp".to_string()),
                model: Some("m".to_string()),
                depth: Some(3),
                status: Some("queued".to_string()),
                input_tokens: None,
                output_tokens: None,
                error_code: None,
            })
            .expect("append");
        journal
            .append(&JournalEvent {
                timestamp_secs: base_ts + 11,
                event_type: JournalEventType::Started,
                working_id: Some("w-unk".to_string()),
                parent_id: None,
                mode: None,
                route: None,
                model: Some("m".to_string()),
                depth: Some(3),
                status: Some("running".to_string()),
                input_tokens: None,
                output_tokens: None,
                error_code: None,
            })
            .expect("append");

        let mgr = JobManager::new(journal.clone(), RetentionPolicy::default());
        let count = mgr.recover_from_journal().await.expect("recover");
        assert_eq!(count, 2);

        let r_int = mgr.get_job("w-int").await.expect("get w-int");
        assert_eq!(r_int.status, JobStatus::Interrupted);
        assert_eq!(r_int.result_state, ResultState::LostOnRestart);

        let r_unk = mgr.get_job("w-unk").await.expect("get w-unk");
        assert_eq!(r_unk.status, JobStatus::Unknown);

        // unknown へ cancel_job を呼んでも状態は unknown のまま backend_stop のみ更新される
        let (out, rec) = mgr
            .request_cancel("w-unk", ConnectionRoute::Ui, "ui-1", "ui", true)
            .await
            .expect("cancel unknown");
        assert_eq!(out, CancelOutcome::UnknownStopAttempted);
        assert_eq!(rec.status, JobStatus::Unknown);
        assert_eq!(rec.backend_stop, Some(BackendStopState::Unverified));
    }

    #[tokio::test]
    async fn 件数上限超過で古い完了結果がexpired墓標になりcontinue_fromは所有チェックされること() {
        let journal = Arc::new(InMemoryJobJournal::new());
        let policy = RetentionPolicy {
            max_stored_results: 1,
            max_continue_count: 1,
            ..Default::default()
        };
        let mgr = JobManager::new(journal, policy);

        let (id1, _) = mgr
            .create_job(
                "agent-1".to_string(),
                ConnectionRoute::Mcp,
                "s1".to_string(),
                "m".to_string(),
                3,
                "p1".to_string(),
                None,
                0,
            )
            .await
            .expect("c1");
        mgr.mark_preparing(&id1).await.expect("p1");
        mgr.mark_running(&id1).await.expect("r1");
        mgr.mark_finished(
            &id1,
            "res1".to_string(),
            None,
            None,
            None,
            None,
            Some((TruncatedReason::MaxTokens, TruncatedConfidence::Confirmed)),
        )
        .await
        .expect("f1");

        // 別セッションからの continue_from は拒否
        assert!(mgr
            .prepare_continue_seed(&id1, ConnectionRoute::Mcp, "s2", "agent-2", "more")
            .await
            .is_err());

        // 同一セッションなら継続可
        let seed = mgr
            .prepare_continue_seed(&id1, ConnectionRoute::Mcp, "s1", "agent-1", "more")
            .await
            .expect("seed");
        assert_eq!(seed.next_continue_count, 1);

        // 2件目を完了させると max_stored_results=1 により id1 が expired になる
        let (id2, _) = mgr
            .create_job(
                "agent-1".to_string(),
                ConnectionRoute::Mcp,
                "s1".to_string(),
                "m".to_string(),
                3,
                seed.combined_prompt,
                Some(id1.clone()),
                seed.next_continue_count,
            )
            .await
            .expect("c2");
        mgr.mark_preparing(&id2).await.expect("p2");
        mgr.mark_running(&id2).await.expect("r2");
        mgr.mark_finished(&id2, "res2".to_string(), None, None, None, None, None)
            .await
            .expect("f2");

        let expired_job = mgr.get_job(&id1).await.expect("get id1");
        assert_eq!(expired_job.result_state, ResultState::Expired);
        assert!(expired_job.result.is_none());
    }

    #[tokio::test]
    async fn list_snapshotはジョブの登録順seq昇順で返却されること() {
        let journal = Arc::new(InMemoryJobJournal::new());
        let mgr = JobManager::new(journal, RetentionPolicy::default());

        let mut expected_ids = Vec::new();
        for i in 0..8 {
            let (id, _) = mgr
                .create_job(
                    format!("caller-{i}"),
                    ConnectionRoute::Ui,
                    "s-order".to_string(),
                    "m".to_string(),
                    2,
                    format!("prompt-{i}"),
                    None,
                    0,
                )
                .await
                .expect("create_job");
            expected_ids.push(id);
        }

        let snap = mgr.list_snapshot().await;
        let actual_ids: Vec<String> = snap.into_iter().map(|r| r.working_id).collect();
        assert_eq!(actual_ids, expected_ids);
    }

    #[tokio::test]
    async fn 個別リセットで実行中拒否およびジョブ一覧とジャーナルが独立クリアできること() {
        let journal = Arc::new(InMemoryJobJournal::new());
        let mgr = JobManager::new(journal.clone(), RetentionPolicy::default());

        let (id, _) = mgr
            .create_job(
                "ui".to_string(),
                ConnectionRoute::Ui,
                "s-reset".to_string(),
                "m".to_string(),
                2,
                "p".to_string(),
                None,
                0,
            )
            .await
            .expect("create_job");

        // 実行中（queued）は両方拒否
        assert!(mgr.clear_completed_jobs().await.is_err());
        assert!(mgr.clear_journal().await.is_err());

        // 完了させる
        mgr.mark_preparing(&id).await.expect("prep");
        mgr.mark_running(&id).await.expect("run");
        mgr.mark_finished(&id, "done".to_string(), None, None, None, None, None)
            .await
            .expect("fin");

        // まずジャーナルのみリセット -> ジョブ一覧は残る
        mgr.clear_journal().await.expect("clear journal");
        assert!(journal.load_all().expect("load").is_empty());
        assert_eq!(mgr.list_snapshot().await.len(), 1);

        // 次にジョブ一覧のみリセット -> 空になる
        let removed = mgr.clear_completed_jobs().await.expect("clear jobs");
        assert_eq!(removed, 1);
        assert!(mgr.list_snapshot().await.is_empty());
    }

    #[tokio::test]
    async fn トランスクリプト記録とプライバシー保護および個別リセットが機能すること() {
        let dir = std::env::temp_dir().join(format!("jm_transcript_{}", Uuid::new_v4()));
        let tpath = dir.join("transcript.jsonl");
        let journal = Arc::new(InMemoryJobJournal::new());
        let mgr = JobManager::new(journal, RetentionPolicy::default());
        mgr.configure_transcript(tpath.clone(), false, true, true)
            .await;

        let (id1, _) = mgr
            .create_job(
                "ui".to_string(),
                ConnectionRoute::Ui,
                "s-tr".to_string(),
                "test-m".to_string(),
                3,
                "Authorization: Bearer secret12345 を使って確認".to_string(),
                None,
                0,
            )
            .await
            .expect("create1");
        mgr.mark_preparing(&id1).await.expect("prep1");
        mgr.mark_running(&id1).await.expect("run1");
        mgr.set_thinking(&id1, "思考: sk-abcdef1234567890 を確認".to_string())
            .await;
        mgr.mark_finished(&id1, "回答本文テスト".to_string(), Some(120), Some(45.5), Some(10), Some(20), None)
            .await
            .expect("fin1");
        // OFF 時は書き込まれない
        mgr.append_transcript_if_enabled(&id1).await;
        assert!(!tpath.exists());

        // ON にして追記 -> 記録時マスク適用
        mgr.set_log_options(Some(true), Some(true), Some(true));
        mgr.append_transcript_if_enabled(&id1).await;

        let raw = mgr.export_log_jsonl("transcript", false).await.expect("raw");
        assert!(raw.contains("[REDACTED]"));
        assert!(!raw.contains("secret12345"));
        assert!(!raw.contains("sk-abcdef1234567890"));
        assert!(raw.contains("回答本文テスト"));
        assert!(raw.contains("\"ttft_ms\":120"));

        // 出力時プライバシー保護 ON -> 本文3項目を [REDACTED: privacy] へ置換
        let masked = mgr.export_log_jsonl("transcript", true).await.expect("masked");
        assert!(masked.contains("[REDACTED: privacy]"));
        assert!(!masked.contains("回答本文テスト"));
        assert!(masked.contains("\"ttft_ms\":120"));

        // 個別クリアで空になる
        mgr.clear_transcript().await.expect("clear");
        let after = mgr.export_log_jsonl("transcript", false).await.expect("after");
        assert!(after.trim().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn csv数式インジェクション対策が先頭記号を安全にエスケープすること() {
        assert_eq!(escape_csv_cell("=CMD|' /C calc'!A0"), "\"'=CMD|' /C calc'!A0\"");
        assert_eq!(escape_csv_cell("+SUM(A1:A2)"), "\"'+SUM(A1:A2)\"");
        assert_eq!(escape_csv_cell("-1+1"), "\"'-1+1\"");
        assert_eq!(escape_csv_cell("@SUM(1,2)"), "\"'@SUM(1,2)\"");
        assert_eq!(escape_csv_cell("\t=1+1"), "\"'\t=1+1\"");
        assert_eq!(escape_csv_cell("normal text"), "normal text");

        let jsonl = "{\"a\":\"=1+1\",\"b\":\"ok\"}\n";
        let csv = jsonl_to_safe_csv(jsonl);
        assert!(csv.contains("\"'=1+1\""));
    }

    #[tokio::test]
    async fn 冪等キーで重複投入が既存idへ集約され期限切れidと不存在idが区別されること() {
        let journal = Arc::new(InMemoryJobJournal::new());
        let mgr = JobManager::new(journal, RetentionPolicy::default());

        assert_eq!(
            mgr.lookup_idempotency_key(ConnectionRoute::Mcp, "req-001")
                .await,
            None
        );
        mgr.record_idempotency_key(ConnectionRoute::Mcp, "req-001", "wid-100")
            .await;
        assert_eq!(
            mgr.lookup_idempotency_key(ConnectionRoute::Mcp, "req-001")
                .await
                .as_deref(),
            Some("wid-100")
        );
        // 経路が異なれば別キー扱い
        assert_eq!(
            mgr.lookup_idempotency_key(ConnectionRoute::Ui, "req-001")
                .await,
            None
        );

        // 期限切れ削除済み ID と存在しない ID の区別
        mgr.mark_purged_expired_for_test("wid-old").await;
        assert!(mgr.is_purged_expired("wid-old").await);
        assert!(!mgr.is_purged_expired("wid-never-existed").await);

        // ログサイズ上限バリデーション
        assert!(mgr.set_max_log_file_mb(0).is_err());
        assert!(mgr.set_max_log_file_mb(513).is_err());
        assert_eq!(mgr.set_max_log_file_mb(32).unwrap(), 32);
        assert_eq!(mgr.get_log_options().max_log_file_mb, 32);
    }
}

/// CSV セルを安全化する（数式インジェクション対策 + RFC4180 クォート）
pub fn escape_csv_cell(raw: &str) -> String {
    let trimmed_start = raw.trim_start_matches([' ', '\t', '\r', '\n']);
    let dangerous = trimmed_start.starts_with(['=', '+', '-', '@'])
        || raw.starts_with(['\t', '\r', '\n']);
    let neutralized = if dangerous {
        format!("'{raw}")
    } else {
        raw.to_string()
    };
    if dangerous || neutralized.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", neutralized.replace('"', "\"\""))
    } else {
        neutralized
    }
}

/// JSONL 文字列を CSV 数式インジェクション対策済みの CSV 文字列へ変換する
pub fn jsonl_to_safe_csv(jsonl: &str) -> String {
    let mut rows: Vec<serde_json::Map<String, serde_json::Value>> = Vec::new();
    let mut cols: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    for line in jsonl.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(t) {
            for k in map.keys() {
                if seen.insert(k.clone()) {
                    cols.push(k.clone());
                }
            }
            rows.push(map);
        }
    }
    if cols.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    let header: Vec<String> = cols.iter().map(|c| escape_csv_cell(c)).collect();
    out.push_str(&header.join(","));
    out.push('\n');
    for r in rows {
        let vals: Vec<String> = cols
            .iter()
            .map(|c| match r.get(c) {
                None | Some(serde_json::Value::Null) => String::new(),
                Some(serde_json::Value::String(s)) => escape_csv_cell(s),
                Some(v) => escape_csv_cell(&v.to_string()),
            })
            .collect();
        out.push_str(&vals.join(","));
        out.push('\n');
    }
    out
}

/// UTF-8 文字境界を壊さずに最大バイト数で切り詰める
fn clip_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// 簡易プライバシーマスク（正規表現クレート不使用で代表的なシークレット表現を `[REDACTED]` 化）
pub fn redact_sensitive_text(input: &str) -> String {
    let mut out = input.to_string();
    // 1. Bearer トークン
    out = redact_after_marker(&out, "Bearer ");
    out = redact_after_marker(&out, "bearer ");
    // 2. OpenAI 風 sk- キー
    out = redact_prefixed_token(&out, "sk-");
    // 3. key=value 形式（api_key / password / token）
    for marker in [
        "api_key=",
        "API_KEY=",
        "apikey=",
        "password=",
        "PASSWORD=",
        "secret=",
        "SECRET=",
    ] {
        out = redact_after_marker(&out, marker);
    }
    out
}

fn redact_after_marker(input: &str, marker: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(marker) {
        result.push_str(&rest[..pos + marker.len()]);
        let after = &rest[pos + marker.len()..];
        let val_len = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | '&' | ')' | '}'))
            .unwrap_or(after.len());
        if val_len > 0 {
            result.push_str("[REDACTED]");
        }
        rest = &after[val_len..];
    }
    result.push_str(rest);
    result
}

fn redact_prefixed_token(input: &str, prefix: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(prefix) {
        let after = &rest[pos + prefix.len()..];
        let tok_len = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_')))
            .unwrap_or(after.len());
        if tok_len >= 8 {
            result.push_str(&rest[..pos]);
            result.push_str("[REDACTED]");
            rest = &after[tok_len..];
        } else {
            result.push_str(&rest[..pos + prefix.len()]);
            rest = after;
        }
    }
    result.push_str(rest);
    result
}
