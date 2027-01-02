# 調停アルゴリズム（Arbiter）リファレンス

> **更新日**: 2027-01-02
> **対象コード**: [arbiter.rs](../src/service/arbiter.rs) / [config.rs](../src/config.rs)
> **関連正本**: [architecture.md](architecture.md) / [roadmap.md](roadmap.md) / [phase6_to_8_roadmap.md](archive/phase6_to_8_roadmap.md)

---

## 1. 概要と基本原則

`Arbiter` は、限られた推論スロット（既定 `1`）を UI 経路・外部エージェント（MCP）経路の要求間で調停するサービスです。

- **非プリエンプティブ原則**: 実行中の推論（`ArbiterGrant` 保持中のジョブ）は強制中断せず、完了・解放後に次ジョブを選定する（明示的なキャンセル要求のみ例外）。
- **複数モデル同時ロード対応**: `ResourceManager::current_loaded_models()` が返すロード済み**全モデル集合**に対して一致判定を行う。2 つ目以降のロード済みモデルも「一致」として扱う。
- **RAII スロット管理**: 選定されたジョブには `ArbiterGrant` を発行し、ドロップ時にスロットを返却して `dirty = true`・`notify_waiters()` により次サイクルを即時起床する。

---

## 2. 全体の流れ（シーケンス図）

```mermaid
sequenceDiagram
    participant Client as UI / 外部エージェント
    participant Arb as Arbiter (調停器)
    participant RM as ResourceManager
    participant Run as InferenceRunner
    participant UI as WebSocket UI

    Client->>Arb: enqueue(ジョブ投入)
    Arb-->>UI: queue_updated 配信

    loop スロット空き / 通知 / 500ms ごと (dispatch_tick)
        Arb->>RM: current_loaded_models()
        RM-->>Arb: ロード済み全モデル一覧
        Arb->>Arb: 1. キャンセル・タイムアウト排出
        Arb->>Arb: 2. 待ち時間超過に救済連番 (rescued_seq) 付与
        Arb->>Arb: 3. ヒステリシス更新 (ui_busy_mode)
        Arb->>Arb: 4. 次ジョブ選定 (①強制救済 → ②バッチ救済 → ③スコア選定)

        alt 空きスロットあり
            Arb->>Run: ArbiterGrant 付与 (スロット占有開始)
            Arb->>Arb: record_dispatched (猶予カウント / 連続数更新)
            Arb-->>UI: queue_updated 配信
            Note over Run: 非プリエンプティブ実行 (途中中断なし)
            Run->>Arb: 完了・ArbiterGrant を Drop (スロット解放)
            Arb-->>UI: queue_updated 配信 (次サイクルを即時起床)
        end
    end
```

---

## 3. 1 回の選定ロジック（フローチャート）

```mermaid
flowchart TD
    Start["空きスロットあり・待機キュー非空"] --> Head["先頭救済対象を特定 (rescued_seq 最小)"]
    Head --> CheckForce{"先頭救済対象あり かつ<br/>(猶予カウント >= 上限-1<br/>または ロード済み待機 == 0)?"}

    CheckForce -- "はい" --> PickForce["① 強制救済:<br/>先頭救済対象を無条件で選定<br/>(ブースト連投でも上限件数以内保証)"]
    CheckForce -- "いいえ" --> CheckBatch{"連続処理数 < 上限 かつ<br/>ロード済みモデルに<br/>救済対象が残っている?"}

    CheckBatch -- "はい" --> PickBatch["② バッチ救済:<br/>ロード済み全候補から<br/>スコア → 救済順 → 投入順で選定"]
    CheckBatch -- "いいえ" --> Score["③ 通常選定:<br/>全候補の実効スコア算出<br/>min(base + aging, UI:1000/MCP:900) + boost*100"]

    Score --> Tie{"スコア同点?"}
    Tie -- "いいえ" --> PickTop["最高スコアを選定"]
    Tie -- "はい" --> Streak{"連続処理数 >= 上限?"}
    Streak -- "いいえ" --> PickLoaded["ロード済み一致を優先 → 投入順"]
    Streak -- "はい" --> PickOther["直前モデル以外を優先 → 投入順"]

    PickForce --> Update["起動記録: 猶予カウント更新<br/>(先頭救済対象以外の起動は全件+1)"]
    PickBatch --> Update
    PickTop --> Update
    PickLoaded --> Update
    PickOther --> Update
```

---

## 4. 実効スコア計算式とヒステリシス

$$\text{effective\_score} = \min(\text{base} + \text{aging\_bonus},\ \text{cap}) + (\text{priority\_boost} \times 100)$$

### 4.1 ベーススコア（`base`）

| 経路 | 条件 | `base` | 設計意図 |
| :--- | :--- | ---: | :--- |
| **UI** | ロード済みモデル集合に一致（または未ロード `[]`） | **1000** | 対話 UI を優先 |
| **UI** | 別モデル かつ `ui_busy_mode == true` | **950** | 混雑時に UI を前倒し |
| **MCP** | ロード済みモデル集合に一致 | **600** | 同一モデル連続処理（切替削減） |
| **UI** | 別モデル かつ `ui_busy_mode == false` | **500** | 軽混雑時はロード済み処理を先に消化 |
| **MCP** | 別モデル | **300** | 切替コスト大のため後回し |

### 4.2 ヒステリシス（`ui_busy_mode`）
`950 ⇄ 500` の境界でロード済み待機件数が増減しても順位が振動しないよう、昇格と降格の閾値を分離しています（`ui_queue_busy_threshold` 既定 `3`）：

- **昇格（`false → true`）**: ロード済み一致の待機件数が **`3 件以上`**
- **維持**: **`2 件`** の場合は前回状態を維持
- **降格（`true → false`）**: ロード済み一致の待機件数が **`1 件以下`**
- `ui_busy_mode` は調停サイクル（`dispatch_tick`）でのみ更新する。キュー表示（`list_queue_snapshot`）や優先度変更・投入では状態を変えない。

### 4.3 簡易エイジング（`aging_bonus` / 上限 `cap`）
- 待機開始から `aging_start` を超えると、以降 `aging_step_secs`（既定 `30 秒`）ごとに `+100` 点。
- 上限を経路ごとに分離し、古いエージェント要求が新着 UI（`1000`）を上回らないようにする：
  - **UI 経路**: 開始 `60 秒`、上限 **`1000`**（`MAX_UI_AGING_SCORE`）
  - **MCP 経路**: 開始 `180 秒`、上限 **`900`**（`MAX_AGENT_AGING_SCORE`）

### 4.4 手動ブースト（`priority_boost`）
- 範囲: **`-5 〜 +10`**（UI 制御 API `POST /api/queue/:working_id/priority` から設定）。
- エイジング上限の**外側**で `priority_boost × 100` が加算されるため、ユーザー操作による明示的な順位逆転が可能。

---

## 5. 飢餓救済とユーザー指定オプション

### 5.1 救済対象化と厳密な猶予カウント
1. 待ち時間が救済閾値を超えたジョブ（負ブースト付与ジョブも含む）へ、救済対象になった順の連番 **`rescued_seq`** を採番する。
2. `rescued_seq` が最小のジョブを **先頭救済対象（`head_rescue_id`）** とする。
3. **厳密な猶予カウント**: 先頭救済対象が確定した後に、**先頭救済対象以外のどのジョブが起動しても（手動ブースト付き・UI ジョブを含む）** `deferrals_since_head_rescue` を `+1` する。
4. オフバイワン防止のため、**`deferrals_since_head_rescue >= rescue_max_deferrals.saturating_sub(1)`**（既定 `10` のとき最大 9 件猶予後の 10 件目）または `loaded_waiting == 0` に達した時点で先頭救済対象を強制起動する。
5. **切替抑制バッチ救済**: ロード済みモデルに救済対象があり連続処理上限未達の場合は、ロード済みの全候補から **スコア → 救済順 → 投入順** で選定する（同一モデルの UI 優先を保ちつつ、他モデルへの往復切替を防ぐ）。
6. **保証の範囲**: 件数の保証は先頭救済対象の 1 件に対するもの。2 件目以降は先頭になってから数え直す。保証は開始件数であり、待ち時間の上限ではない。

### 5.2 ユーザー指定オプション（`GET / POST /api/options`）
範囲外の値は **`400 Bad Request`** で明示拒否されます。

| パラメータ名 | 既定値 | 許容範囲 | 役割 |
| :--- | ---: | :--- | :--- |
| `rescue_wait_ui_secs` | `180` 秒 | `10..=3600` | UI 経路が救済対象になる待ち時間 |
| `rescue_wait_agent_secs` | `300` 秒 | `10..=3600` | エージェント経路が救済対象になる待ち時間 |
| `rescue_max_deferrals` | `10` 件 | `1..=50` | 先頭救済対象確定後に必ず開始するまでの件数上限 |
| `max_same_model_streak` | `5` 件 | `1..=50` | バッチ救済・同点タイブレーク時の同一モデル連続上限 |

---

## 6. 仮想時計シミュレーションテスト（2 観点個別判定）

副作用のない `SchedulerPolicyState` に対して仮想時計を適用し、以下の 2 観点を独立した単体テスト（`cargo test --offline`）で検証しています。

| 観点 | 固定試験条件 | 合格基準 |
| :--- | :--- | :--- |
| **観点 1（切替削減）** | 2 モデル交互到着・計 40 ジョブ・到着間隔 2 秒・実行時間 5 秒・モデル切替 10 秒・ブーストなし | モデル切替回数が単純 FIFO の **50% 以下** |
| **観点 2（飢餓防止・切替抑制両立）** | 序盤に別モデル救済候補 3 件（うち 1 件は負ブースト `-5`）＋モデル A へ正ブースト `+5` を 100 件連投・到着間隔 3 秒・実行時間 5 秒・切替 10 秒 | ① 全先頭救済対象が確定から **10 件以内** に開始<br>② 複数救済対象が `rescued_seq` 昇順で開始<br>③ 単純 FIFO 比でモデル切替が増加しないこと |
| **追加テスト 1（ヒステリシス維持）** | `ui_busy_mode = true` の状態で `enqueue` および `update_priority` を実行 | キュー投入や優先度変更（イベント配信）で `ui_busy_mode` が `false` へリセットされないこと |
| **追加テスト 2（バッチ救済時の UI 優先）** | ロード済みモデルに救済対象エージェント 20 件＋新着 UI 1 件が待機 | バッチ救済中でも同一モデルの新着 UI（スコア 1000）がエージェント（900）より先に選ばれること |
