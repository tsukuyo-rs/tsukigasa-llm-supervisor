//! 複数モデル「議会（Council）」サービス（設計書 5.5 準拠）
//!
//! - 議会全体に 1 つの親 `working_id` を発行し、各発言・ローリング圧縮・投票・議長統合は
//!   1 ターンずつ子ジョブとして `InferenceRunner`（＝`Arbiter` キュー）へ投入する。
//! - 構造化投票（`agree / conditional / disagree / abstain`）をルールで判定し、
//!   初回投票は議長統合再投票後も不変のまま分離保存する。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{watch, RwLock};

use crate::adapter::llama_cpp::LlamaCppManagedAdapter;
use crate::config::SupervisorConfig;
use crate::error::{SupervisorError, SupervisorResult};
use crate::service::event_publisher::{EventPublisher, SupervisorEvent};
use crate::service::job_manager::{ConnectionRoute, JobManager, JobStatus};
use crate::service::resource_manager::{estimate_model_memory_bytes, ResourceManager};
use crate::service::runner::{estimate_tokens, InferenceRunner, RunJobInput};

/// 議会に参加する 1 モデルの設定
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CouncilParticipant {
    /// モデル識別子（例: `"ollama:qwen2.5-coder:3b"`, `"openai-compat:model-a"`）
    pub model: String,
    /// 議論における役割（例: `"アーキテクト"`, `"セキュリティ監査"`）
    #[serde(default = "default_role")]
    pub role: String,
    /// 個別思考深度（1〜7）
    #[serde(default = "default_depth")]
    pub depth: u8,
}

fn default_role() -> String {
    "参加者".to_string()
}

fn default_depth() -> u8 {
    3
}

/// 議会招集パラメータ
#[derive(Debug, Clone)]
pub struct CouncilInput {
    pub caller: String,
    pub route: ConnectionRoute,
    pub session_id: String,
    pub topic: String,
    pub participants: Vec<CouncilParticipant>,
    pub max_rounds: u32,
    pub chair_model: Option<String>,
    pub summarizer_model: Option<String>,
    pub allow_serial: bool,
    pub serial_time_budget_secs: u64,
    /// 子ターンへ引き継ぐコンテキスト長の上書き指定（未指定時は既定値）
    pub num_ctx: Option<u64>,
}

/// 構造化投票の選択肢
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoteChoice {
    Agree,
    Conditional,
    Disagree,
    Abstain,
}

/// 1 モデルの投票記録
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoteRecord {
    pub model: String,
    pub role: String,
    pub vote: VoteChoice,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
}

/// 議会の結論状態（設計書 5.5）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsensusStatus {
    /// 合意（全有効票が agree）
    Agreed,
    /// 条件付き合意（disagree なし、conditional が 1 票以上）
    ConditionallyAgreed,
    /// 意見不一致（disagree が 1 票以上）
    Disagreed,
    /// 結論保留（定足数不足、または投票未了）
    Pending,
    /// 議長統合（議長統合案に対する再投票が定足数満たし disagree ゼロ）
    ChairIntegrated,
}

/// 1 ターンの発言ログ（インメモリ保持・`include_turns: true` 時のみ返却）
#[derive(Debug, Clone, Serialize)]
pub struct CouncilTurnLog {
    pub round: u32,
    pub turn_index: u32,
    pub kind: String,
    pub speaker_model: String,
    pub role: String,
    pub child_working_id: String,
    pub content: String,
    /// 子ターンで生成された思考ブロック（存在時のみ）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
}

/// 議会の結果レポート（初回投票・再投票・結論状態・ターンログを分離保持）
#[derive(Debug, Clone, Serialize)]
pub struct CouncilReport {
    pub working_id: String,
    pub topic: String,
    pub status: JobStatus,
    pub consensus: ConsensusStatus,
    pub summary: String,
    pub final_conclusion: String,
    pub conditions: Vec<String>,
    /// 初回投票（議長統合後も上書きせず不変保持）
    pub initial_votes: Vec<VoteRecord>,
    /// 議長が提示した統合案（議長統合実施時のみ）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chair_proposal: Option<String>,
    /// 議長統合案に対する再投票（実施時のみ）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revotes: Option<Vec<VoteRecord>>,
    /// 再投票に関する補足（再投票不成立時の理由等）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revote_note: Option<String>,
    pub serial_mode: bool,
    pub estimated_switches: usize,
    /// 各ターンログ（`include_turns: true` 指定時のみ同梱）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turns: Option<Vec<CouncilTurnLog>>,
}

/// 招集開始結果（正常受付 or 直列フォールバック確認要求）
#[derive(Debug, Clone)]
pub enum ConveneOutcome {
    Started {
        working_id: String,
        serial_mode: bool,
        estimated_switches: usize,
    },
    SerialFallbackRequired {
        estimated_switches: usize,
        message: String,
    },
}

/// 議会（Council）オーケストレーションサービス
#[derive(Clone)]
pub struct CouncilService {
    config: SupervisorConfig,
    runner: InferenceRunner,
    job_manager: JobManager,
    resource_manager: ResourceManager,
    publisher: EventPublisher,
    llama_cpp: Option<Arc<LlamaCppManagedAdapter>>,
    reports: Arc<RwLock<HashMap<String, CouncilReport>>>,
    turns_store: Arc<RwLock<HashMap<String, Vec<CouncilTurnLog>>>>,
}

impl CouncilService {
    /// `CouncilService` を生成する
    pub fn new(
        config: SupervisorConfig,
        runner: InferenceRunner,
        job_manager: JobManager,
        resource_manager: ResourceManager,
        publisher: EventPublisher,
    ) -> Self {
        Self {
            config,
            runner,
            job_manager,
            resource_manager,
            publisher,
            llama_cpp: None,
            reports: Arc::new(RwLock::new(HashMap::new())),
            turns_store: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// `llama.cpp` マネージドアダプタを連携する（RAM スワップ時の議会事前ウォームアップ用）
    pub fn with_llama_cpp(mut self, llama_cpp: Arc<LlamaCppManagedAdapter>) -> Self {
        self.llama_cpp = Some(llama_cpp);
        self
    }

    /// 議会を招集する（同時ロード可否を判定し、可能または `allow_serial: true` なら親ジョブを起動）
    pub async fn convene(&self, input: CouncilInput) -> SupervisorResult<ConveneOutcome> {
        if input.topic.trim().is_empty() {
            return Err(SupervisorError::Validation("議題 (topic) は必須です".to_string()));
        }
        if input.participants.len() < 2 {
            return Err(SupervisorError::Validation(
                "議会には最低 2 つの参加モデルが必要です".to_string(),
            ));
        }
        if input.max_rounds == 0 || input.max_rounds > 10 {
            return Err(SupervisorError::Validation(
                "max_rounds は 1〜10 の範囲で指定してください".to_string(),
            ));
        }
        for p in &input.participants {
            if p.model.trim().is_empty() {
                return Err(SupervisorError::Validation(
                    "参加モデルの model 名が空です".to_string(),
                ));
            }
            if !(1..=7).contains(&p.depth) {
                return Err(SupervisorError::Validation(format!(
                    "参加モデル {} の思考深度は 1〜7 を指定してください: {}",
                    p.model, p.depth
                )));
            }
        }

        // 複数モデル同時読み込み可否の事前判定
        let (needs_serial, estimated_switches) = self.check_serial_requirement(&input).await;
        if needs_serial && !input.allow_serial {
            let msg = format!(
                "参加モデルの同時読み込みが安全予算または設定（allow_multi_model_load）を超えるため、単一モデル直列切り替えモード（見積もり切替回数: 約 {} 回）が必要です。続行するには allow_serial: true を指定してください。",
                estimated_switches
            );
            self.publisher.publish(SupervisorEvent::council(
                "",
                json!({
                    "phase": "serial_fallback_required",
                    "topic": input.topic,
                    "estimated_switches": estimated_switches,
                    "message": msg
                }),
            ));
            return Ok(ConveneOutcome::SerialFallbackRequired {
                estimated_switches,
                message: msg,
            });
        }

        let summary_label = format!(
            "council({} models, {} rounds)",
            input.participants.len(),
            input.max_rounds
        );
        let (parent_id, cancel_rx) = self
            .job_manager
            .create_job_with_mode(
                input.caller.clone(),
                input.route,
                input.session_id.clone(),
                summary_label,
                input.participants[0].depth,
                input.topic.clone(),
                None,
                0,
                "council",
                None,
            )
            .await?;

        let init_report = CouncilReport {
            working_id: parent_id.clone(),
            topic: input.topic.clone(),
            status: JobStatus::Queued,
            consensus: ConsensusStatus::Pending,
            summary: String::new(),
            final_conclusion: String::new(),
            conditions: Vec::new(),
            initial_votes: Vec::new(),
            chair_proposal: None,
            revotes: None,
            revote_note: None,
            serial_mode: needs_serial,
            estimated_switches,
            turns: None,
        };
        self.reports
            .write()
            .await
            .insert(parent_id.clone(), init_report);
        self.turns_store
            .write()
            .await
            .insert(parent_id.clone(), Vec::new());

        // RAM スワップ高速切替が有効時は参加モデルの GGUF をバックグラウンドで OS キャッシュへウォームアップ
        let load_opts = self.resource_manager.get_load_options().await;
        if load_opts.enable_ram_swap && load_opts.council_ram_warmup {
            if let Some(ref llama) = self.llama_cpp {
                let llama_clone = llama.clone();
                let mut seen_wu = std::collections::BTreeSet::new();
                let mut warmup_models: Vec<String> = Vec::new();
                for p in &input.participants {
                    if seen_wu.insert(p.model.clone()) {
                        warmup_models.push(p.model.clone());
                    }
                }
                if let Some(ref cm) = input.chair_model {
                    if seen_wu.insert(cm.clone()) {
                        warmup_models.push(cm.clone());
                    }
                }
                let budget_bytes = load_opts
                    .ram_swap_budget_gb
                    .map(|gb| gb.saturating_mul(1024 * 1024 * 1024))
                    .unwrap_or(16 * 1024 * 1024 * 1024);
                tokio::spawn(async move {
                    llama_clone
                        .warmup_models_in_ram(&warmup_models, budget_bytes)
                        .await;
                });
            }
        }

        let svc = self.clone();
        let wid = parent_id.clone();
        tokio::spawn(async move {
            svc.execute_council(wid, input, needs_serial, estimated_switches, cancel_rx)
                .await;
        });

        Ok(ConveneOutcome::Started {
            working_id: parent_id,
            serial_mode: needs_serial,
            estimated_switches,
        })
    }

    /// 議会レポートを取得する（`include_turns: false` 時はターンログを省略）
    pub async fn get_report(&self, working_id: &str, include_turns: bool) -> Option<CouncilReport> {
        let mut report = self.reports.read().await.get(working_id).cloned()?;
        if include_turns {
            let turns = self
                .turns_store
                .read()
                .await
                .get(working_id)
                .cloned()
                .unwrap_or_default();
            report.turns = Some(turns);
        } else {
            report.turns = None;
        }
        Some(report)
    }

    /// 複数モデルの同時読み込み可否と直列時見積もり切替回数を判定する
    async fn check_serial_requirement(&self, input: &CouncilInput) -> (bool, usize) {
        let mut unique_models: HashSet<&str> = input
            .participants
            .iter()
            .map(|p| p.model.as_str())
            .collect();
        if let Some(ref cm) = input.chair_model {
            if !cm.trim().is_empty() {
                unique_models.insert(cm.as_str());
            }
        }
        if unique_models.len() <= 1 {
            return (false, 0);
        }

        let estimated_switches = input
            .participants
            .len()
            .saturating_mul(input.max_rounds as usize);

        let load_opts = self.resource_manager.get_load_options().await;
        if !load_opts.allow_multi_model_load {
            return (true, estimated_switches);
        }
        if let Some(limit) = load_opts.max_loaded_models {
            if unique_models.len() > limit {
                return (true, estimated_switches);
            }
        }

        let snap = self.resource_manager.refresh_snapshot().await;
        let budget = match (snap.vram_total_bytes, snap.ram_offload_budget_bytes) {
            (Some(v), Some(r)) => Some(v.saturating_add(r)),
            (Some(v), None) => Some(v),
            (None, Some(r)) => Some(r),
            (None, None) => None,
        };
        let Some(avail) = budget else {
            return (true, estimated_switches);
        };

        let mut total_needed = 0u64;
        for m in unique_models {
            if let Some(prof) = self.config.profile_for_model(m) {
                total_needed = total_needed.saturating_add(estimate_model_memory_bytes(
                    prof,
                    prof.default_num_ctx,
                    1,
                    self.config.memory_safety_margin_ratio,
                ));
            } else {
                total_needed = total_needed.saturating_add(3_000_000_000);
            }
        }

        if total_needed <= avail {
            (false, 0)
        } else {
            (true, estimated_switches)
        }
    }

    async fn execute_council(
        &self,
        parent_id: String,
        input: CouncilInput,
        serial_mode: bool,
        estimated_switches: usize,
        cancel_rx: watch::Receiver<bool>,
    ) {
        if self.job_manager.mark_preparing(&parent_id).await.is_err() {
            return;
        }
        if self.job_manager.mark_running(&parent_id).await.is_err() {
            return;
        }

        let started_at = Instant::now();
        self.update_report_status(&parent_id, JobStatus::Running).await;
        self.publisher.publish(SupervisorEvent::council(
            &parent_id,
            json!({
                "phase": "started",
                "topic": input.topic,
                "participants": input.participants,
                "max_rounds": input.max_rounds,
                "serial_mode": serial_mode,
                "estimated_switches": estimated_switches
            }),
        ));

        let summarizer = input
            .summarizer_model
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| input.chair_model.clone().filter(|s| !s.trim().is_empty()))
            .unwrap_or_else(|| input.participants[0].model.clone());

        let mut rolling_summary = String::new();
        let mut recent_transcript = String::new();
        let mut turn_counter: u32 = 0;

        // 1. 議論ラウンド（各ターンを子ジョブとして Arbiter へ投入）
        for round in 1..=input.max_rounds {
            for participant in &input.participants {
                if *cancel_rx.borrow() {
                    self.finish_cancelled(&parent_id).await;
                    return;
                }
                if serial_mode && started_at.elapsed().as_secs() >= input.serial_time_budget_secs {
                    self.finish_report(
                        &parent_id,
                        ConsensusStatus::Pending,
                        rolling_summary,
                        "直列実行の総時間予算を超過したため結論保留となりました。".to_string(),
                        Vec::new(),
                        Vec::new(),
                        None,
                        None,
                        Some("serial_time_budget_exceeded".to_string()),
                    )
                    .await;
                    return;
                }

                // 履歴が長大化した場合は要約モデルでローリング圧縮を実行
                if estimate_tokens(&recent_transcript) > 2500 {
                    turn_counter += 1;
                    let compress_prompt = format!(
                        "以下の議会議論ログを要点のみ簡潔に要約してください。\n\n既存要約:\n{}\n\n直近議論:\n{}",
                        rolling_summary, recent_transcript
                    );
                    if let Ok((child_id, text, thinking)) = self
                        .run_child_turn(
                            &parent_id,
                            &input,
                            round,
                            turn_counter,
                            "compress",
                            "要約係",
                            &summarizer,
                            2,
                            compress_prompt,
                            &cancel_rx,
                        )
                        .await
                    {
                        rolling_summary = text.clone();
                        recent_transcript.clear();
                        self.record_turn(
                            &parent_id,
                            CouncilTurnLog {
                                round,
                                turn_index: turn_counter,
                                kind: "compress".to_string(),
                                speaker_model: summarizer.clone(),
                                role: "要約係".to_string(),
                                child_working_id: child_id,
                                content: text,
                                thinking,
                            },
                        )
                        .await;
                    }
                }

                turn_counter += 1;
                let prompt = format!(
                    "あなたは複数モデル議会の「{}」です。議題について他の参加者の意見を踏まえ、ラウンド {}/{} として簡潔かつ建設的に発言してください。最終ラウンドまでに合同結論をまとめることが義務付けられています。\n\n議題: {}\n\nこれまでの要約:\n{}\n\n直近の議論:\n{}",
                    participant.role,
                    round,
                    input.max_rounds,
                    input.topic,
                    if rolling_summary.is_empty() { "(なし)" } else { &rolling_summary },
                    if recent_transcript.is_empty() { "(最初の発言)" } else { &recent_transcript },
                );

                match self
                    .run_child_turn(
                        &parent_id,
                        &input,
                        round,
                        turn_counter,
                        "discussion",
                        &participant.role,
                        &participant.model,
                        participant.depth,
                        prompt,
                        &cancel_rx,
                    )
                    .await
                {
                    Ok((child_id, content, thinking)) => {
                        recent_transcript.push_str(&format!(
                            "[R{} {} ({})]: {}\n\n",
                            round, participant.role, participant.model, content
                        ));
                        self.record_turn(
                            &parent_id,
                            CouncilTurnLog {
                                round,
                                turn_index: turn_counter,
                                kind: "discussion".to_string(),
                                speaker_model: participant.model.clone(),
                                role: participant.role.clone(),
                                child_working_id: child_id,
                                content,
                                thinking,
                            },
                        )
                        .await;
                    }
                    Err(ChildTurnErr::Cancelled) => {
                        self.finish_cancelled(&parent_id).await;
                        return;
                    }
                    Err(ChildTurnErr::Failed(msg)) => {
                        self.finish_report(
                            &parent_id,
                            ConsensusStatus::Pending,
                            rolling_summary,
                            format!("議論ターン失敗のため結論保留となりました: {msg}"),
                            Vec::new(),
                            Vec::new(),
                            None,
                            None,
                            Some(msg),
                        )
                        .await;
                        return;
                    }
                }
            }
        }

        // 2. 最終ラウンドの構造化投票
        let mut initial_votes = Vec::new();
        for participant in &input.participants {
            if *cancel_rx.borrow() {
                self.finish_cancelled(&parent_id).await;
                return;
            }
            turn_counter += 1;
            let vote_prompt = format!(
                "議論が完了しました。議題「{}」に対するここまでの議論を踏まえ、必ず次の JSON 形式のみで投票してください。\n{{\"vote\":\"agree|conditional|disagree|abstain\",\"reason\":\"理由1行\",\"condition\":\"conditionalの場合のみ条件1行\"}}\n\n要約:\n{}\n\n議論:\n{}",
                input.topic, rolling_summary, recent_transcript
            );
            match self
                .run_child_turn(
                    &parent_id,
                    &input,
                    input.max_rounds,
                    turn_counter,
                    "vote",
                    &participant.role,
                    &participant.model,
                    participant.depth,
                    vote_prompt,
                    &cancel_rx,
                )
                .await
            {
                Ok((child_id, raw, thinking)) => {
                    let record = parse_vote_response(&raw, &participant.model, &participant.role);
                    initial_votes.push(record.clone());
                    self.record_turn(
                        &parent_id,
                        CouncilTurnLog {
                            round: input.max_rounds,
                            turn_index: turn_counter,
                            kind: "vote".to_string(),
                            speaker_model: participant.model.clone(),
                            role: participant.role.clone(),
                            child_working_id: child_id,
                            content: raw,
                            thinking,
                        },
                    )
                    .await;
                }
                Err(ChildTurnErr::Cancelled) => {
                    self.finish_cancelled(&parent_id).await;
                    return;
                }
                Err(ChildTurnErr::Failed(_)) => {
                    // 投票未了（タイムアウト等）は票を追加せず定足数判定へ委ねる
                }
            }
        }

        let (initial_consensus, initial_conditions) =
            evaluate_votes(input.participants.len(), &initial_votes);
        let mut final_consensus = initial_consensus;
        let mut final_conditions = initial_conditions;
        let mut chair_proposal: Option<String> = None;
        let mut revotes: Option<Vec<VoteRecord>> = None;
        let mut revote_note: Option<String> = None;

        // 3. 議長統合（議長指定時かつ Disagreed / ConditionallyAgreed 時のみ任意 1 回再投票）
        if let Some(ref chair_model) = input.chair_model.as_ref().filter(|s| !s.trim().is_empty()) {
            if matches!(
                initial_consensus,
                ConsensusStatus::Disagreed | ConsensusStatus::ConditionallyAgreed
            ) {
                turn_counter += 1;
                let votes_json = serde_json::to_string_pretty(&initial_votes).unwrap_or_default();
                let chair_prompt = format!(
                    "あなたは議長です。議題「{}」の初回投票結果と議論を踏まえ、各意見・条件を統合した最終統合案を簡潔に提示してください。\n\n初回投票:\n{}\n\n議論:\n{}",
                    input.topic, votes_json, recent_transcript
                );
                if let Ok((child_id, proposal, thinking)) = self
                    .run_child_turn(
                        &parent_id,
                        &input,
                        input.max_rounds + 1,
                        turn_counter,
                        "chair_integration",
                        "議長",
                        chair_model,
                        4,
                        chair_prompt,
                        &cancel_rx,
                    )
                    .await
                {
                    chair_proposal = Some(proposal.clone());
                    self.record_turn(
                        &parent_id,
                        CouncilTurnLog {
                            round: input.max_rounds + 1,
                            turn_index: turn_counter,
                            kind: "chair_integration".to_string(),
                            speaker_model: (*chair_model).clone(),
                            role: "議長".to_string(),
                            child_working_id: child_id,
                            content: proposal.clone(),
                            thinking,
                        },
                    )
                    .await;

                    let mut revote_list = Vec::new();
                    for participant in &input.participants {
                        if *cancel_rx.borrow() {
                            self.finish_cancelled(&parent_id).await;
                            return;
                        }
                        turn_counter += 1;
                        let rv_prompt = format!(
                            "議長から以下の統合案が提示されました。この統合案に対して必ず次の JSON 形式のみで再投票してください。\n{{\"vote\":\"agree|conditional|disagree|abstain\",\"reason\":\"理由1行\",\"condition\":\"conditionalの場合のみ条件1行\"}}\n\n議長統合案:\n{}",
                            proposal
                        );
                        if let Ok((rv_cid, rv_raw, rv_thinking)) = self
                            .run_child_turn(
                                &parent_id,
                                &input,
                                input.max_rounds + 1,
                                turn_counter,
                                "revote",
                                &participant.role,
                                &participant.model,
                                participant.depth,
                                rv_prompt,
                                &cancel_rx,
                            )
                            .await
                        {
                            let rec =
                                parse_vote_response(&rv_raw, &participant.model, &participant.role);
                            revote_list.push(rec);
                            self.record_turn(
                                &parent_id,
                                CouncilTurnLog {
                                    round: input.max_rounds + 1,
                                    turn_index: turn_counter,
                                    kind: "revote".to_string(),
                                    speaker_model: participant.model.clone(),
                                    role: participant.role.clone(),
                                    child_working_id: rv_cid,
                                    content: rv_raw,
                                    thinking: rv_thinking,
                                },
                            )
                            .await;
                        }
                    }

                    let (rv_status, rv_conds, rv_note) = evaluate_chair_revote(
                        input.participants.len(),
                        initial_consensus,
                        &revote_list,
                    );
                    final_consensus = rv_status;
                    if !rv_conds.is_empty() {
                        final_conditions = rv_conds;
                    }
                    revotes = Some(revote_list);
                    revote_note = rv_note;
                }
            }
        }

        let final_conclusion = chair_proposal.clone().unwrap_or_else(|| {
            if !rolling_summary.trim().is_empty() {
                rolling_summary.clone()
            } else {
                recent_transcript
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("議論完了")
                    .to_string()
            }
        });
        let summary = if rolling_summary.trim().is_empty() {
            format!(
                "議題「{}」について {} モデルで {} ラウンド議論し、結論状態は {:?} となりました。",
                input.topic,
                input.participants.len(),
                input.max_rounds,
                final_consensus
            )
        } else {
            rolling_summary
        };

        self.finish_report(
            &parent_id,
            final_consensus,
            summary,
            final_conclusion,
            final_conditions,
            initial_votes,
            chair_proposal,
            revotes,
            revote_note,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_child_turn(
        &self,
        parent_id: &str,
        input: &CouncilInput,
        round: u32,
        turn_index: u32,
        kind: &str,
        role: &str,
        model: &str,
        depth: u8,
        prompt: String,
        parent_cancel_rx: &watch::Receiver<bool>,
    ) -> Result<(String, String, Option<String>), ChildTurnErr> {
        let child_wid = self
            .runner
            .submit_and_spawn(RunJobInput {
                caller: format!("council:{}", parent_id),
                route: input.route,
                session_id: input.session_id.clone(),
                model: model.to_string(),
                depth,
                prompt,
                max_tokens: None,
                num_ctx: input.num_ctx,
                continue_from: None,
                auto_continue: false,
                history: Vec::new(),
            })
            .await
            .map_err(|e| ChildTurnErr::Failed(e.to_string()))?;

        // UI タイムラインで思考・本文ストリームをリアルタイム表示できるよう開始通知を配信
        self.publisher.publish(SupervisorEvent::council(
            parent_id,
            json!({
                "phase": "turn_started",
                "turn": {
                    "round": round,
                    "turn_index": turn_index,
                    "kind": kind,
                    "speaker_model": model,
                    "role": role,
                    "child_working_id": child_wid,
                }
            }),
        ));

        let deadline = Instant::now() + Duration::from_secs(self.config.council_turn_timeout_secs);
        loop {
            if *parent_cancel_rx.borrow() {
                let _ = self
                    .job_manager
                    .request_cancel(
                        &child_wid,
                        ConnectionRoute::Ui,
                        &input.session_id,
                        &input.caller,
                        self.runner.backend_supports_cancel(),
                    )
                    .await;
                return Err(ChildTurnErr::Cancelled);
            }
            if Instant::now() >= deadline {
                let _ = self
                    .job_manager
                    .request_cancel(
                        &child_wid,
                        ConnectionRoute::Ui,
                        &input.session_id,
                        &input.caller,
                        self.runner.backend_supports_cancel(),
                    )
                    .await;
                return Err(ChildTurnErr::Failed(format!(
                    "ターンタイムアウト ({}s)",
                    self.config.council_turn_timeout_secs
                )));
            }
            if let Ok(job) = self.job_manager.get_job(&child_wid).await {
                match job.status {
                    JobStatus::Completed | JobStatus::Truncated => {
                        return Ok((child_wid, job.result.unwrap_or_default(), job.thinking));
                    }
                    JobStatus::Cancelled => return Err(ChildTurnErr::Cancelled),
                    JobStatus::Failed | JobStatus::Interrupted | JobStatus::Unknown => {
                        return Err(ChildTurnErr::Failed(
                            job.error.unwrap_or_else(|| "子ターン失敗".to_string()),
                        ));
                    }
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    async fn record_turn(&self, parent_id: &str, log: CouncilTurnLog) {
        self.publisher.publish(SupervisorEvent::council(
            parent_id,
            json!({
                "phase": "turn",
                "turn": log
            }),
        ));
        if let Some(list) = self.turns_store.write().await.get_mut(parent_id) {
            list.push(log);
        }
    }

    async fn update_report_status(&self, parent_id: &str, status: JobStatus) {
        if let Some(r) = self.reports.write().await.get_mut(parent_id) {
            r.status = status;
        }
    }

    async fn finish_cancelled(&self, parent_id: &str) {
        let _ = self.job_manager.mark_cancelled(parent_id).await;
        self.update_report_status(parent_id, JobStatus::Cancelled).await;
        self.publisher.publish(SupervisorEvent::council(
            parent_id,
            json!({ "phase": "cancelled" }),
        ));
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_report(
        &self,
        parent_id: &str,
        consensus: ConsensusStatus,
        summary: String,
        final_conclusion: String,
        conditions: Vec<String>,
        initial_votes: Vec<VoteRecord>,
        chair_proposal: Option<String>,
        revotes: Option<Vec<VoteRecord>>,
        revote_note: Option<String>,
    ) {
        let updated = {
            let mut guard = self.reports.write().await;
            if let Some(r) = guard.get_mut(parent_id) {
                r.status = JobStatus::Completed;
                r.consensus = consensus;
                r.summary = summary;
                r.final_conclusion = final_conclusion;
                r.conditions = conditions;
                r.initial_votes = initial_votes;
                r.chair_proposal = chair_proposal;
                r.revotes = revotes;
                r.revote_note = revote_note;
                r.clone()
            } else {
                return;
            }
        };

        let result_json = serde_json::to_string(&updated).unwrap_or_default();
        let _ = self
            .job_manager
            .mark_finished(parent_id, result_json, None, None, None, None, None)
            .await;

        self.publisher.publish(SupervisorEvent::council(
            parent_id,
            json!({
                "phase": "completed",
                "report": updated
            }),
        ));
    }
}

enum ChildTurnErr {
    Cancelled,
    Failed(String),
}

/// 定足数（参加モデル数の過半数、かつ最低 2 票）を算出する
pub fn council_quorum(participants_count: usize) -> usize {
    (participants_count / 2 + 1).max(2)
}

/// 構造化投票（初回）を設計書 5.5 のルールで判定する
pub fn evaluate_votes(
    participants_count: usize,
    votes: &[VoteRecord],
) -> (ConsensusStatus, Vec<String>) {
    let valid: Vec<&VoteRecord> = votes
        .iter()
        .filter(|v| v.vote != VoteChoice::Abstain)
        .collect();

    let quorum = council_quorum(participants_count);
    if valid.len() < quorum {
        return (ConsensusStatus::Pending, Vec::new());
    }

    if valid.iter().any(|v| v.vote == VoteChoice::Disagree) {
        return (ConsensusStatus::Disagreed, Vec::new());
    }

    let conditions: Vec<String> = valid
        .iter()
        .filter(|v| v.vote == VoteChoice::Conditional)
        .map(|v| {
            let cond = v
                .condition
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&v.reason);
            format!("[{}] {}", v.model, cond)
        })
        .collect();

    if !conditions.is_empty() {
        return (ConsensusStatus::ConditionallyAgreed, conditions);
    }

    (ConsensusStatus::Agreed, Vec::new())
}

/// 議長統合案に対する再投票を判定する（設計書 5.5 準拠）
pub fn evaluate_chair_revote(
    participants_count: usize,
    initial_status: ConsensusStatus,
    revotes: &[VoteRecord],
) -> (ConsensusStatus, Vec<String>, Option<String>) {
    let valid: Vec<&VoteRecord> = revotes
        .iter()
        .filter(|v| v.vote != VoteChoice::Abstain)
        .collect();

    let quorum = council_quorum(participants_count);
    if valid.len() < quorum {
        return (
            initial_status,
            Vec::new(),
            Some("再投票不成立（定足数不足のため初回判定を維持）".to_string()),
        );
    }

    if valid.iter().any(|v| v.vote == VoteChoice::Disagree) {
        return (
            ConsensusStatus::Disagreed,
            Vec::new(),
            Some("再投票不成立（disagree が残存）".to_string()),
        );
    }

    let conditions: Vec<String> = valid
        .iter()
        .filter(|v| v.vote == VoteChoice::Conditional)
        .map(|v| {
            let cond = v
                .condition
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&v.reason);
            format!("[{}] {}", v.model, cond)
        })
        .collect();

    (ConsensusStatus::ChairIntegrated, conditions, None)
}

/// LLM の投票出力文字列から `VoteRecord` を抽出する
pub fn parse_vote_response(raw: &str, model: &str, role: &str) -> VoteRecord {
    let candidate = extract_json_object(raw).unwrap_or(raw);
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(candidate) {
        let vote_str = val
            .get("vote")
            .and_then(|v| v.as_str())
            .unwrap_or("abstain")
            .trim()
            .to_ascii_lowercase();
        let vote = match vote_str.as_str() {
            "agree" => VoteChoice::Agree,
            "conditional" => VoteChoice::Conditional,
            "disagree" => VoteChoice::Disagree,
            _ => VoteChoice::Abstain,
        };
        let reason = val
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let condition = val
            .get("condition")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        return VoteRecord {
            model: model.to_string(),
            role: role.to_string(),
            vote,
            reason,
            condition,
        };
    }

    // JSON 解析失敗時は棄権として記録
    VoteRecord {
        model: model.to_string(),
        role: role.to_string(),
        vote: VoteChoice::Abstain,
        reason: format!("構造化投票パース失敗: {}", raw.chars().take(80).collect::<String>()),
        condition: None,
    }
}

fn extract_json_object(s: &str) -> Option<&str> {
    let start = s.find('{')?;
    let end = s.rfind('}')?;
    if end >= start {
        Some(&s[start..=end])
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_vote(model: &str, vote: VoteChoice, cond: Option<&str>) -> VoteRecord {
        VoteRecord {
            model: model.to_string(),
            role: "member".to_string(),
            vote,
            reason: "reason".to_string(),
            condition: cond.map(ToString::to_string),
        }
    }

    #[test]
    fn 構造化投票の定足数と4段階判定順が設計書通りであること() {
        // 3人中2人 abstain -> 有効1票 < 定足数2 -> 結論保留
        let (st, _) = evaluate_votes(
            3,
            &[
                mk_vote("m1", VoteChoice::Agree, None),
                mk_vote("m2", VoteChoice::Abstain, None),
                mk_vote("m3", VoteChoice::Abstain, None),
            ],
        );
        assert_eq!(st, ConsensusStatus::Pending);

        // disagree が1票でもあれば意見不一致
        let (st2, _) = evaluate_votes(
            3,
            &[
                mk_vote("m1", VoteChoice::Agree, None),
                mk_vote("m2", VoteChoice::Conditional, Some("条件A")),
                mk_vote("m3", VoteChoice::Disagree, None),
            ],
        );
        assert_eq!(st2, ConsensusStatus::Disagreed);

        // disagree なし + conditional あり -> 条件付き合意（条件を非統合のまま一覧保持）
        let (st3, conds) = evaluate_votes(
            3,
            &[
                mk_vote("m1", VoteChoice::Agree, None),
                mk_vote("m2", VoteChoice::Conditional, Some("条件A")),
                mk_vote("m3", VoteChoice::Conditional, Some("条件B")),
            ],
        );
        assert_eq!(st3, ConsensusStatus::ConditionallyAgreed);
        assert_eq!(conds.len(), 2);

        // 全有効票 agree -> 合意
        let (st4, _) = evaluate_votes(
            3,
            &[
                mk_vote("m1", VoteChoice::Agree, None),
                mk_vote("m2", VoteChoice::Agree, None),
                mk_vote("m3", VoteChoice::Abstain, None),
            ],
        );
        assert_eq!(st4, ConsensusStatus::Agreed);
    }

    #[test]
    fn 議長統合再投票の成否判定と初回判定維持が正しいこと() {
        // 成功（disagree なし・定足数満たす）-> ChairIntegrated
        let (s1, c1, n1) = evaluate_chair_revote(
            3,
            ConsensusStatus::Disagreed,
            &[
                mk_vote("m1", VoteChoice::Agree, None),
                mk_vote("m2", VoteChoice::Conditional, Some("監視追加")),
                mk_vote("m3", VoteChoice::Agree, None),
            ],
        );
        assert_eq!(s1, ConsensusStatus::ChairIntegrated);
        assert_eq!(c1.len(), 1);
        assert!(n1.is_none());

        // disagree 残存 -> Disagreed + 不成立メモ
        let (s2, _, n2) = evaluate_chair_revote(
            3,
            ConsensusStatus::ConditionallyAgreed,
            &[
                mk_vote("m1", VoteChoice::Agree, None),
                mk_vote("m2", VoteChoice::Disagree, None),
            ],
        );
        assert_eq!(s2, ConsensusStatus::Disagreed);
        assert!(n2.is_some());

        // 定足数不足 -> 初回判定維持 + 不成立メモ
        let (s3, _, n3) = evaluate_chair_revote(
            3,
            ConsensusStatus::ConditionallyAgreed,
            &[mk_vote("m1", VoteChoice::Agree, None)],
        );
        assert_eq!(s3, ConsensusStatus::ConditionallyAgreed);
        assert!(n3.is_some());
    }

    #[test]
    fn コードブロック付き投票jsonが正しくパースされること() {
        let raw = "```json\n{\"vote\":\"conditional\",\"reason\":\"妥当\",\"condition\":\"ログを残す\"}\n```";
        let rec = parse_vote_response(raw, "m1", "監査");
        assert_eq!(rec.vote, VoteChoice::Conditional);
        assert_eq!(rec.condition.as_deref(), Some("ログを残す"));
    }
}
