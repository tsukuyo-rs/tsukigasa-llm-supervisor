# RAM スワップ ＆ RAM→VRAM 転送 実機検証レポート（MCP 経路統一）

**実施日**: 2026-12-31  
**検証環境**:
- **OS**: Windows
- **GPU**: NVIDIA GeForce RTX 2070 SUPER（VRAM 8,192 MiB / `cudart` 計測時空き **7,131 MiB**）
- **物理 RAM**: 63.84 GiB（テスト開始時空き約 37.3 GiB）
- **モデル格納ドライブ**: `K:` (`SAMSUNG MZVLW512HMJP-000H1` / NVMe SSD / 476.9 GiB / 空き 293.0 GiB)
- **推論バックエンド**: `llama-server` (`llama-b13733-bin-win-cuda-12.4-x64`, Router 常駐モード, `load-mode = none`, `models_max = 1`)
- **計測経路**: **MCP 経路統一**（`http://127.0.0.1:18080/mcp` の `submit_job` / `get_job_status`）※階層分離計測のみ `cudart64_12.dll` / `llama-server` 単体直起動
- **共通推論設定**: `ctx = 8192`, `cache-type-k = q8_0`, `cache-type-v = q8_0`, `flash-attn = on`, `enable_ram_swap = true`, `allow_multi_model_load = false`, `council_ram_warmup = true`（35B-A3B のみ `moe-cache-fit = true`）

> **実効帯域の単位定義**: `モデルサイズ [MiB] ÷ 所要時間 [s]`（`1 GiB/s = 1,024 MiB/s`）。前回レポート [moe_and_ram_swap.md](moe_and_ram_swap.md)（2026-12-28・`J:` SATA QLC SSD・MCP 経路）と同一経路・同一書式で比較しています。

---

## エグゼクティブサマリー

1. **4 階層の転送帯域を完全分離：PCIe 上限 11.7 GiB/s に対し、`llama-server` 実ロードは 3.2〜3.7 GiB/s**
   - `cudart64_12.dll` 直接計測の純粋な RAM → VRAM 転送は、**Pinned H2D で 11,943〜12,072 MiB/s（11.7 GiB/s）**、**Pageable H2D で 7,710〜8,927 MiB/s（7.5〜8.7 GiB/s）**。
   - `llama-server`（`--load-mode none`・OS RAM キャッシュ済み）の実テンソルロードは、7B で **3,491.6 MiB/s（CUDA0 のみ）/ 3,736.5 MiB/s（合計）**、9B で **3,272.8 MiB/s（CUDA0 のみ）/ 3,643.8 MiB/s（合計）**。一方、35B-A3B は **`CUDA_Host` 18,872.81 MiB の確保・読込がボトルネックとなり 990.8 MiB/s** へ低下しました。
2. **NVMe SSD（`K:`）移行で初回帯域・議会速度が劇的に向上（MCP 統一）**
   - 7B × 9B の初回プリウォーム帯域は **`1,263.8〜1,276.0 MiB/s`**（`K:` NVMe の QD ピーク 1,239.9 MB/s vs 前回 `J:` SATA QLC の QD ピーク 216.7 MB/s で **約 5.7 倍**）。
   - MCP 経由の 4 ターン議会（7B × 9B・1 ラウンド）は **53.97 秒 → 26.27 秒（2.05 倍高速）**、Router 親プロセス再起動は **0 回** で完走しました。
3. **通常ペア（7B × 9B）は実効 1.45〜1.46 GiB/s、大型ペア（35B-A3B × 2）はスキップ時 0.65〜0.69 GiB/s が最速**
   - 7B × 9B（合計 9.60 GiB）の再切替総合実効帯域（TTFT 基準）は **7B: 1,499.7 MiB/s（1.46 GiB/s / TTFT 2.98 秒）**、**9B: 1,489.1 MiB/s（1.45 GiB/s / TTFT 3.61 秒）**。
   - 35B-A3B × 2（合計 39.93 GiB）は、既定予算（16 GiB）でプリウォームをスキップした方が **662.9〜710.5 MiB/s（0.65〜0.69 GiB/s）** と最速で、`ram_swap_budget_gb: 24` で毎回プリウォーム＋LRU 退避すると二重 I/O により **372.8〜397.8 MiB/s（約 42% 低下）** となりました。

---

## 1. ボトルネック調査：ストレージ並列リード ＆ RAM→VRAM 転送 ＆ 4 段帯域比較

### 1.1 `K:`（`SAMSUNG MZVLW512HMJP-000H1` / NVMe SSD）並列チャンク数（QD）実測
16 MiB チャンク読込で並列数（QD）を変化させた実測結果（未キャッシュ領域 128 MiB / `Ornith-1.5-35B-A3B-Q4_K_M.gguf`）:

| 並列チャンク数（QD） | 読込オフセット | 所要時間 | 実測スループット（`K:` NVMe） | 参考：前回 `J:` SATA QLC |
| :---: | :---: | :---: | :---: | :---: |
| `1` | 0.5 GiB | 0.114 s | 1,118.0 MB/s | 191.7 MB/s |
| `2` | 2.0 GiB | 0.131 s | 978.7 MB/s | 154.8 MB/s |
| `4` | 4.0 GiB | 0.113 s | 1,129.2 MB/s | 212.1 MB/s |
| `8` | 6.0 GiB | 0.120 s | 1,070.4 MB/s | **216.7 MB/s（ピーク）** |
| **`16`** | 8.0 GiB | **0.103 s** | **1,239.9 MB/s（ピーク）** | 194.7 MB/s |

スーパーバイザー実ログ（`profile=nvme-ssd, workers=8`）の自動並列プリフェッチ実測:
- `Qwen2.5-coder-7B-Q4_K_M`（4,466 MiB）: **3,534 ms / 1,263.8 MiB/s**
- `Ornith-9B-Q4_K_M`（5,368 MiB）: **4,207 ms / 1,276.0 MiB/s**
- `Qwen3.5-35B-A3B-Q4_K_M`（20,186 MiB）: **16,226 ms / 1,244.1 MiB/s**
- `Ornith-1.5-35B-A3B-Q4_K_M`（20,707 MiB）: **17,052 ms / 1,214.4 MiB/s**

### 1.2 純粋な RAM → VRAM 転送速度実測（`cudart64_12.dll` `cudaMemcpy`）
RTX 2070 SUPER（PCIe 3.0 x16・空き VRAM 7,131 MiB）上での 5 回中央値:

| 転送サイズ | **H2D Pageable（通常メモリ）** | **H2D Pinned（ページロック）** | D2H Pinned（VRAM → RAM） |
| :---: | :---: | :---: | :---: |
| 256 MiB | 8,927.2 MiB/s (28.68 ms) | **12,069.6 MiB/s** (21.21 ms) | 12,443.4 MiB/s (20.57 ms) |
| 512 MiB | 8,773.6 MiB/s (58.36 ms) | **11,943.0 MiB/s** (42.87 ms) | 12,490.7 MiB/s (40.99 ms) |
| 1,024 MiB | 8,848.3 MiB/s (115.73 ms) | **12,072.2 MiB/s** (84.82 ms) | 12,504.1 MiB/s (81.89 ms) |
| 2,048 MiB | 7,709.7 MiB/s (265.64 ms) | **12,034.1 MiB/s** (170.18 ms) | 12,501.4 MiB/s (163.82 ms) |
| **4,096 MiB** | **7,819.1 MiB/s** (523.85 ms) | **12,025.3 MiB/s** (340.62 ms) | **12,506.9 MiB/s** (327.50 ms) |

### 1.3 `llama-server` 実ロード時の RAM → VRAM 転送実測（`--load-mode none`・OS RAM キャッシュ済み）
`llama-server.exe`（`--log-verbosity 4 --log-timestamps`）のロードログおよび `/health 200` 実測:

| モデル | `CUDA0` バッファ | `CUDA_Host` バッファ | テンソルロード時間 | **RAM→VRAM 実効帯域（`CUDA0` のみ / 合計）** | `/health 200` 時間 / 実効帯域 |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **`Qwen2.5-coder-7B-Q4_K_M`** | 4,168.09 MiB | 292.36 MiB | **1.194 s** | **3,491.6 / 3,736.5 MiB/s**（3.41 / 3.65 GiB/s） | 2.132 s / **2,095.1 MiB/s** |
| **`Ornith-9B-Q4_K_M`** | 4,812.25 MiB | 545.62 MiB | **1.470 s** | **3,272.8 / 3,643.8 MiB/s**（3.20 / 3.56 GiB/s） | 2.819 s / **1,904.7 MiB/s** |
| **`Qwen3.5-35B-A3B-Q4_K_M`** | 1,302.90 MiB (+2,439 MiB cache) | **18,872.81 MiB** | **20.374 s** | **990.8 MiB/s（合計）**（0.97 GiB/s） | 29.155 s / **692.4 MiB/s** |

### 1.4 転送階層別 実効帯域まとめ
| 階層 | 実測帯域（`MiB/s`） | 換算（`GiB/s`） | 主な律速要因 |
| :--- | :---: | :---: | :--- |
| ① ストレージ（`K:` NVMe）→ OS RAM | 1,070.4〜1,276.0 MiB/s | 1.05〜1.25 GiB/s | NVMe シーケンシャル読込 |
| ② RAM → VRAM（`cudart` Pageable / Pinned） | 7,709.7〜12,072.2 MiB/s | 7.53〜11.79 GiB/s | PCIe 3.0 x16 帯域上限 |
| ③ OS RAM → `llama-server` テンソルロード（7B/9B） | 3,272.8〜3,736.5 MiB/s | 3.20〜3.65 GiB/s | `load_tensors` 読込・変換・配置 |
| ④ OS RAM → `llama-server` `/health 200`（7B/9B） | 1,904.7〜2,095.1 MiB/s | 1.86〜2.05 GiB/s | ③＋CUDA/コンテキスト初期化 |
| ⑤ MCP 推論 E2E 再切替（TTFT 基準・7B/9B） | **1,489.1〜1,499.7 MiB/s** | **1.45〜1.46 GiB/s** | ④＋Router 切替＋プリフィル |
| ⑥ `llama-server` 35B-A3B テンソルロード / `/health` | 990.8 / 692.4 MiB/s | 0.97 / 0.68 GiB/s | **`CUDA_Host` 18.4 GiB 確保＋`moe-cache-fit`** |

---

## 2. テスト 1：MCP 経由 通常ペア（7B × 9B ＝ 9.60 GiB）RAM スワップ切替比較

- **Model A**: `Qwen2.5-coder-7B-Q4_K_M`（4,466.1 MiB / 4.36 GiB）
- **Model B**: `Ornith-9B-Q4_K_M`（5,368.3 MiB / 5.24 GiB）
- **設定**: `max_tokens = 512`, `depth = 1`, `ram_swap_budget_gb = null`（既定 16 GiB）, **MCP 経路統一**

| 回・モデル | 区分 | **総合実効帯域（TTFT）** | ロード本体帯域 | プリウォーム帯域 | TTFT (`ms`) | 総時間 / 生成速度 | ピーク VRAM | 状態 |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| 1. `7B` | 初回コールド | **442.0 MiB/s** (`0.43 GiB/s`) | 679.7 MiB/s (6.57 s) | 1,263.8 MiB/s (3.53 s) | 10,105 ms | 15.00 s / 61.85 tok/s (261 tok) | 6,441 MiB | `completed` |
| 2. `9B` | 初回切替 | **627.6 MiB/s** (`0.61 GiB/s`) | 1,235.0 MiB/s (4.35 s) | 1,276.0 MiB/s (4.21 s) | 8,554 ms | 18.18 s / 55.52 tok/s (500 tok) | 7,055 MiB | `truncated` |
| **3. `7B`** | **再切替（RAM）** | **1,499.7 MiB/s** (`1.46 GiB/s`) | **1,499.7 MiB/s** | ヒット (0 ms) | **2,978 ms** | 7.46 s / **64.02 tok/s** (228 tok) | 7,023 MiB | `completed` |
| **4. `9B`** | **再切替（RAM）** | **1,489.1 MiB/s** (`1.45 GiB/s`) | **1,489.1 MiB/s** | ヒット (0 ms) | **3,605 ms** | 13.62 s / **55.36 tok/s** (497 tok) | 7,055 MiB | `truncated` |

### 2.1 前回 `J:` ドライブ環境（2026-12-28・MCP 経路）との比較

| 指標 | 前回 `J:`（SATA QLC SSD） | 今回 `K:`（NVMe SSD） | 改善倍率 |
| :--- | :---: | :---: | :---: |
| 初回 `7B` 総合実効帯域 | 25.9 MiB/s (`0.03 GiB/s`) | **442.0 MiB/s** (`0.43 GiB/s`) | **17.1 倍高速** |
| 初回 `9B` 総合実効帯域 | 17.6 MiB/s (`0.02 GiB/s`) | **627.6 MiB/s** (`0.61 GiB/s`) | **35.7 倍高速** |
| 再切替 `7B` 総合実効帯域（RAM） | 1,474.0 MiB/s (`1.44 GiB/s`) | **1,499.7 MiB/s** (`1.46 GiB/s`) | 1.02×（同等・RAM 律速） |
| 再切替 `9B` 総合実効帯域（RAM） | 1,383.6 MiB/s (`1.35 GiB/s`) | **1,489.1 MiB/s** (`1.45 GiB/s`) | 1.08×（同等・RAM 律速） |

---

## 3. テスト 2：MCP 経由 大型ペア（35B-A3B × 2 ＝ 39.93 GiB）切替 ＆ 予算挙動

- **Model C**: `Qwen3.5-35B-A3B-Q4_K_M`（20,186.2 MiB / 19.71 GiB）
- **Model D**: `Ornith-1.5-35B-A3B-Q4_K_M`（20,707.6 MiB / 20.22 GiB）
- **設定**: `max_tokens = 256`, `depth = 1`, `moe-cache-fit = true`, **MCP 経路統一**

### 3.1 パターン A：既定設定（`ram_swap_budget_gb: null` → 推論パス既定 16 GiB・スキップ）

| 回・モデル | **総合実効帯域（TTFT）** | ロード本体帯域 | TTFT (`ms`) | 総時間 / 生成速度 | ピーク VRAM | RAM キャッシュ後 |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| A1. `Qwen3.5-35B` | **710.5 MiB/s** (`0.69 GiB/s`) | 710.5 MiB/s | 28,411 ms | 35.43 s / **38.77 tok/s** (249 tok) | 7,552 MiB | 9.60 GiB（7B/9B 維持） |
| A2. `Ornith-1.5-35B` | **662.9 MiB/s** (`0.65 GiB/s`) | 662.9 MiB/s | 31,240 ms | 38.75 s / **38.15 tok/s** (249 tok) | 7,566 MiB | 9.60 GiB（7B/9B 維持） |
| A3. `Qwen3.5-35B` | **662.9 MiB/s** (`0.65 GiB/s`) | 662.9 MiB/s | 30,451 ms | 37.53 s / **38.97 tok/s** (248 tok) | 7,559 MiB | 9.60 GiB（7B/9B 維持） |
| A4. `Ornith-1.5-35B` | **669.7 MiB/s** (`0.65 GiB/s`) | 669.7 MiB/s | 30,919 ms | 38.50 s / **38.17 tok/s** (251 tok) | 7,573 MiB | 9.60 GiB（7B/9B 維持） |

### 3.2 パターン B：`ram_swap_budget_gb: 24` 指定（1 モデル常駐＋LRU 退避）

| 回・モデル | **総合実効帯域（TTFT）** | ロード本体帯域 | プリウォーム帯域 | TTFT (`ms`) | 総時間 / 生成速度 | ピーク VRAM | RAM キャッシュ後 |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| B1. `Qwen3.5-35B` | **372.8 MiB/s** (`0.36 GiB/s`) | 532.4 MiB/s (37.92 s) | 1,244.1 MiB/s (16.23 s) | 54,142 ms | 61.50 s / 38.08 tok/s (249 tok) | 7,575 MiB | **19.71 GiB**（7B/9B 退避） |
| B2. `Ornith-1.5-35B` | **397.8 MiB/s** (`0.39 GiB/s`) | 591.6 MiB/s (35.00 s) | 1,214.4 MiB/s (17.05 s) | 52,053 ms | 59.55 s / 38.35 tok/s (250 tok) | 7,582 MiB | **20.22 GiB**（Qwen3.5 退避） |

### 3.3 考察
- **PCIe ではなく `CUDA_Host` 18.4 GiB 確保が律速**: 大型 MoE モデルでは全層 GPU 収容ができないため、`llama-server` 側が `CUDA_Host`（ページロック Host バッファ）へ約 18.4 GiB を割り当ててロードします。そのため `budget=24 GiB` で事前プリウォーム（1,214〜1,244 MiB/s）してもロード本体帯域は **532〜592 MiB/s** に留まり、二重 I/O 分だけ総合実効帯域が **0.65〜0.69 GiB/s → 0.36〜0.39 GiB/s（約 42% 低下）** しました。
- **既定予算の不整合（本計測時点）**: 手動プリロード（`ram_preload`、計測時点の `llama_cpp.rs`）は既定 **32 GiB**、推論パスは既定 **16 GiB** 固定でした。結果として当時の既定 16 GiB が大型ペアでのスラッシングを自然に防いでいました。**※ 本計測後の更新により、手動プリロード・推論パス・議会すべてが `auto` / `auto_offset` / `fixed` の共通計算関数へ統一済みです。**

---

## 4. テスト 3：MCP 経由 議会モード完走ベンチマーク（7B × 9B）

条件: `mode: "council"`, `allow_serial: true`, `max_rounds: 1`, `include_turns: true`

| 指標 | 前回 `J:`（SATA QLC SSD） | 今回 `K:`（NVMe SSD） | 改善倍率 |
| :--- | :---: | :---: | :---: |
| ステータス | `completed` | **`completed`** | — |
| 合意状態（`consensus`） | — | `disagreed` | — |
| **総所要時間** | 53.97 s | **26.27 s** | **2.05 倍高速** |
| 完走ターン数（`include_turns: true`） | 4 ターン | **4 ターン** | — |
| Router 親プロセス起動回数 | 1 回 | **1 回（PID `31172`・再起動 0 回）** | — |
| ピーク VRAM | 7,338 MiB | **7,074 MiB** | — |

---

## 5. 実用上の推奨設定まとめ（RTX 2070 SUPER / 8 GB VRAM + 64 GB RAM）

| ユースケース | 推奨設定 | 実測ベースの期待効果 |
| :--- | :--- | :--- |
| **7B〜9B ペアの頻繁な切替・議会** | `enable_ram_swap = true`<br>`allow_multi_model_load = false`<br>`ram_swap_budget_mode = "auto"`（または `"fixed"`, `16` GiB） | 初回プリウォーム 3.5〜4.2 秒（1.26〜1.28 GiB/s）、再切替 **1.45〜1.46 GiB/s（3.0〜3.6 秒）**、議会 4 ターン **26.3 秒** |
| **20 GiB 級 35B-A3B ペアの交互運用** | `ram_swap_budget_mode = "fixed"`・`ram_swap_budget_gb = 16`（プリウォームスキップ）<br>`moe-cache-fit = true` | 二重 I/O を回避し、**実効 0.65〜0.69 GiB/s（28.4〜31.2 秒）**・生成 **38.2〜39.0 tok/s** で安定切替（※ `auto` は `(ram_free + ram_cached) - max(8 GiB, total × 20%)` で算出するため、64 GB RAM 環境で空きが大きいとプリウォームが走る点に注意） |
| **小型ペア（合計 6 GB 以下）の同時運用** | `allow_multi_model_load = true` | 2 モデル同時 VRAM 常駐により切替 0 秒 |

---

## 後処理確認
- スーパーバイザーおよび `llama-server` 子プロセスを `/api/shutdown` で正常停止（`interrupted=0`）。
- `data/settings.json` をテスト開始前バックアップから復元し、SHA-256 ハッシュ完全一致を確認済み。
