# <img src="assets/tsukigasa.png" alt="月暈" width="40" align="absmiddle" /> Tsukigasa LLM Supervisor（月暈）

[![Platform: Windows x64](https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-0078D6?logo=windows)](README.md)
[![Rust: 1.89+](https://img.shields.io/badge/Rust-1.89%2B-orange?logo=rust)](Cargo.toml)
[![MCP: 2025-03-26](https://img.shields.io/badge/MCP-2025--03--26-purple)](README.md)
[![License: Source-Available](https://img.shields.io/badge/License-Source--Available%20(Personal%20Use)-red)](LICENSE)

[日本語](#日本語) | [English](#english)

<a id="日本語"></a>

**Tsukigasa LLM Supervisor（月暈）** は、Windows 上で **Ollama**・**llama.cpp**・**LM Studio**（実験的・実機未検証）を統合管理する **Local LLM Supervisor / Local LLM Inference Scheduler** です。単なるチャット UI やクライアントではなく、以下の 3 領域を 1 つの軽量常駐基盤として統合しています：

1. **Local LLM Management（ローカル LLM 管理）**: 複数バックエンドのモデル切替・常駐管理・GGUF モデル運用。
2. **GPU Resource Scheduling（GPU リソース管理・調停）**: VRAM / RAM 予算を考慮した非プリエンプティブな推論ジョブ調停と切替コスト低減。
3. **MCP Inference Infrastructure（仮想 MCP サーバー）**: IDE や複数エージェントからの推論ジョブ投入・状態照会・結果取得・取消を共通窓口で提供。

本体サーバー（`tsukigasa-llm-supervisor.exe`）とタスクトレイランチャー（`tsukigasa-llm-supervisor-tray.exe`）の 2 つの軽量実行ファイルで構成され、**外部 CDN やランタイム外部ファイルに依存しない単一 HTML 同梱の Web UI** と、外部エージェント向けの **仮想 MCP 窓口（Streamable HTTP ＋ `stdio` ブリッジ）** を備えています。

> **ライセンスに関する重要な注意**: 本ソフトウェアは OSI 認定のオープンソース（OSS）ではなく、**個人所有環境での私的利用限定・再配布禁止の Source-Available ライセンス**（[LICENSE](LICENSE)）で提供されています。法人・組織利用、勤務先 PC での私用、個人事業主／フリーランスを含む事業・商用利用には事前の書面契約が必要です。また、**Anthropic 社（Claude・ClaudeBot を含む）によるクローラー取得・学習・評価等の利用は禁止**されています。

---

## 解決する課題

- **モデルのロード・アンロードの繰り返しと遅いモデル切替**
  - 複数クライアントが別モデルを要求すると発生しやすい切替待ちに対し、**Arbiter（非プリエンプティブ調停器）** が UI 優先・同一モデル優先・ヒステリシスで切替回数を抑え、**RAM スワップ** で再切替待ち時間を短縮します。
- **複数モデル運用時の VRAM 不足**
  - GPU メモリを実測（`nvidia-smi`＋`llama.cpp` ログ）で把握し、**VRAM 予算管理・MoE キャッシュ最適化・LRU 退避** によって VRAM 枯渇を防ぎます。
- **複数 IDE・エージェントからの推論要求の衝突**
  - 限られた GPU スロットへの同時要求を **推論ジョブキュー** で一元調停し、エイジングと飢餓救済により特定ジョブの待ち続けを防ぎます。
- **推論バックエンド運用の分断**
  - Ollama・`llama.cpp`（`llama-server`）・LM Studio（実験的・実機未検証）を**共通の仮想 MCP 窓口・Web UI** から統一的に扱えます。

---

## ローカル LLM バックエンド管理

月暈は推論エンジンそのものではなく、既存の推論バックエンドを上位レイヤーから管理・調停するスーパーバイザーです。

- **Ollama**: `ollama pull` 済みモデルの切替・ロード状態管理、VRAM 監視、思考深度制御に対応。
- **`llama.cpp` / `llama-server`**: GGUF モデル管理、`llama-server` の Router 常駐による無再起動モデル切替、MoE VRAM キャッシュ最適化、ストレージ種別に応じた並列チャンク RAM スワップ、モデル最大コンテキスト長の自動検出と段階バケット拡張（縮小再起動なし）、非互換 GGUF の事前検出、共有フォルダへの GGUF 直接登録に対応。
- **LM Studio（実験的・実機未検証）**: 実装済み（単体テストで応答パース確認済み、実機起動下での検証は未実施）。

---

## ローカル LLM 推論向け仮想 MCP サーバー

MCP 対応クライアントや IDE から `http://127.0.0.1:18080/mcp`（Streamable HTTP `POST /mcp` JSON-RPC 2.0 サブセット）または `stdio` ブリッジ経由で接続し、複数の推論バックエンドを共通インターフェースで利用できます。

- **公開ツール（4 種）**: `submit_job`（推論ジョブ／複数モデル議会の投入、`num_ctx` 指定可）、`get_job_status`（状態照会・結果取得）、`cancel_job`（ジョブ取消）、`list_models`（利用可能・ロード済みモデル一覧）。
- **責務の境界（重要）**: 月暈の仮想 MCP は**推論ジョブ管理専用**であり、一般的なツール実行・承認・中継を行う MCP サーバーとは目的が異なります。ツールの実行・承認・中継は IDE / クライアント側で完結します。
- **プロトコル対応範囲**: MCP リビジョン **`2025-03-26`**（`2024-11-05` 互換）。`GET /mcp` SSE ストリームは未実装（`405 Method Not Allowed` を返却）。JSON-RPC バッチ受信は未対応（単一リクエストのみ）。

---

## 技術的特徴と将来構想の区別

### 実装済み（v0.1.0）
- **Model Residency Management**: RAM スワップ（`auto` / `auto_offset` / `fixed` 予算）、並列プリフェッチ、LRU 退避。
- **VRAM-aware / RAM-aware Scheduling**: 実測ログ＋`nvidia-smi` のハイブリッド VRAM 分離計測、OS 安全マージンを考慮した RAM オフロード・スワップ予算。
- **GPU Resource Arbitration**: 実行中推論を中断しない非プリエンプティブ調停、UI 優先・同一モデル優先・ヒステリシス・エイジング・飢餓救済。
- **Multi-backend Architecture**: Ollama / `llama.cpp` / LM Studio（実験的・実機未検証）の登録・単一選択切替。
- **Multi-Model Council（議会）**: 役割付きマルチモデル議論・ローリング要約・構造化投票・議長統合再投票。
- **Windows 子プロセス保護・内蔵 Web UI**: Job Object（`KILL_ON_JOB_CLOSE`）による `llama-server` ゾンビ防止、240° 円弧ゲージ、VRAM/RAM 分離バー、`SSD ⇄ RAM ⇄ VRAM` フロー図、ワンクリック解放モード。

### 将来構想（未実装・後日公開予定）
- ローカル認証トークンの導入（マルチユーザー環境対応）
- VS Code / Antigravity 拡張機能（`.vsix`）の公開（UI・専用 README 整備後）
- `GET /mcp` SSE ストリームおよび MCP `2025-06-18` 対応の検討
- LM Studio の実機動作検証

---

## 実測ベンチマーク（個人開発環境）

> ※ 個人開発環境（Windows / **RTX 2070 SUPER 8 GB VRAM** / **64 GB RAM**）での実測値であり、統計的再現性を保証するものではありません。ストレージ種別・RAM 使用量・キャッシュ状態・`moe-cache-fit` 有無などの測定条件が異なる結果は単純比較できません。

- **MoE VRAM キャッシュ自動最適化**（2026-12-28 / `J:` SATA QLC SSD）: `Ornith-1.5-35B-A3B-Q4_K_M`（20.7 GB）を 8 GB VRAM 上で推論した際、`-ngl 19` 固定比で生成速度 **7.86 → 45.80 tok/s（5.83 倍）**（[詳細レポート](docs/benchmarks/moe_and_ram_swap.md)）。
- **RAM スワップ切替**（2026-12-28 / `J:` SATA QLC SSD）: 7B × 9B の往復切替 TTFT が **149.5 秒 → 3.03 秒（49.4 倍）**（[詳細レポート](docs/benchmarks/moe_and_ram_swap.md)）。
- **NVMe SSD 移行＆MCP 経路統一**（2026-12-31 / `K:` NVMe SSD）: 7B × 9B の初回プリウォーム **1,263.8〜1,276.0 MiB/s**、再切替 **1.45〜1.46 GiB/s（3.0〜3.6 秒）**、4 ターン議会 **26.27 秒**（前回 `J:` SATA QLC SSD 環境の 53.97 秒に対する実測比較。測定条件差の詳細は[詳細レポート](docs/benchmarks/ram_swap_benchmark.md)を参照）。
  - ※ 20 GiB 級 35B-A3B ペアでは `CUDA_Host` 18.4 GiB 確保が律速となるため、プリウォームをスキップする運用（`fixed` 16 GiB 等）が安定・高速でした。

---

## クイックスタート（配布版で最初の推論まで）

> **準備中**: 初回バイナリ配布（[GitHub Releases](https://github.com/tsukuyo-rs/tsukigasa-llm-supervisor/releases)）は現在準備中です。それまでは下の「[ソースからのビルド・配布パッケージ生成](#ソースからのビルド配布パッケージ生成)」をご利用ください。

1. **入手と検証**: [GitHub Releases](https://github.com/tsukuyo-rs/tsukigasa-llm-supervisor/releases) から配布物 `tsukigasa-llm-supervisor-v0.1.0-win-x64.zip` と `SHA256SUMS.txt` を入手し、PowerShell でハッシュを算出して `SHA256SUMS.txt` の該当行の値と一致することを確認します。
   ```powershell
   Get-FileHash .\tsukigasa-llm-supervisor-v0.1.0-win-x64.zip -Algorithm SHA256
   ```
2. **展開**: 任意のフォルダへ ZIP を展開します（または Inno Setup インストーラー版を実行）。
3. **起動**: **`tsukigasa-llm-supervisor-tray.exe`** をダブルクリックします（黒い画面なしで通知領域へ常駐し、裏で本体サーバーが自動起動します）。
4. **ダッシュボードを開く**: タスクトレイアイコンをダブルクリックするか、ブラウザで `http://127.0.0.1:18081/` を開きます。
5. **バックエンド設定**: 「オプション」タブでアクティブバックエンド（`Ollama` / `llama-cpp` / `LM Studio`）を選択します（`llama-cpp` を使う場合は `llama-server.exe` のパスと共有モデルフォルダを指定）。設定は即時自動保存されます。
6. **モデルの準備**: まだモデルを用意していない場合は、Ollama なら事前に `ollama pull <モデル名>` で取得、`llama-cpp` なら「オプション」タブからの GGUF 登録または共有モデルフォルダへの配置を行います。
7. **最初の推論**: 「深度付きチャット」タブでモデルと思考深度（Lv.1〜Lv.7）を選び、メッセージを送信します。

---

## 動作環境

- **OS**: Windows 10 / Windows 11 (x64)
- **対応 LLM バックエンド**（いずれか 1 つ以上）: [Ollama](https://ollama.com/) / [llama.cpp](https://github.com/ggml-org/llama.cpp) (`llama-server.exe`) / [LM Studio](https://lmstudio.ai/)（実験的対応・実機未検証）
- **GPU（任意）**: NVIDIA GPU（`nvidia-smi` により VRAM 総量・空きを実測取得）

---

## 起動方法・クライアント連携

起動後は以下がループバック（`127.0.0.1`）限定で待ち受けます：
- **内蔵 Web UI**: `http://127.0.0.1:18081/`
- **仮想 MCP（Streamable HTTP）**: `http://127.0.0.1:18080/mcp`

### 1. タスクトレイ常駐ランチャー（推奨）
- **`tsukigasa-llm-supervisor-tray.exe`** をダブルクリックして常駐起動します。
- 右クリックメニューから「監視ダッシュボードを開く」「モデルを完全解放 (VRAM+RAM)」「再起動」「Windows 起動時に自動起動」「安全終了」を操作できます。
- ※ トレイランチャーは既定ポート `18081` 固定で監視します。環境変数 `SUPERVISOR_UI_PORT` でポートを変更する場合は、`tsukigasa-llm-supervisor.exe` を直接起動してください。

### 2. ターミナルから直接起動（ログ確認用）
```powershell
.\tsukigasa-llm-supervisor.exe
```

### 3. 外部 MCP クライアントからの接続
- **Streamable HTTP 対応クライアント**: `http://127.0.0.1:18080/mcp` へ接続（`POST /mcp` JSON-RPC 2.0 サブセット、対応 MCP プロトコルリビジョン: `2025-03-26`／`2024-11-05` 互換。`GET /mcp` SSE ストリームは未実装で `405 Method Not Allowed` を返却。JSON-RPC バッチ受信は未対応で単一リクエストのみ）。
- **`stdio` 専用クライアント**: 本体起動後、クライアント側の起動コマンドに以下を指定：
  ```powershell
  tsukigasa-llm-supervisor.exe bridge
  ```
- 公開ツール: `submit_job`（`mode: "infer" | "council"`, `num_ctx` 指定可）, `get_job_status`, `cancel_job`, `list_models`

---

## セキュリティと保護範囲

- **ループバック限定バインド**: すべての HTTP / WebSocket / MCP 窓口は `127.0.0.1` にのみバインドされ、LAN や外部ネットワークからは到達できません。
- **`Host` / `Origin` ヘッダ検証（CSRF・DNS Rebinding 対策）**: 両ポート（`18080` MCP / `18081` UI）のすべてのエンドポイントで `Host` ヘッダおよびブラウザ由来の `Origin` ヘッダを検証し、不一致時は `403 Forbidden` を返却します。
- **窓口分離による権限制限**: モデル解放・設定変更・GGUF 登録・安全終了などの管理／破壊的操作は `18081`（UI 窓口）のみに限定しており、`18080`（仮想 MCP 窓口）からは実行できません（`18080` で許可される状態変更は `submit_job` / `cancel_job` による推論ジョブの投入・キャンセルのみです）。
- **守れない範囲（受容済みリスク）**: 初回公開版は単一ユーザー専用であり、ローカル認証トークンは未導入です。**同一 PC 上で動作する他のローカルプロセスや同一マシン上の他ユーザーからの接続は防護対象外**となります。共有 PC や不特定多数がログインする環境での利用は想定していません。

---

## ソースからのビルド・配布パッケージ生成

- **推奨ビルド環境**: Rust 1.89 以上（検証済み環境: `Rust 1.100.1`、MSVC ツールチェーン）、Python 3.11 以上

```powershell
# 単体テスト
cargo test

# リリースビルド（本体 exe + タスクトレイ exe）
cargo build --release
```
※ 完全にオフライン環境でビルドする場合は、事前にオンライン環境で `cargo fetch` を実行したうえで `--offline` を付与してください。

### 配布パッケージ（ZIP / インストーラー）の一括生成
```powershell
python scripts\package_release.py
```
以下が `dist/` 配下へ自動生成されます：
- `dist/tsukigasa-llm-supervisor-v0.1.0-win-x64.zip`（ポータブル配布版）
- `dist/TsukigasaLlmSupervisor-Setup-0.1.0.exe`（※ [Inno Setup 6](https://jrsoftware.org/isinfo.php) 導入環境のみ自動生成。未導入時は `winget install JRSoftware.InnoSetup` 後に再実行）
- `dist/SHA256SUMS.txt`

---

## 開発者向けドキュメント

詳細な設計・内部仕様・ベンチマーク・回帰検証手順は `docs/` 配下に整理しています（※ リポジトリ内ドキュメントへのリンクです。ZIP 配布版には `docs/` は未同梱）：
- アーキテクチャ設計書: [docs/architecture.md](docs/architecture.md)
- 処理フロー・API リファレンス: [docs/api_and_flow.md](docs/api_and_flow.md)
- 全ファイル・全 API 詳細解説: [docs/reference.md](docs/reference.md)
- MoE 最適化＆RAM スワップ実測レポート: [docs/benchmarks/moe_and_ram_swap.md](docs/benchmarks/moe_and_ram_swap.md)
- RAM スワップ＆RAM→VRAM 転送ベンチマーク（NVMe 移行後）: [docs/benchmarks/ram_swap_benchmark.md](docs/benchmarks/ram_swap_benchmark.md)
- 開発ロードマップ: [docs/roadmap.md](docs/roadmap.md)

---

## ライセンス・帰属表示

- **本体ライセンス**: [LICENSE](LICENSE)（Tsukuyomi Japan Code Lab 独自 Source-Available ライセンス v1.0）
  - 個人所有環境での私的利用限定・再配布禁止・勤務先 PC での私用禁止・Anthropic 社（Claude・ClaudeBot 含む）によるクローラー取得／学習利用禁止。
- **法人・組織・個人事業主・商用利用のお問い合わせ**: 法人・組織は所属組織の公式メールアドレス、個人事業主・フリーランスは事業用メールアドレスまたは本人確認可能な連絡先より `contact.tjcl@gmail.com` までご連絡ください（書面による個別契約が必要です）。
- **サードパーティ製クレート帰属表示**: [THIRD_PARTY_NOTICES.txt](THIRD_PARTY_NOTICES.txt)（全依存 Rust クレートはパーミッシブ系ライセンスのみを採用・自動監査済み）

---

<a id="english"></a>

# <img src="assets/tsukigasa.png" alt="Tsukigasa" width="40" align="absmiddle" /> Tsukigasa LLM Supervisor (English)

**Tsukigasa LLM Supervisor** is a Windows-native **Local LLM Supervisor and Local LLM Inference Scheduler** that unifies **Ollama**, **llama.cpp**, and **LM Studio** (experimental, not yet verified on a live instance) under a single **GPU Resource Management** layer. Rather than being another chat frontend, it integrates three core domains in one lightweight resident runtime:

1. **Local LLM Management**: Multi-backend model switching, model residency management, and GGUF model operations.
2. **GPU Resource Scheduling**: VRAM-aware and RAM-aware arbitration with non-preemptive inference job scheduling to reduce switching overhead.
3. **MCP Inference Infrastructure**: A virtual **MCP Server for Local LLM** inference that exposes unified job submission, status polling, result retrieval, and cancellation to IDEs and multi-agent clients.

It ships as two lightweight Rust executables — the core server (`tsukigasa-llm-supervisor.exe`) and the system tray launcher (`tsukigasa-llm-supervisor-tray.exe`) — featuring a **single-HTML embedded Web UI with zero external runtime dependencies** and a **virtual MCP endpoint (Streamable HTTP + `stdio` bridge)**.

> **Important License Notice**: This software is **not** OSI-approved Open Source (OSS). It is provided under a **Source-Available, personal-use-only, no-redistribution license** ([LICENSE](LICENSE)). Any organizational, employer-issued device, sole proprietorship, freelance, or commercial use requires a separate written agreement. **Crawling, training, evaluation, or other use by Anthropic (including Claude and ClaudeBot) is strictly prohibited.** The Japanese version of `LICENSE` is authoritative.

## Problems Tsukigasa Addresses

- **Repeated model unloading/reloading and slow model switching**: The non-preemptive **Arbiter** minimizes swaps using UI priority, same-model affinity, and hysteresis, while **RAM swap** accelerates switching back to recently used models.
- **Limited VRAM when running multiple models**: Hybrid VRAM accounting (`nvidia-smi` + `llama.cpp` logs), MoE VRAM cache optimization, and LRU eviction help keep memory usage within safe budgets.
- **Competing inference requests from multiple clients and agents**: Requests from IDEs, agents, and local chat share a single GPU slot through a centralized inference queue with aging and starvation rescue.
- **Fragmented local LLM backend operations**: Manage Ollama, `llama.cpp` (`llama-server`), and LM Studio (experimental) through one consistent Web UI and MCP inference endpoint.

## Local LLM Backend Management

Tsukigasa does not replace inference engines; it operates as a management and arbitration layer on top of existing local LLM backends.

- **Ollama**: Model switching, load-state tracking, VRAM monitoring, and thinking-depth control for models pulled via `ollama pull`.
- **`llama.cpp` / `llama-server`**: GGUF model management, zero-restart model switching in Router mode, MoE VRAM cache optimization, storage-aware parallel chunked RAM swap, max context-length detection with bucketed auto-expansion (no shrink-restarts), pre-load incompatibility checks, and direct GGUF registration into the shared folder.
- **LM Studio (Experimental, Unverified)**: Adapter implemented and unit-tested against mocked payloads, not yet verified against a live LM Studio instance.

## MCP Server for Local LLM Inference

MCP-compatible clients and IDEs connect to `http://127.0.0.1:18080/mcp` (Streamable HTTP `POST /mcp` JSON-RPC 2.0 subset) or via the `stdio` bridge to access multiple backends through one common API.

- **Exposed Tools (4)**: `submit_job` (`mode: "infer" | "council"`, optional `num_ctx`), `get_job_status`, `cancel_job`, and `list_models`.
- **Responsibility Boundary (Important)**: Tsukigasa's virtual MCP server is strictly for **inference job management**. Unlike general-purpose tool-execution or relay MCP servers, tool execution, approval, and proxying remain inside the IDE / client.
- **Protocol Coverage**: Supports MCP revision **`2025-03-26`** (with `2024-11-05` compatibility). `GET /mcp` SSE stream is not implemented (`405 Method Not Allowed`). JSON-RPC batch requests are not supported (single request only).

## Technical Highlights vs. Planned Work

### Implemented (v0.1.0)
- **Model Residency Management**: RAM swap (`auto` / `auto_offset` / `fixed` budgets), parallel prefetching, and LRU eviction.
- **VRAM-aware / RAM-aware Scheduling**: Hybrid VRAM accounting (`stderr` + `nvidia-smi`) and OS safety-margin-aware RAM budgets.
- **GPU Resource Arbitration**: Non-preemptive scheduling with UI priority, same-model affinity, hysteresis, aging, and starvation rescue.
- **Multi-backend Architecture**: Single-active switching across Ollama, `llama.cpp`, and LM Studio (experimental).
- **Multi-Model Council**: Role-assigned multi-model discussion, rolling summarization, structured voting, and chair-synthesized revote.
- **Windows Safety & Embedded Web UI**: Job Object (`KILL_ON_JOB_CLOSE`) cleanup for `llama-server` child processes, 240° arc gauges, VRAM/RAM breakdown bar, `SSD ⇄ RAM ⇄ VRAM` flow view, and one-click unload modes.

### Planned / Future Work (Not Yet Implemented or Released)
- Local authentication tokens for multi-user environments
- Public release of the VS Code / Antigravity extension (`.vsix`) after UI and documentation completion
- `GET /mcp` SSE stream and evaluation of MCP `2025-06-18` support
- Live verification with LM Studio

## Measured Benchmarks (Personal Dev Machine)

> Measured on a personal development machine (Windows / **RTX 2070 SUPER 8 GB VRAM** / **64 GB RAM**). These figures are single-environment observations rather than statistically reproduced lab benchmarks; results under different drives, RAM availability, cache states, or `moe-cache-fit` settings should not be compared directly.

- **MoE VRAM Cache Optimization** (2026-12-28 / `J:` SATA QLC SSD): Running `Ornith-1.5-35B-A3B-Q4_K_M` (20.7 GB) on 8 GB VRAM improved decode throughput from **7.86 → 45.80 tok/s (5.83x)** compared to fixed `-ngl 19` ([report](docs/benchmarks/moe_and_ram_swap.md)).
- **RAM Swap Model Switching** (2026-12-28 / `J:` SATA QLC SSD): Round-trip switching TTFT for a 7B × 9B pair dropped from **149.5 s → 3.03 s (49.4x)** ([report](docs/benchmarks/moe_and_ram_swap.md)).
- **NVMe SSD Migration & Unified MCP Path** (2026-12-31 / `K:` NVMe SSD): Initial prewarm reached **1,263.8–1,276.0 MiB/s**, warm re-switching reached **1.45–1.46 GiB/s (3.0–3.6 s)**, and a 4-turn council finished in **26.27 s** (observed comparison against 53.97 s on the earlier `J:` SATA QLC SSD run; see the [report](docs/benchmarks/ram_swap_benchmark.md) for measurement differences).
  - For 20 GiB-class 35B-A3B pairs, `CUDA_Host` allocation (18.4 GiB) became the bottleneck, so skipping prewarm (e.g., `fixed` 16 GiB budget) was faster and more stable.

## Quickstart

> **Coming Soon**: Prebuilt binary releases on [GitHub Releases](https://github.com/tsukuyo-rs/tsukigasa-llm-supervisor/releases) are currently being prepared. Until then, please build from source using the instructions in [Building from Source](#building-from-source) below.

1. **Download & Verify**: Download `tsukigasa-llm-supervisor-v0.1.0-win-x64.zip` and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/tsukuyo-rs/tsukigasa-llm-supervisor/releases), then verify the SHA-256 hash matches the corresponding entry in `SHA256SUMS.txt`.
   ```powershell
   Get-FileHash .\tsukigasa-llm-supervisor-v0.1.0-win-x64.zip -Algorithm SHA256
   ```
2. **Extract**: Extract the ZIP archive to any folder (or run the Inno Setup installer if provided).
3. **Launch**: Double-click **`tsukigasa-llm-supervisor-tray.exe`** (starts in the Windows notification area without a console window and automatically launches the core server).
4. **Open Dashboard**: Double-click the tray icon or open `http://127.0.0.1:18081/` in a browser.
5. **Configure Backend**: Open the Options tab and choose your active backend (`Ollama` / `llama-cpp` / `LM Studio`). For `llama-cpp`, specify the path to `llama-server.exe` and your shared model directory. Changes are saved automatically.
6. **Prepare a Model**: If you do not have a model yet, pull one via `ollama pull <model>` (for Ollama) or register/place a GGUF file in the shared directory (for `llama-cpp`).
7. **First Inference**: Open the Chat tab, select a model and thinking depth (`Lv.1`–`Lv.7`), and send a message.

## Endpoints & MCP Integration

- **Web UI**: `http://127.0.0.1:18081/` (loopback only)
- **Virtual MCP (Streamable HTTP)**: `http://127.0.0.1:18080/mcp` (loopback only)
  - `POST /mcp` JSON-RPC 2.0 subset supporting protocol revision **`2025-03-26`** (with `2024-11-05` compatibility). `GET /mcp` SSE stream is not implemented and returns `405 Method Not Allowed`. JSON-RPC batch requests are not supported (single request only).
- **`stdio` Bridge**: For `stdio`-only MCP clients, configure:
  ```powershell
  tsukigasa-llm-supervisor.exe bridge
  ```
- Exposed tools: `submit_job` (`mode: "infer" | "council"`, optional `num_ctx`), `get_job_status`, `cancel_job`, `list_models`.

## Security Scope

- **Loopback-Only Binding**: All HTTP, WebSocket, and MCP listeners bind strictly to `127.0.0.1`.
- **`Host` / `Origin` Validation**: Both ports (`18080` and `18081`) validate `Host` and `Origin` headers (exact match against the active UI port `http://localhost:<ui_port>` / `http://127.0.0.1:<ui_port>`) and reject mismatches with `403 Forbidden`. Note: the tray launcher (`tsukigasa-llm-supervisor-tray.exe`) monitors default port `18081` only; launch `tsukigasa-llm-supervisor.exe` directly when overriding `SUPERVISOR_UI_PORT`.
- **Port Separation**: Administrative and destructive operations (model unload, option changes, GGUF import, shutdown) are restricted to `18081` (UI) only. Port `18080` (MCP) only permits job state changes via `submit_job` / `cancel_job`.
- **Accepted Risk**: Designed for single-user personal machines without local auth tokens. Other local processes or users on the same PC are outside the protection boundary.

## Building from Source

- **Requirements**: Rust 1.89 or later (verified on `Rust 1.100.1`, MSVC toolchain), Python 3.11 or later.
  ```powershell
  cargo test
  cargo build --release
  python scripts\package_release.py
  ```
- **Third-Party Notices**: [THIRD_PARTY_NOTICES.txt](THIRD_PARTY_NOTICES.txt) (all 87 Rust crates audited as permissive licenses only).
- **Commercial / Organizational Licensing Inquiries**: Organizations must contact from an official organizational email address; sole proprietors/freelancers from a business or verifiable contact: `contact.tjcl@gmail.com` (a separate written agreement is required).
- **Documentation** (in repository; not bundled in the ZIP archive):
  - [docs/architecture.md](docs/architecture.md)
  - [docs/api_and_flow.md](docs/api_and_flow.md)
  - [docs/reference.md](docs/reference.md)
  - [docs/benchmarks/moe_and_ram_swap.md](docs/benchmarks/moe_and_ram_swap.md)
  - [docs/benchmarks/ram_swap_benchmark.md](docs/benchmarks/ram_swap_benchmark.md)
  - [docs/roadmap.md](docs/roadmap.md)
