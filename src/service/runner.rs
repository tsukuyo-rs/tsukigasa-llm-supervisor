//! 推論ランナー（思考深度変換・入力超過検知・キャンセル連携・length判定・計測）

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::sync::{mpsc, watch, RwLock};

use crate::boundary::llm::{
    ChatMessage, InferenceRequest, LlmBackend, LlmToolSpec, StreamChunk, StreamFinish,
};
use crate::config::SupervisorConfig;
use crate::error::{SupervisorError, SupervisorResult};
use crate::service::arbiter::{Arbiter, ArbiterDecision, ArbiterGrant};
use crate::service::capability::{CapabilityRegistry, ThinkMode};
use crate::service::depth::resolve_system_prompt;
use crate::service::event_publisher::{EventPublisher, SupervisorEvent};
use crate::service::job_manager::{
    ConnectionRoute, JobManager, JobStatus, TruncatedConfidence, TruncatedReason,
};
use crate::service::resource_manager::ResourceManager;

/// 推論ランナーが受け取る実行パラメータ
#[derive(Debug, Clone)]
pub struct RunJobInput {
    pub caller: String,
    pub route: ConnectionRoute,
    pub session_id: String,
    pub model: String,
    pub depth: u8,
    pub prompt: String,
    pub max_tokens: Option<u32>,
    /// コンテキスト長の上書き指定（未指定時はモデルプロファイルまたは既定値）
    pub num_ctx: Option<u64>,
    pub continue_from: Option<String>,
    /// UI 経路限定の自動継続オプション（エージェント経路では常に無効）
    pub auto_continue: bool,
    /// 直前までの会話履歴（`user` / `assistant` ターンのみ有効・最新最大 40 件）
    pub history: Vec<ChatMessage>,
}

/// ユーザーオプションから動的変更可能なジョブ実行・出力量上限
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RunnerLimits {
    /// 1 ジョブの最大実行時間（秒、30..=7200）
    pub max_job_exec_secs: u64,
    /// 1 ジョブの最大出力サイズ（KiB、64..=16384）
    pub max_job_output_kib: usize,
}

impl RunnerLimits {
    /// `SupervisorConfig` から初期上限値を生成する
    pub fn from_config(cfg: &SupervisorConfig) -> Self {
        Self {
            max_job_exec_secs: cfg.max_job_exec_secs,
            max_job_output_kib: (cfg.max_job_output_bytes / 1024).max(64),
        }
    }

    /// 出力サイズ上限をバイト単位で返す
    pub fn max_output_bytes(&self) -> usize {
        self.max_job_output_kib.saturating_mul(1024)
    }

    /// 上下限を検証する
    pub fn validate(&self) -> SupervisorResult<()> {
        if !(30..=7200).contains(&self.max_job_exec_secs) {
            return Err(SupervisorError::Validation(
                "max_job_exec_secs は 30〜7200 秒の範囲で指定してください".to_string(),
            ));
        }
        if !(64..=16384).contains(&self.max_job_output_kib) {
            return Err(SupervisorError::Validation(
                "max_job_output_kib は 64〜16384 KiB（16 MiB）の範囲で指定してください".to_string(),
            ));
        }
        Ok(())
    }
}

/// ユーザーオプションから動的変更可能な実験的リトライ設定
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RetryOptions {
    /// [実験的] 低エントロピー検知時に自動でリトライするか（既定: false）
    pub experimental_auto_retry_on_low_entropy: bool,
    /// [実験的] 低エントロピー自動リトライの最大回数（1〜3、既定: 1）
    pub experimental_auto_retry_max: u32,
}

impl RetryOptions {
    /// `SupervisorConfig` から初期設定を生成する
    pub fn from_config(cfg: &SupervisorConfig) -> Self {
        Self {
            experimental_auto_retry_on_low_entropy: cfg.experimental_auto_retry_on_low_entropy,
            experimental_auto_retry_max: cfg.experimental_auto_retry_max.clamp(1, 3),
        }
    }

    /// 上下限を検証する
    pub fn validate(&self) -> SupervisorResult<()> {
        if !(1..=3).contains(&self.experimental_auto_retry_max) {
            return Err(SupervisorError::Validation(
                "experimental_auto_retry_max は 1〜3 の範囲で指定してください".to_string(),
            ));
        }
        Ok(())
    }
}

/// 低エントロピー（縮退出力・反復ループ）を有界メモリで検知する検出器
#[derive(Debug, Clone)]
pub struct EntropyDetector {
    window: VecDeque<char>,
    window_capacity: usize,
    min_sample_chars: usize,
    warn_threshold: f64,
    check_interval_chars: usize,
    repeat_warn_count: usize,
    chars_since_check: usize,
}

impl EntropyDetector {
    /// 設定値から検出器を生成する
    pub fn from_config(cfg: &SupervisorConfig) -> Self {
        Self::new(
            cfg.entropy_window_chars,
            cfg.entropy_min_sample_chars,
            cfg.entropy_warn_threshold,
            cfg.entropy_check_interval_chars,
            cfg.entropy_repeat_warn_count,
        )
    }

    /// 任意のしきい値で検出器を生成する
    pub fn new(
        window_capacity: usize,
        min_sample_chars: usize,
        warn_threshold: f64,
        check_interval_chars: usize,
        repeat_warn_count: usize,
    ) -> Self {
        Self {
            window: VecDeque::with_capacity(window_capacity.max(64)),
            window_capacity: window_capacity.max(64),
            min_sample_chars: min_sample_chars.max(32),
            warn_threshold,
            check_interval_chars: check_interval_chars.max(1),
            repeat_warn_count: repeat_warn_count.max(3),
            chars_since_check: 0,
        }
    }

    /// 新規テキストをウィンドウへ追加し、検知された場合のみ警告詳細文字列を返す
    pub fn push_and_check(&mut self, delta: &str) -> Option<String> {
        for ch in delta.chars() {
            if self.window.len() >= self.window_capacity {
                self.window.pop_front();
            }
            self.window.push_back(ch);
            self.chars_since_check = self.chars_since_check.saturating_add(1);
        }

        if self.window.len() < self.min_sample_chars
            || self.chars_since_check < self.check_interval_chars
        {
            return None;
        }
        self.chars_since_check = 0;

        let entropy = self.compute_shannon_entropy();
        if entropy < self.warn_threshold {
            return Some(format!(
                "文字エントロピー低下を検知しました ({entropy:.2} bits/char < 閾値 {:.2} bits/char / 直近 {} 文字)",
                self.warn_threshold,
                self.window.len()
            ));
        }

        if let Some((period, reps)) = self.detect_repeated_suffix() {
            return Some(format!(
                "短周期パターンの連続反復を検知しました (周期 {period} 文字 × {reps} 回連続)"
            ));
        }

        None
    }

    /// 現在のウィンドウに対する文字レベル Shannon エントロピー（bits/char）を計算する
    pub fn compute_shannon_entropy(&self) -> f64 {
        let len = self.window.len();
        if len == 0 {
            return 0.0;
        }
        let mut counts: HashMap<char, usize> = HashMap::new();
        for &ch in &self.window {
            *counts.entry(ch).or_insert(0) += 1;
        }
        let total = len as f64;
        let mut h = 0.0;
        for count in counts.values() {
            let p = (*count as f64) / total;
            if p > 0.0 {
                h -= p * p.log2();
            }
        }
        h
    }

    /// 末尾の短周期パターン（2〜48 文字）が連続反復しているかを検査する
    fn detect_repeated_suffix(&self) -> Option<(usize, usize)> {
        let chars: Vec<char> = self.window.iter().copied().collect();
        let n = chars.len();
        let max_period = 48.min(n / self.repeat_warn_count);
        for period in 2..=max_period {
            let mut reps = 1usize;
            while (reps + 1) * period <= n {
                let start_a = n - reps * period;
                let start_b = n - (reps + 1) * period;
                if chars[start_a..start_a + period] == chars[start_b..start_b + period] {
                    reps += 1;
                } else {
                    break;
                }
            }
            if reps >= self.repeat_warn_count {
                // 空白や記号のみのインデント／罫線は誤検知防止のため除外
                let pat = &chars[n - period..n];
                let has_content = pat.iter().any(|c| c.is_alphanumeric() || *c > '\u{3000}');
                if has_content {
                    return Some((period, reps));
                }
            }
        }
        None
    }
}

/// 推論実行をオーケストレーションするランナー
#[derive(Clone)]
pub struct InferenceRunner {
    backend: Arc<dyn LlmBackend>,
    job_manager: JobManager,
    publisher: EventPublisher,
    config: SupervisorConfig,
    arbiter: Arbiter,
    resource_manager: ResourceManager,
    capability: CapabilityRegistry,
    limits: Arc<RwLock<RunnerLimits>>,
    retry_options: Arc<RwLock<RetryOptions>>,
}

impl InferenceRunner {
    /// ランナーを生成する
    pub fn new(
        backend: Arc<dyn LlmBackend>,
        job_manager: JobManager,
        publisher: EventPublisher,
        config: SupervisorConfig,
        arbiter: Arbiter,
        resource_manager: ResourceManager,
    ) -> Self {
        let capability = CapabilityRegistry::new(config.clone());
        let limits = Arc::new(RwLock::new(RunnerLimits::from_config(&config)));
        let retry_options = Arc::new(RwLock::new(RetryOptions::from_config(&config)));
        Self {
            backend,
            job_manager,
            publisher,
            config,
            arbiter,
            resource_manager,
            capability,
            limits,
            retry_options,
        }
    }

    /// 現在の実験的リトライ設定を取得する
    pub async fn get_retry_options(&self) -> RetryOptions {
        *self.retry_options.read().await
    }

    /// 実験的リトライ設定を検証して動的更新する
    pub async fn set_retry_options(
        &self,
        experimental_auto_retry_on_low_entropy: Option<bool>,
        experimental_auto_retry_max: Option<u32>,
    ) -> SupervisorResult<RetryOptions> {
        let mut guard = self.retry_options.write().await;
        let mut next = *guard;
        if let Some(v) = experimental_auto_retry_on_low_entropy {
            next.experimental_auto_retry_on_low_entropy = v;
        }
        if let Some(v) = experimental_auto_retry_max {
            next.experimental_auto_retry_max = v;
        }
        next.validate()?;
        *guard = next;
        Ok(next)
    }

    /// 現在のジョブ実行・出力上限を取得する
    pub async fn get_limits(&self) -> RunnerLimits {
        *self.limits.read().await
    }

    /// ジョブ実行・出力上限を検証して動的更新する
    pub async fn set_limits(
        &self,
        max_job_exec_secs: Option<u64>,
        max_job_output_kib: Option<usize>,
    ) -> SupervisorResult<RunnerLimits> {
        let mut guard = self.limits.write().await;
        let mut next = *guard;
        if let Some(v) = max_job_exec_secs {
            next.max_job_exec_secs = v;
        }
        if let Some(v) = max_job_output_kib {
            next.max_job_output_kib = v;
        }
        next.validate()?;
        *guard = next;
        Ok(next)
    }

    /// 外部共有された `CapabilityRegistry` を差し込む（VirtualMCP `list_models` と自動検出結果を共有）
    pub fn with_capability(mut self, capability: CapabilityRegistry) -> Self {
        self.capability = capability;
        self
    }

    /// バックエンドがキャンセルに対応しているか返す
    pub fn backend_supports_cancel(&self) -> bool {
        self.backend.supports_cancel()
    }

    /// ジョブを登録（`submitted` fsync）して即時 `working_id` を返し、バックグラウンドで推論を実行する
    pub async fn submit_and_spawn(&self, input: RunJobInput) -> SupervisorResult<String> {
        let (effective_model, effective_depth, effective_prompt, continued_from, continue_count) =
            if let Some(ref src_id) = input.continue_from {
                let seed = self
                    .job_manager
                    .prepare_continue_seed(
                        src_id,
                        input.route,
                        &input.session_id,
                        &input.caller,
                        &input.prompt,
                    )
                    .await?;
                (
                    seed.model,
                    seed.depth,
                    seed.combined_prompt,
                    Some(seed.continued_from_id),
                    seed.next_continue_count,
                )
            } else {
                (
                    input.model.clone(),
                    input.depth,
                    input.prompt.clone(),
                    None,
                    0,
                )
            };

        let system_prompt = resolve_system_prompt(effective_depth)?.to_string();
        if let Some(ctx) = input.num_ctx {
            if ctx < 512 {
                return Err(crate::error::SupervisorError::Validation(
                    "num_ctx は 512 以上を指定してください".to_string(),
                ));
            }
        }
        let explicit_num_ctx = input.num_ctx;

        let (working_id, cancel_rx) = self
            .job_manager
            .create_job(
                input.caller.clone(),
                input.route,
                input.session_id.clone(),
                effective_model.clone(),
                effective_depth,
                effective_prompt.clone(),
                continued_from,
                continue_count,
            )
            .await?;

        let mut queued_ev = SupervisorEvent::basic(
            "queued",
            &working_id,
            JobStatus::Queued,
            &effective_model,
            effective_depth,
        );
        queued_ev.elapsed_ms = Some(0);
        self.publisher.publish(queued_ev);

        let decision_rx = self
            .arbiter
            .enqueue(
                working_id.clone(),
                input.route,
                effective_model.clone(),
                effective_depth,
                cancel_rx.clone(),
            )
            .await;

        let runner = self.clone();
        let wid = working_id.clone();
        let max_tokens = input.max_tokens;
        let route = input.route;
        let auto_continue = input.auto_continue && route == ConnectionRoute::Ui;
        let history = input.history;
        tokio::spawn(async move {
            match decision_rx.await {
                Ok(ArbiterDecision::Granted(grant)) => {
                    runner
                        .execute_job(
                            wid,
                            route,
                            effective_model,
                            effective_depth,
                            system_prompt,
                            history,
                            effective_prompt,
                            max_tokens,
                            explicit_num_ctx,
                            auto_continue,
                            cancel_rx,
                            grant,
                        )
                        .await;
                }
                Ok(ArbiterDecision::Cancelled) => {
                    let _ = runner.job_manager.mark_cancelled(&wid).await;
                    runner.publisher.publish(SupervisorEvent::basic(
                        "cancelled",
                        &wid,
                        JobStatus::Cancelled,
                        &effective_model,
                        effective_depth,
                    ));
                }
                Ok(ArbiterDecision::TimedOut) => {
                    runner
                        .fail_job(
                            &wid,
                            &effective_model,
                            effective_depth,
                            "queue_wait_timeout: 調停キューの待機タイムアウトを超過しました".to_string(),
                            "queue_wait_timeout",
                            None,
                            0,
                            0,
                        )
                        .await;
                }
                Err(_) => {
                    runner
                        .fail_job(
                            &wid,
                            &effective_model,
                            effective_depth,
                            "arbiter_closed: 調停ディスパッチャが停止しました".to_string(),
                            "arbiter_closed",
                            None,
                            0,
                            0,
                        )
                        .await;
                }
            }
        });

        Ok(working_id)
    }

    /// バックグラウンドタスクとしてストリーミング推論（Tool Calling 反復ループ・スタール検知含む）を実行する
    #[allow(clippy::too_many_arguments)]
    async fn execute_job(
        &self,
        working_id: String,
        route: ConnectionRoute,
        model: String,
        depth: u8,
        system_prompt: String,
        history: Vec<ChatMessage>,
        user_prompt: String,
        max_tokens: Option<u32>,
        explicit_num_ctx: Option<u64>,
        auto_continue: bool,
        cancel_rx: watch::Receiver<bool>,
        _grant: ArbiterGrant,
    ) {
        if self.job_manager.mark_preparing(&working_id).await.is_err() {
            return;
        }
        self.publisher.publish(SupervisorEvent::basic(
            "preparing",
            &working_id,
            JobStatus::Preparing,
            &model,
            depth,
        ));

        let mut messages = vec![ChatMessage {
            role: "system".to_string(),
            content: system_prompt,
            tool_calls: None,
            tool_call_id: None,
            tool_name: None,
        }];
        // 有効な会話履歴（user / assistant のみ、非空、最新最大 40 ターン）を先頭へ組み込む
        let valid_history: Vec<ChatMessage> = history
            .into_iter()
            .filter(|m| {
                (m.role == "user" || m.role == "assistant") && !m.content.trim().is_empty()
            })
            .collect();
        let skip = valid_history.len().saturating_sub(40);
        for h in valid_history.into_iter().skip(skip) {
            messages.push(ChatMessage {
                role: h.role,
                content: h.content,
                tool_calls: None,
                tool_call_id: None,
                tool_name: None,
            });
        }
        messages.push(ChatMessage {
            role: "user".to_string(),
            content: user_prompt,
            tool_calls: None,
            tool_call_id: None,
            tool_name: None,
        });

        let estimated_input = estimate_messages_tokens(&messages, &[]);
        let (default_ctx, auto_expand) = self.resource_manager.get_ctx_options();
        let loaded_ctx = self.resource_manager.loaded_context_length_for(&model).await;
        let model_max_ctx = self.capability.max_context_length_for(&model);
        let output_reserve = max_tokens.map(u64::from).unwrap_or(2048).clamp(512, 8192);
        let requested_num_ctx = resolve_target_num_ctx(
            explicit_num_ctx,
            default_ctx,
            auto_expand,
            estimated_input,
            output_reserve,
            loaded_ctx,
            model_max_ctx,
        );

        // ResourceManager により安全な num_ctx を自動決定する
        let alloc = self
            .resource_manager
            .plan_allocation(&model, requested_num_ctx)
            .await;
        let num_ctx = alloc.effective_num_ctx;
        if let Some(warn_msg) = alloc.warning {
            let mut warn_ev = SupervisorEvent::basic(
                "warning",
                &working_id,
                JobStatus::Preparing,
                &model,
                depth,
            );
            warn_ev.warning = Some(warn_msg);
            self.publisher.publish(warn_ev);
        }
        self.resource_manager.record_used_model(&model).await;

        let safe_limit = ((num_ctx as f64) * self.config.input_token_safety_ratio) as u64;

        // 送信前の概算入力トークンチェック（黙示切り捨て防止・縮小後未達の明示区別）
        if estimated_input > safe_limit {
            let (err_code, err_msg) = if num_ctx < requested_num_ctx {
                (
                    "input_too_long_after_shrink",
                    format!(
                        "input_too_long_after_shrink: VRAM予算により num_ctx が {requested_num_ctx}→{num_ctx} へ自動縮小されましたが、概算入力トークン数（{estimated_input}）が縮小後の安全上限（{safe_limit}）を超過しているため実行できません"
                    ),
                )
            } else {
                (
                    "input_too_long",
                    format!(
                        "input_too_long: 概算入力トークン数（{estimated_input}）が安全上限（{safe_limit} / num_ctx={num_ctx}）を超過しています"
                    ),
                )
            };
            self.fail_job(&working_id, &model, depth, err_msg, err_code, None, 0, 0)
                .await;
            return;
        }

        if *cancel_rx.borrow() {
            let _ = self.job_manager.mark_cancelled(&working_id).await;
            self.publisher.publish(SupervisorEvent::basic(
                "cancelled",
                &working_id,
                JobStatus::Cancelled,
                &model,
                depth,
            ));
            return;
        }

        if self.job_manager.mark_running(&working_id).await.is_err() {
            return;
        }

        let started_at = Instant::now();
        let mut run_ev = SupervisorEvent::basic(
            "running",
            &working_id,
            JobStatus::Running,
            &model,
            depth,
        );
        run_ev.elapsed_ms = Some(0);
        self.publisher.publish(run_ev);

        let mut combined_result = String::new();
        let mut combined_thinking = String::new();
        let mut ttft_ms: Option<u64> = None;
        let mut first_token_at: Option<Instant> = None;
        let mut total_chunk_count: u64 = 0;
        let mut accumulated_output_tokens: u64 = 0;
        let mut last_input_tokens: Option<u64>;
        let mut last_thinking_tokens: Option<u64>;
        let mut last_done_reason: Option<String>;
        let mut auto_continue_count: u32 = 0;
        let mut auto_retry_count: u32 = 0;
        // 未登録モデルのみバックエンド境界経由で思考対応可否を自動検出（Ollama は /api/show を使用）
        if !self.capability.has_known_think_mode(&model) {
            if let Some(supports_think) = self.backend.detect_thinking_capability(&model).await {
                let mode = if supports_think {
                    ThinkMode::Bool
                } else {
                    ThinkMode::None
                };
                self.capability.record_detected_think_mode(&model, mode);
            }
        }
        let think_setting = self.capability.think_setting_for(&model, depth);

        loop {
            // 反復ごとの入力トークン上限チェック
            let est = estimate_messages_tokens(&messages, &[]);
            if est > safe_limit {
                self.fail_job(
                    &working_id,
                    &model,
                    depth,
                    format!(
                        "input_too_long: 概算入力トークン数（{est}）が安全上限（{safe_limit} / num_ctx={num_ctx}）を超過しました"
                    ),
                    "input_too_long",
                    ttft_ms,
                    total_chunk_count,
                    started_at.elapsed().as_millis() as u64,
                )
                .await;
                return;
            }

            if *cancel_rx.borrow() {
                self.cancel_running_job(&working_id, &model, depth, started_at)
                    .await;
                return;
            }

            // 未ロードモデルへの推論開始時はロード中（オレンジ帯）を即時通知し、初回トークン到着または終了時に解除する
            let mut marked_auto_loading = false;
            if !self.resource_manager.is_model_loaded(&model).await {
                self.resource_manager.set_activity("loading").await;
                marked_auto_loading = true;
            }

            let (tx, mut rx) = mpsc::channel::<StreamChunk>(128);
            let backend = Arc::clone(&self.backend);
            let req = InferenceRequest {
                model: model.clone(),
                messages: messages.clone(),
                tools: Vec::new(),
                max_tokens,
                num_ctx: Some(num_ctx),
                think_setting: think_setting.clone(),
            };
            let cancel_clone = cancel_rx.clone();
            let backend_handle =
                tokio::spawn(async move { backend.chat_stream(req, tx, cancel_clone).await });

            let mut iter_text = String::new();
            let mut iter_chunk_count: u64 = 0;
            let mut iter_input_tokens: Option<u64> = None;
            let mut iter_output_tokens: Option<u64> = None;
            let mut iter_thinking_tokens: Option<u64> = None;
            let mut iter_done_reason: Option<String> = None;

            // スタール検知・低速警告用トラッカー（ツール実行中は本ループ外のため自動抑止）
            let mut last_activity_at = Instant::now();
            let mut prefill_warned = false;
            let mut gen_warned = false;
            let mut gen_err_warned = false;
            let mut slow_since: Option<Instant> = None;
            let mut slow_warned = false;
            let mut thinking_started_at: Option<Instant> = None;
            let mut thinking_limit_warned = false;

            let limits = *self.limits.read().await;
            let retry_opts = *self.retry_options.read().await;
            let max_output_bytes = limits.max_output_bytes();
            let mut limit_exceeded: Option<(&'static str, String)> = None;
            let mut entropy_detector = EntropyDetector::from_config(&self.config);
            let mut entropy_warned = false;
            let mut auto_retry_triggered = false;

            loop {
                if started_at.elapsed().as_secs() >= limits.max_job_exec_secs {
                    limit_exceeded = Some((
                        "job_exec_timeout",
                        format!(
                            "job_exec_timeout: ジョブ実行時間が上限（{} 秒）を超過したため打ち切りました",
                            limits.max_job_exec_secs
                        ),
                    ));
                    break;
                }
                match tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
                    Ok(Some(chunk)) => {
                        last_activity_at = Instant::now();
                        gen_warned = false;
                        gen_err_warned = false;

                        match chunk {
                            StreamChunk::ThinkingDelta(delta) => {
                                if marked_auto_loading {
                                    self.resource_manager.set_activity("idle").await;
                                    marked_auto_loading = false;
                                }
                                // 実際に思考チャンクを受信したモデルは次回以降 think 制御対象として自動登録
                                if !self.capability.has_known_think_mode(&model) {
                                    self.capability
                                        .record_detected_think_mode(&model, ThinkMode::Bool);
                                }
                                let now = Instant::now();
                                if ttft_ms.is_none() {
                                    ttft_ms = Some(started_at.elapsed().as_millis() as u64);
                                    first_token_at = Some(now);
                                }
                                iter_chunk_count = iter_chunk_count.saturating_add(1);
                                total_chunk_count = total_chunk_count.saturating_add(1);
                                combined_thinking.push_str(&delta);

                                let tps = compute_tokens_per_sec(first_token_at, total_chunk_count);
                                let elapsed_ms = started_at.elapsed().as_millis() as u64;

                                let t_start = *thinking_started_at.get_or_insert(now);
                                if !thinking_limit_warned
                                    && t_start.elapsed().as_secs() >= self.config.thinking_max_secs
                                {
                                    thinking_limit_warned = true;
                                    let mut w = SupervisorEvent::basic(
                                        "warning",
                                        &working_id,
                                        JobStatus::Running,
                                        &model,
                                        depth,
                                    );
                                    w.warning = Some(format!(
                                        "thinking_limit_warning: 思考継続時間が上限（{} 秒）に達しました",
                                        self.config.thinking_max_secs
                                    ));
                                    self.publisher.publish(w);
                                }
                                let mut th_ev = SupervisorEvent::basic(
                                    "thinking",
                                    &working_id,
                                    JobStatus::Running,
                                    &model,
                                    depth,
                                );
                                let delta_for_entropy = delta.clone();
                                th_ev.thinking_delta = Some(delta);
                                th_ev.ttft_ms = ttft_ms;
                                th_ev.tokens_per_sec = tps;
                                th_ev.output_tokens = Some(total_chunk_count);
                                th_ev.elapsed_ms = Some(elapsed_ms);
                                self.publisher.publish(th_ev);

                                if !entropy_warned {
                                    if let Some(detail) = entropy_detector.push_and_check(&delta_for_entropy) {
                                        entropy_warned = true;
                                        let can_retry = retry_opts.experimental_auto_retry_on_low_entropy
                                            && auto_retry_count < retry_opts.experimental_auto_retry_max;
                                        let mut w = SupervisorEvent::basic(
                                            "warning",
                                            &working_id,
                                            JobStatus::Running,
                                            &model,
                                            depth,
                                        );
                                        if can_retry {
                                            auto_retry_count = auto_retry_count.saturating_add(1);
                                            w.warning = Some(format!(
                                                "low_entropy_warning: [実験的自動リトライ {}/{}] 思考出力で{detail}",
                                                auto_retry_count,
                                                retry_opts.experimental_auto_retry_max
                                            ));
                                            self.publisher.publish(w);
                                            auto_retry_triggered = true;
                                            break;
                                        }
                                        w.warning = Some(format!(
                                            "low_entropy_warning: 思考出力で{detail}"
                                        ));
                                        self.publisher.publish(w);
                                    }
                                }
                            }
                            StreamChunk::TextDelta(delta) => {
                                if marked_auto_loading {
                                    self.resource_manager.set_activity("idle").await;
                                    marked_auto_loading = false;
                                }
                                let now = Instant::now();
                                if ttft_ms.is_none() {
                                    ttft_ms = Some(started_at.elapsed().as_millis() as u64);
                                    first_token_at = Some(now);
                                }
                                iter_chunk_count = iter_chunk_count.saturating_add(1);
                                total_chunk_count = total_chunk_count.saturating_add(1);
                                iter_text.push_str(&delta);
                                combined_result.push_str(&delta);

                                let tps = compute_tokens_per_sec(first_token_at, total_chunk_count);
                                let elapsed_ms = started_at.elapsed().as_millis() as u64;

                                // 低速警告（tokens/s < 閾値 が一定秒数継続）
                                if let Some(speed) = tps {
                                    if speed < self.config.slow_tps_threshold {
                                        let since = *slow_since.get_or_insert(now);
                                        if !slow_warned
                                            && since.elapsed().as_secs()
                                                >= self.config.slow_tps_duration_secs
                                        {
                                            slow_warned = true;
                                            let mut w = SupervisorEvent::basic(
                                                "warning",
                                                &working_id,
                                                JobStatus::Running,
                                                &model,
                                                depth,
                                            );
                                            w.warning = Some(format!(
                                                "low_speed: 生成速度（{speed:.2} tokens/s）が閾値（{:.1} tokens/s）未満で {} 秒以上継続しています",
                                                self.config.slow_tps_threshold,
                                                self.config.slow_tps_duration_secs
                                            ));
                                            self.publisher.publish(w);
                                        }
                                    } else {
                                        slow_since = None;
                                    }
                                }

                                let mut chunk_ev = SupervisorEvent::basic(
                                    "chunk",
                                    &working_id,
                                    JobStatus::Running,
                                    &model,
                                    depth,
                                );
                                let delta_for_entropy = delta.clone();
                                chunk_ev.delta = Some(delta);
                                chunk_ev.ttft_ms = ttft_ms;
                                chunk_ev.tokens_per_sec = tps;
                                chunk_ev.output_tokens = Some(total_chunk_count);
                                chunk_ev.elapsed_ms = Some(elapsed_ms);
                                self.publisher.publish(chunk_ev);
                                if combined_result.len().saturating_add(combined_thinking.len())
                                    > max_output_bytes
                                {
                                    limit_exceeded = Some((
                                        "job_output_limit",
                                        format!(
                                            "job_output_limit: ジョブ出力サイズが上限（{} KiB）を超過したため打ち切りました",
                                            limits.max_job_output_kib
                                        ),
                                    ));
                                    break;
                                }
                                if !entropy_warned {
                                    if let Some(detail) = entropy_detector.push_and_check(&delta_for_entropy) {
                                        entropy_warned = true;
                                        let can_retry = retry_opts.experimental_auto_retry_on_low_entropy
                                            && auto_retry_count < retry_opts.experimental_auto_retry_max;
                                        let mut w = SupervisorEvent::basic(
                                            "warning",
                                            &working_id,
                                            JobStatus::Running,
                                            &model,
                                            depth,
                                        );
                                        if can_retry {
                                            auto_retry_count = auto_retry_count.saturating_add(1);
                                            w.warning = Some(format!(
                                                "low_entropy_warning: [実験的自動リトライ {}/{}] {detail}",
                                                auto_retry_count,
                                                retry_opts.experimental_auto_retry_max
                                            ));
                                            self.publisher.publish(w);
                                            auto_retry_triggered = true;
                                            break;
                                        }
                                        w.warning = Some(format!(
                                            "low_entropy_warning: {detail}"
                                        ));
                                        self.publisher.publish(w);
                                    }
                                }
                            }
                            StreamChunk::ToolCalls(_) => {
                                // Phase 6a: スーパーバイザー内でのツール実行は廃止（責務外）のため無視する
                            }
                            StreamChunk::Done {
                                input_tokens,
                                output_tokens,
                                thinking_tokens,
                                done_reason,
                            } => {
                                iter_input_tokens = input_tokens;
                                iter_output_tokens = output_tokens;
                                iter_thinking_tokens = thinking_tokens;
                                iter_done_reason = done_reason;
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(_) => {
                        let idle_secs = last_activity_at.elapsed().as_secs();
                        if first_token_at.is_none() {
                            if !prefill_warned && idle_secs >= self.config.stall_prefill_warn_secs {
                                prefill_warned = true;
                                let mut w = SupervisorEvent::basic(
                                    "warning",
                                    &working_id,
                                    JobStatus::Running,
                                    &model,
                                    depth,
                                );
                                w.warning = Some(format!(
                                    "stall_prefill_warning: ロード・prefill 中の無通信が {} 秒に達しました",
                                    idle_secs
                                ));
                                self.publisher.publish(w);
                            }
                        } else {
                            if !gen_warned && idle_secs >= self.config.stall_gen_warn_secs {
                                gen_warned = true;
                                let mut w = SupervisorEvent::basic(
                                    "warning",
                                    &working_id,
                                    JobStatus::Running,
                                    &model,
                                    depth,
                                );
                                w.warning = Some(format!(
                                    "stall_generation_warning: 生成中の無通信が {} 秒に達しました",
                                    idle_secs
                                ));
                                self.publisher.publish(w);
                            }
                            if !gen_err_warned && idle_secs >= self.config.stall_gen_error_secs {
                                gen_err_warned = true;
                                let mut w = SupervisorEvent::basic(
                                    "warning",
                                    &working_id,
                                    JobStatus::Running,
                                    &model,
                                    depth,
                                );
                                w.warning = Some(format!(
                                    "stall_error_candidate: 生成中の無通信が {} 秒に達しました（ハング候補）",
                                    idle_secs
                                ));
                                self.publisher.publish(w);
                            }
                        }
                    }
                }
            }

            if marked_auto_loading {
                self.resource_manager.set_activity("idle").await;
            }

            if auto_retry_triggered {
                backend_handle.abort();
                combined_result.clear();
                combined_thinking.clear();
                ttft_ms = None;
                first_token_at = None;
                total_chunk_count = 0;
                accumulated_output_tokens = 0;
                continue;
            }

            if let Some((code, msg)) = limit_exceeded {
                backend_handle.abort();
                self.fail_job(
                    &working_id,
                    &model,
                    depth,
                    msg,
                    code,
                    ttft_ms,
                    total_chunk_count,
                    started_at.elapsed().as_millis() as u64,
                )
                .await;
                return;
            }

            match backend_handle.await {
                Ok(Ok(StreamFinish::Cancelled)) => {
                    self.cancel_running_job(&working_id, &model, depth, started_at)
                        .await;
                    return;
                }
                Ok(Ok(StreamFinish::Completed)) => {}
                Ok(Err(e)) => {
                    self.fail_job(
                        &working_id,
                        &model,
                        depth,
                        e.to_string(),
                        "backend_error",
                        ttft_ms,
                        total_chunk_count,
                        started_at.elapsed().as_millis() as u64,
                    )
                    .await;
                    return;
                }
                Err(join_err) => {
                    self.fail_job(
                        &working_id,
                        &model,
                        depth,
                        format!("推論タスクが異常終了しました: {join_err}"),
                        "task_panic",
                        ttft_ms,
                        total_chunk_count,
                        started_at.elapsed().as_millis() as u64,
                    )
                    .await;
                    return;
                }
            }

            accumulated_output_tokens =
                accumulated_output_tokens.saturating_add(iter_output_tokens.unwrap_or(iter_chunk_count));
            last_input_tokens = iter_input_tokens;
            last_thinking_tokens = iter_thinking_tokens;
            last_done_reason = iter_done_reason;

            // 事後入力トークン近傍警告
            if let Some(in_tok) = last_input_tokens {
                if in_tok >= ((num_ctx as f64) * 0.95) as u64 {
                    let mut warn_ev = SupervisorEvent::basic(
                        "warning",
                        &working_id,
                        JobStatus::Running,
                        &model,
                        depth,
                    );
                    warn_ev.warning = Some(format!(
                        "実測入力トークン数（{in_tok}）が num_ctx（{num_ctx}）に近いため、切り捨ての可能性があります"
                    ));
                    self.publisher.publish(warn_ev);
                }
            }

            // UI 限定 Auto-Continue 判定、または推論完了
            if route == ConnectionRoute::Ui
                && auto_continue
                && last_done_reason.as_deref() == Some("length")
                && !iter_text.trim().is_empty()
                && auto_continue_count < self.config.ui_max_auto_continue
            {
                auto_continue_count = auto_continue_count.saturating_add(1);
                messages.push(ChatMessage {
                    role: "assistant".to_string(),
                    content: iter_text,
                    tool_calls: None,
                    tool_call_id: None,
                    tool_name: None,
                });
                messages.push(ChatMessage {
                    role: "user".to_string(),
                    content: "途中で出力が途切れました。直前の続きから重複なく生成を続けてください。".to_string(),
                    tool_calls: None,
                    tool_call_id: None,
                    tool_name: None,
                });
                continue;
            }
            break;
        }

        let final_tps = compute_tokens_per_sec(first_token_at, accumulated_output_tokens);
        let elapsed_ms = started_at.elapsed().as_millis() as u64;

        let truncated_info = if last_done_reason.as_deref() == Some("length") {
            Some(classify_truncated_reason(
                max_tokens,
                num_ctx,
                last_input_tokens,
                accumulated_output_tokens,
                last_thinking_tokens,
                combined_result.trim().is_empty(),
            ))
        } else {
            None
        };

        if !combined_thinking.is_empty() {
            self.job_manager
                .set_thinking(&working_id, combined_thinking)
                .await;
        }

        match self
            .job_manager
            .mark_finished(
                &working_id,
                combined_result,
                ttft_ms,
                final_tps,
                last_input_tokens,
                Some(accumulated_output_tokens),
                truncated_info,
            )
            .await
        {
            Ok(final_status) => {
                let event_type = if final_status == JobStatus::Truncated {
                    "truncated"
                } else {
                    "completed"
                };
                let mut ev =
                    SupervisorEvent::basic(event_type, &working_id, final_status, model, depth);
                ev.ttft_ms = ttft_ms;
                ev.tokens_per_sec = final_tps;
                ev.output_tokens = Some(accumulated_output_tokens);
                ev.input_tokens = last_input_tokens;
                ev.elapsed_ms = Some(elapsed_ms);
                if let Some((reason, conf)) = truncated_info {
                    ev.truncated_reason = Some(reason);
                    ev.truncated_reason_confidence = Some(conf);
                }
                self.publisher.publish(ev);
                self.job_manager
                    .append_transcript_if_enabled(&working_id)
                    .await;
            }
            Err(e) => {
                eprintln!("[ERROR] 完了状態更新に失敗 working_id={working_id} error={e}");
            }
        }
    }

    async fn cancel_running_job(
        &self,
        working_id: &str,
        model: &str,
        depth: u8,
        started_at: Instant,
    ) {
        let _ = self.job_manager.mark_cancelled(working_id).await;
        let mut ev = SupervisorEvent::basic(
            "cancelled",
            working_id,
            JobStatus::Cancelled,
            model,
            depth,
        );
        ev.elapsed_ms = Some(started_at.elapsed().as_millis() as u64);
        self.publisher.publish(ev);
        self.job_manager
            .append_transcript_if_enabled(working_id)
            .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn fail_job(
        &self,
        working_id: &str,
        model: &str,
        depth: u8,
        err_msg: String,
        reason_code: &str,
        ttft_ms: Option<u64>,
        output_tokens: u64,
        elapsed_ms: u64,
    ) {
        let _ = self
            .job_manager
            .mark_failed(working_id, err_msg.clone(), reason_code)
            .await;
        let mut ev = SupervisorEvent::basic("failed", working_id, JobStatus::Failed, model, depth);
        ev.ttft_ms = ttft_ms;
        ev.output_tokens = Some(output_tokens);
        ev.elapsed_ms = Some(elapsed_ms);
        ev.error = Some(err_msg);
        self.publisher.publish(ev);
        self.job_manager
            .append_transcript_if_enabled(working_id)
            .await;
    }
}

/// 初回トークン受信時刻からの生成速度（tokens/s）を計算する
///
/// 1トークン目の瞬間的な極端値を避けるため、2トークン以上かつ 10ms 以上経過後のみ算出する。
pub fn compute_tokens_per_sec(first_token_at: Option<Instant>, tokens: u64) -> Option<f64> {
    if tokens < 2 {
        return None;
    }
    let start = first_token_at?;
    let secs = start.elapsed().as_secs_f64();
    if secs < 0.01 {
        return None;
    }
    Some(tokens as f64 / secs)
}

/// 簡易トークン数見積もり（ASCII は約4文字=1トークン、非ASCII は1文字≒1.5トークン）
pub fn estimate_tokens(text: &str) -> u64 {
    let mut ascii_chars = 0u64;
    let mut non_ascii_chars = 0u64;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_chars += 1;
        } else {
            non_ascii_chars += 1;
        }
    }
    let ascii_est = (ascii_chars + 3) / 4;
    let non_ascii_est = (non_ascii_chars * 3 + 1) / 2;
    ascii_est + non_ascii_est
}

/// 会話履歴とツール定義全体の概算入力トークン数を算出する
pub fn estimate_messages_tokens(messages: &[ChatMessage], tools: &[LlmToolSpec]) -> u64 {
    let mut total = 0u64;
    for msg in messages {
        total = total.saturating_add(estimate_tokens(&msg.content));
        if let Some(ref calls) = msg.tool_calls {
            for c in calls {
                total = total.saturating_add(estimate_tokens(&c.name));
                total = total.saturating_add(estimate_tokens(&c.arguments.to_string()));
            }
        }
    }
    for t in tools {
        total = total.saturating_add(estimate_tokens(&t.name));
        total = total.saturating_add(estimate_tokens(&t.description));
        total = total.saturating_add(estimate_tokens(&t.parameters.to_string()));
    }
    total
}

/// 要求・既定値・入力概算・ロード済み実測長・モデル最大長から最適な目標 `num_ctx` を算出する
///
/// - 段階バケット（`4096` / `8192` / `16384` / `32768` / `65536` / `131072` / `262144`）へ切り上げ
/// - 縮小方向での無駄な再起動を防止（ロード済み `loaded_ctx >= target` なら再利用）
/// - モデル最大長 `model_max_ctx` が判明している場合は必ずそれ以下へクランプ
pub fn resolve_target_num_ctx(
    explicit_num_ctx: Option<u64>,
    default_num_ctx: u64,
    auto_ctx_expand: bool,
    estimated_input_tokens: u64,
    output_reserve_tokens: u64,
    loaded_ctx: Option<u64>,
    model_max_ctx: Option<u64>,
) -> u64 {
    const BUCKETS: [u64; 7] = [4096, 8192, 16384, 32768, 65536, 131072, 262144];
    let mut target = explicit_num_ctx.unwrap_or_else(|| default_num_ctx.max(1024));

    if explicit_num_ctx.is_none() && auto_ctx_expand {
        let needed = estimated_input_tokens
            .saturating_add(output_reserve_tokens)
            .saturating_add(256);
        if needed > target {
            let bucketed = BUCKETS
                .iter()
                .copied()
                .find(|&b| b >= needed)
                .unwrap_or(262_144);
            target = target.max(bucketed);
        }
    }

    // 縮小再起動の防止: 明示指定がなくロード済み ctx が十分大きい場合はそのまま維持
    if explicit_num_ctx.is_none() {
        if let Some(cur) = loaded_ctx {
            if cur >= target {
                target = cur;
            }
        }
    }

    // モデル最大コンテキスト長で安全クランプ
    if let Some(max_c) = model_max_ctx {
        if max_c >= 512 {
            target = target.min(max_c);
        }
    }

    target.max(512)
}

/// `done_reason: "length"` の原因と確度を判定する
pub fn classify_truncated_reason(
    max_tokens: Option<u32>,
    num_ctx: u64,
    input_tokens: Option<u64>,
    output_tokens: u64,
    thinking_tokens: Option<u64>,
    result_empty: bool,
) -> (TruncatedReason, TruncatedConfidence) {
    if result_empty {
        if let Some(tt) = thinking_tokens {
            if tt > 0 {
                return (TruncatedReason::ThinkingOnly, TruncatedConfidence::Confirmed);
            }
        }
        return (TruncatedReason::ThinkingOnly, TruncatedConfidence::Estimated);
    }

    if let Some(max_t) = max_tokens {
        if output_tokens >= max_t as u64 {
            return (TruncatedReason::MaxTokens, TruncatedConfidence::Confirmed);
        }
    }

    if let Some(in_t) = input_tokens {
        let total = in_t.saturating_add(output_tokens);
        if total >= ((num_ctx as f64) * 0.95) as u64 {
            return (TruncatedReason::Context, TruncatedConfidence::Estimated);
        }
    }

    (TruncatedReason::Unknown, TruncatedConfidence::Unknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length原因の3区分と確度が正しく判定されること() {
        assert_eq!(
            classify_truncated_reason(Some(100), 4096, Some(50), 100, None, false),
            (TruncatedReason::MaxTokens, TruncatedConfidence::Confirmed)
        );
        assert_eq!(
            classify_truncated_reason(None, 4096, Some(3900), 100, None, false),
            (TruncatedReason::Context, TruncatedConfidence::Estimated)
        );
        assert_eq!(
            classify_truncated_reason(Some(100), 4096, Some(50), 100, Some(95), true),
            (TruncatedReason::ThinkingOnly, TruncatedConfidence::Confirmed)
        );
        assert_eq!(
            classify_truncated_reason(None, 4096, None, 10, None, false),
            (TruncatedReason::Unknown, TruncatedConfidence::Unknown)
        );
    }

    #[test]
    fn 入力トークン見積もりが安全側に算出されること() {
        assert_eq!(estimate_tokens("hello"), 2);
        assert!(estimate_tokens("あいうえお") >= 7);
    }

    struct MockLoopBackend {
        responses: std::sync::Mutex<Vec<Vec<StreamChunk>>>,
    }

    #[async_trait::async_trait]
    impl LlmBackend for MockLoopBackend {
        fn supports_cancel(&self) -> bool {
            false
        }

        async fn chat_stream(
            &self,
            _req: InferenceRequest,
            tx: mpsc::Sender<StreamChunk>,
            _cancel_rx: watch::Receiver<bool>,
        ) -> SupervisorResult<StreamFinish> {
            let chunks = {
                let mut guard = self.responses.lock().unwrap();
                if guard.is_empty() {
                    vec![]
                } else {
                    guard.remove(0)
                }
            };
            for ch in chunks {
                let _ = tx.send(ch).await;
            }
            Ok(StreamFinish::Completed)
        }
    }

    struct SlowStallBackend;

    #[async_trait::async_trait]
    impl LlmBackend for SlowStallBackend {
        fn supports_cancel(&self) -> bool {
            false
        }

        async fn chat_stream(
            &self,
            _req: InferenceRequest,
            tx: mpsc::Sender<StreamChunk>,
            _cancel_rx: watch::Receiver<bool>,
        ) -> SupervisorResult<StreamFinish> {
            // 1.3秒無通信（prefill スタール警告 1秒を発火させる）
            tokio::time::sleep(Duration::from_millis(1300)).await;
            let _ = tx.send(StreamChunk::TextDelta("ok".to_string())).await;
            let _ = tx
                .send(StreamChunk::Done {
                    input_tokens: Some(5),
                    output_tokens: Some(1),
                    thinking_tokens: None,
                    done_reason: Some("stop".to_string()),
                })
                .await;
            Ok(StreamFinish::Completed)
        }
    }

    #[tokio::test]
    async fn prefill無通信時にスタール警告イベントが配信されること() {
        let mut cfg = SupervisorConfig::default();
        cfg.stall_prefill_warn_secs = 1;
        cfg.journal_path = std::env::temp_dir()
            .join(format!("runner_stall_{}.jsonl", uuid::Uuid::new_v4()));
        let publisher = EventPublisher::new(64);
        let mut sub = publisher.subscribe();
        let journal = Arc::new(
            crate::adapter::storage::journal::JsonlJobJournal::new(cfg.journal_path.clone())
                .unwrap(),
        );
        let jm = JobManager::new(journal, crate::service::job_manager::RetentionPolicy::default());
        let backend: Arc<dyn LlmBackend> = Arc::new(SlowStallBackend);
        let arbiter = Arbiter::new(cfg.clone(), publisher.clone());
        let rm = ResourceManager::new(cfg.clone(), backend.clone(), publisher.clone());
        let _disp = arbiter.spawn_dispatcher(rm.clone());

        let runner = InferenceRunner::new(backend, jm.clone(), publisher, cfg.clone(), arbiter, rm);
        let _wid = runner
            .submit_and_spawn(RunJobInput {
                caller: "tester".to_string(),
                route: ConnectionRoute::Mcp,
                session_id: "sess-stall".to_string(),
                model: "test-model".to_string(),
                depth: 3,
                prompt: "hi".to_string(),
                max_tokens: None,
                num_ctx: None,
                continue_from: None,
                auto_continue: false,
                history: Vec::new(),
            })
            .await
            .unwrap();

        let mut saw_stall_warn = false;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(200), sub.recv()).await {
                if ev.event_type == "warning"
                    && ev
                        .warning
                        .as_deref()
                        .unwrap_or("")
                        .contains("stall_prefill_warning")
                {
                    saw_stall_warn = true;
                    break;
                }
            }
        }
        let _ = std::fs::remove_file(&cfg.journal_path);
        assert!(saw_stall_warn, "stall_prefill_warning が配信されませんでした");
    }

    #[tokio::test]
    async fn ui経路のauto_continueで自動継続結合されエージェント経路では継続しないこと() {
        let mut cfg = SupervisorConfig::default();
        cfg.ui_max_auto_continue = 2;
        cfg.journal_path = std::env::temp_dir()
            .join(format!("runner_autocont_{}.jsonl", uuid::Uuid::new_v4()));
        let publisher = EventPublisher::new(64);
        let journal = Arc::new(
            crate::adapter::storage::journal::JsonlJobJournal::new(cfg.journal_path.clone())
                .unwrap(),
        );
        let jm = JobManager::new(journal, crate::service::job_manager::RetentionPolicy::default());

        let backend = Arc::new(MockLoopBackend {
            responses: std::sync::Mutex::new(vec![
                vec![
                    StreamChunk::TextDelta("Part1-".to_string()),
                    StreamChunk::Done {
                        input_tokens: Some(10),
                        output_tokens: Some(5),
                        thinking_tokens: None,
                        done_reason: Some("length".to_string()),
                    },
                ],
                vec![
                    StreamChunk::TextDelta("Part2".to_string()),
                    StreamChunk::Done {
                        input_tokens: Some(20),
                        output_tokens: Some(5),
                        thinking_tokens: None,
                        done_reason: Some("stop".to_string()),
                    },
                ],
            ]),
        });

        let arbiter = Arbiter::new(cfg.clone(), publisher.clone());
        let rm = ResourceManager::new(cfg.clone(), backend.clone(), publisher.clone());
        let _disp = arbiter.spawn_dispatcher(rm.clone());
        let runner = InferenceRunner::new(backend, jm.clone(), publisher, cfg.clone(), arbiter, rm);

        let wid = runner
            .submit_and_spawn(RunJobInput {
                caller: "ui-user".to_string(),
                route: ConnectionRoute::Ui,
                session_id: "ui-sess".to_string(),
                model: "test-model".to_string(),
                depth: 3,
                prompt: "long story".to_string(),
                max_tokens: Some(5),
                num_ctx: None,
                continue_from: None,
                auto_continue: true,
                history: Vec::new(),
            })
            .await
            .unwrap();

        for _ in 0..50 {
            let st = jm.get_job(&wid).await.unwrap();
            if st.status == JobStatus::Completed {
                assert_eq!(st.result.as_deref(), Some("Part1-Part2"));
                let _ = std::fs::remove_file(&cfg.journal_path);
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = std::fs::remove_file(&cfg.journal_path);
        panic!("Auto-Continue ジョブが完了しませんでした");
    }

    #[tokio::test]
    async fn thinkingチャンクでもテレメトリ速度が計測され完了レコードにthinkingが保持されること() {
        let mut cfg = SupervisorConfig::default();
        cfg.journal_path = std::env::temp_dir()
            .join(format!("runner_thinking_{}.jsonl", uuid::Uuid::new_v4()));
        let publisher = EventPublisher::new(64);
        let mut sub = publisher.subscribe();
        let journal = Arc::new(
            crate::adapter::storage::journal::JsonlJobJournal::new(cfg.journal_path.clone())
                .unwrap(),
        );
        let jm = JobManager::new(journal, crate::service::job_manager::RetentionPolicy::default());

        let backend = Arc::new(MockLoopBackend {
            responses: std::sync::Mutex::new(vec![vec![
                StreamChunk::ThinkingDelta("思考ステップ1。".to_string()),
                StreamChunk::ThinkingDelta("思考ステップ2。".to_string()),
                StreamChunk::TextDelta("最終回答です。".to_string()),
                StreamChunk::Done {
                    input_tokens: Some(15),
                    output_tokens: Some(12),
                    thinking_tokens: Some(8),
                    done_reason: Some("stop".to_string()),
                },
            ]]),
        });

        let arbiter = Arbiter::new(cfg.clone(), publisher.clone());
        let rm = ResourceManager::new(cfg.clone(), backend.clone(), publisher.clone());
        let _disp = arbiter.spawn_dispatcher(rm.clone());
        let runner = InferenceRunner::new(backend, jm.clone(), publisher, cfg.clone(), arbiter, rm);

        let wid = runner
            .submit_and_spawn(RunJobInput {
                caller: "ui-user".to_string(),
                route: ConnectionRoute::Ui,
                session_id: "ui-think".to_string(),
                model: "test-model".to_string(),
                depth: 3,
                prompt: "考えて".to_string(),
                max_tokens: None,
                num_ctx: None,
                continue_from: None,
                auto_continue: false,
                history: Vec::new(),
            })
            .await
            .unwrap();

        let mut saw_thinking_metrics = false;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(100), sub.recv()).await {
                if ev.event_type == "thinking" && ev.ttft_ms.is_some() && ev.output_tokens.is_some() {
                    saw_thinking_metrics = true;
                }
                if ev.event_type == "completed" && ev.working_id == wid {
                    break;
                }
            }
        }

        let st = jm.get_job(&wid).await.unwrap();
        let _ = std::fs::remove_file(&cfg.journal_path);
        assert!(saw_thinking_metrics, "thinking イベントにテレメトリ指標が含まれていません");
        assert_eq!(st.status, JobStatus::Completed);
        assert_eq!(st.result.as_deref(), Some("最終回答です。"));
        assert_eq!(st.thinking.as_deref(), Some("思考ステップ1。思考ステップ2。"));
    }

    #[tokio::test]
    async fn 出力サイズ上限超過でjob_output_limit失敗になり上限バリデーションが機能すること() {
        let mut cfg = SupervisorConfig::default();
        cfg.max_job_output_bytes = 64 * 1024;
        cfg.journal_path = std::env::temp_dir()
            .join(format!("runner_outlimit_{}.jsonl", uuid::Uuid::new_v4()));
        let publisher = EventPublisher::new(64);
        let journal = Arc::new(
            crate::adapter::storage::journal::JsonlJobJournal::new(cfg.journal_path.clone())
                .unwrap(),
        );
        let jm = JobManager::new(journal, crate::service::job_manager::RetentionPolicy::default());
        let big_chunk = "A".repeat(70 * 1024);
        let backend = Arc::new(MockLoopBackend {
            responses: std::sync::Mutex::new(vec![vec![
                StreamChunk::TextDelta(big_chunk),
                StreamChunk::Done {
                    input_tokens: Some(10),
                    output_tokens: Some(1000),
                    thinking_tokens: None,
                    done_reason: Some("stop".to_string()),
                },
            ]]),
        });
        let arbiter = Arbiter::new(cfg.clone(), publisher.clone());
        let rm = ResourceManager::new(cfg.clone(), backend.clone(), publisher.clone());
        let _disp = arbiter.spawn_dispatcher(rm.clone());
        let runner = InferenceRunner::new(backend, jm.clone(), publisher, cfg.clone(), arbiter, rm);

        // バリデーション確認
        assert!(runner.set_limits(Some(10), None).await.is_err());
        assert!(runner.set_limits(None, Some(32)).await.is_err());
        assert!(runner.set_limits(Some(120), Some(64)).await.is_ok());

        let wid = runner
            .submit_and_spawn(RunJobInput {
                caller: "tester".to_string(),
                route: ConnectionRoute::Mcp,
                session_id: "sess-out".to_string(),
                model: "test-model".to_string(),
                depth: 2,
                prompt: "hi".to_string(),
                max_tokens: None,
                num_ctx: None,
                continue_from: None,
                auto_continue: false,
                history: Vec::new(),
            })
            .await
            .unwrap();

        for _ in 0..50 {
            let st = jm.get_job(&wid).await.unwrap();
            if st.status == JobStatus::Failed {
                assert!(st
                    .error
                    .as_deref()
                    .unwrap_or("")
                    .contains("job_output_limit"));
                let _ = std::fs::remove_file(&cfg.journal_path);
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = std::fs::remove_file(&cfg.journal_path);
        panic!("job_output_limit で失敗しませんでした");
    }

    struct CaptureMessagesBackend {
        captured: Arc<std::sync::Mutex<Vec<Vec<ChatMessage>>>>,
    }

    #[async_trait::async_trait]
    impl LlmBackend for CaptureMessagesBackend {
        fn supports_cancel(&self) -> bool {
            false
        }

        async fn chat_stream(
            &self,
            req: InferenceRequest,
            tx: mpsc::Sender<StreamChunk>,
            _cancel_rx: watch::Receiver<bool>,
        ) -> SupervisorResult<StreamFinish> {
            self.captured.lock().unwrap().push(req.messages);
            let _ = tx.send(StreamChunk::TextDelta("了解しました".to_string())).await;
            let _ = tx
                .send(StreamChunk::Done {
                    input_tokens: Some(20),
                    output_tokens: Some(4),
                    thinking_tokens: None,
                    done_reason: Some("stop".to_string()),
                })
                .await;
            Ok(StreamFinish::Completed)
        }
    }

    #[tokio::test]
    async fn 会話履歴がシステム直後から最新ユーザー入力直前まで順序通りに送信されること() {
        let mut cfg = SupervisorConfig::default();
        cfg.journal_path = std::env::temp_dir()
            .join(format!("runner_history_{}.jsonl", uuid::Uuid::new_v4()));
        let publisher = EventPublisher::new(64);
        let journal = Arc::new(
            crate::adapter::storage::journal::JsonlJobJournal::new(cfg.journal_path.clone())
                .unwrap(),
        );
        let jm = JobManager::new(journal, crate::service::job_manager::RetentionPolicy::default());
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let backend: Arc<dyn LlmBackend> = Arc::new(CaptureMessagesBackend {
            captured: captured.clone(),
        });
        let arbiter = Arbiter::new(cfg.clone(), publisher.clone());
        let rm = ResourceManager::new(cfg.clone(), backend.clone(), publisher.clone());
        let _disp = arbiter.spawn_dispatcher(rm.clone());
        let runner = InferenceRunner::new(backend, jm.clone(), publisher, cfg.clone(), arbiter, rm);

        let wid = runner
            .submit_and_spawn(RunJobInput {
                caller: "ui-chat".to_string(),
                route: ConnectionRoute::Ui,
                session_id: "sess-hist".to_string(),
                model: "test-model".to_string(),
                depth: 3,
                prompt: "私の名前は何でしたか？".to_string(),
                max_tokens: None,
                num_ctx: None,
                continue_from: None,
                auto_continue: false,
                history: vec![
                    ChatMessage {
                        role: "system".to_string(),
                        content: "不正なsystem注入は無視されること".to_string(),
                        tool_calls: None,
                        tool_call_id: None,
                        tool_name: None,
                    },
                    ChatMessage {
                        role: "user".to_string(),
                        content: "私の名前はツクヨミです。".to_string(),
                        tool_calls: None,
                        tool_call_id: None,
                        tool_name: None,
                    },
                    ChatMessage {
                        role: "assistant".to_string(),
                        content: "ツクヨミさんですね、覚えました。".to_string(),
                        tool_calls: None,
                        tool_call_id: None,
                        tool_name: None,
                    },
                ],
            })
            .await
            .unwrap();

        for _ in 0..50 {
            let st = jm.get_job(&wid).await.unwrap();
            if st.status == JobStatus::Completed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = std::fs::remove_file(&cfg.journal_path);

        let sent = captured.lock().unwrap();
        assert_eq!(sent.len(), 1);
        let msgs = &sent[0];
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0].role, "system");
        assert_eq!(msgs[1].role, "user");
        assert_eq!(msgs[1].content, "私の名前はツクヨミです。");
        assert_eq!(msgs[2].role, "assistant");
        assert_eq!(msgs[2].content, "ツクヨミさんですね、覚えました。");
        assert_eq!(msgs[3].role, "user");
        assert_eq!(msgs[3].content, "私の名前は何でしたか？");
    }

    #[test]
    fn コンテキスト長が段階バケット拡張と縮小再起動防止とモデル最大長クランプを守ること() {
        // 通常入力: 既定 8192 を維持
        assert_eq!(
            resolve_target_num_ctx(None, 8192, true, 1200, 2048, None, Some(32768)),
            8192
        );
        // 長文入力: 10000 + 2048 + 256 > 8192 -> 16384 バケットへ自動拡張
        assert_eq!(
            resolve_target_num_ctx(None, 8192, true, 10000, 2048, Some(8192), Some(32768)),
            16384
        );
        // 縮小再起動防止: すでに 16384 でロード済みなら短い入力でも 8192 へ縮めず 16384 を維持
        assert_eq!(
            resolve_target_num_ctx(None, 8192, true, 500, 2048, Some(16384), Some(32768)),
            16384
        );
        // モデル最大長クランプ: OLMoE (max 4096) は既定 8192 でも 4096 に収める
        assert_eq!(
            resolve_target_num_ctx(None, 8192, true, 500, 1024, None, Some(4096)),
            4096
        );
        // MCP 明示指定でもモデル最大長を超えない
        assert_eq!(
            resolve_target_num_ctx(Some(65536), 8192, true, 500, 1024, None, Some(32768)),
            32768
        );
    }

    #[test]
    fn entropy_detectorが通常文を誤検知せず低エントロピーと反復を検知すること() {
        let mut det = EntropyDetector::new(512, 128, 1.5, 32, 6);

        // サンプル長未満では発火しない
        assert!(det.push_and_check(&"a".repeat(100)).is_none());

        // 通常の日本語・英数字文章は誤検知しない
        let mut normal_det = EntropyDetector::new(512, 128, 1.5, 32, 6);
        let normal_text = "ローカルLLMスーパーバイザーはVRAMとRAMを統合管理し、\
            複数モデルを効率よく調停します。Rust and Tokio provide safe async concurrency. ";
        let repeated_normal = normal_text.repeat(4);
        assert!(
            normal_det.push_and_check(&repeated_normal).is_none(),
            "通常の文章で誤検知しました"
        );

        // 同一文字連続は低エントロピーで検知する
        let mut mono_det = EntropyDetector::new(512, 128, 1.5, 32, 6);
        let hit = mono_det.push_and_check(&"A".repeat(200));
        assert!(hit.is_some(), "同一文字連続が検知されませんでした");
        assert!(hit.unwrap().contains("エントロピー低下"));

        // 短周期反復（文字種類が多くても連続周期一致）を検知する
        let mut rep_det = EntropyDetector::new(512, 128, 1.5, 32, 6);
        let hit_rep = rep_det.push_and_check(&"AbCdEfGhIjKlMn".repeat(12));
        assert!(hit_rep.is_some(), "短周期反復が検知されませんでした");
        assert!(hit_rep.unwrap().contains("連続反復"));
    }
}
