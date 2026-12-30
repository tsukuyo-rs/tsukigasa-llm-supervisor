//! Ollama ネイティブ API アダプタ実装（キャンセル中断・Tool Calling 対応）

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::adapter::http_client::LocalHttpClient;
use crate::boundary::llm::{
    ChatMessage, DetectedModelMeta, InferenceRequest, LlmBackend, LlmToolSpec, LoadedModelInfo,
    StreamChunk, StreamFinish, ThinkSetting, ToolCallRequest,
};
use crate::error::{SupervisorError, SupervisorResult};

/// Ollama `/api/chat` リクエストボディ
#[derive(Debug, Serialize)]
struct OllamaChatRequest {
    model: String,
    messages: Vec<OllamaMessage>,
    stream: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<OllamaTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    think: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<OllamaOptions>,
}

/// Ollama ツール定義
#[derive(Debug, Serialize)]
struct OllamaTool {
    #[serde(rename = "type")]
    kind: &'static str,
    function: OllamaToolFunction,
}

#[derive(Debug, Serialize)]
struct OllamaToolFunction {
    name: String,
    description: String,
    parameters: Value,
}

/// Ollama メッセージ構造
#[derive(Debug, Serialize, Deserialize)]
struct OllamaMessage {
    role: String,
    #[serde(default)]
    content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thinking: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<OllamaToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_name: Option<String>,
}

/// Ollama ツール呼び出し構造
#[derive(Debug, Serialize, Deserialize)]
struct OllamaToolCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    function: OllamaToolCallFunction,
}

#[derive(Debug, Serialize, Deserialize)]
struct OllamaToolCallFunction {
    name: String,
    #[serde(default)]
    arguments: Value,
}

/// Ollama 生成オプション
#[derive(Debug, Serialize)]
struct OllamaOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    num_predict: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    num_ctx: Option<u64>,
}

/// Ollama `/api/chat` ストリーミングチャンク応答
#[derive(Debug, Deserialize)]
struct OllamaChatResponseChunk {
    #[serde(default)]
    message: Option<OllamaMessage>,
    #[serde(default)]
    done: bool,
    #[serde(default)]
    done_reason: Option<String>,
    #[serde(default)]
    prompt_eval_count: Option<u64>,
    #[serde(default)]
    eval_count: Option<u64>,
    #[serde(default)]
    error: Option<String>,
}

/// Ollama HTTP クライアントアダプタ
#[derive(Debug, Clone)]
pub struct OllamaAdapter {
    client: LocalHttpClient,
    base_url: String,
}

impl OllamaAdapter {
    /// 指定されたベースURLでアダプタを生成する
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            client: LocalHttpClient::new(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
        }
    }

    /// 1行分の NDJSON 応答を処理する
    async fn handle_line(line: &str, tx: &mpsc::Sender<StreamChunk>) -> SupervisorResult<bool> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }

        let chunk: OllamaChatResponseChunk = serde_json::from_str(trimmed).map_err(|e| {
            SupervisorError::Backend(format!("Ollama応答JSONのパースに失敗: {e} ({trimmed})"))
        })?;

        if let Some(err_msg) = chunk.error {
            return Err(SupervisorError::Backend(format!(
                "Ollamaがエラーを返却しました: {err_msg}"
            )));
        }

        if let Some(msg) = chunk.message {
            if let Some(thinking) = msg.thinking {
                if !thinking.is_empty() {
                    tx.send(StreamChunk::ThinkingDelta(thinking))
                        .await
                        .map_err(|e| {
                            SupervisorError::Internal(format!(
                                "思考チャンク送信チャネルが閉じました: {e}"
                            ))
                        })?;
                }
            }
            if !msg.content.is_empty() {
                tx.send(StreamChunk::TextDelta(msg.content))
                    .await
                    .map_err(|e| {
                        SupervisorError::Internal(format!("チャンク送信チャネルが閉じました: {e}"))
                    })?;
            }
            if let Some(tcs) = msg.tool_calls {
                if !tcs.is_empty() {
                    let mapped: Vec<ToolCallRequest> = tcs
                        .into_iter()
                        .map(|tc| ToolCallRequest {
                            id: tc
                                .id
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| format!("tc_{}", Uuid::new_v4())),
                            name: tc.function.name,
                            arguments: tc.function.arguments,
                        })
                        .collect();
                    tx.send(StreamChunk::ToolCalls(mapped)).await.map_err(|e| {
                        SupervisorError::Internal(format!("tool_calls 送信チャネルが閉じました: {e}"))
                    })?;
                }
            }
        }

        if chunk.done {
            tx.send(StreamChunk::Done {
                input_tokens: chunk.prompt_eval_count,
                output_tokens: chunk.eval_count,
                thinking_tokens: None,
                done_reason: chunk.done_reason,
            })
            .await
            .map_err(|e| {
                SupervisorError::Internal(format!("完了通知チャネルが閉じました: {e}"))
            })?;
            return Ok(true);
        }

        Ok(false)
    }
}

fn map_messages(messages: Vec<ChatMessage>) -> Vec<OllamaMessage> {
    messages
        .into_iter()
        .map(|m| OllamaMessage {
            role: m.role,
            content: m.content,
            thinking: None,
            tool_calls: m.tool_calls.map(|tcs| {
                tcs.into_iter()
                    .map(|tc| OllamaToolCall {
                        id: Some(tc.id),
                        function: OllamaToolCallFunction {
                            name: tc.name,
                            arguments: tc.arguments,
                        },
                    })
                    .collect()
            }),
            tool_name: m.tool_name,
        })
        .collect()
}

fn map_tools(tools: Vec<LlmToolSpec>) -> Vec<OllamaTool> {
    tools
        .into_iter()
        .map(|t| OllamaTool {
            kind: "function",
            function: OllamaToolFunction {
                name: t.name,
                description: t.description,
                parameters: t.parameters,
            },
        })
        .collect()
}

#[async_trait]
impl LlmBackend for OllamaAdapter {
    fn supports_cancel(&self) -> bool {
        true
    }

    async fn chat_stream(
        &self,
        request: InferenceRequest,
        tx: mpsc::Sender<StreamChunk>,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> SupervisorResult<StreamFinish> {
        if *cancel_rx.borrow() {
            return Ok(StreamFinish::Cancelled);
        }

        let url = format!("{}/api/chat", self.base_url);
        let options = if request.max_tokens.is_some() || request.num_ctx.is_some() {
            Some(OllamaOptions {
                num_predict: request.max_tokens,
                num_ctx: request.num_ctx,
            })
        } else {
            None
        };

        let think = request.think_setting.map(|ts| match ts {
            ThinkSetting::Bool(b) => Value::Bool(b),
            ThinkSetting::Level(lvl) => Value::String(lvl),
        });

        let body = OllamaChatRequest {
            model: request.model,
            messages: map_messages(request.messages),
            stream: true,
            tools: map_tools(request.tools),
            think,
            options,
        };

        let body_bytes = serde_json::to_vec(&body)?;

        let mut response = tokio::select! {
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    return Ok(StreamFinish::Cancelled);
                }
                return Err(SupervisorError::Internal("キャンセルチャネル異常終了".to_string()));
            }
            res = self.client.post_json_stream(&url, &[], &body_bytes) => {
                res.map_err(|e| SupervisorError::Backend(format!("Ollama接続エラー: {e}")))?
            }
        };

        if !response.is_success() {
            let status = response.status;
            let text = response.read_all_text().await.unwrap_or_default();
            return Err(SupervisorError::Backend(format!(
                "Ollama HTTPエラー ({status}): {text}"
            )));
        }

        let mut buffer = String::new();

        loop {
            tokio::select! {
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() {
                        drop(response);
                        return Ok(StreamFinish::Cancelled);
                    }
                }
                next_item = response.next_chunk() => {
                    match next_item? {
                        Some(bytes) => {
                            let text = String::from_utf8_lossy(&bytes);
                            buffer.push_str(&text);

                            while let Some(pos) = buffer.find('\n') {
                                let line: String = buffer.drain(..=pos).collect();
                                if Self::handle_line(&line, &tx).await? {
                                    return Ok(StreamFinish::Completed);
                                }
                            }
                        }
                        None => break,
                    }
                }
            }
        }

        if !buffer.trim().is_empty() {
            let _ = Self::handle_line(&buffer, &tx).await?;
        }

        Ok(StreamFinish::Completed)
    }

    async fn list_loaded_models(&self) -> SupervisorResult<Vec<LoadedModelInfo>> {
        let url = format!("{}/api/ps", self.base_url);
        let resp = self
            .client
            .get_text(&url, &[], Duration::from_secs(5))
            .await?;
        if !resp.is_success() {
            return Err(SupervisorError::Backend(format!(
                "Ollama /api/ps エラー ({}): {}",
                resp.status, resp.body
            )));
        }

        #[derive(Deserialize)]
        struct PsResponse {
            #[serde(default)]
            models: Vec<PsModel>,
        }
        #[derive(Deserialize)]
        struct PsModel {
            name: String,
            #[serde(default)]
            size: u64,
            #[serde(default)]
            size_vram: u64,
            #[serde(default)]
            context_length: Option<u64>,
        }

        let parsed: PsResponse = serde_json::from_str(resp.body.trim())?;
        Ok(parsed
            .models
            .into_iter()
            .map(|m| LoadedModelInfo {
                name: m.name,
                size_bytes: m.size,
                size_vram_bytes: m.size_vram,
                kv_cache_bytes: None,
                context_length: m.context_length,
            })
            .collect())
    }

    async fn list_available_models(&self) -> SupervisorResult<Vec<String>> {
        let url = format!("{}/api/tags", self.base_url);
        let resp = self
            .client
            .get_text(&url, &[], Duration::from_secs(5))
            .await?;
        if !resp.is_success() {
            return Err(SupervisorError::Backend(format!(
                "Ollama /api/tags エラー ({}): {}",
                resp.status, resp.body
            )));
        }

        #[derive(Deserialize)]
        struct TagsResponse {
            #[serde(default)]
            models: Vec<TagModel>,
        }
        #[derive(Deserialize)]
        struct TagModel {
            name: String,
        }

        let parsed: TagsResponse = serde_json::from_str(resp.body.trim())?;
        Ok(parsed.models.into_iter().map(|m| m.name).collect())
    }

    async fn preload_model(&self, model: &str) -> SupervisorResult<()> {
        let url = format!("{}/api/generate", self.base_url);
        let body = serde_json::to_vec(&json!({
            "model": model,
            "keep_alive": "5m"
        }))?;
        let resp = self
            .client
            .post_json_text(&url, &[], &body, Duration::from_secs(120))
            .await?;
        if !resp.is_success() {
            return Err(SupervisorError::Backend(format!(
                "Ollama 事前ロードエラー ({}): {}",
                resp.status, resp.body
            )));
        }
        Ok(())
    }

    async fn unload_model(&self, model: &str) -> SupervisorResult<()> {
        let url = format!("{}/api/generate", self.base_url);
        let body = serde_json::to_vec(&json!({
            "model": model,
            "keep_alive": 0
        }))?;
        let resp = self
            .client
            .post_json_text(&url, &[], &body, Duration::from_secs(15))
            .await?;
        if !resp.is_success() {
            return Err(SupervisorError::Backend(format!(
                "Ollama アンロードエラー ({}): {}",
                resp.status, resp.body
            )));
        }
        Ok(())
    }

    /// Ollama `/api/show` の `capabilities` から `"thinking"` 対応有無を実測検出する
    async fn detect_thinking_capability(&self, model: &str) -> Option<bool> {
        let url = format!("{}/api/show", self.base_url);
        let body = serde_json::to_vec(&json!({ "model": model })).ok()?;
        let resp = self
            .client
            .post_json_text(&url, &[], &body, Duration::from_secs(5))
            .await
            .ok()?;
        if !resp.is_success() {
            return None;
        }
        #[derive(Deserialize)]
        struct ShowResponse {
            #[serde(default)]
            capabilities: Option<Vec<String>>,
        }
        let parsed: ShowResponse = serde_json::from_str(resp.body.trim()).ok()?;
        let has_thinking = parsed
            .capabilities
            .map(|caps| caps.iter().any(|c| c.eq_ignore_ascii_case("thinking")))
            .unwrap_or(false);
        Some(has_thinking)
    }

    /// Ollama `/api/show` の `details` / `model_info` から量子化・MoE・アクティブパラメータを実測検出する
    async fn detect_model_metadata(&self, model: &str) -> DetectedModelMeta {
        let url = format!("{}/api/show", self.base_url);
        let Ok(body) = serde_json::to_vec(&json!({ "model": model })) else {
            return DetectedModelMeta::default();
        };
        let Ok(resp) = self
            .client
            .post_json_text(&url, &[], &body, Duration::from_secs(5))
            .await
        else {
            return DetectedModelMeta::default();
        };
        if !resp.is_success() {
            return DetectedModelMeta::default();
        }
        parse_ollama_show_metadata(resp.body.trim())
    }
}

/// 文字列中から MoE アクティブパラメータ表記（例: `A3B`, `A1B`, `A3.5B`）を抽出して大文字正規化する
fn extract_active_params_token(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    for i in 0..len {
        let c = chars[i];
        if c != 'a' && c != 'A' {
            continue;
        }
        // 直前が先頭または区切り文字（英数字以外）であること
        if i > 0 && chars[i - 1].is_ascii_alphanumeric() {
            continue;
        }
        let mut j = i + 1;
        let mut has_digit = false;
        let mut has_dot = false;
        while j < len {
            let ch = chars[j];
            if ch.is_ascii_digit() {
                has_digit = true;
                j += 1;
            } else if ch == '.' && has_digit && !has_dot {
                has_dot = true;
                j += 1;
            } else {
                break;
            }
        }
        if has_digit && j < len && (chars[j] == 'b' || chars[j] == 'B') {
            let after_b = j + 1;
            if after_b == len || !chars[after_b].is_ascii_alphanumeric() {
                let num_part: String = chars[i + 1..j].iter().collect();
                return Some(format!("A{num_part}B"));
            }
        }
    }
    None
}

/// Ollama `/api/show` 応答 JSON から量子化・MoE 判定・アクティブパラメータを抽出する
fn parse_ollama_show_metadata(body: &str) -> DetectedModelMeta {
    let Ok(val) = serde_json::from_str::<Value>(body) else {
        return DetectedModelMeta::default();
    };
    let quantization_level = val
        .get("details")
        .and_then(|d| d.get("quantization_level"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let mut is_moe: Option<bool> = None;
    let mut active_params: Option<String> = None;
    let mut max_context_length: Option<u64> = None;

    if let Some(info) = val.get("model_info").and_then(Value::as_object) {
        let mut found_expert_count = false;
        for (k, v) in info {
            if k.ends_with(".expert_count") {
                if let Some(cnt) = v.as_u64() {
                    found_expert_count = cnt > 0;
                }
            } else if k.ends_with(".context_length") {
                if let Some(ctx) = v.as_u64() {
                    if ctx > 0 {
                        max_context_length = Some(ctx);
                    }
                }
            }
        }
        is_moe = Some(found_expert_count);

        if let Some(base_name) = info
            .get("general.base_model.0.name")
            .and_then(Value::as_str)
        {
            active_params = extract_active_params_token(base_name);
        }
    }

    if active_params.is_none() {
        if let Some(parent) = val
            .get("details")
            .and_then(|d| d.get("parent_model"))
            .and_then(Value::as_str)
        {
            active_params = extract_active_params_token(parent);
        }
    }

    DetectedModelMeta {
        quantization_level,
        is_moe,
        active_params,
        detected_think_mode: None,
        incompatible_reason: None,
        max_context_length,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ollama_show応答から量子化とmoeとアクティブパラメータを抽出できること() {
        let body = r#"{
            "details":{"family":"qwen35","parameter_size":"35B","quantization_level":"Q4_K_M","parent_model":"qwen35:35b-a3b-q4"},
            "model_info":{"general.base_model.0.name":"Qwen3.5 35B A3B Base","qwen35moe.expert_count":256}
        }"#;
        let meta = parse_ollama_show_metadata(body);
        assert_eq!(meta.quantization_level.as_deref(), Some("Q4_K_M"));
        assert_eq!(meta.is_moe, Some(true));
        assert_eq!(meta.active_params.as_deref(), Some("A3B"));

        // base_model.0.name が無い MoE モデルは is_moe=true, active_params=None になること
        let body_no_active = r#"{
            "details":{"quantization_level":"Q4_K_M"},
            "model_info":{"qwen35moe.expert_count":256}
        }"#;
        let meta2 = parse_ollama_show_metadata(body_no_active);
        assert_eq!(meta2.is_moe, Some(true));
        assert_eq!(meta2.active_params, None);

        // 非 MoE モデル
        let body_dense = r#"{
            "details":{"quantization_level":"Q2_0"},
            "model_info":{"general.parameter_count":9000000000}
        }"#;
        let meta3 = parse_ollama_show_metadata(body_dense);
        assert_eq!(meta3.quantization_level.as_deref(), Some("Q2_0"));
        assert_eq!(meta3.is_moe, Some(false));
        assert_eq!(meta3.active_params, None);
    }
}
