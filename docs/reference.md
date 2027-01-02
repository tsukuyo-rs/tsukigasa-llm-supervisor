# Tsukigasa LLM Supervisor（月暈） 全ファイル・全API詳細解説書（v0.1.0）

> **更新日**: 2027-01-02
> **関連正本**: `docs/architecture.md`（v1.5） / `docs/roadmap.md` / `docs/archive/phase6_to_8_roadmap.md`

本ドキュメントは、**v0.1.0 時点**における **`src/` 配下 31 ファイル** および **`web/src/` 配下 8 ファイル（`build.rs` により単一 HTML へ自動結合・バイナリ内蔵・外部依存ゼロ・4 タブ構成）** のレイヤー構成・全モジュール責務・全 HTTP/WS API・永続化設定を網羅した詳細リファレンスです。

---

## 1. 全体構造とレイヤー構成（v0.1.0）

```mermaid
flowchart LR
    Browser["Web ブラウザ (127.0.0.1:18081/)"] -->|"GET /, REST API, WS /ws"| UiWs["server::ui_ws"]
    StdioClient["stdio MCP クライアント"] -->|"stdin/stdout"| Bridge["bridge"]
    Bridge -->|"POST /mcp (18080)"| VirtualMCP["server::virtual_mcp"]
    McpClient["Streamable HTTP MCP クライアント"] -->|"POST /mcp (18080)"| VirtualMCP

    VirtualMCP -->|"mode=infer"| Runner["service::runner"]
    VirtualMCP -->|"mode=council"| Council["service::council"]
    VirtualMCP -->|"list_models"| CapReg["service::capability"]
    UiWs --> Runner
    UiWs --> Council
    UiWs --> ModelSync["service::model_sync"]

    Council --> Runner
    Council --> ResMgr["service::resource_manager"]
    Council --> JobMgr["service::job_manager"]
    Runner --> Arbiter["service::arbiter"]
    Runner --> ResMgr
    Runner --> CapReg
    Runner --> Router["service::backend_router"]

    Router --> Ollama["adapter::ollama"]
    Router --> LlamaCpp["adapter::llama_cpp"]
    Router --> LmStudio["adapter::openai_compat"]
```

---

## 2. `src/` 全 31 ファイル一覧と責務

| ファイル | 層 | 主な責務 |
| :--- | :--- | :--- |
| `src/main.rs` | Entry | 設定読込、`data/settings.json` 復元、各サービス結線、UI/MCP サーバ起動・安全終了 |
| `src/bin/supervisor_tray.rs` | Entry | Windows ネイティブ タスクトレイ常駐ランチャー（`tsukigasa-llm-supervisor-tray.exe`、外部クレートゼロ・既定ポート `18081` 固定） |
| `src/config.rs` | Config | 環境変数・既定値・モデルプロファイル・予算閾値定義、`default_allowed_origins_for_port`（`SUPERVISOR_UI_PORT` 追従） |
| `src/error.rs` | Error | 統一エラー型 `SupervisorError` / `SupervisorResult<T>`（`Result<T, E>` 伝搬） |
| `src/boundary/mod.rs` | Boundary | 境界モジュール公開 |
| `src/boundary/llm.rs` | Boundary | `LlmBackend` トレイト、`LoadedModelInfo`（`kv_cache_bytes` 含む）、`DetectedModelMeta`（`incompatible_reason` / `max_context_length` 含む） |
| `src/boundary/storage.rs` | Boundary | `JobJournal` トレイト・ジャーナルレコード型 |
| `src/adapter/mod.rs` | Adapter | アダプタモジュール公開 |
| `src/adapter/http_client.rs` | Adapter | `hyper` 直接利用の軽量ローカル HTTP/1.1 クライアント（TLS・外部依存削減） |
| `src/adapter/ollama.rs` | Adapter | Ollama ネイティブ API（`/api/chat`, `/api/ps`, `/api/tags`, `/api/show` 最大 ctx・MoE・量子化・思考検出） |
| `src/adapter/llama_cpp.rs` | Adapter | `llama-server` ライフサイクル管理（`ProcessJobGuard` による Windows Job Object 保護・Router プリセット INI 自動生成・MoE VRAM キャッシュ・並列チャンク RAM スワップ・`effective_ram_swap_budget_bytes()`・`stderr`/`stdout` VRAM 実測トラッカー・GGUF ヘッダ事前検査・`-t` スレッド数・KV 量子化フォールバック） |
| `src/adapter/openai_compat.rs` | Adapter | OpenAI 互換 API（`llama.cpp` 単一モード `/props`・`/slots`、LM Studio `/api/v0/models` 実測［実験的・実機未検証］） |
| `src/adapter/storage/mod.rs` | Adapter | ストレージモジュール公開 |
| `src/adapter/storage/journal.rs` | Adapter | 所有者限定権限 JSONL ジャーナル（`fsync`・サイズ上限 1 世代ローテーション） |
| `src/adapter/storage/settings.rs` | Adapter | `data/settings.json` 永続化ストア（`PersistedSettings`・所有者限定権限） |
| `src/service/mod.rs` | Service | サービスモジュール公開 |
| `src/service/arbiter.rs` | Service | 非プリエンプティブ調停・UI 優先・ヒステリシス・エイジング・飢餓救済・仮想時計テスト |
| `src/service/backend_router.rs` | Service | マルチバックエンド登録・単一アクティブ選択・プレフィックス付きモデルルーティング |
| `src/service/capability.rs` | Service | モデル能力レジストリ（思考制御・表示名・量子化・MoE・対応 KVQ・最大 ctx・対応外理由管理） |
| `src/service/council.rs` | Service | 複数モデル議会・ローリング要約（`compress`）・構造化投票・議長統合再投票・RAM ウォームアップ |
| `src/service/depth.rs` | Service | 7 段階思考深度プロファイルとシステムプロンプト解決 |
| `src/service/event_publisher.rs` | Service | WebSocket 向け有界 Pub/Sub イベントブロードキャスト |
| `src/service/job_manager.rs` | Service | ジョブ状態遷移・冪等キー・墓標（`expired` / `not_found` 区別）・トランスクリプト・CSV 出力対策 |
| `src/service/model_sync.rs` | Service | Ollama `manifests` / `manifests-v2` → 共有フォルダへのハードリンク同期（重複抑止・非破壊） |
| `src/service/resource_manager.rs` | Service | `nvidia-smi`＋`stderr` ハイブリッド VRAM 実測・Windows RAM/スタンバイキャッシュ実測・`compute_ram_swap_budget_bytes()`（`auto` / `auto_offset` / `fixed` 共通計算）・予算ガード・LRU 退避・コンテキスト長設定保持 |
| `src/service/runner.rs` | Service | 推論実行・会話履歴組み立て・`resolve_target_num_ctx()`（段階バケット自動拡張・縮小再起動防止・モデル最大長クランプ）・出力上限・Auto-Continue |
| `src/server/mod.rs` | Server | サーバモジュール公開 |
| `src/server/security.rs` | Server | ローカル `Host` / `Origin` 完全一致検証（DNS Rebinding / CSRF 対策、`vscode-webview://` 無条件許可なし） |
| `src/server/ui_ws.rs` | Server | 内蔵 Web UI 配信（`include_str!(concat!(env!("OUT_DIR"), "/index.html"))`）・全 HTTP REST API・WebSocket `/ws` |
| `src/server/virtual_mcp.rs` | Server | 仮想 MCP 窓口（Streamable HTTP `POST /mcp`、`2025-03-26` / `2024-11-05` ネゴシエーション、`submit_job` / `get_job_status` / `cancel_job` / `list_models`） |
| `src/bridge/mod.rs` | Bridge | 独立 `stdio-to-HTTP` ブリッジ（`stdio` 専用 MCP クライアント互換用） |

---

## 3. UI HTTP / WebSocket API 全エンドポイント（`127.0.0.1:18081`）

| メソッド | パス | 概要 |
| :--- | :--- | :--- |
| `GET` | `/` | 内蔵 Web UI（単一 HTML）配信 |
| `GET` | `/ws` | リアルタイムイベント・テレメトリ配信（WebSocket） |
| `POST` | `/api/shutdown` | スーパーバイザー安全終了（子プロセス停止＋状態保存） |
| `GET` / `POST` | `/api/jobs` | ジョブ一覧取得 / UI チャット推論ジョブ投入 |
| `GET` | `/api/jobs/:working_id` | 個別ジョブ状態・結果取得（`410 expired` / `404 not_found` 区別） |
| `POST` | `/api/jobs/:working_id/cancel` | ジョブキャンセル要求 |
| `POST` | `/api/council` | 複数モデル議会（Council）招集 |
| `GET` | `/api/council/:working_id` | 議会結果・ターンログ取得 |
| `GET` | `/api/queue` | 調停キュー一覧取得 |
| `POST` | `/api/queue/:working_id/priority` | 手動優先度ブースト更新 |
| `GET` | `/api/resources` | VRAM 3 色内訳・RAM 分離内訳・ロード済み／RAM キャッシュ済みモデル・データフロー状態取得 |
| `GET` | `/api/models` | バックエンド別利用可能モデル一覧（`?refresh=1` で強制再スキャン） |
| `GET` | `/api/models/capabilities` | モデル能力一覧（表示名・量子化・対応 KVQ・最大 ctx・MoE・思考対応・対応外理由） |
| `POST` | `/api/models/think_mode` | 思考制御の手動上書き（`auto` / `bool` / `none`） |
| `POST` | `/api/models/display_name` | 表示名モード切替（`auto` / `default` / `manual`） |
| `POST` | `/api/models/active_params` | MoE アクティブパラメータ手動設定 |
| `POST` | `/api/models/detect_think` | Ollama 思考対応の個別再検出 |
| `POST` | `/api/models/preload` | 指定モデルの VRAM 事前ロード |
| `POST` | `/api/models/unload` | 指定モデルの解放（`also_unload_ram: true` で VRAM＋RAM 完全解放） |
| `POST` | `/api/models/unload_all` | 全モデル一括解放（`?mode=all` / `vram_only` / `ram_only`） |
| `POST` | `/api/models/ram_preload` | 指定モデルの RAM スワップキャッシュ事前読込 |
| `POST` | `/api/models/ram_unload` | 指定モデルの RAM キャッシュ解放 |
| `POST` | `/api/models/ram_unload_all` | 全 RAM キャッシュ解放 |
| `POST` | `/api/models/sync` | Ollama → 共有モデルフォルダのハードリンク同期（`dry_run` 対応） |
| `POST` | `/api/models/import_gguf` | 選択 GGUF の共有フォルダ（`custom/`）登録（任意で `ollama create` 同時実行） |
| `POST` | `/api/system/pick_folder` | OS ネイティブフォルダ選択ダイアログ |
| `POST` | `/api/system/pick_file` | OS ネイティブファイル選択ダイアログ（フィルタ指定対応） |
| `POST` | `/api/system/probe_llama_cpp` | `llama-server` バイナリ・CUDA DLL フォルダ自動検出 |
| `GET` / `POST` | `/api/options` | 全オプション取得・更新（即時 `data/settings.json` 永続化） |
| `GET` | `/api/logs/export` | ログエクスポート（JSON / CSV 数式インジェクション対策・プライバシーマスク） |
| `POST` | `/api/logs/reset` | ジョブ一覧・ジャーナル・トランスクリプトの個別リセット |

---

## 4. `data/settings.json` 主な永続化項目

- バックエンド選択・共有パス: `active_backend`, `shared_models_dir`, `ollama_models_dir`
- `llama.cpp` 管理: `llama_server_path`, `llama_cpp_dll_dir`, `llama_cpp_port`, `llama_cpp_ngl`, `llama_offload_mode`, `llama_flash_attn`, `llama_moe_cache_mode`, `llama_moe_cache_mib`, `llama_threads`
- コンテキスト長・ロード戦略: `default_num_ctx`, `auto_ctx_expand`, `allow_multi_model_load`, `max_loaded_models_mode`, `max_loaded_models`, `enable_ram_swap`, `ram_swap_budget_mode`（`auto` / `auto_offset` / `fixed`）, `ram_swap_budget_offset_gb`, `ram_swap_budget_gb`, `council_ram_warmup`
- KV 量子化: `backend_quant_settings`, `model_quant_caps`
- モデル個別設定: `manual_display_names`, `display_name_modes`, `manual_think_modes`, `manual_active_params`
- 調停・保護・ログ: `rescue_wait_ui_secs`, `rescue_wait_agent_secs`, `rescue_max_deferrals`, `max_same_model_streak`, `max_job_exec_secs`, `max_job_output_kib`, `record_transcript`, `privacy_mask_record`, `privacy_mask_export`, `max_log_file_mb`
