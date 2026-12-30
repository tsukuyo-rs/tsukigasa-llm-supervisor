//! スーパーバイザー全体の統一エラー定義モジュール（標準ライブラリのみで実装）

use std::fmt;

/// スーパーバイザー全体で使用する統一エラー型
#[derive(Debug)]
pub enum SupervisorError {
    /// 設定値・入力パラメータの検証エラー
    Validation(String),

    /// 指定されたジョブIDが存在しない
    JobNotFound(String),

    /// 所有権不一致や操作権限なしによる拒否
    Forbidden(String),

    /// 不正な状態遷移または継続不可条件
    InvalidState(String),

    /// LLMバックエンドとの通信または応答エラー
    Backend(String),

    /// 永続化・ジョブジャーナルの入出力エラー
    Storage(String),

    /// HTTP / WebSocket サーバー起動または通信エラー
    Server(String),

    /// JSON シリアライズ／デシリアライズエラー
    Serialization(serde_json::Error),

    /// 内部ロック・チャネル等の状態エラー
    Internal(String),
}

impl fmt::Display for SupervisorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Validation(msg) => write!(f, "入力または設定の検証エラー: {msg}"),
            Self::JobNotFound(id) => write!(f, "指定されたジョブが見つかりません: {id}"),
            Self::Forbidden(msg) => write!(f, "操作が許可されていません: {msg}"),
            Self::InvalidState(msg) => write!(f, "状態遷移または継続条件エラー: {msg}"),
            Self::Backend(msg) => write!(f, "LLMバックエンドエラー: {msg}"),
            Self::Storage(msg) => write!(f, "ストレージエラー: {msg}"),
            Self::Server(msg) => write!(f, "サーバーエラー: {msg}"),
            Self::Serialization(err) => write!(f, "JSON変換エラー: {err}"),
            Self::Internal(msg) => write!(f, "内部処理エラー: {msg}"),
        }
    }
}

impl std::error::Error for SupervisorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Serialization(err) => Some(err),
            _ => None,
        }
    }
}

impl From<serde_json::Error> for SupervisorError {
    fn from(err: serde_json::Error) -> Self {
        Self::Serialization(err)
    }
}

/// 統一Result型エイリアス
pub type SupervisorResult<T> = Result<T, SupervisorError>;
