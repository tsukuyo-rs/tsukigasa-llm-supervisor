//! 非プリエンプティブ調停コア（Arbiter）
//!
//! 実行中の推論（スロット保持中のジョブ）は強制中断せず、完了後に待機キューから
//! 接続経路・ロード済みモデル一致・UI 動的優先度（ヒステリシス付き）・
//! 簡易エイジング（UI 上限 1000 / エージェント上限 900）・手動ブースト（順位逆転可）・
//! 飢餓救済（切替抑制両立）に基づき次に実行するジョブを選定する。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, watch, Mutex, Notify};

use crate::config::SupervisorConfig;
use crate::error::{SupervisorError, SupervisorResult};
use crate::service::event_publisher::{EventPublisher, SupervisorEvent};
use crate::service::job_manager::ConnectionRoute;
use crate::service::resource_manager::ResourceManager;

/// UI 経路のエイジングによる優先度上昇上限
pub const MAX_UI_AGING_SCORE: i64 = 1000;
/// エージェント（MCP）経路のエイジングによる優先度上昇上限（新着 UI 1000 を超えない）
pub const MAX_AGENT_AGING_SCORE: i64 = 900;
/// 互換エイリアス
#[allow(dead_code)]
pub const MAX_AGING_SCORE: i64 = MAX_UI_AGING_SCORE;

/// ユーザーオプションから動的変更可能な調停・飢餓管理パラメータ
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArbiterOptions {
    /// 飢餓救済の対象となる待ち時間（UI 経路、秒、10..=3600）
    pub rescue_wait_ui_secs: u64,
    /// 飢餓救済の対象となる待ち時間（エージェント経路、秒、10..=3600）
    pub rescue_wait_agent_secs: u64,
    /// 先頭救済対象が確定してから開始する最大件数上限（1..=50、既定 10 件以内）
    pub rescue_max_deferrals: usize,
    /// 同点タイブレーク時の同一モデル連続処理上限（1..=50、既定 5 件）
    pub max_same_model_streak: usize,
}

impl ArbiterOptions {
    /// `SupervisorConfig` から初期値を生成する
    pub fn from_config(cfg: &SupervisorConfig) -> Self {
        Self {
            rescue_wait_ui_secs: cfg.rescue_wait_ui_secs,
            rescue_wait_agent_secs: cfg.rescue_wait_agent_secs,
            rescue_max_deferrals: cfg.rescue_max_deferrals,
            max_same_model_streak: cfg.max_same_model_streak,
        }
    }

    /// 値の妥当性を検証する（範囲外は明示的に拒否）
    pub fn validate(&self) -> SupervisorResult<()> {
        if !(10..=3600).contains(&self.rescue_wait_ui_secs) {
            return Err(SupervisorError::Validation(
                "rescue_wait_ui_secs は 10〜3600 秒の範囲で指定してください".to_string(),
            ));
        }
        if !(10..=3600).contains(&self.rescue_wait_agent_secs) {
            return Err(SupervisorError::Validation(
                "rescue_wait_agent_secs は 10〜3600 秒の範囲で指定してください".to_string(),
            ));
        }
        if !(1..=50).contains(&self.rescue_max_deferrals) {
            return Err(SupervisorError::Validation(
                "rescue_max_deferrals は 1〜50 件の範囲で指定してください".to_string(),
            ));
        }
        if !(1..=50).contains(&self.max_same_model_streak) {
            return Err(SupervisorError::Validation(
                "max_same_model_streak は 1〜50 件の範囲で指定してください".to_string(),
            ));
        }
        Ok(())
    }
}

/// 調停結果
pub enum ArbiterDecision {
    /// 推論スロット獲得（RAII ガードを保持している間スロットを占有）
    Granted(ArbiterGrant),
    /// 待機中にタイムアウト超過
    TimedOut,
    /// 待機中にキャンセル要求あり
    Cancelled,
}

/// 推論スロットの RAII ガード（ドロップ時にスロットを返却して次ジョブを起床）
pub struct ArbiterGrant {
    working_id: String,
    state: Arc<Mutex<ArbiterState>>,
    notify: Arc<Notify>,
}

impl Drop for ArbiterGrant {
    fn drop(&mut self) {
        let state = Arc::clone(&self.state);
        let notify = Arc::clone(&self.notify);
        let wid = self.working_id.clone();
        tokio::spawn(async move {
            let mut guard = state.lock().await;
            if guard.active_slots.remove(&wid).is_some() {
                // スロット解放時は待機キューが空であっても UI へ即時通知する
                guard.dirty = true;
            }
            drop(guard);
            notify.notify_waiters();
        });
    }
}

/// 待機キュー内の1ジョブ
struct QueuedTicket {
    working_id: String,
    route: ConnectionRoute,
    model: String,
    depth: u8,
    enqueued_at: Instant,
    priority_boost: i32,
    /// 飢餓救済対象になった連番（小さいほど先に救済対象になった）
    rescued_seq: Option<u64>,
    cancel_rx: watch::Receiver<bool>,
    decision_tx: Option<oneshot::Sender<ArbiterDecision>>,
}

/// 実行中スロットの内部保持情報
struct ActiveSlotInfo {
    working_id: String,
    route: ConnectionRoute,
    model: String,
    depth: u8,
    started_at: Instant,
    priority_boost: i32,
    effective_score: i64,
}

/// 副作用のない調停ポリシー状態（本番・仮想時計シミュレーション共通）
#[derive(Debug, Clone, Default)]
pub struct SchedulerPolicyState {
    /// 950 / 500 境界のヒステリシス状態（>= threshold で true、<= 1 で false）
    pub ui_busy_mode: bool,
    /// 直前に起動したモデル名（連続処理上限カウント用）
    pub last_dispatched_model: Option<String>,
    /// 直前モデルの連続起動回数
    pub same_model_streak: usize,
    /// 現在の先頭救済対象ジョブ ID
    pub head_rescue_id: Option<String>,
    /// 先頭救済対象確定後に「先頭救済対象以外のどのジョブ（手動ブースト・UI含む）」が起動した件数
    pub deferrals_since_head_rescue: usize,
    /// 救済対象化連番カウンタ
    pub rescue_seq_counter: u64,
}

/// 仮想時計・本番共通の候補表現
#[derive(Debug, Clone)]
pub struct CandidateView<'a> {
    pub working_id: &'a str,
    pub route: ConnectionRoute,
    pub model: &'a str,
    pub wait_secs: u64,
    pub enqueued_order: u64,
    pub priority_boost: i32,
    pub rescued_seq: Option<u64>,
}

impl SchedulerPolicyState {
    /// ヒステリシス付きで `ui_busy_mode` を更新する
    pub fn update_ui_busy_mode(&mut self, loaded_waiting: usize, cfg: &SupervisorConfig) -> bool {
        let high = cfg.ui_queue_busy_threshold.max(2);
        let low = high.saturating_sub(2).max(1);
        if loaded_waiting >= high {
            self.ui_busy_mode = true;
        } else if loaded_waiting <= low {
            self.ui_busy_mode = false;
        }
        self.ui_busy_mode
    }

    /// 待ち時間が救済規定値を超えたジョブへ救済連番を採番する
    pub fn assign_rescue_seq(
        &mut self,
        route: ConnectionRoute,
        wait_secs: u64,
        rescued_seq: &mut Option<u64>,
        opts: &ArbiterOptions,
    ) {
        if rescued_seq.is_some() {
            return;
        }
        let threshold = match route {
            ConnectionRoute::Ui => opts.rescue_wait_ui_secs,
            ConnectionRoute::Mcp => opts.rescue_wait_agent_secs,
        };
        if wait_secs > threshold {
            self.rescue_seq_counter = self.rescue_seq_counter.saturating_add(1);
            *rescued_seq = Some(self.rescue_seq_counter);
        }
    }

    /// 候補群から次に実行すべきインデックスと実効スコアを選定する
    pub fn select_next(
        &mut self,
        candidates: &[CandidateView<'_>],
        loaded_models: &[String],
        cfg: &SupervisorConfig,
        opts: &ArbiterOptions,
    ) -> Option<(usize, i64)> {
        if candidates.is_empty() {
            self.head_rescue_id = None;
            self.deferrals_since_head_rescue = 0;
            return None;
        }

        let loaded_waiting = candidates
            .iter()
            .filter(|c| loaded_models.iter().any(|lm| lm == c.model))
            .count();
        let ui_busy = self.update_ui_busy_mode(loaded_waiting, cfg);

        // 1. 先頭救済対象（rescued_seq 最小）を特定し、変化時は猶予カウンタをリセット
        let head_rescue: Option<(usize, &CandidateView<'_>)> = candidates
            .iter()
            .enumerate()
            .filter_map(|(i, c)| c.rescued_seq.map(|seq| (seq, i, c)))
            .min_by_key(|(seq, _, _)| *seq)
            .map(|(_, i, c)| (i, c));

        match head_rescue {
            Some((_, hc)) => {
                if self.head_rescue_id.as_deref() != Some(hc.working_id) {
                    self.head_rescue_id = Some(hc.working_id.to_string());
                    self.deferrals_since_head_rescue = 0;
                }
            }
            None => {
                self.head_rescue_id = None;
                self.deferrals_since_head_rescue = 0;
            }
        }

        // 2. 飢餓救済の強制発動判定（オフバイワン防止: max_deferrals=10 のとき 9 件猶予後の 10 件目で強制開始）
        let max_other_starts = opts.rescue_max_deferrals.saturating_sub(1);
        if let Some((h_idx, hc)) = head_rescue {
            let force_rescue =
                self.deferrals_since_head_rescue >= max_other_starts || loaded_waiting == 0;
            if force_rescue {
                let score = compute_effective_score_with_busy(
                    hc.route,
                    hc.model,
                    loaded_models,
                    ui_busy,
                    hc.wait_secs,
                    hc.priority_boost,
                    cfg,
                );
                return Some((h_idx, score));
            }
        }

        // 2.5. 切替抑制バッチ救済:
        // ロード済みモデルに救済対象があり連続処理上限未達の場合は、
        // ロード済みの全候補から「スコア → 救済順 → 投入順」で選定する
        let is_loaded_cand = |c: &CandidateView<'_>| loaded_models.iter().any(|m| m == c.model);
        let has_loaded_rescued = candidates
            .iter()
            .any(|c| c.rescued_seq.is_some() && is_loaded_cand(c));

        if has_loaded_rescued && self.same_model_streak < opts.max_same_model_streak {
            if let Some((idx, _, score)) = candidates
                .iter()
                .enumerate()
                .filter(|(_, c)| is_loaded_cand(c))
                .map(|(i, c)| {
                    let s = compute_effective_score_with_busy(
                        c.route,
                        c.model,
                        loaded_models,
                        ui_busy,
                        c.wait_secs,
                        c.priority_boost,
                        cfg,
                    );
                    (i, c, s)
                })
                .max_by_key(|(_, c, s)| {
                    (
                        *s,
                        std::cmp::Reverse(c.rescued_seq.unwrap_or(u64::MAX)),
                        std::cmp::Reverse(c.enqueued_order),
                    )
                })
            {
                return Some((idx, score));
            }
        }

        // 3. 通常選定：実効スコア降順 → 同点時タイブレーク（ロード済み優先・連続処理上限考慮）→ 投入順
        let streak_reached = self.same_model_streak >= opts.max_same_model_streak;
        let mut best_idx = 0usize;
        let mut best_score = i64::MIN;
        let mut best_tie_loaded = false;
        let mut best_order = u64::MAX;

        for (i, c) in candidates.iter().enumerate() {
            let score = compute_effective_score_with_busy(
                c.route,
                c.model,
                loaded_models,
                ui_busy,
                c.wait_secs,
                c.priority_boost,
                cfg,
            );
            let is_loaded = loaded_models.iter().any(|lm| lm == c.model);
            let is_same_as_last = self
                .last_dispatched_model
                .as_deref()
                .is_some_and(|lm| lm == c.model);
            // 連続処理上限到達時は、同点において直前モデル以外を優先して切替機会を確保
            let tie_prefer = if streak_reached {
                !is_same_as_last
            } else {
                is_loaded
            };

            let is_better = i == 0
                || score > best_score
                || (score == best_score
                    && (tie_prefer && !best_tie_loaded
                        || (tie_prefer == best_tie_loaded && c.enqueued_order < best_order)));

            if is_better {
                best_idx = i;
                best_score = score;
                best_tie_loaded = tie_prefer;
                best_order = c.enqueued_order;
            }
        }

        Some((best_idx, best_score))
    }

    /// 選定されたジョブの起動後にポリシー状態を更新する
    /// （先頭救済対象以外のどのジョブが起動しても厳密に猶予カウントを進める）
    pub fn record_dispatched(&mut self, working_id: &str, model: &str) {
        if let Some(ref head_id) = self.head_rescue_id {
            if head_id == working_id {
                self.head_rescue_id = None;
                self.deferrals_since_head_rescue = 0;
            } else {
                self.deferrals_since_head_rescue =
                    self.deferrals_since_head_rescue.saturating_add(1);
            }
        }

        if self.last_dispatched_model.as_deref() == Some(model) {
            self.same_model_streak = self.same_model_streak.saturating_add(1);
        } else {
            self.last_dispatched_model = Some(model.to_string());
            self.same_model_streak = 1;
        }
    }
}

struct ArbiterState {
    active_slots: HashMap<String, ActiveSlotInfo>,
    queue: Vec<QueuedTicket>,
    options: ArbiterOptions,
    policy: SchedulerPolicyState,
    /// ディスパッチャが最後に取得したロード済みモデル一覧（イベント配信用）
    last_loaded_models: Vec<String>,
    /// スロット解放などディスパッチャ外で発生した状態変化の未配信フラグ
    dirty: bool,
}

/// UI API 向けの実行中スロット表現
#[derive(Debug, Clone, Serialize)]
pub struct ActiveSlotView {
    pub working_id: String,
    pub route: ConnectionRoute,
    pub model: String,
    pub depth: u8,
    pub elapsed_secs: u64,
    pub priority_boost: i32,
    pub effective_score: i64,
}

/// UI API 向けの待機ジョブ表現
#[derive(Debug, Clone, Serialize)]
pub struct QueueItemView {
    pub working_id: String,
    pub route: ConnectionRoute,
    pub model: String,
    pub depth: u8,
    pub wait_secs: u64,
    pub priority_boost: i32,
    pub effective_score: i64,
}

/// UI API 向けのキュー全体スナップショット
#[derive(Debug, Clone, Serialize)]
pub struct QueueSnapshot {
    pub active_slots: usize,
    pub max_concurrent_inferences: usize,
    pub active_working_ids: Vec<String>,
    pub active_items: Vec<ActiveSlotView>,
    pub queued: Vec<QueueItemView>,
}

/// 非プリエンプティブ調停サービス
#[derive(Clone)]
pub struct Arbiter {
    config: SupervisorConfig,
    state: Arc<Mutex<ArbiterState>>,
    notify: Arc<Notify>,
    publisher: EventPublisher,
}

impl Arbiter {
    /// `Arbiter` を生成する
    pub fn new(config: SupervisorConfig, publisher: EventPublisher) -> Self {
        let options = ArbiterOptions::from_config(&config);
        Self {
            config,
            state: Arc::new(Mutex::new(ArbiterState {
                active_slots: HashMap::new(),
                queue: Vec::new(),
                options,
                policy: SchedulerPolicyState::default(),
                last_loaded_models: Vec::new(),
                dirty: false,
            })),
            notify: Arc::new(Notify::new()),
            publisher,
        }
    }

    /// 現在の調停・飢餓管理オプションを取得する
    pub async fn get_options(&self) -> ArbiterOptions {
        self.state.lock().await.options
    }

    /// 調停・飢餓管理オプションを検証・更新する
    pub async fn set_options(
        &self,
        rescue_wait_ui_secs: Option<u64>,
        rescue_wait_agent_secs: Option<u64>,
        rescue_max_deferrals: Option<usize>,
        max_same_model_streak: Option<usize>,
    ) -> SupervisorResult<ArbiterOptions> {
        let mut guard = self.state.lock().await;
        let mut next = guard.options;
        if let Some(v) = rescue_wait_ui_secs {
            next.rescue_wait_ui_secs = v;
        }
        if let Some(v) = rescue_wait_agent_secs {
            next.rescue_wait_agent_secs = v;
        }
        if let Some(v) = rescue_max_deferrals {
            next.rescue_max_deferrals = v;
        }
        if let Some(v) = max_same_model_streak {
            next.max_same_model_streak = v;
        }
        next.validate()?;
        guard.options = next;
        guard.dirty = true;
        drop(guard);
        self.notify.notify_waiters();
        Ok(next)
    }

    /// ジョブを調停キューへ投入し、スロット獲得通知用レシーバを返す
    pub async fn enqueue(
        &self,
        working_id: String,
        route: ConnectionRoute,
        model: String,
        depth: u8,
        cancel_rx: watch::Receiver<bool>,
    ) -> oneshot::Receiver<ArbiterDecision> {
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.state.lock().await;
            guard.queue.push(QueuedTicket {
                working_id,
                route,
                model,
                depth,
                enqueued_at: Instant::now(),
                priority_boost: 0,
                rescued_seq: None,
                cancel_rx,
                decision_tx: Some(tx),
            });
        }
        self.notify.notify_waiters();
        self.publish_queue_event().await;
        rx
    }

    /// 待機中ジョブの手動優先度ブーストを変更する（UI 制御 API 用、順位逆転を明示許可）
    pub async fn update_priority(
        &self,
        working_id: &str,
        priority_boost: i32,
    ) -> SupervisorResult<()> {
        let clamped = priority_boost.clamp(-5, 10);
        {
            let mut guard = self.state.lock().await;
            let Some(item) = guard.queue.iter_mut().find(|t| t.working_id == working_id) else {
                return Err(SupervisorError::JobNotFound(format!(
                    "待機キューに対象ジョブが見つかりません: {working_id}"
                )));
            };
            item.priority_boost = clamped;
        }
        self.notify.notify_waiters();
        self.publish_queue_event().await;
        Ok(())
    }

    /// 現在の実行中スロットと待機キューのスナップショットを返す（ui_busy_mode は読み取り専用）
    pub async fn list_queue_snapshot(&self, loaded_models: &[String]) -> QueueSnapshot {
        let guard = self.state.lock().await;
        let now = Instant::now();
        let ui_busy = guard.policy.ui_busy_mode;

        let mut queued: Vec<QueueItemView> = guard
            .queue
            .iter()
            .map(|t| {
                let wait_secs = now.saturating_duration_since(t.enqueued_at).as_secs();
                let score = compute_effective_score_with_busy(
                    t.route,
                    &t.model,
                    loaded_models,
                    ui_busy,
                    wait_secs,
                    t.priority_boost,
                    &self.config,
                );
                QueueItemView {
                    working_id: t.working_id.clone(),
                    route: t.route,
                    model: t.model.clone(),
                    depth: t.depth,
                    wait_secs,
                    priority_boost: t.priority_boost,
                    effective_score: score,
                }
            })
            .collect();

        queued.sort_by(|a, b| {
            b.effective_score
                .cmp(&a.effective_score)
                .then_with(|| b.wait_secs.cmp(&a.wait_secs))
        });

        let mut active_items: Vec<ActiveSlotView> = guard
            .active_slots
            .values()
            .map(|a| ActiveSlotView {
                working_id: a.working_id.clone(),
                route: a.route,
                model: a.model.clone(),
                depth: a.depth,
                elapsed_secs: now.saturating_duration_since(a.started_at).as_secs(),
                priority_boost: a.priority_boost,
                effective_score: a.effective_score,
            })
            .collect();
        active_items.sort_by(|a, b| {
            b.elapsed_secs
                .cmp(&a.elapsed_secs)
                .then_with(|| a.working_id.cmp(&b.working_id))
        });

        let mut active_ids: Vec<String> = guard.active_slots.keys().cloned().collect();
        active_ids.sort();

        QueueSnapshot {
            active_slots: guard.active_slots.len(),
            max_concurrent_inferences: self.config.max_concurrent_inferences,
            active_working_ids: active_ids,
            active_items,
            queued,
        }
    }

    /// バックグラウンドの調停ディスパッチャを起動する
    pub fn spawn_dispatcher(&self, resource_manager: ResourceManager) -> tokio::task::JoinHandle<()> {
        let arbiter = self.clone();
        tokio::spawn(async move {
            loop {
                let loaded = resource_manager.current_loaded_models().await;
                let changed = arbiter.dispatch_tick(&loaded).await;
                if changed {
                    arbiter.publish_queue_event().await;
                }
                tokio::select! {
                    _ = arbiter.notify.notified() => {}
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                }
            }
        })
    }

    /// 1 回の調停サイクルを実行する（キャンセル・タイムアウト排出＋空きスロットへの割当）
    pub async fn dispatch_tick(&self, loaded_models: &[String]) -> bool {
        let mut guard = self.state.lock().await;
        let now = Instant::now();
        let mut changed = std::mem::take(&mut guard.dirty);

        // 1. 待機中キャンセル・待機タイムアウトを先に排出する
        let mut idx = 0;
        while idx < guard.queue.len() {
            let is_cancelled = *guard.queue[idx].cancel_rx.borrow();
            let wait_secs = now
                .saturating_duration_since(guard.queue[idx].enqueued_at)
                .as_secs();
            let is_timed_out = wait_secs >= self.config.queue_wait_timeout_secs;

            if is_cancelled || is_timed_out {
                let mut ticket = guard.queue.remove(idx);
                if let Some(tx) = ticket.decision_tx.take() {
                    let dec = if is_cancelled {
                        ArbiterDecision::Cancelled
                    } else {
                        ArbiterDecision::TimedOut
                    };
                    let _ = tx.send(dec);
                }
                changed = true;
            } else {
                idx += 1;
            }
        }

        // 1.5. 最後に取得したロード済みモデルとヒステリシス状態を調停サイクル側で更新する
        guard.last_loaded_models = loaded_models.to_vec();
        let loaded_waiting = count_loaded_model_waiting(&guard.queue, loaded_models);
        guard
            .policy
            .update_ui_busy_mode(loaded_waiting, &self.config);

        // 2. 待ち時間超過ジョブへ救済連番を付与する
        let opts = guard.options;
        let ArbiterState {
            ref mut queue,
            ref mut policy,
            ref mut active_slots,
            ..
        } = *guard;

        for t in queue.iter_mut() {
            let wait_secs = now.saturating_duration_since(t.enqueued_at).as_secs();
            policy.assign_rescue_seq(t.route, wait_secs, &mut t.rescued_seq, &opts);
        }

        // 3. 空きスロットがある限り最優先ジョブを 1 件ずつ選定して起動する
        while active_slots.len() < self.config.max_concurrent_inferences && !queue.is_empty() {
            let candidates: Vec<CandidateView<'_>> = queue
                .iter()
                .enumerate()
                .map(|(order, t)| CandidateView {
                    working_id: &t.working_id,
                    route: t.route,
                    model: &t.model,
                    wait_secs: now.saturating_duration_since(t.enqueued_at).as_secs(),
                    enqueued_order: order as u64,
                    priority_boost: t.priority_boost,
                    rescued_seq: t.rescued_seq,
                })
                .collect();

            let Some((best_idx, selected_score)) =
                policy.select_next(&candidates, loaded_models, &self.config, &opts)
            else {
                break;
            };

            let mut selected = queue.remove(best_idx);
            let wid = selected.working_id.clone();
            policy.record_dispatched(&wid, &selected.model);

            active_slots.insert(
                wid.clone(),
                ActiveSlotInfo {
                    working_id: wid.clone(),
                    route: selected.route,
                    model: selected.model.clone(),
                    depth: selected.depth,
                    started_at: now,
                    priority_boost: selected.priority_boost,
                    effective_score: selected_score,
                },
            );
            let grant = ArbiterGrant {
                working_id: wid,
                state: Arc::clone(&self.state),
                notify: Arc::clone(&self.notify),
            };
            if let Some(tx) = selected.decision_tx.take() {
                if tx.send(ArbiterDecision::Granted(grant)).is_err() {
                    // 受信側がすでに消えていた場合は即解放される
                }
            }
            changed = true;
        }

        changed
    }

    async fn publish_queue_event(&self) {
        let loaded = self.state.lock().await.last_loaded_models.clone();
        let snap = self.list_queue_snapshot(&loaded).await;
        if let Ok(val) = serde_json::to_value(&snap) {
            self.publisher.publish(SupervisorEvent::queue_updated(val));
        }
    }
}

fn count_loaded_model_waiting(queue: &[QueuedTicket], loaded_models: &[String]) -> usize {
    if loaded_models.is_empty() {
        return 0;
    }
    queue
        .iter()
        .filter(|t| loaded_models.iter().any(|lm| lm == &t.model))
        .count()
}

/// ヒステリシス判定済みの `ui_busy` を使って実効優先度スコアを算出する
pub fn compute_effective_score_with_busy(
    route: ConnectionRoute,
    model: &str,
    loaded_models: &[String],
    ui_busy: bool,
    wait_secs: u64,
    priority_boost: i32,
    cfg: &SupervisorConfig,
) -> i64 {
    let matches_loaded = loaded_models.iter().any(|lm| lm == model);

    let base: i64 = match route {
        ConnectionRoute::Ui => {
            if matches_loaded || loaded_models.is_empty() {
                // 要求モデルがロード済み（または未ロード）：UI 最優先
                1000
            } else if ui_busy {
                // 混雑状態（ヒステリシス適用後）：先頭へ優先挿入
                950
            } else {
                // 軽混雑：ロード済みモデル待機予約（600）を先に消化
                500
            }
        }
        ConnectionRoute::Mcp => {
            if matches_loaded {
                // 同一モデル連続処理（スラッシング防止）
                600
            } else {
                300
            }
        }
    };

    // 簡易エイジング（UI 上限 1000 / エージェント上限 900 で分離し UI を優先）
    let (aging_start, aging_cap) = match route {
        ConnectionRoute::Ui => (cfg.aging_start_ui_secs, MAX_UI_AGING_SCORE),
        ConnectionRoute::Mcp => (cfg.aging_start_agent_secs, MAX_AGENT_AGING_SCORE),
    };
    let aging_bonus: i64 = if wait_secs >= aging_start {
        let step = cfg.aging_step_secs.max(1);
        let levels = ((wait_secs - aging_start) / step).saturating_add(1);
        (levels as i64).saturating_mul(100)
    } else {
        0
    };

    let aged = base.saturating_add(aging_bonus).min(aging_cap);
    // 手動ブーストはエイジング上限の外側で加算（順位逆転を明示許可）
    aged.saturating_add((priority_boost as i64).saturating_mul(100))
}

/// 設計書 4.3 に基づく実効優先度スコアを算出する（ステートレス版）
#[allow(dead_code)]
pub fn compute_effective_score(
    route: ConnectionRoute,
    model: &str,
    loaded_models: &[String],
    loaded_model_waiting_count: usize,
    wait_secs: u64,
    priority_boost: i32,
    cfg: &SupervisorConfig,
) -> i64 {
    let ui_busy = loaded_model_waiting_count >= cfg.ui_queue_busy_threshold;
    compute_effective_score_with_busy(
        route,
        model,
        loaded_models,
        ui_busy,
        wait_secs,
        priority_boost,
        cfg,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui動的優先度ルールと同一モデル優先が設計書通りであること() {
        let cfg = SupervisorConfig::default();
        let loaded = vec!["model-a".to_string()];

        let s_ui_same =
            compute_effective_score(ConnectionRoute::Ui, "model-a", &loaded, 2, 0, 0, &cfg);
        assert_eq!(s_ui_same, 1000);

        let s_ui_diff_few =
            compute_effective_score(ConnectionRoute::Ui, "model-b", &loaded, 2, 0, 0, &cfg);
        let s_mcp_same =
            compute_effective_score(ConnectionRoute::Mcp, "model-a", &loaded, 2, 0, 0, &cfg);
        assert!(s_mcp_same > s_ui_diff_few);

        let s_ui_diff_busy =
            compute_effective_score(ConnectionRoute::Ui, "model-b", &loaded, 3, 0, 0, &cfg);
        assert!(s_ui_diff_busy > s_mcp_same);
    }

    #[test]
    fn 複数モデル同時ロード時に全ロード済みモデルが一致扱いになること() {
        let cfg = SupervisorConfig::default();
        let loaded = vec!["model-a".to_string(), "model-b".to_string()];

        assert_eq!(
            compute_effective_score(ConnectionRoute::Ui, "model-a", &loaded, 0, 0, 0, &cfg),
            1000
        );
        assert_eq!(
            compute_effective_score(ConnectionRoute::Ui, "model-b", &loaded, 0, 0, 0, &cfg),
            1000
        );
        assert_eq!(
            compute_effective_score(ConnectionRoute::Mcp, "model-b", &loaded, 0, 0, 0, &cfg),
            600
        );
        assert_eq!(
            compute_effective_score(ConnectionRoute::Ui, "model-c", &loaded, 2, 0, 0, &cfg),
            500
        );
        assert_eq!(
            compute_effective_score(ConnectionRoute::Ui, "model-c", &loaded, 3, 0, 0, &cfg),
            950
        );
        assert_eq!(
            compute_effective_score(ConnectionRoute::Mcp, "model-c", &loaded, 0, 0, 0, &cfg),
            300
        );
    }

    #[test]
    fn 簡易エイジングはエージェント上限900でui1000を超えないこと() {
        let cfg = SupervisorConfig::default();
        let loaded = vec!["model-a".to_string()];
        // エージェント別モデル(300) が 180s + 30s*3 = 270s 待機 -> +400 = 700 > 同一モデル(600)
        let aged =
            compute_effective_score(ConnectionRoute::Mcp, "model-b", &loaded, 1, 270, 0, &cfg);
        assert_eq!(aged, 700);

        // 長時間待機してもエージェントは MAX_AGENT_AGING_SCORE(900) を超えず、新着 UI(1000) より低い
        let capped_agent = compute_effective_score(
            ConnectionRoute::Mcp,
            "model-b",
            &loaded,
            1,
            10_000,
            0,
            &cfg,
        );
        assert_eq!(capped_agent, MAX_AGENT_AGING_SCORE);
        assert!(capped_agent < MAX_UI_AGING_SCORE);

        // UI は MAX_UI_AGING_SCORE(1000) が上限
        let capped_ui = compute_effective_score(
            ConnectionRoute::Ui,
            "model-b",
            &loaded,
            0,
            10_000,
            0,
            &cfg,
        );
        assert_eq!(capped_ui, MAX_UI_AGING_SCORE);
    }

    #[test]
    fn ヒステリシスにより待機2件と3件の往復で950と500が振動しないこと() {
        let cfg = SupervisorConfig::default();
        let mut policy = SchedulerPolicyState::default();

        assert!(!policy.update_ui_busy_mode(2, &cfg)); // 初期 false、2件では false 維持
        assert!(policy.update_ui_busy_mode(3, &cfg));  // 3件で true へ昇格
        assert!(policy.update_ui_busy_mode(2, &cfg));  // 2件へ戻っても true を維持（振動しない）
        assert!(!policy.update_ui_busy_mode(1, &cfg)); // 1件以下で false へ降格
        assert!(!policy.update_ui_busy_mode(2, &cfg)); // 再び 2件になっても false 維持
    }

    #[test]
    fn 飢餓管理オプションのバリデーションが上下限を検証すること() {
        let ok = ArbiterOptions {
            rescue_wait_ui_secs: 180,
            rescue_wait_agent_secs: 300,
            rescue_max_deferrals: 10,
            max_same_model_streak: 5,
        };
        assert!(ok.validate().is_ok());

        let bad_wait = ArbiterOptions {
            rescue_wait_ui_secs: 0,
            ..ok
        };
        assert!(bad_wait.validate().is_err());

        let bad_def = ArbiterOptions {
            rescue_max_deferrals: 0,
            ..ok
        };
        assert!(bad_def.validate().is_err());

        let bad_streak = ArbiterOptions {
            max_same_model_streak: 51,
            ..ok
        };
        assert!(bad_streak.validate().is_err());
    }

    #[derive(Clone)]
    struct SimJob {
        id: String,
        route: ConnectionRoute,
        model: String,
        arrive_sec: u64,
        exec_sec: u64,
        boost: i32,
        rescued_seq: Option<u64>,
        became_head_at_dispatch: Option<usize>,
    }

    /// 仮想時計シミュレータ（単一モデルロード・切替コスト反映）
    fn run_virtual_clock_sim(
        mut incoming: Vec<SimJob>,
        switch_sec: u64,
        use_fifo: bool,
        cfg: &SupervisorConfig,
        opts: &ArbiterOptions,
    ) -> (usize, Vec<(String, Option<u64>, Option<usize>, usize)>) {
        incoming.sort_by_key(|j| j.arrive_sec);
        let mut policy = SchedulerPolicyState::default();
        let mut queue: Vec<SimJob> = Vec::new();
        let mut loaded_model: Option<String> = None;
        let mut now: u64 = 0;
        let mut switches: usize = 0;
        let mut dispatches: usize = 0;
        let mut next_inc = 0usize;
        let mut started_log: Vec<(String, Option<u64>, Option<usize>, usize)> = Vec::new();

        while next_inc < incoming.len() || !queue.is_empty() {
            while next_inc < incoming.len() && incoming[next_inc].arrive_sec <= now {
                queue.push(incoming[next_inc].clone());
                next_inc += 1;
            }
            if queue.is_empty() {
                now = incoming[next_inc].arrive_sec;
                continue;
            }

            // 救済対象マーク
            for j in queue.iter_mut() {
                let wait = now.saturating_sub(j.arrive_sec);
                policy.assign_rescue_seq(j.route, wait, &mut j.rescued_seq, opts);
            }
            // 先頭救済対象が確定したディスパッチ番号を記録
            if let Some(min_pos) = queue
                .iter()
                .enumerate()
                .filter_map(|(i, j)| j.rescued_seq.map(|s| (s, i)))
                .min_by_key(|(s, _)| *s)
                .map(|(_, i)| i)
            {
                if queue[min_pos].became_head_at_dispatch.is_none() {
                    queue[min_pos].became_head_at_dispatch = Some(dispatches);
                }
            }

            let loaded_vec: Vec<String> = loaded_model.clone().into_iter().collect();
            let chosen_idx = if use_fifo {
                0
            } else {
                let candidates: Vec<CandidateView<'_>> = queue
                    .iter()
                    .enumerate()
                    .map(|(order, j)| CandidateView {
                        working_id: &j.id,
                        route: j.route,
                        model: &j.model,
                        wait_secs: now.saturating_sub(j.arrive_sec),
                        enqueued_order: order as u64,
                        priority_boost: j.boost,
                        rescued_seq: j.rescued_seq,
                    })
                    .collect();
                policy
                    .select_next(&candidates, &loaded_vec, cfg, opts)
                    .map(|(idx, _)| idx)
                    .unwrap_or(0)
            };

            let job = queue.remove(chosen_idx);
            if !use_fifo {
                policy.record_dispatched(&job.id, &job.model);
            }
            dispatches += 1;
            started_log.push((
                job.id.clone(),
                job.rescued_seq,
                job.became_head_at_dispatch,
                dispatches,
            ));

            if let Some(ref cur) = loaded_model {
                if cur != &job.model {
                    switches += 1;
                    now += switch_sec;
                }
            }
            loaded_model = Some(job.model.clone());
            now += job.exec_sec;
        }

        (switches, started_log)
    }

    #[test]
    fn 仮想時計テスト_観点1_切替削減がfifoの50パーセント以下であること() {
        let cfg = SupervisorConfig::default();
        let opts = ArbiterOptions::from_config(&cfg);
        // 固定条件: 2モデル交互到着・40ジョブ・到着間隔2s・実行5s・切替10s・ブーストなし
        let jobs: Vec<SimJob> = (0..40)
            .map(|i| SimJob {
                id: format!("job-{i:02}"),
                route: ConnectionRoute::Mcp,
                model: if i % 2 == 0 {
                    "model-a".to_string()
                } else {
                    "model-b".to_string()
                },
                arrive_sec: (i as u64) * 2,
                exec_sec: 5,
                boost: 0,
                rescued_seq: None,
                became_head_at_dispatch: None,
            })
            .collect();

        let (fifo_sw, _) = run_virtual_clock_sim(jobs.clone(), 10, true, &cfg, &opts);
        let (arb_sw, _) = run_virtual_clock_sim(jobs, 10, false, &cfg, &opts);

        assert!(fifo_sw >= 30, "FIFO切替数が少なすぎます: {fifo_sw}");
        assert!(
            arb_sw * 2 <= fifo_sw,
            "切替削減不足: arbiter={arb_sw}, fifo={fifo_sw}"
        );
    }

    #[test]
    fn 仮想時計テスト_観点2_手動ブースト連投や負ブーストでも10件以内に救済され切替が増えないこと() {
        let cfg = SupervisorConfig::default();
        let opts = ArbiterOptions {
            rescue_wait_ui_secs: 180,
            rescue_wait_agent_secs: 300,
            rescue_max_deferrals: 10,
            max_same_model_streak: 5,
        };

        // 固定条件: 到着間隔3s・実行5s・切替10s。
        // 序盤にモデルBの負ブースト(-5)と通常ジョブを複数入れ、その後モデルAへ正ブースト(+5)を連投
        let mut jobs: Vec<SimJob> = Vec::new();
        jobs.push(SimJob {
            id: "seed-a".to_string(),
            route: ConnectionRoute::Mcp,
            model: "model-a".to_string(),
            arrive_sec: 0,
            exec_sec: 5,
            boost: 0,
            rescued_seq: None,
            became_head_at_dispatch: None,
        });
        // 救済対象になる別モデル（負ブースト含む）
        for k in 0..3 {
            jobs.push(SimJob {
                id: format!("starve-b-{k}"),
                route: ConnectionRoute::Mcp,
                model: "model-b".to_string(),
                arrive_sec: (k as u64 + 1) * 3,
                exec_sec: 5,
                boost: if k == 0 { -5 } else { 0 },
                rescued_seq: None,
                became_head_at_dispatch: None,
            });
        }
        // モデルAへの正ブースト連投（100件、序盤から同時到着させてモデルB群を飢餓状態にする）
        for i in 0..100 {
            jobs.push(SimJob {
                id: format!("boost-a-{i:03}"),
                route: ConnectionRoute::Mcp,
                model: "model-a".to_string(),
                arrive_sec: (i as u64 + 1) * 3,
                exec_sec: 5,
                boost: 5,
                rescued_seq: None,
                became_head_at_dispatch: None,
            });
        }

        let (fifo_sw, _) = run_virtual_clock_sim(jobs.clone(), 10, true, &cfg, &opts);
        let (arb_sw, log) = run_virtual_clock_sim(jobs, 10, false, &cfg, &opts);

        // 1. すべての先頭救済対象が確定から以後 10 件以内に開始されたこと
        let mut rescued_starts: Vec<(u64, usize)> = Vec::new();
        for (id, rseq, head_at, started_at) in &log {
            if let Some(h) = head_at {
                let delta = started_at.saturating_sub(*h);
                assert!(
                    delta <= opts.rescue_max_deferrals,
                    "救済対象 {id} が 10 件以内に開始されませんでした: delta={delta}"
                );
            }
            if let Some(seq) = rseq {
                rescued_starts.push((*seq, *started_at));
            }
        }
        assert!(
            !rescued_starts.is_empty(),
            "救済対象が 1 件も発生していません"
        );

        // 2. 複数の救済対象が救済対象になった順（rescued_seq 昇順）で開始されたこと
        for win in rescued_starts.windows(2) {
            assert!(
                win[0].0 < win[1].0,
                "救済対象の開始順序が逆転しました: {:?}",
                rescued_starts
            );
        }

        // 3. 単純 FIFO 比でモデル切替回数が増えていないこと
        assert!(
            arb_sw <= fifo_sw,
            "飢餓救済によりモデル切替が増加しました: arbiter={arb_sw}, fifo={fifo_sw}"
        );
    }

    #[tokio::test]
    async fn 非プリエンプティブに1スロットずつ調停され手動ブーストが効くこと() {
        let cfg = SupervisorConfig::default();
        let pub_ = EventPublisher::new(64);
        let arbiter = Arbiter::new(cfg, pub_);
        let loaded = vec!["m-a".to_string()];

        let (_tx1, rx1) = watch::channel(false);
        let (_tx2, rx2) = watch::channel(false);
        let (_tx3, rx3) = watch::channel(false);

        let d1 = arbiter
            .enqueue(
                "j1".to_string(),
                ConnectionRoute::Mcp,
                "m-a".to_string(),
                3,
                rx1,
            )
            .await;
        let d2 = arbiter
            .enqueue(
                "j2".to_string(),
                ConnectionRoute::Mcp,
                "m-b".to_string(),
                3,
                rx2,
            )
            .await;
        let d3 = arbiter
            .enqueue(
                "j3".to_string(),
                ConnectionRoute::Mcp,
                "m-b".to_string(),
                3,
                rx3,
            )
            .await;

        // j3 の優先度をブースト（順位逆転）
        arbiter.update_priority("j3", 5).await.unwrap();

        arbiter.dispatch_tick(&loaded).await;
        let grant3 = match d3.await.unwrap() {
            ArbiterDecision::Granted(g) => g,
            _ => panic!("j3 が獲得できるはず"),
        };

        let snap = arbiter.list_queue_snapshot(&loaded).await;
        assert_eq!(snap.active_slots, 1);
        assert_eq!(snap.queued.len(), 2);

        drop(grant3);
        tokio::time::sleep(Duration::from_millis(30)).await;
        arbiter.dispatch_tick(&loaded).await;
        let grant1 = match d1.await.unwrap() {
            ArbiterDecision::Granted(g) => g,
            _ => panic!("j1 が獲得できるはず"),
        };
        drop(grant1);
        tokio::time::sleep(Duration::from_millis(30)).await;
        arbiter.dispatch_tick(&loaded).await;
        assert!(matches!(d2.await.unwrap(), ArbiterDecision::Granted(_)));
    }

    #[tokio::test]
    async fn スロット解放時に待機キューが空でもchangedがtrueとなりqueue_updatedを配信できること() {
        let cfg = SupervisorConfig::default();
        let pub_ = EventPublisher::new(64);
        let mut rx_ev = pub_.subscribe();
        let arbiter = Arbiter::new(cfg, pub_);

        let (_tx1, rx1) = watch::channel(false);
        let d1 = arbiter
            .enqueue(
                "j-only".to_string(),
                ConnectionRoute::Ui,
                "m-a".to_string(),
                2,
                rx1,
            )
            .await;
        let _ = rx_ev.recv().await;

        assert!(arbiter.dispatch_tick(&[]).await);
        let grant = match d1.await.unwrap() {
            ArbiterDecision::Granted(g) => g,
            _ => panic!("j-only が獲得できるはず"),
        };

        let active_snap = arbiter.list_queue_snapshot(&[]).await;
        assert_eq!(active_snap.active_items.len(), 1);
        assert_eq!(active_snap.active_items[0].working_id, "j-only");
        assert_eq!(active_snap.active_items[0].model, "m-a");

        drop(grant);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(arbiter.dispatch_tick(&[]).await);
        arbiter.publish_queue_event().await;

        let ev = rx_ev.recv().await.unwrap();
        assert_eq!(ev.event_type, "queue_updated");
        let payload = ev.payload.unwrap();
        assert_eq!(payload["active_slots"], 0);
        assert_eq!(payload["active_items"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn 投入と優先度変更でヒステリシス状態が維持されること() {
        let arbiter = Arbiter::new(SupervisorConfig::default(), EventPublisher::new(64));
        arbiter.state.lock().await.policy.ui_busy_mode = true;

        let (_tx, rx) = watch::channel(false);
        let _d = arbiter
            .enqueue("j1".into(), ConnectionRoute::Mcp, "m-a".into(), 0, rx)
            .await;
        assert!(arbiter.state.lock().await.policy.ui_busy_mode);

        arbiter.update_priority("j1", 1).await.unwrap();
        assert!(arbiter.state.lock().await.policy.ui_busy_mode);
    }

    #[test]
    fn 救済対象が多数でも同一モデルのuiが先に選ばれること() {
        let cfg = SupervisorConfig::default();
        let opts = ArbiterOptions::from_config(&cfg);
        let mut policy = SchedulerPolicyState::default();
        let loaded = vec!["m-a".to_string()];
        let ids: Vec<String> = (0..20).map(|i| format!("agent-{i}")).collect();

        let mut candidates: Vec<CandidateView<'_>> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| CandidateView {
                working_id: id,
                route: ConnectionRoute::Mcp,
                model: "m-a",
                wait_secs: 400,
                enqueued_order: i as u64,
                priority_boost: 0,
                rescued_seq: Some(i as u64 + 1),
            })
            .collect();
        candidates.push(CandidateView {
            working_id: "ui-new",
            route: ConnectionRoute::Ui,
            model: "m-a",
            wait_secs: 0,
            enqueued_order: 20,
            priority_boost: 0,
            rescued_seq: None,
        });

        let (idx, _) = policy
            .select_next(&candidates, &loaded, &cfg, &opts)
            .unwrap();
        assert_eq!(candidates[idx].working_id, "ui-new");
    }
}
