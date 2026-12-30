//! OpenAI 互換 API アダプタ実装（llama.cpp / vLLM / LM Studio 等向け）
//!
//! `LocalHttpClient` を用いて `/v1/chat/completions`（SSE ストリーミング・Tool Calling・
//! `reasoning_content` 思考チャンク）および `/v1/models` に対応する。

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::adapter::http_client::LocalHttpClient;
use crate::boundary::llm::{
    ChatMessage, DetectedModelMeta, InferenceRequest, LlmBackend, LlmToolSpec, LoadedModelInfo,
    StreamChunk, StreamFinish, ThinkSetting, ToolCallRequest,
};
use crate::error::{SupervisorError, SupervisorResult};

/// OpenAI 互換バックエンドの方言区分（実測 API の差違を吸収する）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompatDialect {
    /// 汎用 OpenAI 互換（vLLM / SGLang 等：`/v1/models` のみ）
    Generic,
    /// `llama.cpp` (`llama-server`)：`/props` および `/slots` から実測状態を取得
    LlamaCpp,
    /// `LM Studio`：`/api/v0/models` からロード状態・コンテキスト長を実測取得
    LmStudio,
}

/// OpenAI 互換 API クライアントアダプタ
#[derive(Debug, Clone)]
pub struct OpenAiCompatAdapter {
    client: LocalHttpClient,
    base_url: String,
    api_key: Option<String>,
    dialect: CompatDialect,
}

/// ストリーミング中の部分ツール呼び出し蓄積用
#[derive(Debug, Default)]
struct PartialToolCall {
    id: Option<String>,
    name: String,
    arguments_raw: String,
}

impl OpenAiCompatAdapter {
    /// 指定されたベース URL と任意 API キーで汎用アダプタを生成する
    pub fn new(base_url: impl Into<String>, api_key: Option<String>) -> Self {
        Self::with_dialect(base_url, api_key, CompatDialect::Generic)
    }

    /// 方言区分（`LlamaCpp` / `LmStudio` / `Generic`）を指定してアダプタを生成する
    pub fn with_dialect(
        base_url: impl Into<String>,
        api_key: Option<String>,
        dialect: CompatDialect,
    ) -> Self {
        Self {
            client: LocalHttpClient::new(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key,
            dialect,
        }
    }

    fn build_request_body(request: InferenceRequest) -> Value {
        let messages: Vec<Value> = request.messages.into_iter().map(map_openai_message).collect();
        let mut obj = serde_json::Map::new();
        obj.insert("model".to_string(), Value::String(request.model));
        obj.insert("messages".to_string(), Value::Array(messages));
        obj.insert("stream".to_string(), Value::Bool(true));

        if let Some(mt) = request.max_tokens {
            obj.insert("max_tokens".to_string(), Value::from(mt));
        }
        if !request.tools.is_empty() {
            let tools: Vec<Value> = request.tools.into_iter().map(map_openai_tool).collect();
            obj.insert("tools".to_string(), Value::Array(tools));
        }
        if let Some(ThinkSetting::Level(lvl)) = request.think_setting {
            obj.insert("reasoning_effort".to_string(), Value::String(lvl));
        }
        Value::Object(obj)
    }
}

fn map_openai_message(m: ChatMessage) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("role".to_string(), Value::String(m.role));
    obj.insert("content".to_string(), Value::String(m.content));
    if let Some(tcs) = m.tool_calls {
        let mapped: Vec<Value> = tcs
            .into_iter()
            .map(|tc| {
                json!({
                    "id": tc.id,
                    "type": "function",
                    "function": {
                        "name": tc.name,
                        "arguments": tc.arguments.to_string()
                    }
                })
            })
            .collect();
        obj.insert("tool_calls".to_string(), Value::Array(mapped));
    }
    if let Some(tcid) = m.tool_call_id {
        obj.insert("tool_call_id".to_string(), Value::String(tcid));
    }
    if let Some(tname) = m.tool_name {
        obj.insert("name".to_string(), Value::String(tname));
    }
    Value::Object(obj)
}

fn map_openai_tool(t: LlmToolSpec) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": t.name,
            "description": t.description,
            "parameters": t.parameters
        }
    })
}

/// SSE 1 行（`data: ...`）をパースしてチャンク・usage・終了理由を反映する
fn parse_openai_sse_chunk(
    data_json: &str,
    partial_tools: &mut BTreeMap<usize, PartialToolCall>,
    finish_reason_out: &mut Option<String>,
    usage_out: &mut (Option<u64>, Option<u64>, Option<u64>),
) -> SupervisorResult<Vec<StreamChunk>> {
    let val: Value = serde_json::from_str(data_json)
        .map_err(|e| SupervisorError::Backend(format!("OpenAI互換 SSE JSON パース失敗: {e}")))?;

    if let Some(err) = val.get("error") {
        return Err(SupervisorError::Backend(format!(
            "OpenAI互換バックエンドエラー: {err}"
        )));
    }

    if let Some(usage) = val.get("usage") {
        if let Some(pt) = usage.get("prompt_tokens").and_then(Value::as_u64) {
            usage_out.0 = Some(pt);
        }
        if let Some(ct) = usage.get("completion_tokens").and_then(Value::as_u64) {
            usage_out.1 = Some(ct);
        }
        if let Some(rt) = usage
            .get("completion_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
            .and_then(Value::as_u64)
        {
            usage_out.2 = Some(rt);
        }
    }

    let mut out = Vec::new();
    let Some(choice) = val
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    else {
        return Ok(out);
    };

    if let Some(delta) = choice.get("delta") {
        if let Some(thinking) = delta
            .get("reasoning_content")
            .or_else(|| delta.get("thinking"))
            .and_then(Value::as_str)
        {
            if !thinking.is_empty() {
                out.push(StreamChunk::ThinkingDelta(thinking.to_string()));
            }
        }
        if let Some(content) = delta.get("content").and_then(Value::as_str) {
            if !content.is_empty() {
                out.push(StreamChunk::TextDelta(content.to_string()));
            }
        }
        if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let entry = partial_tools.entry(idx).or_default();
                if let Some(id) = tc.get("id").and_then(Value::as_str) {
                    if !id.is_empty() {
                        entry.id = Some(id.to_string());
                    }
                }
                if let Some(func) = tc.get("function") {
                    if let Some(name) = func.get("name").and_then(Value::as_str) {
                        entry.name.push_str(name);
                    }
                    if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                        entry.arguments_raw.push_str(args);
                    }
                }
            }
        }
    }

    if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
        if !reason.is_empty() {
            *finish_reason_out = Some(reason.to_string());
        }
    }

    Ok(out)
}

#[async_trait]
impl LlmBackend for OpenAiCompatAdapter {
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

        let url = format!("{}/v1/chat/completions", self.base_url);
        let body = Self::build_request_body(request);
        let body_bytes = serde_json::to_vec(&body)?;

        let auth_header = self.api_key.as_ref().map(|k| format!("Bearer {k}"));
        let mut extra_headers: Vec<(&str, &str)> = vec![("Accept", "text/event-stream")];
        if let Some(ref auth) = auth_header {
            extra_headers.push(("Authorization", auth.as_str()));
        }

        let mut response = tokio::select! {
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    return Ok(StreamFinish::Cancelled);
                }
                return Err(SupervisorError::Internal("キャンセルチャネル異常終了".to_string()));
            }
            res = self.client.post_json_stream(&url, &extra_headers, &body_bytes) => {
                res.map_err(|e| SupervisorError::Backend(format!("OpenAI互換接続エラー: {e}")))?
            }
        };

        if !response.is_success() {
            let status = response.status;
            let text = response.read_all_text().await.unwrap_or_default();
            return Err(SupervisorError::Backend(format!(
                "OpenAI互換 HTTPエラー ({status}): {text}"
            )));
        }

        let mut buffer = String::new();
        let mut partial_tools: BTreeMap<usize, PartialToolCall> = BTreeMap::new();
        let mut finish_reason: Option<String> = None;
        let mut usage: (Option<u64>, Option<u64>, Option<u64>) = (None, None, None);

        'outer: loop {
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
                            buffer.push_str(&String::from_utf8_lossy(&bytes));
                            while let Some(pos) = buffer.find('\n') {
                                let line: String = buffer.drain(..=pos).collect();
                                let trimmed = line.trim();
                                if trimmed.is_empty() || trimmed.starts_with(':') {
                                    continue;
                                }
                                let Some(data) = trimmed.strip_prefix("data:") else {
                                    continue;
                                };
                                let payload = data.trim();
                                if payload == "[DONE]" {
                                    break 'outer;
                                }
                                let chunks = parse_openai_sse_chunk(
                                    payload,
                                    &mut partial_tools,
                                    &mut finish_reason,
                                    &mut usage,
                                )?;
                                for ch in chunks {
                                    tx.send(ch).await.map_err(|e| {
                                        SupervisorError::Internal(format!("チャンク送信失敗: {e}"))
                                    })?;
                                }
                            }
                        }
                        None => break 'outer,
                    }
                }
            }
        }

        if !partial_tools.is_empty() {
            let mapped: Vec<ToolCallRequest> = partial_tools
                .into_values()
                .map(|pt| {
                    let args = serde_json::from_str::<Value>(&pt.arguments_raw)
                        .unwrap_or_else(|_| json!({}));
                    ToolCallRequest {
                        id: pt.id.unwrap_or_else(|| format!("tc_{}", Uuid::new_v4())),
                        name: pt.name,
                        arguments: args,
                    }
                })
                .collect();
            tx.send(StreamChunk::ToolCalls(mapped)).await.map_err(|e| {
                SupervisorError::Internal(format!("tool_calls 送信失敗: {e}"))
            })?;
        }

        tx.send(StreamChunk::Done {
            input_tokens: usage.0,
            output_tokens: usage.1,
            thinking_tokens: usage.2,
            done_reason: finish_reason,
        })
        .await
        .map_err(|e| SupervisorError::Internal(format!("完了通知送信失敗: {e}")))?;

        Ok(StreamFinish::Completed)
    }

    async fn list_loaded_models(&self) -> SupervisorResult<Vec<LoadedModelInfo>> {
        let auth_header = self.api_key.as_ref().map(|k| format!("Bearer {k}"));
        let mut extra_headers: Vec<(&str, &str)> = Vec::new();
        if let Some(ref auth) = auth_header {
            extra_headers.push(("Authorization", auth.as_str()));
        }

        match self.dialect {
            CompatDialect::Generic => Ok(Vec::new()),
            CompatDialect::LlamaCpp => {
                let props_url = format!("{}/props", self.base_url);
                let props_resp = self
                    .client
                    .get_text(&props_url, &extra_headers, Duration::from_secs(3))
                    .await?;
                if !props_resp.is_success() {
                    return Ok(Vec::new());
                }
                let slots_url = format!("{}/slots", self.base_url);
                let slots_body = self
                    .client
                    .get_text(&slots_url, &extra_headers, Duration::from_secs(2))
                    .await
                    .ok()
                    .filter(|r| r.is_success())
                    .map(|r| r.body);
                Ok(parse_llama_cpp_props_and_slots(
                    props_resp.body.trim(),
                    slots_body.as_deref(),
                ))
            }
            CompatDialect::LmStudio => {
                let v0_url = format!("{}/api/v0/models", self.base_url);
                let resp = self
                    .client
                    .get_text(&v0_url, &extra_headers, Duration::from_secs(3))
                    .await?;
                if !resp.is_success() {
                    return Ok(Vec::new());
                }
                let (_, loaded) = parse_lm_studio_v0_models(resp.body.trim())?;
                Ok(loaded)
            }
        }
    }

    async fn list_available_models(&self) -> SupervisorResult<Vec<String>> {
        let auth_header = self.api_key.as_ref().map(|k| format!("Bearer {k}"));
        let mut extra_headers: Vec<(&str, &str)> = Vec::new();
        if let Some(ref auth) = auth_header {
            extra_headers.push(("Authorization", auth.as_str()));
        }

        // LM Studio は /api/v0/models を優先し、非対応時のみ /v1/models へフォールバック
        if self.dialect == CompatDialect::LmStudio {
            let v0_url = format!("{}/api/v0/models", self.base_url);
            if let Ok(resp) = self
                .client
                .get_text(&v0_url, &extra_headers, Duration::from_secs(3))
                .await
            {
                if resp.is_success() {
                    if let Ok((models, _)) = parse_lm_studio_v0_models(resp.body.trim()) {
                        return Ok(models);
                    }
                }
            }
        }

        let url = format!("{}/v1/models", self.base_url);
        let resp = self
            .client
            .get_text(&url, &extra_headers, Duration::from_secs(5))
            .await?;
        if !resp.is_success() {
            return Err(SupervisorError::Backend(format!(
                "OpenAI互換 /v1/models エラー ({}): {}",
                resp.status, resp.body
            )));
        }

        #[derive(Deserialize)]
        struct ModelsResp {
            #[serde(default)]
            data: Vec<ModelItem>,
        }
        #[derive(Deserialize)]
        struct ModelItem {
            id: String,
        }

        let parsed: ModelsResp = serde_json::from_str(resp.body.trim())?;
        Ok(parsed.data.into_iter().map(|m| m.id).collect())
    }

    async fn detect_model_metadata(&self, model: &str) -> DetectedModelMeta {
        if self.dialect != CompatDialect::LmStudio {
            return DetectedModelMeta::default();
        }
        let auth_header = self.api_key.as_ref().map(|k| format!("Bearer {k}"));
        let mut extra_headers: Vec<(&str, &str)> = Vec::new();
        if let Some(ref auth) = auth_header {
            extra_headers.push(("Authorization", auth.as_str()));
        }
        let v0_url = format!("{}/api/v0/models", self.base_url);
        let Ok(resp) = self
            .client
            .get_text(&v0_url, &extra_headers, Duration::from_secs(3))
            .await
        else {
            return DetectedModelMeta::default();
        };
        if !resp.is_success() {
            return DetectedModelMeta::default();
        }
        let Ok(val) = serde_json::from_str::<Value>(resp.body.trim()) else {
            return DetectedModelMeta::default();
        };
        let Some(arr) = val.get("data").and_then(Value::as_array) else {
            return DetectedModelMeta::default();
        };
        for item in arr {
            if item.get("id").and_then(Value::as_str) == Some(model) {
                let quantization_level = item
                    .get("quantization")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let max_context_length = item
                    .get("max_context_length")
                    .and_then(Value::as_u64)
                    .filter(|&v| v > 0);
                return DetectedModelMeta {
                    quantization_level,
                    is_moe: None,
                    active_params: None,
                    detected_think_mode: None,
                    incompatible_reason: None,
                    max_context_length,
                };
            }
        }
        DetectedModelMeta::default()
    }
}

/// `llama-server` の `/props`（および任意 `/slots`）応答からロード済みモデル情報を抽出する
fn parse_llama_cpp_props_and_slots(
    props_json: &str,
    slots_json: Option<&str>,
) -> Vec<LoadedModelInfo> {
    let Ok(val) = serde_json::from_str::<Value>(props_json) else {
        return Vec::new();
    };
    let model_name = val
        .get("model_alias")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            val.get("model_path")
                .and_then(Value::as_str)
                .and_then(|p| p.rsplit(['/', '\\']).next())
                .filter(|s| !s.trim().is_empty())
                .map(ToString::to_string)
        });
    let Some(name) = model_name else {
        return Vec::new();
    };

    let mut n_ctx = val
        .get("default_generation_settings")
        .and_then(|g| g.get("n_ctx"))
        .and_then(Value::as_u64);

    if n_ctx.is_none() {
        if let Some(sj) = slots_json {
            if let Ok(arr) = serde_json::from_str::<Value>(sj) {
                n_ctx = arr
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(|s| s.get("n_ctx"))
                    .and_then(Value::as_u64);
            }
        }
    }

    vec![LoadedModelInfo {
        name,
        size_bytes: 0,
        size_vram_bytes: 0,
        kv_cache_bytes: None,
        context_length: n_ctx,
    }]
}

/// `LM Studio` の `/api/v0/models` 応答から全モデル一覧とロード済みモデル一覧を抽出する
fn parse_lm_studio_v0_models(body: &str) -> SupervisorResult<(Vec<String>, Vec<LoadedModelInfo>)> {
    #[derive(Deserialize)]
    struct LmStudioV0Resp {
        #[serde(default)]
        data: Vec<LmStudioV0Model>,
    }
    #[derive(Deserialize)]
    struct LmStudioV0Model {
        id: String,
        #[serde(default)]
        state: Option<String>,
        #[serde(default)]
        loaded_context_length: Option<u64>,
        #[serde(default)]
        max_context_length: Option<u64>,
    }

    let parsed: LmStudioV0Resp = serde_json::from_str(body)?;
    let mut all_names = Vec::with_capacity(parsed.data.len());
    let mut loaded = Vec::new();
    for m in parsed.data {
        all_names.push(m.id.clone());
        if m.state.as_deref() == Some("loaded") {
            loaded.push(LoadedModelInfo {
                name: m.id,
                size_bytes: 0,
                size_vram_bytes: 0,
                kv_cache_bytes: None,
                context_length: m.loaded_context_length.or(m.max_context_length),
            });
        }
    }
    Ok((all_names, loaded))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai互換sseから思考チャンクと本文とtool_callsとusageを抽出できること() {
        let mut tools = BTreeMap::new();
        let mut finish = None;
        let mut usage = (None, None, None);

        let c1 = parse_openai_sse_chunk(
            r#"{"choices":[{"delta":{"reasoning_content":"step1"}}]}"#,
            &mut tools,
            &mut finish,
            &mut usage,
        )
        .unwrap();
        assert!(matches!(c1.as_slice(), [StreamChunk::ThinkingDelta(s)] if s == "step1"));

        let c2 = parse_openai_sse_chunk(
            r#"{"choices":[{"delta":{"content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":12,"completion_tokens":5}}"#,
            &mut tools,
            &mut finish,
            &mut usage,
        )
        .unwrap();
        assert!(matches!(c2.as_slice(), [StreamChunk::TextDelta(s)] if s == "hello"));
        assert_eq!(finish.as_deref(), Some("stop"));
        assert_eq!(usage.0, Some(12));
        assert_eq!(usage.1, Some(5));
    }

    #[test]
    fn llama_cppのpropsとslotsからロード済みモデルとコンテキスト長を抽出できること() {
        let props = r#"{"model_alias":"qwen3.5-4b-q4","default_generation_settings":{"n_ctx":16384}}"#;
        let loaded = parse_llama_cpp_props_and_slots(props, None);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "qwen3.5-4b-q4");
        assert_eq!(loaded[0].context_length, Some(16384));

        // model_alias 欠落時は model_path のファイル名＋slots の n_ctx を使うこと
        let props2 = r#"{"model_path":"D:\\models\\gemma-2-9b.gguf"}"#;
        let slots2 = r#"[{"id":0,"n_ctx":8192}]"#;
        let loaded2 = parse_llama_cpp_props_and_slots(props2, Some(slots2));
        assert_eq!(loaded2.len(), 1);
        assert_eq!(loaded2[0].name, "gemma-2-9b.gguf");
        assert_eq!(loaded2[0].context_length, Some(8192));
    }

    #[test]
    fn lm_studioのv0モデル一覧からloadedのみ実測ロード済みとして抽出できること() {
        let body = r#"{
            "data": [
                {"id": "qwen2.5-coder-7b", "state": "loaded", "loaded_context_length": 12288, "max_context_length": 32768},
                {"id": "llama-3.1-8b", "state": "not-loaded", "max_context_length": 8192}
            ]
        }"#;
        let (all, loaded) = parse_lm_studio_v0_models(body).unwrap();
        assert_eq!(all, vec!["qwen2.5-coder-7b", "llama-3.1-8b"]);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "qwen2.5-coder-7b");
        assert_eq!(loaded[0].context_length, Some(12288));
    }
}
