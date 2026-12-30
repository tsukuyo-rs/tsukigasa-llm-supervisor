//! 追記専用 JSONL ジョブジャーナル実装

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::boundary::storage::{JobJournal, JournalEvent};
use crate::error::{SupervisorError, SupervisorResult};

/// ファイルのアクセス権を現在の所有者のみに制限する（Unix: 0600 / Windows: icacls で他ユーザー遮断）
pub fn restrict_file_to_owner(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(windows)]
    {
        if let Ok(user) = std::env::var("USERNAME") {
            if !user.trim().is_empty() {
                let grant = format!("{user}:(F)");
                let _ = std::process::Command::new("icacls")
                    .arg(path)
                    .arg("/inheritance:r")
                    .arg("/grant:r")
                    .arg(grant)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
    }
}

/// ファイルサイズが上限に達している場合、`.1` 世代へローテーションする（最大 1 世代保持）
pub fn rotate_file_if_needed(path: &Path, max_bytes: u64) -> SupervisorResult<bool> {
    if max_bytes == 0 || !path.exists() {
        return Ok(false);
    }
    let len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if len < max_bytes {
        return Ok(false);
    }
    let mut rotated = path.as_os_str().to_os_string();
    rotated.push(".1");
    let rotated_path = PathBuf::from(rotated);
    if rotated_path.exists() {
        let _ = fs::remove_file(&rotated_path);
    }
    fs::rename(path, &rotated_path).map_err(|e| {
        SupervisorError::Storage(format!("ログローテーション失敗 ({}): {e}", path.display()))
    })?;
    restrict_file_to_owner(&rotated_path);
    Ok(true)
}

/// 追記専用 JSONL ファイルによるジョブジャーナル
pub struct JsonlJobJournal {
    path: PathBuf,
    write_lock: Mutex<()>,
    max_bytes: Arc<AtomicU64>,
}

impl JsonlJobJournal {
    /// 指定されたパスでジャーナルを初期化する（親ディレクトリが存在しない場合は作成する）
    #[cfg(test)]
    pub fn new(path: PathBuf) -> SupervisorResult<Self> {
        Self::with_max_bytes(path, 16 * 1024 * 1024)
    }

    /// サイズ上限付きでジャーナルを初期化する
    pub fn with_max_bytes(path: PathBuf, max_bytes: u64) -> SupervisorResult<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    SupervisorError::Storage(format!("ジャーナルディレクトリ作成失敗: {e}"))
                })?;
            }
        }
        Ok(Self {
            path,
            write_lock: Mutex::new(()),
            max_bytes: Arc::new(AtomicU64::new(max_bytes)),
        })
    }

    /// サイズ上限を動的変更するための共有ハンドルを返す
    pub fn max_bytes_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.max_bytes)
    }
}

impl JobJournal for JsonlJobJournal {
    fn append(&self, event: &JournalEvent) -> SupervisorResult<()> {
        let _guard = self.write_lock.lock().map_err(|e| {
            SupervisorError::Storage(format!("ジャーナル書き込みロック取得失敗: {e}"))
        })?;

        let limit = self.max_bytes.load(Ordering::Relaxed);
        let _ = rotate_file_if_needed(&self.path, limit)?;
        let existed = self.path.exists();

        let line = serde_json::to_string(event)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| SupervisorError::Storage(format!("ジャーナルファイルオープン失敗: {e}")))?;

        if !existed {
            restrict_file_to_owner(&self.path);
        }

        writeln!(file, "{line}")
            .map_err(|e| SupervisorError::Storage(format!("ジャーナル書き込み失敗: {e}")))?;

        file.sync_all()
            .map_err(|e| SupervisorError::Storage(format!("ジャーナル fsync 失敗: {e}")))?;

        Ok(())
    }

    fn load_all(&self) -> SupervisorResult<Vec<JournalEvent>> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }

        let file = File::open(&self.path)
            .map_err(|e| SupervisorError::Storage(format!("ジャーナル読み込みオープン失敗: {e}")))?;
        let reader = BufReader::new(file);
        let mut events = Vec::new();

        for (idx, line_res) in reader.lines().enumerate() {
            let line = line_res.map_err(|e| {
                SupervisorError::Storage(format!("ジャーナル行読み込み失敗 ({}行目): {e}", idx + 1))
            })?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let ev: JournalEvent = serde_json::from_str(trimmed).map_err(|e| {
                SupervisorError::Storage(format!("ジャーナルJSONパース失敗 ({}行目): {e}", idx + 1))
            })?;
            events.push(ev);
        }

        Ok(events)
    }

    fn clear(&self) -> SupervisorResult<()> {
        let _guard = self.write_lock.lock().map_err(|e| {
            SupervisorError::Storage(format!("ジャーナル書き込みロック取得失敗: {e}"))
        })?;

        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)
            .map_err(|e| SupervisorError::Storage(format!("ジャーナル初期化失敗: {e}")))?;

        file.sync_all()
            .map_err(|e| SupervisorError::Storage(format!("ジャーナル初期化 fsync 失敗: {e}")))?;
        Ok(())
    }
}

/// テスト・メモリ検証用のインメモリジャーナル
#[cfg(test)]
#[derive(Default)]
pub struct InMemoryJobJournal {
    events: Mutex<Vec<JournalEvent>>,
}

#[cfg(test)]
impl InMemoryJobJournal {
    /// 空のインメモリジャーナルを生成する
    pub fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
        }
    }
}

#[cfg(test)]
impl JobJournal for InMemoryJobJournal {
    fn append(&self, event: &JournalEvent) -> SupervisorResult<()> {
        let mut guard = self.events.lock().map_err(|e| {
            SupervisorError::Storage(format!("インメモリジャーナルロック失敗: {e}"))
        })?;
        guard.push(event.clone());
        Ok(())
    }

    fn load_all(&self) -> SupervisorResult<Vec<JournalEvent>> {
        let guard = self.events.lock().map_err(|e| {
            SupervisorError::Storage(format!("インメモリジャーナルロック失敗: {e}"))
        })?;
        Ok(guard.clone())
    }

    fn clear(&self) -> SupervisorResult<()> {
        let mut guard = self.events.lock().map_err(|e| {
            SupervisorError::Storage(format!("インメモリジャーナルロック失敗: {e}"))
        })?;
        guard.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boundary::storage::JournalEventType;

    #[test]
    fn jsonlジャーナルへの追記と全件読み込みができること() {
        let mut temp_path = std::env::temp_dir();
        temp_path.push(format!("supervisor_journal_test_{}.jsonl", uuid::Uuid::new_v4()));

        let journal = JsonlJobJournal::new(temp_path.clone()).expect("journal init");
        let ev1 = JournalEvent {
            timestamp_secs: 1000,
            event_type: JournalEventType::Submitted,
            working_id: Some("wid-1".to_string()),
            parent_id: None,
            mode: Some("infer".to_string()),
            route: Some("mcp".to_string()),
            model: Some("qwen2.5-coder:3b".to_string()),
            depth: Some(3),
            status: Some("queued".to_string()),
            input_tokens: None,
            output_tokens: None,
            error_code: None,
        };
        journal.append(&ev1).expect("append ev1");

        let loaded = journal.load_all().expect("load_all");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].working_id.as_deref(), Some("wid-1"));
        assert_eq!(loaded[0].event_type, JournalEventType::Submitted);

        let _ = fs::remove_file(temp_path);
    }

    #[test]
    fn ジャーナルがサイズ上限到達時に1世代ローテーションされること() {
        let mut temp_path = std::env::temp_dir();
        temp_path.push(format!("supervisor_rot_test_{}.jsonl", uuid::Uuid::new_v4()));
        let mut rot_os = temp_path.as_os_str().to_os_string();
        rot_os.push(".1");
        let rot_path = PathBuf::from(rot_os);

        // 1行あたり約200バイトなので上限150バイトなら2回目の追記前にローテーションされる
        let journal = JsonlJobJournal::with_max_bytes(temp_path.clone(), 150).expect("init");
        let ev = JournalEvent {
            timestamp_secs: 1000,
            event_type: JournalEventType::Submitted,
            working_id: Some("wid-rot-1".to_string()),
            parent_id: None,
            mode: Some("infer".to_string()),
            route: Some("mcp".to_string()),
            model: Some("qwen2.5-coder:3b".to_string()),
            depth: Some(3),
            status: Some("queued".to_string()),
            input_tokens: None,
            output_tokens: None,
            error_code: None,
        };
        journal.append(&ev).expect("append 1");
        assert!(!rot_path.exists());

        let mut ev2 = ev.clone();
        ev2.working_id = Some("wid-rot-2".to_string());
        journal.append(&ev2).expect("append 2");
        assert!(rot_path.exists(), "ローテーションファイル .1 が作成されていません");

        let loaded = journal.load_all().expect("load_all");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].working_id.as_deref(), Some("wid-rot-2"));

        let _ = fs::remove_file(temp_path);
        let _ = fs::remove_file(rot_path);
    }
}
