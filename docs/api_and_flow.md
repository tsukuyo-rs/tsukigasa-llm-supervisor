# Tsukigasa LLM Supervisor（月暈） 処理フロー・API・運用リファレンス（v0.1.0）

> **更新日**: 2027-01-02
> **関連正本**: `docs/architecture.md`（v1.5） / `docs/roadmap.md` / `docs/archive/phase6_to_8_roadmap.md` / `docs/benchmarks/moe_and_ram_swap.md` / `docs/benchmarks/ram_swap_benchmark.md`

本ドキュメントは、**v0.1.0 時点**における **マルチバックエンド推論（Ollama / `llama.cpp` Router / LM Studio［実験的・実機未検証］）・コンテキスト長自動拡張＆モデル最大長クランプ・並列チャンク RAM スワップ・VRAM 実測ハイブリッド・議会（Council）・GGUF 登録・ワンクリック解放** の処理フローと検証手順をまとめたものです。

---

## 1. 推論・コンテキスト長決定・`llama.cpp` Router 実行シーケンス

```mermaid
sequenceDiagram
    participant Caller as "UI / 外部エージェント (MCP)"
    participant Runner as "service::runner (InferenceRunner)"
    participant Cap as "service::capability"
    participant Res as "service::resource_manager"
    participant Arb as "service::arbiter"
    participant Llama as "LlamaCppManagedAdapter (Router)"

    Caller->>Runner: "submit(model, depth, prompt, num_ctx?, history)"
    Runner->>Arb: "enqueue (UI優先・ヒステリシス・飢餓救済)"
    Arb-->>Runner: "ArbiterGrant 付与 (非プリエンプティブ)"
    Runner->>Cap: "max_context_length_for(model) 照会"
    Runner->>Res: "loaded_context_length_for(model) + get_ctx_options()"
    Note over Runner: "resolve_target_num_ctx(): 段階バケット自動拡張 / 縮小再起動なし / モデル最大長クランプ"
    Runner->>Res: "plan_allocation(model, target_ctx) (VRAM予算ガード)"
    Runner->>Llama: "chat_stream(model, effective_num_ctx)"
    Note over Llama: "Router常駐 (--models-preset / load-mode=none / log-verbosity=4 / --moe-cache-fit)"
    Llama-->>Runner: "SSEストリーム (thinking / delta / usage)"
    Runner-->>Caller: "WSテレメトリ配信 + 最終結果保存"
```

---

## 2. VRAM 実測ハイブリッド ＋ RAM オフロード／RAM スワップ可視化フロー

```mermaid
flowchart LR
    Stderr["llama-server stderr/stdout (CUDA0 model/KV/RS/compute, --moe-cache-mib / CUDA_Host除外)"] --> Tracker["LlamaVramTracker (モデル別)"]
    NvSmi["nvidia-smi (GPU総量・空き / プロセス別VRAM)"] --> Reconcile["reconcile_loaded_models_vram()"]
    Tracker --> Reconcile
    Reconcile --> Breakdown["compute_vram_breakdown() (KV実測優先)"]
    WinRam["Windows API (GlobalMemoryStatusEx / K32GetPerformanceInfo)"] --> Snap["ResourceSnapshot"]
    RamCache["RAMスワップ LRU常駐ハンドル (NVMe/SATA 8並列プリフェッチ)"] --> Snap
    Breakdown --> Snap
    Snap --> UI["内蔵 Web UI (240°円弧ゲージ / VRAM・RAM分離バー / データフロー図 / モデル管理表)"]
```

- **VRAM 3 色分離**: `その他 (OS/他アプリ)`・`モデル重み＋MoEキャッシュ＋計算`（モデル別区切り）・`KV(実測) / KV(推計)` に分離し、`CUDA_Host` や `CPU_Mapped` などのホスト RAM バッファは VRAM から除外する。
- **RAM 分離表示**: `OS・他アプリ実使用`・`モデル RAM`（オフロード実行中 `size_bytes - size_vram_bytes` ＋ RAM スワップキャッシュ常駐を重複排除して緑表示）・`OS キャッシュ済（スタンバイ）` の 3 区分で可視化する。

---

## 3. 議会（Council）実行シーケンス

```mermaid
sequenceDiagram
    participant Caller as "UI / 外部エージェント (MCP)"
    participant Council as "service::council"
    participant Res as "service::resource_manager"
    participant Runner as "service::runner -> Arbiter"

    Caller->>Council: "convene(topic, participants, max_rounds, chair_model, allow_serial, num_ctx?)"
    Council->>Res: "check_serial_requirement() + RAMウォームアップ(有効時)"
    alt "同時ロード不可 かつ allow_serial == false"
        Council-->>Caller: "409 / serial_fallback_required"
    else "実行許可"
        Council-->>Caller: "親 working_id 即時返却 (mode='council')"
        loop "ラウンド 1..=max_rounds x 各参加モデル"
            Note over Council: "議論履歴肥大時は compress ターンでローリング要約"
            Council->>Runner: "1ターンずつ子ジョブ投入 (Arbiter経由)"
            Runner-->>Council: "発言 + thinking -> WS council(turn) 配信"
        end
        loop "最終構造化投票 (全参加モデル)"
            Council->>Runner: "vote 子ジョブ投入"
        end
        opt "合意未達 かつ chair_model あり"
            Council->>Runner: "議長統合 -> 再投票 (初回投票は不変保持)"
        end
        Council-->>Caller: "完了レコード確定 (WS council_completed)"
    end
```

---

## 4. 仮想 MCP 窓口（`http://127.0.0.1:18080/mcp`）ツール仕様

プロトコル対応: Streamable HTTP `POST /mcp` JSON-RPC 2.0 サブセット（**`2025-03-26`** 既定 / `2024-11-05` 互換）。`GET /mcp` SSE ストリームは未実装（`405 Method Not Allowed`）、JSON-RPC バッチ受信は未対応（単一リクエストのみ）。

| ツール名 | 主な引数 | 概要 |
| :--- | :--- | :--- |
| `submit_job` | `mode` (`infer`/`council`), `model`, `depth` (1〜7), `prompt`, `max_tokens?`, `num_ctx?`, `continue_from?`, `idempotency_key?` | 非同期ジョブを受付し、乱数 `working_id` を即時返却。`num_ctx` 未指定時は既定値＋入力自動拡張・モデル最大長自動クランプが適用される |
| `get_job_status` | `working_id`, `include_turns?` | 状態・結合済み結果・`truncated_reason`・エラー詳細を返却（期限切れは `expired`、不存在は `not_found`） |
| `cancel_job` | `working_id` | 所有一致の待機中・実行中ジョブへキャンセル要求 |
| `list_models` | なし | `Arbiter` 非経由でモデル一覧・Capability（思考対応・量子化・MoE・対応 KVQ・最大コンテキスト長・対応外理由・ロード状態）を返却 |

---

## 5. 検証手順

```powershell
# 単体テスト（71件）
cargo test --offline

# リリースビルド（本体 exe + タスクトレイ exe）
cargo build --release --offline

# 統合 E2E 回帰テスト（開発用）
python scripts\verify_phase7.py  # 開発用回帰検証スクリプト（公開リポジトリ未同梱）
```
