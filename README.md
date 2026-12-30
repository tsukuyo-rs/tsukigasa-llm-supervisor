# Tsukigasa LLM Supervisor（月暈）

複数の IDE・エージェントやユーザーチャットが 1 台の GPU を取り合う環境で、ローカル LLM への推論要求を一元的に調停・管理し、**モデル切替ロスや VRAM 枯渇を防ぐ** Windows ネイティブ常駐スーパーバイザーです。

本体サーバー（`tsukigasa-llm-supervisor.exe`）とタスクトレイランチャー（`tsukigasa-llm-supervisor-tray.exe`）の 2 つの軽量実行ファイルで構成され、**外部 CDN やランタイム外部ファイルに依存しない単一 HTML 同梱の Web UI** と、外部エージェント向けの **仮想 MCP 窓口（Streamable HTTP ＋ `stdio` ブリッジ）** を提供します。

> **ライセンスに関する重要な注意**: 本ソフトウェアは OSI 認定のオープンソース（OSS）ではなく、**個人所有環境での私的利用限定・再配布禁止の Source-Available ライセンス**（[LICENSE](LICENSE)）で提供されています。法人・組織利用、勤務先 PC での私用、個人事業主／フリーランスを含む事業・商用利用には事前の書面契約が必要です。また、**Anthropic 社（Claude・ClaudeBot を含む）によるクローラー取得・学習・評価等の利用は禁止**されています。

---

## クイックスタート（配布版で最初の推論まで）

1. **入手と検証**: リポジトリの GitHub Releases ページ等から配布物 `tsukigasa-llm-supervisor-v0.1.0-win-x64.zip` と `SHA256SUMS.txt` を入手し、PowerShell でハッシュを算出して `SHA256SUMS.txt` の該当行の値と一致することを確認します。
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
- **Windows 標準 3 バックエンド（単一選択）**: `Ollama` / `llama.cpp`（`llama-server` 自動管理） / `LM Studio` を登録・切替可能。
- **`llama.cpp` 最適化管理**: Router 常駐による無再起動モデル切替、MoE VRAM キャッシュ最適化、ストレージ種別に応じた並列チャンク RAM スワップ、実測ログ＋`nvidia-smi` による VRAM 3 色分離、モデル最大コンテキスト長自動検出＆段階バケット自動拡張（縮小再起動なし）、GGUF 非互換モデルの事前検出、共有フォルダへの GGUF 直接登録。
- **複数モデル「議会（Council）」**: 役割付きマルチモデル議論・ローリング自動要約・構造化投票・議長統合再投票。
- **内蔵 Web UI**: 240° タコメーター風ゲージ、VRAM/RAM 分離バー（オフロード・キャッシュ統合表示）、`SSD ⇄ RAM ⇄ VRAM` フロー図、ワンクリックモデル解放モード。

---

## 動作環境

- **OS**: Windows 10 / Windows 11 (x64)
- **対応 LLM バックエンド**（いずれか 1 つ以上）: [Ollama](https://ollama.com/) / [llama.cpp](https://github.com/ggml-org/llama.cpp) (`llama-server.exe`) / [LM Studio](https://lmstudio.ai/)
- **GPU（任意）**: NVIDIA GPU（`nvidia-smi` により VRAM 総量・空きを実測取得）

---

## 起動方法・クライアント連携

起動後は以下がループバック（`127.0.0.1`）限定で待ち受けます：
- **内蔵 Web UI**: `http://127.0.0.1:18081/`
- **仮想 MCP（Streamable HTTP）**: `http://127.0.0.1:18080/mcp`

### 1. タスクトレイ常駐ランチャー（推奨）
- **`tsukigasa-llm-supervisor-tray.exe`** をダブルクリックして常駐起動します。
- 右クリックメニューから「監視ダッシュボードを開く」「モデルを完全解放 (VRAM+RAM)」「再起動」「Windows 起動時に自動起動」「安全終了」を操作できます。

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

詳細な設計・内部仕様・ベンチマーク・回帰検証手順は `docs/` 配下に整理しています：
- アーキテクチャ設計書: [docs/architecture.md](docs/architecture.md)
- 処理フロー・API リファレンス: [docs/api_and_flow.md](docs/api_and_flow.md)
- 全ファイル・全 API 詳細解説: [docs/reference.md](docs/reference.md)
- MoE 最適化＆RAM スワップ実測レポート: [docs/benchmarks/moe_and_ram_swap.md](docs/benchmarks/moe_and_ram_swap.md)
- 開発ロードマップ: [docs/roadmap.md](docs/roadmap.md)

---

## ライセンス・帰属表示

- **本体ライセンス**: [LICENSE](LICENSE)（Tsukuyomi Japan Code Lab 独自 Source-Available ライセンス v1.0）
  - 個人所有環境での私的利用限定・再配布禁止・勤務先 PC での私用禁止・Anthropic 社（Claude・ClaudeBot 含む）によるクローラー取得／学習利用禁止。
- **法人・組織・個人事業主・商用利用のお問い合わせ**: 法人・組織は所属組織の公式メールアドレス、個人事業主・フリーランスは事業用メールアドレスまたは本人確認可能な連絡先より `contact.tjcl@gmail.com` までご連絡ください（書面による個別契約が必要です）。
- **サードパーティ製クレート帰属表示**: [THIRD_PARTY_NOTICES.txt](THIRD_PARTY_NOTICES.txt)（全依存 Rust クレートはパーミッシブ系ライセンスのみを採用・自動監査済み）
