# Tsukigasa LLM Supervisor（月暈）

[![Platform: Windows x64](https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-0078D6?logo=windows)](README.md)
[![Rust: 1.89+](https://img.shields.io/badge/Rust-1.89%2B-orange?logo=rust)](Cargo.toml)
[![MCP: 2025-03-26](https://img.shields.io/badge/MCP-2025--03--26-purple)](README.md)
[![License: Source-Available](https://img.shields.io/badge/License-Source--Available%20(Personal%20Use)-red)](LICENSE)

[日本語](#日本語) | [English](#english)

<a id="日本語"></a>

複数の IDE・エージェントやユーザーチャットが 1 台の GPU を取り合う環境で、ローカル LLM への推論要求を一元的に調停・管理し、**モデル切替ロスや VRAM 枯渇を防ぐ** Windows ネイティブ常駐スーパーバイザーです。

本体サーバー（`tsukigasa-llm-supervisor.exe`）とタスクトレイランチャー（`tsukigasa-llm-supervisor-tray.exe`）の 2 つの軽量実行ファイルで構成され、**外部 CDN やランタイム外部ファイルに依存しない単一 HTML 同梱の Web UI** と、外部エージェント向けの **仮想 MCP 窓口（Streamable HTTP ＋ `stdio` ブリッジ）** を提供します。

> **ライセンスに関する重要な注意**: 本ソフトウェアは OSI 認定のオープンソース（OSS）ではなく、**個人所有環境での私的利用限定・再配布禁止の Source-Available ライセンス**（[LICENSE](LICENSE)）で提供されています。法人・組織利用、勤務先 PC での私用、個人事業主／フリーランスを含む事業・商用利用には事前の書面契約が必要です。また、**Anthropic 社（Claude・ClaudeBot を含む）によるクローラー取得・学習・評価等の利用は禁止**されています。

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

## 主な特徴

- **非プリエンプティブ調停（Arbiter）**: 実行中の推論を中断せず、UI 優先・同一モデル優先・ヒステリシス・エイジング・飢餓救済によりモデル切替回数を最小化。
- **Windows 標準 3 バックエンド（単一選択）**: `Ollama` / `llama.cpp`（`llama-server` 自動管理） / `LM Studio`（実験的対応・実機未検証）を登録・切替可能。
- **`llama.cpp` 最適化管理**: Router 常駐による無再起動モデル切替、MoE VRAM キャッシュ最適化、ストレージ種別に応じた並列チャンク RAM スワップ、実測ログ＋`nvidia-smi` による VRAM 3 色分離、モデル最大コンテキスト長自動検出＆段階バケット自動拡張（縮小再起動なし）、GGUF 非互換モデルの事前検出、共有フォルダへの GGUF 直接登録。
- **複数モデル「議会（Council）」**: 役割付きマルチモデル議論・ローリング自動要約・構造化投票・議長統合再投票。
- **内蔵 Web UI**: 240° 円弧ゲージ、VRAM/RAM 分離バー（オフロード・キャッシュ統合表示）、`SSD ⇄ RAM ⇄ VRAM` フロー図、ワンクリックモデル解放モード。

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

# Tsukigasa LLM Supervisor (English)

A Windows-native resident supervisor that centrally arbitrates and manages local LLM inference requests across multiple IDEs, agents, and user chats on a single GPU to **minimize model-switching overhead and prevent VRAM exhaustion**.

It consists of two lightweight executables — the core server (`tsukigasa-llm-supervisor.exe`) and the system tray launcher (`tsukigasa-llm-supervisor-tray.exe`) — providing a **single-HTML embedded Web UI with zero external runtime dependencies** and a **virtual MCP endpoint (Streamable HTTP + `stdio` bridge)** for external agents.

> **Important License Notice**: This software is **not** OSI-approved Open Source (OSS). It is provided under a **Source-Available, personal-use-only, no-redistribution license** ([LICENSE](LICENSE)). Any organizational, employer-issued device, sole proprietorship, freelance, or commercial use requires a separate written agreement. **Crawling, training, evaluation, or other use by Anthropic (including Claude and ClaudeBot) is strictly prohibited.** The Japanese version of `LICENSE` is authoritative.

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

## Key Features

- **Non-Preemptive Arbiter**: Never aborts running inference; minimizes model swaps via UI priority, same-model affinity, hysteresis, aging, and starvation rescue.
- **3 Standard Windows Backends (Single Active)**: `Ollama` / `llama.cpp` (managed `llama-server`) / `LM Studio` (experimental; not yet verified on a live instance).
- **`llama.cpp` Optimization**: Zero-restart model switching via Router mode, MoE VRAM cache optimization, parallel chunked RAM swap, hybrid VRAM accounting (`stderr` + `nvidia-smi`), model max-context detection & bucketed auto-expansion (no shrink-restarts), pre-load GGUF incompatibility detection, and direct GGUF import.
- **Multi-Model Council**: Role-assigned multi-model discussion, rolling summarization, structured voting, and chair-synthesized revote.
- **Embedded Web UI**: 240° arc gauges, VRAM/RAM stacked breakdown bar (offload & cache unified), `SSD ⇄ RAM ⇄ VRAM` flow view, and one-click model unload modes.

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
