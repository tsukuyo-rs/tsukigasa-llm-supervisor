//! 独立した `stdio-to-HTTP` ブリッジモジュール
//!
//! Claude Desktop / Cursor 等の stdio 専用 MCP クライアントから、
//! Streamable HTTP で待ち受ける VirtualMCP へ接続するための軽量プロキシ。

use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::adapter::http_client::LocalHttpClient;
use crate::error::{SupervisorError, SupervisorResult};

/// stdio から JSON-RPC 行を読み取り、Streamable HTTP エンドポイントへ中継する
pub async fn run_bridge(url: String, caller: Option<String>) -> SupervisorResult<()> {
    let client = LocalHttpClient::new();

    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin).lines();
    let mut stdout = tokio::io::stdout();
    let mut session_id: Option<String> = None;

    while let Some(line) = reader
        .next_line()
        .await
        .map_err(|e| SupervisorError::Internal(format!("stdin 読み取り失敗: {e}")))?
    {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let mut payload: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                write_stdout_line(&mut stdout, &err_resp).await?;
                continue;
            }
        };

        if let Some(ref caller_name) = caller {
            inject_caller_if_needed(&mut payload, caller_name);
        }

        let req_id = payload.get("id").cloned();
        let body_bytes = serde_json::to_vec(&payload)?;

        let mut headers: Vec<(&str, &str)> = vec![("Accept", "application/json, text/event-stream")];
        if let Some(ref sid) = session_id {
            headers.push(("mcp-session-id", sid.as_str()));
        }

        let resp = match client
            .post_json_text(&url, &headers, &body_bytes, Duration::from_secs(120))
            .await
        {
            Ok(r) => r,
            Err(e) => {
                if let Some(id) = req_id {
                    let err_resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32000, "message": format!("HTTP 送信失敗: {e}") }
                    });
                    write_stdout_line(&mut stdout, &err_resp).await?;
                }
                continue;
            }
        };

        if let Some(sid_val) = resp.header("mcp-session-id") {
            if !sid_val.trim().is_empty() {
                session_id = Some(sid_val.trim().to_string());
            }
        }

        let status = resp.status;
        let content_type = resp.header("content-type").unwrap_or("").to_lowercase();
        let body = resp.body;

        if !(200..300).contains(&status) {
            if let Some(id) = req_id {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32000, "message": format!("HTTP {status}: {body}") }
                });
                write_stdout_line(&mut stdout, &err_resp).await?;
            }
            continue;
        }

        if body.trim().is_empty() {
            continue;
        }

        if content_type.contains("text/event-stream") {
            for raw_line in body.lines() {
                if let Some(data) = raw_line.strip_prefix("data:") {
                    let data_trimmed = data.trim();
                    if data_trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(json_val) = serde_json::from_str::<Value>(data_trimmed) {
                        write_stdout_line(&mut stdout, &json_val).await?;
                    }
                }
            }
        } else if let Ok(json_val) = serde_json::from_str::<Value>(body.trim()) {
            write_stdout_line(&mut stdout, &json_val).await?;
        }
    }

    Ok(())
}

/// `submit_job` / `cancel_job` 呼び出し時に `caller` が未指定なら CLI 指定値を補完する
pub fn inject_caller_if_needed(payload: &mut Value, caller_name: &str) {
    let method = payload.get("method").and_then(Value::as_str);
    if method != Some("tools/call") {
        return;
    }
    let Some(params) = payload.get_mut("params").and_then(Value::as_object_mut) else {
        return;
    };
    let tool_name = params.get("name").and_then(Value::as_str);
    if !matches!(tool_name, Some("submit_job") | Some("cancel_job")) {
        return;
    }
    let Some(args) = params.get_mut("arguments").and_then(Value::as_object_mut) else {
        return;
    };
    let needs_caller = match args.get("caller") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.trim().is_empty(),
        _ => false,
    };
    if needs_caller {
        args.insert("caller".to_string(), Value::String(caller_name.to_string()));
    }
}

async fn write_stdout_line(stdout: &mut tokio::io::Stdout, val: &Value) -> SupervisorResult<()> {
    let mut line = serde_json::to_string(val)
        .map_err(|e| SupervisorError::Internal(format!("JSON シリアライズ失敗: {e}")))?;
    line.push('\n');
    stdout
        .write_all(line.as_bytes())
        .await
        .map_err(|e| SupervisorError::Internal(format!("stdout 書き込み失敗: {e}")))?;
    stdout
        .flush()
        .await
        .map_err(|e| SupervisorError::Internal(format!("stdout flush 失敗: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller未指定時にcli指定値が補完されること() {
        let mut req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "submit_job",
                "arguments": {
                    "model": "qwen2.5-coder:3b",
                    "prompt": "hello"
                }
            }
        });
        inject_caller_if_needed(&mut req, "claude-desktop");
        assert_eq!(
            req["params"]["arguments"]["caller"].as_str(),
            Some("claude-desktop")
        );
    }

    #[test]
    fn caller既定値がある場合は上書きしないこと() {
        let mut req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "submit_job",
                "arguments": {
                    "caller": "custom-agent",
                    "model": "qwen2.5-coder:3b",
                    "prompt": "hello"
                }
            }
        });
        inject_caller_if_needed(&mut req, "claude-desktop");
        assert_eq!(
            req["params"]["arguments"]["caller"].as_str(),
            Some("custom-agent")
        );
    }
}
