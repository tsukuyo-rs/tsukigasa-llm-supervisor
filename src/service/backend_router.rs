//! マルチバックエンドルーター（BackendRouter）
//!
//! モデル識別子の接頭辞（例: `ollama:qwen2.5-coder:3b`, `openai-compat:llama-3.1-8b`）
//! または設定プロファイルの `backend` に応じて適切な `LlmBackend` 実装へルーティングする。

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use tokio::sync::{mpsc, watch};

use crate::boundary::llm::{
    DetectedModelMeta, InferenceRequest, LlmBackend, LoadedModelInfo, StreamChunk, StreamFinish,
};
use crate::error::{SupervisorError, SupervisorResult};

/// 複数 LLM バックエンドを統合ルーティングするアダプタ（初回公開は単一選択運用）
#[derive(Clone)]
pub struct BackendRouter {
    /// 現在選択中のアクティブバックエンド名（動的切替可能）
    active_backend: Arc<RwLock<String>>,
    backends: BTreeMap<String, Arc<dyn LlmBackend>>,
    model_backend_hints: HashMap<String, String>,
}

impl BackendRouter {
    /// 既定バックエンド名を指定してルーターを生成する
    pub fn new(default_backend: impl Into<String>) -> Self {
        Self {
            active_backend: Arc::new(RwLock::new(default_backend.into())),
            backends: BTreeMap::new(),
            model_backend_hints: HashMap::new(),
        }
    }

    /// 現在のアクティブバックエンド名を返す
    pub fn active_backend(&self) -> String {
        self.active_backend
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "ollama".to_string())
    }

    /// アクティブバックエンドを切り替える（登録済みバックエンドのみ許可）
    pub fn set_active_backend(&self, name: &str) -> SupervisorResult<String> {
        let trimmed = name.trim();
        if !self.backends.contains_key(trimmed) {
            return Err(SupervisorError::Validation(format!(
                "未登録のバックエンドは選択できません: {trimmed}"
            )));
        }
        if let Ok(mut guard) = self.active_backend.write() {
            *guard = trimmed.to_string();
        }
        Ok(trimmed.to_string())
    }

    /// 登録済みバックエンド名一覧を返す
    pub fn registered_backends(&self) -> Vec<String> {
        self.backends.keys().cloned().collect()
    }

    /// バックエンド実装を登録する
    pub fn register_backend(&mut self, name: impl Into<String>, backend: Arc<dyn LlmBackend>) {
        self.backends.insert(name.into(), backend);
    }

    /// モデル名からバックエンド名へのヒント（設定プロファイル由来）を登録する
    pub fn register_model_hint(&mut self, model_id: impl Into<String>, backend_name: impl Into<String>) {
        self.model_backend_hints
            .insert(model_id.into(), backend_name.into());
    }

    /// モデル指定文字列を `(バックエンド名, 実モデル名)` に解決する
    ///
    /// `qwen2.5-coder:3b` のようなコロンを含むモデル名を誤分割しないよう、
    /// 登録済みバックエンド名と一致する接頭辞のみをバックエンド指定として解釈する。
    pub fn resolve_target(&self, model_spec: &str) -> (String, String) {
        if let Some((prefix, rest)) = model_spec.split_once(':') {
            if self.backends.contains_key(prefix) && !rest.trim().is_empty() {
                return (prefix.to_string(), rest.to_string());
            }
        }
        if let Some(hint) = self.model_backend_hints.get(model_spec) {
            if self.backends.contains_key(hint) {
                return (hint.clone(), model_spec.to_string());
            }
        }
        (self.active_backend(), model_spec.to_string())
    }

    /// 全登録バックエンドそれぞれの接続可否と利用可能モデル一覧を並列取得する
    pub async fn list_available_models_by_backend(&self) -> Vec<(String, bool, Vec<String>)> {
        let mut join_set = tokio::task::JoinSet::new();
        for (name, backend) in &self.backends {
            let b_name = name.clone();
            let b_ref = backend.clone();
            join_set.spawn(async move {
                match b_ref.list_available_models().await {
                    Ok(models) => (b_name, true, models),
                    Err(_) => (b_name, false, Vec::new()),
                }
            });
        }
        let mut results = Vec::with_capacity(self.backends.len());
        while let Some(joined) = join_set.join_next().await {
            if let Ok(item) = joined {
                results.push(item);
            }
        }
        results.sort_by(|a, b| a.0.cmp(&b.0));
        results
    }

    fn get_backend(&self, name: &str) -> SupervisorResult<&Arc<dyn LlmBackend>> {
        self.backends.get(name).ok_or_else(|| {
            SupervisorError::Validation(format!("未登録のバックエンドです: {name}"))
        })
    }
}

#[async_trait]
impl LlmBackend for BackendRouter {
    fn supports_cancel(&self) -> bool {
        self.backends.values().any(|b| b.supports_cancel())
    }

    async fn chat_stream(
        &self,
        mut request: InferenceRequest,
        tx: mpsc::Sender<StreamChunk>,
        cancel_rx: watch::Receiver<bool>,
    ) -> SupervisorResult<StreamFinish> {
        let (backend_name, real_model) = self.resolve_target(&request.model);
        let backend = self.get_backend(&backend_name)?;
        request.model = real_model;
        backend.chat_stream(request, tx, cancel_rx).await
    }

    async fn list_loaded_models(&self) -> SupervisorResult<Vec<LoadedModelInfo>> {
        // 単一選択方針に従い、現在アクティブなバックエンドのみ実測照会する
        let active = self.active_backend();
        if let Some(backend) = self.backends.get(&active) {
            return backend.list_loaded_models().await;
        }
        Ok(Vec::new())
    }

    async fn list_available_models(&self) -> SupervisorResult<Vec<String>> {
        let mut all = Vec::new();
        for backend in self.backends.values() {
            if let Ok(list) = backend.list_available_models().await {
                all.extend(list);
            }
        }
        Ok(all)
    }

    async fn preload_model(&self, model: &str) -> SupervisorResult<()> {
        let (backend_name, real_model) = self.resolve_target(model);
        let backend = self.get_backend(&backend_name)?;
        backend.preload_model(&real_model).await
    }

    async fn unload_model(&self, model: &str) -> SupervisorResult<()> {
        let (backend_name, real_model) = self.resolve_target(model);
        let backend = self.get_backend(&backend_name)?;
        backend.unload_model(&real_model).await
    }

    async fn detect_thinking_capability(&self, model: &str) -> Option<bool> {
        let (backend_name, real_model) = self.resolve_target(model);
        let backend = self.get_backend(&backend_name).ok()?;
        backend.detect_thinking_capability(&real_model).await
    }

    async fn detect_model_metadata(&self, model: &str) -> DetectedModelMeta {
        let (backend_name, real_model) = self.resolve_target(model);
        match self.get_backend(&backend_name) {
            Ok(backend) => backend.detect_model_metadata(&real_model).await,
            Err(_) => DetectedModelMeta::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyBackend;
    #[async_trait]
    impl LlmBackend for DummyBackend {
        fn supports_cancel(&self) -> bool {
            true
        }
        async fn chat_stream(
            &self,
            _request: InferenceRequest,
            _tx: mpsc::Sender<StreamChunk>,
            _cancel_rx: watch::Receiver<bool>,
        ) -> SupervisorResult<StreamFinish> {
            Ok(StreamFinish::Completed)
        }
    }

    #[test]
    fn 接頭辞ありモデルとコロン含むモデル名が正しくルーティングされること() {
        let mut router = BackendRouter::new("ollama");
        router.register_backend("ollama", Arc::new(DummyBackend));
        router.register_backend("openai-compat", Arc::new(DummyBackend));
        router.register_model_hint("local-vllm-model", "openai-compat");

        assert_eq!(
            router.resolve_target("qwen2.5-coder:3b"),
            ("ollama".to_string(), "qwen2.5-coder:3b".to_string())
        );
        assert_eq!(
            router.resolve_target("ollama:qwen2.5-coder:3b"),
            ("ollama".to_string(), "qwen2.5-coder:3b".to_string())
        );
        assert_eq!(
            router.resolve_target("openai-compat:llama-3.1-8b"),
            ("openai-compat".to_string(), "llama-3.1-8b".to_string())
        );
        assert_eq!(
            router.resolve_target("local-vllm-model"),
            ("openai-compat".to_string(), "local-vllm-model".to_string())
        );
    }

    struct LoadedMockBackend(&'static str);
    #[async_trait]
    impl LlmBackend for LoadedMockBackend {
        fn supports_cancel(&self) -> bool {
            true
        }
        async fn chat_stream(
            &self,
            _request: InferenceRequest,
            _tx: mpsc::Sender<StreamChunk>,
            _cancel_rx: watch::Receiver<bool>,
        ) -> SupervisorResult<StreamFinish> {
            Ok(StreamFinish::Completed)
        }
        async fn list_loaded_models(&self) -> SupervisorResult<Vec<LoadedModelInfo>> {
            Ok(vec![LoadedModelInfo {
                name: self.0.to_string(),
                size_bytes: 0,
                size_vram_bytes: 0,
                kv_cache_bytes: None,
                context_length: Some(8192),
            }])
        }
    }

    #[tokio::test]
    async fn active_backend切替と単一選択ロード照会が機能すること() {
        let mut router = BackendRouter::new("ollama");
        router.register_backend("ollama", Arc::new(LoadedMockBackend("ollama-m")));
        router.register_backend("llama-cpp", Arc::new(LoadedMockBackend("llama-m")));
        router.register_backend("lm-studio", Arc::new(LoadedMockBackend("lms-m")));

        assert_eq!(router.active_backend(), "ollama");
        let l1 = router.list_loaded_models().await.unwrap();
        assert_eq!(l1.len(), 1);
        assert_eq!(l1[0].name, "ollama-m");

        router.set_active_backend("llama-cpp").unwrap();
        assert_eq!(router.active_backend(), "llama-cpp");
        let l2 = router.list_loaded_models().await.unwrap();
        assert_eq!(l2.len(), 1);
        assert_eq!(l2[0].name, "llama-m");

        assert!(router.set_active_backend("unknown-backend").is_err());
    }
}
