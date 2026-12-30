//! 軽量ローカル HTTP/1.1 クライアント（`hyper` 直接利用・TLS 非依存）
//!
//! ローカルバックエンド（Ollama 等）およびローカル Streamable HTTP MCP への
//! POST JSON 送信・NDJSON ストリーミング受信を最小依存で実現する。

use std::collections::HashMap;
use std::time::Duration;

use bytes::Bytes;
use http::header::{CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST};
use http::{Method, Request};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1::SendRequest;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

use crate::error::{SupervisorError, SupervisorResult};

/// パース済みのローカル HTTP URL
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHttpUrl {
    /// TCP 接続先（`host:port` または `[ipv6]:port`）
    pub connect_addr: String,
    /// `Host` ヘッダ値
    pub host_header: String,
    /// リクエスト対象パス＋クエリ（例: `/api/chat`）
    pub path_and_query: String,
}

/// テキスト本文を一括取得済みの HTTP レスポンス
#[derive(Debug, Clone)]
pub struct HttpTextResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: String,
}

impl HttpTextResponse {
    /// 2xx 応答であるか判定する
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// 小文字ヘッダ名で値を取得する
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }
}

/// ストリーミング読み出し可能な HTTP レスポンス
pub struct HttpStreamResponse {
    pub status: u16,
    #[allow(dead_code)]
    pub headers: HashMap<String, String>,
    body: Incoming,
    /// `hyper` HTTP/1.1 接続を応答読み取り完了まで維持するハンドル（ドロップで即時切断）
    _sender: SendRequest<Full<Bytes>>,
}

impl HttpStreamResponse {
    /// 2xx 応答であるか判定する
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// 次のデータチャンクを非同期で取得する（EOF 時は `Ok(None)`）
    pub async fn next_chunk(&mut self) -> SupervisorResult<Option<Bytes>> {
        loop {
            match self.body.frame().await {
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        if !data.is_empty() {
                            return Ok(Some(data));
                        }
                    }
                }
                Some(Err(e)) => {
                    return Err(SupervisorError::Backend(format!(
                        "HTTP ストリーム読み取りエラー: {e}"
                    )));
                }
                None => return Ok(None),
            }
        }
    }

    /// 残りの本文をすべて UTF-8 テキストとして読み取る
    pub async fn read_all_text(self) -> SupervisorResult<String> {
        let collected = self
            .body
            .collect()
            .await
            .map_err(|e| SupervisorError::Backend(format!("HTTP 応答本文読み取りエラー: {e}")))?;
        Ok(String::from_utf8_lossy(&collected.to_bytes()).into_owned())
    }
}

/// ローカル HTTP/1.1 クライアント
#[derive(Debug, Clone, Default)]
pub struct LocalHttpClient;

impl LocalHttpClient {
    /// クライアントを生成する
    pub fn new() -> Self {
        Self
    }

    /// JSON ボディを POST し、ストリーミング応答ハンドルを返す
    pub async fn post_json_stream(
        &self,
        url: &str,
        extra_headers: &[(&str, &str)],
        body_json: &[u8],
    ) -> SupervisorResult<HttpStreamResponse> {
        let parsed = parse_http_url(url)?;
        let stream = TcpStream::connect(&parsed.connect_addr)
            .await
            .map_err(|e| {
                SupervisorError::Backend(format!(
                    "HTTP 接続に失敗しました ({}): {e}",
                    parsed.connect_addr
                ))
            })?;

        let io = TokioIo::new(stream);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(|e| SupervisorError::Backend(format!("HTTP ハンドシェイク失敗: {e}")))?;

        tokio::spawn(async move {
            let _ = conn.await;
        });

        let mut req_builder = Request::builder()
            .method(Method::POST)
            .uri(&parsed.path_and_query)
            .header(HOST, &parsed.host_header)
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_LENGTH, body_json.len().to_string())
            .header(CONNECTION, "close");

        for (k, v) in extra_headers {
            req_builder = req_builder.header(*k, *v);
        }

        let req = req_builder
            .body(Full::new(Bytes::copy_from_slice(body_json)))
            .map_err(|e| SupervisorError::Internal(format!("HTTP リクエスト構築失敗: {e}")))?;

        let resp = sender
            .send_request(req)
            .await
            .map_err(|e| SupervisorError::Backend(format!("HTTP リクエスト送信失敗: {e}")))?;

        let status = resp.status().as_u16();
        let mut headers = HashMap::new();
        for (name, val) in resp.headers() {
            if let Ok(s) = val.to_str() {
                headers.insert(name.as_str().to_ascii_lowercase(), s.to_string());
            }
        }

        Ok(HttpStreamResponse {
            status,
            headers,
            body: resp.into_body(),
            _sender: sender,
        })
    }

    /// JSON ボディを POST し、タイムアウト付きで応答本文を一括取得する
    pub async fn post_json_text(
        &self,
        url: &str,
        extra_headers: &[(&str, &str)],
        body_json: &[u8],
        timeout: Duration,
    ) -> SupervisorResult<HttpTextResponse> {
        let fut = async {
            let stream_resp = self.post_json_stream(url, extra_headers, body_json).await?;
            let status = stream_resp.status;
            let headers = stream_resp.headers.clone();
            let body = stream_resp.read_all_text().await?;
            Ok(HttpTextResponse {
                status,
                headers,
                body,
            })
        };

        tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| {
                SupervisorError::Backend(format!(
                    "HTTP リクエストがタイムアウトしました ({}s): {url}",
                    timeout.as_secs()
                ))
            })?
    }

    /// GET リクエストを送信し、タイムアウト付きで応答本文を一括取得する
    pub async fn get_text(
        &self,
        url: &str,
        extra_headers: &[(&str, &str)],
        timeout: Duration,
    ) -> SupervisorResult<HttpTextResponse> {
        let fut = async {
            let parsed = parse_http_url(url)?;
            let stream = TcpStream::connect(&parsed.connect_addr)
                .await
                .map_err(|e| {
                    SupervisorError::Backend(format!(
                        "HTTP 接続に失敗しました ({}): {e}",
                        parsed.connect_addr
                    ))
                })?;

            let io = TokioIo::new(stream);
            let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
                .await
                .map_err(|e| SupervisorError::Backend(format!("HTTP ハンドシェイク失敗: {e}")))?;

            tokio::spawn(async move {
                let _ = conn.await;
            });

            let mut req_builder = Request::builder()
                .method(Method::GET)
                .uri(&parsed.path_and_query)
                .header(HOST, &parsed.host_header)
                .header(CONNECTION, "close");

            for (k, v) in extra_headers {
                req_builder = req_builder.header(*k, *v);
            }

            let req = req_builder
                .body(Full::new(Bytes::new()))
                .map_err(|e| SupervisorError::Internal(format!("HTTP リクエスト構築失敗: {e}")))?;

            let resp = sender
                .send_request(req)
                .await
                .map_err(|e| SupervisorError::Backend(format!("HTTP リクエスト送信失敗: {e}")))?;

            let status = resp.status().as_u16();
            let mut headers = HashMap::new();
            for (name, val) in resp.headers() {
                if let Ok(s) = val.to_str() {
                    headers.insert(name.as_str().to_ascii_lowercase(), s.to_string());
                }
            }

            let stream_resp = HttpStreamResponse {
                status,
                headers: headers.clone(),
                body: resp.into_body(),
                _sender: sender,
            };
            let body = stream_resp.read_all_text().await?;
            Ok(HttpTextResponse {
                status,
                headers,
                body,
            })
        };

        tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| {
                SupervisorError::Backend(format!(
                    "HTTP GET リクエストがタイムアウトしました ({}s): {url}",
                    timeout.as_secs()
                ))
            })?
    }
}

/// `http://host[:port][/path[?query]]` 形式の URL をパースする
pub fn parse_http_url(url: &str) -> SupervisorResult<ParsedHttpUrl> {
    let trimmed = url.trim();
    let rest = if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else if trimmed.starts_with("https://") {
        return Err(SupervisorError::Validation(format!(
            "現在 https:// 接続は無効化されています（ローカル http:// を指定してください）: {trimmed}"
        )));
    } else {
        return Err(SupervisorError::Validation(format!(
            "不正な HTTP URL です（http:// で開始してください）: {trimmed}"
        )));
    };

    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };

    if authority.is_empty() {
        return Err(SupervisorError::Validation(format!(
            "HTTP URL のホスト部が空です: {trimmed}"
        )));
    }

    let (host, port, connect_addr, host_header) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some(end_idx) = after_bracket.find(']') else {
            return Err(SupervisorError::Validation(format!(
                "IPv6 ホスト表記が不正です: {trimmed}"
            )));
        };
        let ipv6 = &after_bracket[..end_idx];
        let remainder = &after_bracket[end_idx + 1..];
        let port = if let Some(p_str) = remainder.strip_prefix(':') {
            p_str.parse::<u16>().map_err(|e| {
                SupervisorError::Validation(format!("ポート番号が不正です ({trimmed}): {e}"))
            })?
        } else if remainder.is_empty() {
            80
        } else {
            return Err(SupervisorError::Validation(format!(
                "ホスト表記が不正です: {trimmed}"
            )));
        };
        (
            ipv6,
            port,
            format!("[{ipv6}]:{port}"),
            if remainder.is_empty() {
                format!("[{ipv6}]")
            } else {
                format!("[{ipv6}]:{port}")
            },
        )
    } else {
        match authority.rsplit_once(':') {
            Some((h, p_str)) => {
                if h.is_empty() {
                    return Err(SupervisorError::Validation(format!(
                        "ホスト名が空です: {trimmed}"
                    )));
                }
                let port = p_str.parse::<u16>().map_err(|e| {
                    SupervisorError::Validation(format!("ポート番号が不正です ({trimmed}): {e}"))
                })?;
                (h, port, format!("{h}:{port}"), format!("{h}:{port}"))
            }
            None => (authority, 80, format!("{authority}:80"), authority.to_string()),
        }
    };

    if host.is_empty() || port == 0 {
        return Err(SupervisorError::Validation(format!(
            "ホストまたはポートが不正です: {trimmed}"
        )));
    }

    Ok(ParsedHttpUrl {
        connect_addr,
        host_header,
        path_and_query: path_and_query.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_urlが正しくパースされること() {
        let p = parse_http_url("http://127.0.0.1:11434/api/chat").unwrap();
        assert_eq!(p.connect_addr, "127.0.0.1:11434");
        assert_eq!(p.host_header, "127.0.0.1:11434");
        assert_eq!(p.path_and_query, "/api/chat");

        let p2 = parse_http_url("http://localhost/mcp?v=1").unwrap();
        assert_eq!(p2.connect_addr, "localhost:80");
        assert_eq!(p2.host_header, "localhost");
        assert_eq!(p2.path_and_query, "/mcp?v=1");

        let p3 = parse_http_url("http://[::1]:18080/mcp").unwrap();
        assert_eq!(p3.connect_addr, "[::1]:18080");
        assert_eq!(p3.host_header, "[::1]:18080");
        assert_eq!(p3.path_and_query, "/mcp");
    }

    #[test]
    fn httpsや不正urlが検証エラーになること() {
        assert!(parse_http_url("https://example.com/api").is_err());
        assert!(parse_http_url("http:///mcp").is_err());
        assert!(parse_http_url("127.0.0.1:18080").is_err());
    }
}
