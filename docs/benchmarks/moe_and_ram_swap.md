# MoE VRAM 最適化 ＆ RAM スワップ 実機検証レポート

**実施日**: 2026-12-28  
**検証環境**:
- **OS**: Windows
- **GPU**: NVIDIA GeForce RTX 2070 SUPER（VRAM 8,192 MiB）
- **物理 RAM**: 63.8 GB（テスト開始時空き約 30.7 GB）
- **モデル格納ドライブ**: `J:` (`TS2TSSD220Q-E` / SATA 接続 QLC SSD / 2 TB)
- **推論バックエンド**: `llama-server` (`llama-b13733-bin-win-cuda-12.4-x64`, Router 常駐モード)
- **共通推論設定**: `ctx=8192`, `cache-type-k=q8_0`, `cache-type-v=q8_0`, `flash-attn=on`, `max_tokens=512`, `depth=1`

---

## エグゼクティブサマリー

1. **MoE VRAM キャッシュ自動最適化（`auto` / `--moe-cache-fit`）で 5.83 倍高速化**
   - 20.7 GB の大型 MoE モデル（`Ornith-1.5-35B-A3B-Q4_K_M`）を 8 GB VRAM 上で推論した結果、従来の `-ngl 19` 固定比で **生成速度が 7.86 → 45.80 tok/s（5.83 倍）**、**ウォーム TTFT が 3,020 → 851 ms（3.55 倍）** へ劇的に向上しました。
2. **`load-mode = none` ＋ RAM 常駐キャッシュで RAM スワップ切替が最大 49.4 倍高速化**
   - Windows 上の `llama-server` 既定（`load-mode = auto` ＝ `mmap`）が 4 KB コマ読みにより 25.9 MB/s へ劣化していた問題を特定し、`load-mode = none`＋ドライブ自動並列プリフェッチ＋LRU RAM 常駐ハンドル保持を導入しました。
   - VRAM 8 GB に同時収容できない大型ペア（**7B 4.47 GB × 9B 5.37 GB ＝ 合計 9.84 GB**）の往復切替 TTFT が、**149.5 秒 → 3.03 秒（49.4 倍）**、**152.5 秒 → 3.88 秒（39.3 倍）**（プロセス切替＋プリフィル込みで **実効 1.38〜1.48 GB/s**）へ短縮されました。
   - 7B × 9B の 4 ターン議会（議論 2 ターン＋投票 2 ターン）も **総所要時間 53.97 秒** で完全完走しました。

---

## 1. テスト 1：MoE VRAM キャッシュ最適化比較（`Ornith-1.5-35B-A3B-Q4_K_M`, 20.7 GB）

### 1.1 実測結果テーブル

| モード | 実効 INI 設定 | 1 発目（ロード込）総時間 / TTFT / 速度 | 2 発目（ウォーム定常）総時間 / TTFT | **2 発目 生成速度 (`tok/s`)** | 従来比 | ピーク VRAM |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: |
| **A. 無効（従来）** | `n-gpu-layers = 19` のみ | 256.72s / 153.8s / 4.87 tok/s (499 tok) | 65.92s / 3,020 ms | **7.86 tok/s** (488 tok) | 1.00× | 7,514 MiB |
| **B. 自動最適化（推奨）** | `n-gpu-layers = 999`<br>`moe-cache-fit = true` | 118.04s / 104.8s / 39.63 tok/s (495 tok) | **12.05s / 851 ms** | **45.80 tok/s** (499 tok) | **5.83×** | 7,469 MiB |
| **C. 手動 2048 MiB** | `n-gpu-layers = 999`<br>`cpu-moe = true`<br>`moe-cache-mib = 2048` | 99.40s / 84.0s / 33.10 tok/s (490 tok) | 17.27s / **838 ms** | **29.75 tok/s** (478 tok) | **3.79×** | **5,728 MiB** |

### 1.2 考察
- **`auto`（`--moe-cache-fit`）**: 全層の Attention・KV キャッシュ・Shared Expert を VRAM へ常駐させた上で、空き VRAM に収まる分だけよく使われる Routed Experts を動的に GPU キャッシュへ乗せるため、20.7 GB の 35B モデルが **45.80 tok/s** で動作しました。
- **`manual`（`--moe-cache-mib 2048`）**: ピーク VRAM を **5,728 MiB**（`auto` 比で **約 1.74 GiB 節約**）に抑えつつ **29.75 tok/s（従来比 3.79 倍）** を達成し、他 GPU アプリ併用時の明確な選択肢として機能します。

---

## 2. ボトルネック調査：ストレージ並列リード ＆ `llama-server` `load-mode` 比較

### 2.1 `TS2TSSD220Q-E`（SATA QLC SSD）並列チャンク数（QD）実測
16 MiB チャンク読込で並列数（QD）を変化させた実測結果（未キャッシュ領域 128 MiB）：

| 並列チャンク数（QD） | 所要時間 | 実測スループット | 備考 |
| :---: | :---: | :---: | :--- |
| `1` | 0.67s | 191.7 MB/s | 単一シーケンシャル |
| `2` | 0.83s | 154.8 MB/s | — |
| `4` | 0.60s | 212.1 MB/s | 高効率 |
| **`8`** | **0.59s** | **216.7 MB/s（ピーク）** | **SATA/NVMe SSD 推奨値** |
| `16` | 0.66s | 194.7 MB/s | 内部競合で低下開始 |

※スーパーバイザー側では共有フォルダのドライブ種別（`BusType` / `MediaType`）を自動判定し、**NVMe SSD = 8 並列 / SATA SSD = 8 並列 / HDD・USB・不明 = 1 並列** へ自動切換えする実装としました。  
※なお、QLC SSD の一部古い書込領域（長期保存セル）ではリード電圧リトライ等により 27〜35 MB/s 程度まで低下するファイルも観測されましたが、初回のみ RAM へ吸い上げれば 2 回目以降は SSD に一切アクセスせず GB/s 帯域でスワップできます。

### 2.2 `llama-server` `load-mode` 4 種の比較（`Qwen2.5-coder-3B` 1,840 MB・RAM キャッシュ済み）

| `load-mode` | 起動〜`/health 200` 所要時間 | 実効帯域（プロセス起動＋CUDA 初期化込） | 備考 |
| :--- | :---: | :---: | :--- |
| `mmap`（既定 `auto`） | 71.12 秒 | 25.9 MB/s | Windows 上で 4 KB ページフォールトによるコマ読み発生 |
| **`none`** | **1.56 秒** | **1,182.6 MB/s** | **最速（`mmap` 比 45.6 倍高速）** |
| `mlock` | 1.67 秒 | 1,102.8 MB/s | `none` とほぼ同等 |
| `mmap+mlock` | 63.88 秒 | 28.8 MB/s | `mmap` 同様のコマ読み発生 |

この結果を受け、スーパーバイザーは Router プリセット INI および単一起動引数の双方へ **`load-mode = none`** を自動付与する設計へ改善しました。

---

## 3. テスト 2：MCP 経由 RAM スワップ改善前後比較（7B 4.47 GB × 9B 5.37 GB ＝ 合計 9.84 GB）

**対象ペア**（各単体は VRAM 8 GB に全層 GPU で収まるが、2 モデル同時ロードは不可能）:
- **Model A**: `Qwen2.5-coder-7B-Q4_K_M`（4.47 GB）
- **Model B**: `Ornith-9B-Q4_K_M`（5.37 GB）
- **設定**: `enable_ram_swap = true`, `allow_multi_model_load = false`（`--models-max 1`）, `council_ram_warmup = true`

### 3.1 往復生成ベンチマーク（A → B → A → B、各 512 トークン）

| 回・モデル | 改善前 TTFT (`load-mode=auto`) | **改善後 TTFT (`load-mode=none` + RAM常駐)** | 改善後 総時間 / 速度 (`tok/s`) | ピーク VRAM | 改善倍率 |
| :--- | :---: | :---: | :---: | :---: | :---: |
| 1. `7B`（初回コールド・SSD 読込込） | 187.4 秒 | 172.7 秒（うちプリウォーム 164.3s → **ロード本体 8.4s**） | 177.98s / **59.67 tok/s** (270 tok) | 6,804 MiB | — |
| 2. `9B`（初回切替・SSD 読込込） | 203.2 秒 | 305.6 秒（うちプリウォーム 154.9s） | 315.86s / **51.06 tok/s** (498 tok) | 7,251 MiB | — |
| **3. `7B`（再切替・RAM スワップ）** | 149.5 秒 | **3.03 秒**（**実効 1.48 GB/s**） | **9.50s / 65.46 tok/s** (384 tok) | 7,244 MiB | **49.4 倍高速** |
| **4. `9B`（再切替・RAM スワップ）** | 152.5 秒 | **3.88 秒**（**実効 1.38 GB/s**） | **12.81s / 57.51 tok/s** (491 tok) | 7,339 MiB | **39.3 倍高速** |

### 3.2 議会モード完走ベンチマーク（7B × 9B、`mode: "council"`, `allow_serial: true`, `max_rounds: 1`）

| 指標 | 改善前 | **改善後** |
| :--- | :---: | :---: |
| ステータス | `completed` | **`completed`** |
| 総所要時間 | 120.48 秒 | **53.97 秒（2.23 倍高速）** |
| 完走ターン数（`include_turns: true`） | 0（取得漏れ） | **4 ターン**（`discussion` × 2 ＋ `vote` × 2） |
| Router 親プロセス起動回数 | 1 回 | **1 回（切替中再起動ゼロ）** |
| ピーク VRAM | 7,051 MiB | 7,338 MiB |

---

## 4. 実用上の推奨設定まとめ（RTX 2070 SUPER / 8 GB VRAM + 64 GB RAM）

| ユースケース | 推奨設定 | 実測ベースの期待効果 |
| :--- | :--- | :--- |
| **大型 MoE（35B-A3B 等）の単体最速運用** | `llama_moe_cache_mode = "auto"`<br>`kv_cache_k/v = "q8_0"`, `flash_attn = true` | 20.7 GB モデルを **45.8 tok/s**（従来の 5.8 倍）で高速推論 |
| **大型 MoE ＋ 他 GPU アプリ併用** | `llama_moe_cache_mode = "manual"`<br>`llama_moe_cache_mib = 2048` | VRAM を **5.7 GiB** へ抑えつつ **29.8 tok/s**（従来の 3.8 倍） |
| **VRAM 超過ペア（7B〜9B 複数）の頻繁な切替・議会** | `enable_ram_swap = true`<br>`allow_multi_model_load = false`<br>`council_ram_warmup = true` | 初回のみ RAM 常駐後、4.5〜5.4 GB のモデル切替が **3〜4 秒（1.4〜1.5 GB/s）**、議会 4 ターンが **54 秒** で完走 |
| **小型ペア（合計 6 GB 以下）の同時運用** | `allow_multi_model_load = true` | 2 モデル同時 VRAM 常駐により切替 0 秒 |
