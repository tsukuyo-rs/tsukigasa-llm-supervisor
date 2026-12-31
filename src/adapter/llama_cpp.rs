//! `llama.cpp` (`llama-server`) マネージドアダプタ
//!
//! スーパーバイザー本体側で `llama-server` 子プロセスの自動起動・モデル切替・アンロード停止・
//! 共有モデルフォルダ配下の `.gguf` 自動列挙を管理し、UI / 仮想 MCP の双方から
//! Ollama と統一された操作感で `llama.cpp` を利用可能にする。
//!
//! - 外部で既に起動済みの `LLAMA_CPP_BASE_URL` への接続モードともシームレスに併用可能。
//! - 起動コマンドはシェルを経由せず引数配列で直接実行し、コマンドインジェクションを防ぐ。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader as AsyncBufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch, Mutex, RwLock};

use crate::adapter::http_client::LocalHttpClient;
use crate::adapter::openai_compat::{CompatDialect, OpenAiCompatAdapter};
use crate::boundary::llm::{
    DetectedModelMeta, InferenceRequest, LlmBackend, LoadedModelInfo, StreamChunk, StreamFinish,
};
use crate::error::{SupervisorError, SupervisorResult};
use crate::service::capability::{
    quant_compression_rank, validate_backend_quant_value, CapabilityRegistry,
};
use crate::service::resource_manager::query_nvidia_smi_vram;

/// 子プロセス `stderr` リングバッファの最大保持行数
const MAX_STDERR_LINES: usize = 32;
/// 子プロセス `stderr` 1 行あたりの最大バイト数
const MAX_STDERR_LINE_BYTES: usize = 512;
/// GGUF メタデータキャッシュの最大エントリ数（長期稼働時の有界性保証）
const MAX_GGUF_META_CACHE_ENTRIES: usize = 256;

/// `llama-server` 実行設定（動的変更・永続化対象）
#[derive(Debug, Clone)]
pub struct LlamaCppRuntimeConfig {
    /// 外部起動済みの `llama-server` URL（`LLAMA_CPP_BASE_URL` 指定時）
    pub external_base_url: Option<String>,
    /// 任意 API キー
    pub api_key: Option<String>,
    /// `llama-server` 実行バイナリの絶対パスまたは親フォルダ
    pub binary_path: Option<String>,
    /// 追加 DLL フォルダ（任意：別解凍した `cudart` フォルダ等を子プロセス `PATH` 先頭へ付与）
    pub dll_dir: Option<String>,
    /// 自動起動時の待受ポート（既定: 8080）
    pub port: u16,
    /// オフロード最適化モード（`"auto"` = VRAM 実測から最高速 `-ngl` を自動算出 / `"manual"` = 手動 `-ngl`）
    pub offload_mode: String,
    /// 手動指定時の GPU オフロードレイヤー数（`-ngl`、既定: 99）
    pub n_gpu_layers: u32,
    /// Flash Attention を有効化するか（`-fa on`、既定: true）
    pub flash_attn: bool,
    /// MoE エキスパート VRAM キャッシュ最適化モード（`"auto"` / `"manual"` / `"off"`、既定: `"auto"`）
    pub moe_cache_mode: String,
    /// MoE VRAM キャッシュ手動容量（MiB、`manual` 時に使用、既定: None=2048）
    pub moe_cache_mib: Option<u32>,
    /// 後方互換用 KV キャッシュ量子化（`kv_cache_k` と同期）
    pub kv_cache_type: String,
    /// KV キャッシュ K 量子化（`-ctk`、既定: `"q8_0"`）
    pub kv_cache_k: String,
    /// KV キャッシュ V 量子化（`-ctv`、既定: `"q8_0"`）
    pub kv_cache_v: String,
    /// Router モード時の最大同時ロードモデル数（`--models-max`、既定: 1）
    pub models_max: usize,
    /// RAM スワップ高速切替が有効か（`load-mode = none`＋並列プリフェッチ＋LRU 常駐保持）
    pub enable_ram_swap: bool,
    /// RAM スワップ予算モード（`"auto"` / `"auto_offset"` / `"fixed"`）
    pub ram_swap_budget_mode: String,
    /// RAM スワップ予算オフセット（`auto_offset` 時の `-64..=64` GiB）
    pub ram_swap_budget_offset_gb: i64,
    /// RAM スワップ時のウォーム予算（バイト、`fixed` 時のみ有効）
    pub ram_swap_budget_bytes: Option<u64>,
    /// 既定コンテキスト長（`-c`、既定: 8192）
    pub default_ctx: u64,
    /// CPU スレッド数（`-t`、None = 自動）
    pub threads: Option<u32>,
    /// 共有モデルフォルダ（`.gguf` 走査対象）
    pub shared_models_dir: Option<String>,
}

/// RAM キャッシュに常駐しているモデル情報（UI モデル管理表示用）
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RamCachedModelInfo {
    /// モデル名（エイリアス）
    pub name: String,
    /// モデルファイルサイズ（バイト）
    pub size_bytes: u64,
}

/// 共有ドライブのストレージ種別（並列チャンクプリフェッチ数の自動切換え用）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoragePrefetchProfile {
    /// NVMe SSD（高並列シーケンシャル）
    NvmeSsd,
    /// SATA SSD（`TS2TSSD220Q` 等の QLC/TLC SATA SSD）
    SataSsd,
    /// HDD（回転ディスク）または USB / 判定不能（シーク劣化防止のため 1 並列）
    HddOrUnknown,
}

impl StoragePrefetchProfile {
    /// ストレージ種別に応じた最適な並列チャンク数（16 MiB チャンク単位）を返す
    pub fn recommended_parallel_chunks(self) -> usize {
        match self {
            Self::NvmeSsd => 8,
            Self::SataSsd => 8,
            Self::HddOrUnknown => 1,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::NvmeSsd => "nvme-ssd",
            Self::SataSsd => "sata-ssd",
            Self::HddOrUnknown => "hdd-or-unknown",
        }
    }
}

/// 管理中 `llama-server` 子プロセスの動作モード
enum ProcessMode {
    /// 単一モデル固定起動モード（`-m <gguf>`）
    Single {
        model_alias: String,
        gguf_path: PathBuf,
        kv_k: String,
        kv_v: String,
    },
    /// Router 常駐モード（`--models-preset <INI> --models-max <N> --models-autoload`）
    Router {
        preset_sig: String,
        models_max: usize,
    },
}

/// `llama-server` の `stderr` から抽出したモデル別 VRAM 実測値（バイト）
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LlamaModelVramMetrics {
    /// GPU デバイスごとのモデル重みバッファ合計（バイト）
    pub model_buffer_bytes: u64,
    /// GPU デバイスごとの KV キャッシュバッファ合計（バイト）
    pub kv_buffer_bytes: u64,
    /// GPU デバイスごとの計算バッファ合計（バイト）
    pub compute_buffer_bytes: u64,
}

impl LlamaModelVramMetrics {
    /// モデル重み・KV キャッシュ・計算バッファの GPU VRAM 合計（バイト）
    pub fn total_vram_bytes(&self) -> u64 {
        self.model_buffer_bytes
            .saturating_add(self.kv_buffer_bytes)
            .saturating_add(self.compute_buffer_bytes)
    }
}

/// GPU バッファ種別（`stderr` パース結果）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlamaVramBufferKind {
    Model,
    Kv,
    Compute,
}

/// モデル別・GPU デバイス別のバッファ実測マップ
#[derive(Debug, Default, Clone)]
struct ModelDeviceBuffers {
    model_by_dev: BTreeMap<String, u64>,
    kv_by_dev: BTreeMap<String, u64>,
    compute_by_dev: BTreeMap<String, u64>,
}

impl ModelDeviceBuffers {
    fn to_metrics(&self) -> LlamaModelVramMetrics {
        LlamaModelVramMetrics {
            model_buffer_bytes: self
                .model_by_dev
                .values()
                .copied()
                .fold(0u64, u64::saturating_add),
            kv_buffer_bytes: self
                .kv_by_dev
                .values()
                .copied()
                .fold(0u64, u64::saturating_add),
            compute_buffer_bytes: self
                .compute_by_dev
                .values()
                .copied()
                .fold(0u64, u64::saturating_add),
        }
    }
}

/// `llama-server` 子プロセス出力の `stderr` からモデル別 VRAM 実測値を追跡する有界トラッカー
#[derive(Debug, Default)]
pub struct LlamaVramTracker {
    /// 現在ロード／出力中の対象モデルキー
    current_model: Option<String>,
    /// モデルキー -> GPU デバイス別バッファ実測（最大 64 エントリ）
    by_model: HashMap<String, ModelDeviceBuffers>,
}

impl LlamaVramTracker {
    const MAX_MODELS: usize = 64;
    const DEFAULT_KEY: &'static str = "__default__";

    pub fn new(initial_model: Option<String>) -> Self {
        Self {
            current_model: initial_model,
            by_model: HashMap::new(),
        }
    }

    /// ロード対象モデルキーを明示設定する（Router ロード直前等のヒント）
    pub fn set_current_model(&mut self, model: &str) {
        let trimmed = model.trim();
        if !trimmed.is_empty() {
            self.current_model = Some(trimmed.to_string());
        }
    }

    /// アンロードされたモデルの記録を削除する
    pub fn remove_model(&mut self, model: &str) {
        let norm = normalize_vram_model_key(model);
        self.by_model
            .retain(|k, _| k != model && normalize_vram_model_key(k) != norm);
    }

    /// `stderr` / `stdout` 1 行を解析してモデル切替と GPU バッファサイズ実測を更新する
    pub fn ingest_line(&mut self, line: &str) {
        if let Some(detected_model) = extract_model_hint_from_stderr_line(line) {
            let lower = line.to_ascii_lowercase();
            let is_load_start =
                lower.contains("loading model") || lower.contains("spawning server instance");
            if is_load_start {
                // 新規ロード開始時は同モデルの前回計測をリセットして二重加算を防ぐ
                self.remove_model(&detected_model);
            }
            self.current_model = Some(detected_model);
        }
        if let Some((dev, kind, bytes)) = parse_llama_stderr_vram_line(line) {
            let key = self
                .current_model
                .clone()
                .unwrap_or_else(|| Self::DEFAULT_KEY.to_string());
            if !self.by_model.contains_key(&key) && self.by_model.len() >= Self::MAX_MODELS {
                if let Some(evict) = self.by_model.keys().next().cloned() {
                    self.by_model.remove(&evict);
                }
            }
            let entry = self.by_model.entry(key).or_default();
            match kind {
                // 同一 GPU デバイスでフィッティング試行や sched_reserve 等により複数回出力されるため最新確定値で上書き（マルチ GPU は別キーで合算）
                LlamaVramBufferKind::Model => {
                    entry.model_by_dev.insert(dev, bytes);
                }
                LlamaVramBufferKind::Kv => {
                    entry.kv_by_dev.insert(dev, bytes);
                }
                LlamaVramBufferKind::Compute => {
                    entry.compute_by_dev.insert(dev, bytes);
                }
            }
        }
    }

    /// モデル識別子に対応する実測 VRAM メトリクスを検索する
    pub fn lookup(&self, model_id: &str) -> Option<LlamaModelVramMetrics> {
        if let Some(buf) = self.by_model.get(model_id) {
            let m = buf.to_metrics();
            if m.total_vram_bytes() > 0 {
                return Some(m);
            }
        }
        let target_norm = normalize_vram_model_key(model_id);
        for (k, buf) in &self.by_model {
            if normalize_vram_model_key(k) == target_norm {
                let m = buf.to_metrics();
                if m.total_vram_bytes() > 0 {
                    return Some(m);
                }
            }
        }
        // 単一エントリのみ保持時（デフォルトキーまたは Router 単一ロード時）はフォールバック返却
        if self.by_model.len() == 1 {
            if let Some(buf) = self.by_model.values().next() {
                let m = buf.to_metrics();
                if m.total_vram_bytes() > 0 {
                    return Some(m);
                }
            }
        }
        None
    }
}

/// モデル名・GGUF ファイル名比較用の正規化キー
fn normalize_vram_model_key(raw: &str) -> String {
    let base = raw
        .trim()
        .trim_matches(|c| c == '\'' || c == '"' || c == '[' || c == ']')
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw)
        .trim();
    let lower = base.to_ascii_lowercase();
    lower.strip_suffix(".gguf").unwrap_or(&lower).to_string()
}

/// `stderr` 行からロード対象モデル名のヒント（`.gguf` パスや `loading model` 行）を抽出する
fn extract_model_hint_from_stderr_line(line: &str) -> Option<String> {
    // `.gguf` ファイルパスを含むトークンがあればベース名をモデルキーにする
    for tok in line.split_whitespace() {
        let cleaned = tok.trim_matches(|c| {
            c == '\''
                || c == '"'
                || c == ','
                || c == ';'
                || c == '('
                || c == ')'
                || c == '['
                || c == ']'
        });
        if cleaned.to_ascii_lowercase().ends_with(".gguf") {
            let base = cleaned.rsplit(['/', '\\']).next().unwrap_or(cleaned);
            let stem = base
                .get(..base.len().saturating_sub(5))
                .unwrap_or(base)
                .trim();
            if !stem.is_empty() {
                return Some(stem.to_string());
            }
        }
    }
    None
}

/// デバイス名が CPU（ホスト RAM）ではなく GPU バックエンドかどうか判定する
fn is_gpu_backend_device_token(dev: &str) -> bool {
    let upper = dev.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return false;
    }
    // CPU / CPU_Mapped / CPU_REPACK / CUDA_Host / ROCm_Host 等のホスト RAM バッファは除外
    if upper == "CPU"
        || upper.starts_with("CPU_")
        || upper.starts_with("HOST")
        || upper.contains("_HOST")
        || upper.ends_with("HOST")
    {
        return false;
    }
    upper.starts_with("CUDA")
        || upper.starts_with("VULKAN")
        || upper.starts_with("ROCM")
        || upper.starts_with("HIP")
        || upper.starts_with("METAL")
        || upper.starts_with("MTL")
        || upper.starts_with("SYCL")
        || upper.starts_with("OPENCL")
        || upper.starts_with("KOMPUTE")
        || upper.starts_with("CANN")
        || upper.starts_with("MUSA")
        || upper.starts_with("RPC")
}

/// `llama-server` の `stderr` / `stdout` 1 行から `(device, buffer_kind, bytes)` を抽出する
///
/// 例:
/// - `load_tensors:        CUDA0 model buffer size =  4429.22 MiB`
/// - `llama_kv_cache:      CUDA0 KV buffer size =   112.00 MiB`
/// - `llama_memory_recurrent: CUDA0 RS buffer size = 251.25 MiB`
/// - `sched_reserve:       CUDA0 compute buffer size = 296.00 MiB`
/// - `common_moe_cache_fit: --moe-cache-mib : 2439 (...)`
pub fn parse_llama_stderr_vram_line(line: &str) -> Option<(String, LlamaVramBufferKind, u64)> {
    let lower = line.to_ascii_lowercase();

    // MoE VRAM キャッシュ自動フィット実測（例: `common_moe_cache_fit:   --moe-cache-mib        : 2439 (...)`）
    if lower.contains("common_moe_cache_fit") && lower.contains("--moe-cache-mib") && lower.contains(':') {
        if let Some(pos) = lower.find("--moe-cache-mib") {
            if let Some(after) = line.get(pos + "--moe-cache-mib".len()..) {
                if let Some(colon) = after.find(':') {
                    let rhs = after.get(colon + 1..)?.trim();
                    let num_tok = rhs.split_whitespace().next()?;
                    if let Ok(mib) = num_tok.parse::<f64>() {
                        if mib.is_finite() && mib > 0.0 {
                            let bytes = (mib * 1024.0 * 1024.0).round() as u64;
                            return Some(("MOE_CACHE".to_string(), LlamaVramBufferKind::Model, bytes));
                        }
                    }
                }
            }
        }
    }

    let (kind, marker, dev_suffix) = if lower.contains("model buffer size") {
        (LlamaVramBufferKind::Model, "model buffer size", "")
    } else if lower.contains("kv buffer size") {
        (LlamaVramBufferKind::Kv, "kv buffer size", "")
    } else if lower.contains("rs buffer size") {
        (LlamaVramBufferKind::Kv, "rs buffer size", "_RS")
    } else if lower.contains("compute buffer size") {
        (LlamaVramBufferKind::Compute, "compute buffer size", "")
    } else {
        return None;
    };

    let marker_idx = lower.find(marker)?;
    let prefix = line.get(..marker_idx)?.trim();
    // マーカー直前のトークンがデバイス名（例: `CUDA0`, `CPU_Mapped`, `CUDA_Host`）
    let dev_raw = prefix.split_whitespace().last()?.trim_matches(':');
    if !is_gpu_backend_device_token(dev_raw) {
        return None;
    }

    let after_marker = line.get(marker_idx + marker.len()..)?;
    let eq_idx = after_marker.find('=')?;
    let rhs = after_marker.get(eq_idx + 1..)?.trim();
    let mut parts = rhs.split_whitespace();
    let num_str = parts.next()?;
    let unit_str = parts.next().unwrap_or("MiB");
    let val: f64 = num_str.parse().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    let scale: f64 = match unit_str.trim_matches(|c: char| !c.is_ascii_alphabetic()) {
        "GiB" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "GB" | "gb" => 1_000_000_000.0,
        "MiB" | "mib" => 1024.0 * 1024.0,
        "MB" | "mb" => 1_000_000.0,
        "KiB" | "kib" => 1024.0,
        "KB" | "kb" => 1_000.0,
        "B" | "b" => 1.0,
        _ => return None,
    };
    let bytes = (val * scale).round();
    if !bytes.is_finite() || bytes < 0.0 {
        return None;
    }
    let dev_key = if dev_suffix.is_empty() {
        dev_raw.to_string()
    } else {
        format!("{dev_raw}{dev_suffix}")
    };
    Some((dev_key, kind, bytes as u64))
}

/// スーパーバイザーが起動・管理している `llama-server` 子プロセス状態
/// 親プロセス終了・強制終了・クラッシュ時に子・孫プロセスを OS レベルで一括終了させるガード
struct ProcessJobGuard {
    #[cfg(windows)]
    handle: isize,
}

#[cfg(windows)]
impl ProcessJobGuard {
    /// 子プロセス PID を新規 Job Object（`KILL_ON_JOB_CLOSE`）へ紐づける
    fn attach_pid(pid: u32) -> Result<Self, String> {
        #[repr(C)]
        struct JobObjectBasicLimitInformation {
            per_process_user_time_limit: i64,
            per_job_user_time_limit: i64,
            limit_flags: u32,
            minimum_working_set_size: usize,
            maximum_working_set_size: usize,
            active_process_limit: u32,
            affinity: usize,
            priority_class: u32,
            scheduling_class: u32,
        }

        #[repr(C)]
        struct IoCounters {
            read_operation_count: u64,
            write_operation_count: u64,
            other_operation_count: u64,
            read_transfer_count: u64,
            write_transfer_count: u64,
            other_transfer_count: u64,
        }

        #[repr(C)]
        struct JobObjectExtendedLimitInformation {
            basic_limit_information: JobObjectBasicLimitInformation,
            io_info: IoCounters,
            process_memory_limit: usize,
            job_memory_limit: usize,
            peak_process_memory_used: usize,
            peak_job_memory_used: usize,
        }

        const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
        const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
        const PROCESS_SET_QUOTA: u32 = 0x0100;
        const PROCESS_TERMINATE: u32 = 0x0001;

        #[link(name = "kernel32")]
        extern "system" {
            fn CreateJobObjectW(
                lp_job_attributes: *const std::ffi::c_void,
                lp_name: *const u16,
            ) -> isize;
            fn SetInformationJobObject(
                h_job: isize,
                job_object_information_class: i32,
                lp_job_object_information: *const std::ffi::c_void,
                cb_job_object_information_length: u32,
            ) -> i32;
            fn OpenProcess(
                dw_desired_access: u32,
                b_inherit_handle: i32,
                dw_process_id: u32,
            ) -> isize;
            fn AssignProcessToJobObject(h_job: isize, h_process: isize) -> i32;
            fn CloseHandle(h_object: isize) -> i32;
            fn GetLastError() -> u32;
        }

        // SAFETY: Windows 標準 kernel32 API を正しく初期化された構造体・ハンドルで呼び出す
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job == 0 {
                return Err(format!("CreateJobObjectW 失敗 (err={})", GetLastError()));
            }
            let mut info: JobObjectExtendedLimitInformation = std::mem::zeroed();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok_set = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                (&info as *const JobObjectExtendedLimitInformation).cast(),
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            );
            if ok_set == 0 {
                let err = GetLastError();
                let _ = CloseHandle(job);
                return Err(format!("SetInformationJobObject 失敗 (err={err})"));
            }

            let proc_handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if proc_handle == 0 {
                let err = GetLastError();
                let _ = CloseHandle(job);
                return Err(format!("OpenProcess 失敗 (pid={pid}, err={err})"));
            }
            let ok_assign = AssignProcessToJobObject(job, proc_handle);
            let assign_err = if ok_assign == 0 { GetLastError() } else { 0 };
            let _ = CloseHandle(proc_handle);
            if ok_assign == 0 {
                let _ = CloseHandle(job);
                return Err(format!(
                    "AssignProcessToJobObject 失敗 (pid={pid}, err={assign_err})"
                ));
            }
            Ok(Self { handle: job })
        }
    }
}

#[cfg(windows)]
impl Drop for ProcessJobGuard {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        extern "system" {
            fn CloseHandle(h_object: isize) -> i32;
        }
        if self.handle != 0 {
            // SAFETY: 所有している有効な Job Object ハンドルを 1 度だけ閉じる
            unsafe {
                let _ = CloseHandle(self.handle);
            }
            self.handle = 0;
        }
    }
}

#[cfg(not(windows))]
impl ProcessJobGuard {
    fn attach_pid(_pid: u32) -> Result<Self, String> {
        Ok(Self {})
    }
}

struct ManagedProcess {
    mode: ProcessMode,
    port: u16,
    child: Child,
    /// 子・孫プロセスの孤立防止用 Windows Job Object ガード
    _job_guard: Option<ProcessJobGuard>,
    stderr_lines: Arc<std::sync::Mutex<VecDeque<String>>>,
    vram_tracker: Arc<std::sync::Mutex<LlamaVramTracker>>,
}

/// `llama-server` のライフサイクルを内包する `LlmBackend` 実装
#[derive(Clone)]
pub struct LlamaCppManagedAdapter {
    cfg: Arc<RwLock<LlamaCppRuntimeConfig>>,
    proc_state: Arc<Mutex<Option<ManagedProcess>>>,
    http: LocalHttpClient,
    capability: Option<CapabilityRegistry>,
    /// `llama-server` が Router モード（`--models-preset`）に対応しているか（非対応エラー検知時は false へ固定）
    router_supported: Arc<AtomicBool>,
    /// Router モードでいずれかのモデルが `status.value == "loading"` か（グラフのロード中表示維持用）
    router_loading: Arc<AtomicBool>,
    /// `.gguf` ファイルごとのメタデータキャッシュ（`PathBuf -> (size_bytes, mtime_ms, DetectedModelMeta)`）
    gguf_meta_cache: Arc<std::sync::Mutex<HashMap<PathBuf, (u64, u128, DetectedModelMeta)>>>,
    /// RAM スワップ用の LRU 常駐ファイルハンドル（予算上限内でプリフェッチ済みモデルを保持）
    ram_pinned_handles: Arc<Mutex<VecDeque<(String, PathBuf, u64, File)>>>,
    /// RAM キャッシュ操作状態（`"idle"` / `"warming"` / `"unloading"`）
    ram_activity: Arc<RwLock<String>>,
    /// ドライブ文字ごとのストレージ種別キャッシュ（`"J" -> StoragePrefetchProfile`）
    drive_profile_cache: Arc<std::sync::Mutex<HashMap<String, StoragePrefetchProfile>>>,
}

impl LlamaCppManagedAdapter {
    /// 設定を指定してマネージドアダプタを生成する
    pub fn new(config: LlamaCppRuntimeConfig) -> Self {
        Self {
            cfg: Arc::new(RwLock::new(config)),
            proc_state: Arc::new(Mutex::new(None)),
            http: LocalHttpClient::new(),
            capability: None,
            router_supported: Arc::new(AtomicBool::new(true)),
            router_loading: Arc::new(AtomicBool::new(false)),
            gguf_meta_cache: Arc::new(std::sync::Mutex::new(HashMap::new())),
            ram_pinned_handles: Arc::new(Mutex::new(VecDeque::new())),
            ram_activity: Arc::new(RwLock::new("idle".to_string())),
            drive_profile_cache: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    /// 現在 RAM キャッシュに常駐しているモデル一覧を返す
    pub async fn list_ram_cached_models(&self) -> Vec<RamCachedModelInfo> {
        let guard = self.ram_pinned_handles.lock().await;
        guard
            .iter()
            .map(|(name, _, sz, _)| RamCachedModelInfo {
                name: name.clone(),
                size_bytes: *sz,
            })
            .collect()
    }

    /// 現在の RAM キャッシュ操作状態（`"idle"` / `"warming"` / `"unloading"`）を返す
    pub async fn current_ram_activity(&self) -> String {
        self.ram_activity.read().await.clone()
    }

    /// 現在の設定と実測 RAM 情報から RAM スワップの実効予算（バイト）を算出する
    pub async fn effective_ram_swap_budget_bytes(&self) -> u64 {
        let cached_bytes: u64 = self
            .ram_pinned_handles
            .lock()
            .await
            .iter()
            .map(|(_, _, sz, _)| *sz)
            .sum();
        let cfg = self.cfg.read().await;
        let mode = crate::service::resource_manager::RamSwapBudgetMode::parse_str(
            &cfg.ram_swap_budget_mode,
        )
        .unwrap_or(crate::service::resource_manager::RamSwapBudgetMode::Auto);
        let fixed_gb = cfg.ram_swap_budget_bytes.map(|b| b / (1024 * 1024 * 1024));
        let (total, free) = crate::service::resource_manager::query_system_ram_bytes()
            .map(|(t, f)| (Some(t), Some(f)))
            .unwrap_or((None, None));
        crate::service::resource_manager::compute_ram_swap_budget_bytes(
            mode,
            cfg.ram_swap_budget_offset_gb,
            fixed_gb,
            total,
            free,
            cached_bytes,
        )
    }

    /// 指定モデルをドライブ自動並列プリフェッチで RAM キャッシュへ事前読み込みする
    pub async fn preload_model_to_ram(&self, model: &str) -> SupervisorResult<RamCachedModelInfo> {
        let clean = model.strip_prefix("llama-cpp:").unwrap_or(model).trim();
        let shared_dir = self.cfg.read().await.shared_models_dir.clone();
        let budget = self.effective_ram_swap_budget_bytes().await;
        let path = resolve_gguf_for_model(shared_dir.as_deref(), clean)?;
        let sz = fs::metadata(&path)
            .map(|m| m.len())
            .map_err(|e| SupervisorError::Storage(format!("モデルサイズ取得失敗: {e}")))?;
        let effective_budget = budget.max(sz);
        self.warmup_models_in_ram(&[clean.to_string()], effective_budget)
            .await;
        Ok(RamCachedModelInfo {
            name: clean.to_string(),
            size_bytes: sz,
        })
    }

    /// 指定モデルの RAM 常駐ハンドルを個別解放し、OS キャッシュ解放ヒントも送信する
    pub async fn unload_model_from_ram(&self, model: &str) -> bool {
        let clean = model.strip_prefix("llama-cpp:").unwrap_or(model).trim();
        *self.ram_activity.write().await = "unloading".to_string();
        let removed_paths: Vec<PathBuf> = {
            let mut guard = self.ram_pinned_handles.lock().await;
            let mut kept = VecDeque::with_capacity(guard.len());
            let mut paths = Vec::new();
            while let Some(item) = guard.pop_front() {
                if item.0.eq_ignore_ascii_case(clean) {
                    paths.push(item.1);
                } else {
                    kept.push_back(item);
                }
            }
            *guard = kept;
            paths
        };
        let removed = !removed_paths.is_empty();
        // ハンドル解放後に OS ファイルキャッシュ解放ヒントを送る
        for p in removed_paths {
            hint_purge_file_cache(&p);
        }
        *self.ram_activity.write().await = "idle".to_string();
        removed
    }

    /// 全モデルの RAM 常駐ハンドルを一括解放し、子プロセスの RAM 占有も確実に OS へ返却する
    pub async fn unload_all_models_from_ram(&self) -> usize {
        *self.ram_activity.write().await = "unloading".to_string();
        let removed_paths: Vec<PathBuf> = {
            let mut guard = self.ram_pinned_handles.lock().await;
            let mut paths = Vec::with_capacity(guard.len());
            while let Some(item) = guard.pop_front() {
                paths.push(item.1);
            }
            paths
        };
        let count = removed_paths.len();
        for p in removed_paths {
            hint_purge_file_cache(&p);
        }
        // llama-server 子プロセス自身が RAM 上に保持している重み・CPU オフロード層も確実に解放する
        self.shutdown().await;
        *self.ram_activity.write().await = "idle".to_string();
        count
    }

    /// `(ファイルサイズ, 更新日時)` ベースでキャッシュされた GGUF メタデータを取得する（未変更時はディスク I/O なし）
    fn cached_gguf_metadata(&self, gguf_path: &Path, model_name: &str) -> DetectedModelMeta {
        let sig = fs::metadata(gguf_path).ok().map(|m| {
            let sz = m.len();
            let mtime_ms = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis())
                .unwrap_or(0);
            (sz, mtime_ms)
        });
        if let Some((sz, mtime_ms)) = sig {
            if let Ok(guard) = self.gguf_meta_cache.lock() {
                if let Some((c_sz, c_mtime, meta)) = guard.get(gguf_path) {
                    if *c_sz == sz && *c_mtime == mtime_ms {
                        return meta.clone();
                    }
                }
            }
            let meta = inspect_gguf_metadata(gguf_path, model_name);
            if let Ok(mut guard) = self.gguf_meta_cache.lock() {
                if guard.len() >= MAX_GGUF_META_CACHE_ENTRIES && !guard.contains_key(gguf_path) {
                    guard.clear();
                }
                guard.insert(gguf_path.to_path_buf(), (sz, mtime_ms, meta.clone()));
            }
            return meta;
        }
        inspect_gguf_metadata(gguf_path, model_name)
    }

    /// `CapabilityRegistry`（モデル別 KV 量子化フォールバック学習用）を連携する
    pub fn with_capability(mut self, capability: CapabilityRegistry) -> Self {
        self.capability = Some(capability);
        self
    }

    /// 現在の実行設定スナップショットを返す
    pub async fn get_config(&self) -> LlamaCppRuntimeConfig {
        self.cfg.read().await.clone()
    }

    /// Router モードの最大同時ロードモデル数（`--models-max`）を更新する
    pub async fn set_models_max(&self, models_max: usize) {
        let mut guard = self.cfg.write().await;
        guard.models_max = models_max.clamp(1, 8);
    }

    /// RAM スワップ有効/無効とウォーム予算設定を同期する（無効化時は保持ハンドルを即時解放）
    pub async fn set_ram_swap_options(
        &self,
        enabled: bool,
        budget_mode: &str,
        budget_offset_gb: i64,
        budget_gb: Option<u64>,
    ) {
        {
            let mut guard = self.cfg.write().await;
            guard.enable_ram_swap = enabled;
            guard.ram_swap_budget_mode = budget_mode.to_string();
            guard.ram_swap_budget_offset_gb = budget_offset_gb;
            guard.ram_swap_budget_bytes = budget_gb.map(|gb| gb.saturating_mul(1024 * 1024 * 1024));
        }
        if !enabled {
            self.ram_pinned_handles.lock().await.clear();
        }
    }

    /// 対象ファイルが存在するドライブのストレージ種別を自動判定する（キャッシュ付き）
    fn detect_storage_profile(&self, path: &Path) -> StoragePrefetchProfile {
        #[cfg(windows)]
        {
            let drive_key = path
                .to_string_lossy()
                .chars()
                .next()
                .filter(|c| c.is_ascii_alphabetic())
                .map(|c| c.to_ascii_uppercase().to_string())
                .unwrap_or_default();
            if drive_key.is_empty() {
                return StoragePrefetchProfile::HddOrUnknown;
            }
            if let Ok(g) = self.drive_profile_cache.lock() {
                if let Some(&prof) = g.get(&drive_key) {
                    return prof;
                }
            }
            let ps_cmd = format!(
                "$d = Get-Partition -DriveLetter '{drive_key}' -ErrorAction SilentlyContinue | Get-Disk -ErrorAction SilentlyContinue; if ($d) {{ \"$($d.BusType)|$($d.MediaType)|$($d.FriendlyName)\" }}"
            );
            let prof = std::process::Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", &ps_cmd])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| {
                    let s = String::from_utf8_lossy(&o.stdout).to_ascii_uppercase();
                    classify_storage_profile_from_info(&s)
                })
                .unwrap_or(StoragePrefetchProfile::HddOrUnknown);
            if let Ok(mut g) = self.drive_profile_cache.lock() {
                g.insert(drive_key, prof);
            }
            prof
        }
        #[cfg(not(windows))]
        {
            let _ = path;
            StoragePrefetchProfile::SataSsd
        }
    }

    /// MoE エキスパート VRAM キャッシュ最適化設定を検証・更新する
    pub async fn update_moe_cache(
        &self,
        mode: Option<String>,
        mib: Option<u32>,
    ) -> SupervisorResult<LlamaCppRuntimeConfig> {
        let mut guard = self.cfg.write().await;
        if let Some(m) = mode {
            let norm = m.trim().to_ascii_lowercase();
            if !matches!(norm.as_str(), "auto" | "manual" | "off") {
                return Err(SupervisorError::Validation(
                    "llama_moe_cache_mode は auto / manual / off を指定してください".to_string(),
                ));
            }
            guard.moe_cache_mode = norm;
        }
        if let Some(v) = mib {
            if !(256..=65536).contains(&v) {
                return Err(SupervisorError::Validation(
                    "llama_moe_cache_mib は 256〜65536 MiB の範囲で指定してください".to_string(),
                ));
            }
            guard.moe_cache_mib = Some(v);
        }
        Ok(guard.clone())
    }

    /// 既定コンテキスト長および CPU スレッド数（`-t`）を動的に更新する
    pub async fn update_ctx_and_threads(
        &self,
        default_ctx: Option<u64>,
        threads: Option<Option<u32>>,
    ) -> SupervisorResult<LlamaCppRuntimeConfig> {
        let mut guard = self.cfg.write().await;
        if let Some(ctx) = default_ctx {
            if !(1024..=262_144).contains(&ctx) {
                return Err(SupervisorError::Validation(
                    "既定コンテキスト長 (default_num_ctx) は 1024〜262144 を指定してください"
                        .to_string(),
                ));
            }
            guard.default_ctx = ctx;
        }
        if let Some(th) = threads {
            if let Some(n) = th {
                if !(1..=128).contains(&n) {
                    return Err(SupervisorError::Validation(
                        "CPU スレッド数 (-t) は 1〜128 を指定してください".to_string(),
                    ));
                }
            }
            guard.threads = th;
        }
        Ok(guard.clone())
    }

    /// 実行設定を動的に更新する（UI オプション変更時）
    #[allow(clippy::too_many_arguments)]
    pub async fn update_config(
        &self,
        binary_path: Option<Option<String>>,
        dll_dir: Option<Option<String>>,
        port: Option<u16>,
        n_gpu_layers: Option<u32>,
        shared_models_dir: Option<Option<String>>,
        offload_mode: Option<String>,
        flash_attn: Option<bool>,
        kv_cache_type: Option<String>,
        kv_cache_k: Option<String>,
        kv_cache_v: Option<String>,
    ) -> SupervisorResult<LlamaCppRuntimeConfig> {
        let mut guard = self.cfg.write().await;
        if let Some(bp) = binary_path {
            let norm = bp.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            if let Some(ref p) = norm {
                let path = Path::new(p);
                if path.is_dir() {
                    if resolve_llama_server_binary(Some(p)).is_none() {
                        return Err(SupervisorError::Validation(format!(
                            "指定されたフォルダ配下に llama-server が見つかりません: {p}"
                        )));
                    }
                } else if !path.is_file() {
                    return Err(SupervisorError::Validation(format!(
                        "指定された llama-server パスが見つかりません: {p}"
                    )));
                }
            }
            guard.binary_path = norm;
        }
        if let Some(dd) = dll_dir {
            let norm = dd.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            if let Some(ref d) = norm {
                if !Path::new(d).is_dir() {
                    return Err(SupervisorError::Validation(format!(
                        "指定された DLL フォルダが見つかりません: {d}"
                    )));
                }
            }
            guard.dll_dir = norm;
        }
        if let Some(p) = port {
            if p < 1024 {
                return Err(SupervisorError::Validation(
                    "llama.cpp ポートは 1024〜65535 を指定してください".to_string(),
                ));
            }
            guard.port = p;
        }
        if let Some(ngl) = n_gpu_layers {
            if ngl > 999 {
                return Err(SupervisorError::Validation(
                    "GPU レイヤー数 (-ngl) は 0〜999 を指定してください".to_string(),
                ));
            }
            guard.n_gpu_layers = ngl;
        }
        if let Some(sd) = shared_models_dir {
            guard.shared_models_dir = sd.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        }
        if let Some(om) = offload_mode {
            let norm = om.trim().to_ascii_lowercase();
            if norm != "auto" && norm != "manual" {
                return Err(SupervisorError::Validation(
                    "offload_mode は auto / manual を指定してください".to_string(),
                ));
            }
            guard.offload_mode = norm;
        }
        if let Some(fa) = flash_attn {
            guard.flash_attn = fa;
        }
        if let Some(kv) = kv_cache_type {
            let norm = validate_backend_quant_value("llama-cpp", "kv_cache_k", &kv)?;
            guard.kv_cache_type = norm.clone();
            if kv_cache_k.is_none() {
                guard.kv_cache_k = norm.clone();
            }
            if kv_cache_v.is_none() {
                guard.kv_cache_v = norm;
            }
        }
        if let Some(k) = kv_cache_k {
            let norm = validate_backend_quant_value("llama-cpp", "kv_cache_k", &k)?;
            guard.kv_cache_k = norm.clone();
            guard.kv_cache_type = norm;
        }
        if let Some(v) = kv_cache_v {
            let norm = validate_backend_quant_value("llama-cpp", "kv_cache_v", &v)?;
            guard.kv_cache_v = norm;
        }
        Ok(guard.clone())
    }

    /// 指定モデル群の `.gguf` をドライブ種別に応じた最適並列チャンク数（NVMe/SATA SSD=8並列, HDD=1並列）で
    /// 安全 RAM 予算内の OS ページキャッシュへ一気に吸い上げ、LRU ハンドルとして常駐保持する
    pub async fn warmup_models_in_ram(&self, models: &[String], ram_budget_bytes: u64) {
        let shared_dir = self.cfg.read().await.shared_models_dir.clone();
        let mut seen_paths = std::collections::BTreeSet::new();
        let mut paths: Vec<(String, PathBuf, u64)> = Vec::new();
        let mut total_planned = 0u64;
        for m in models {
            let clean = m.strip_prefix("llama-cpp:").unwrap_or(m);
            if let Ok(p) = resolve_gguf_for_model(shared_dir.as_deref(), clean) {
                if !seen_paths.insert(p.clone()) {
                    continue;
                }
                if let Ok(meta) = fs::metadata(&p) {
                    let sz = meta.len();
                    if total_planned.saturating_add(sz) <= ram_budget_bytes {
                        total_planned = total_planned.saturating_add(sz);
                        paths.push((clean.to_string(), p, sz));
                    }
                }
            }
        }
        if paths.is_empty() {
            return;
        }

        // 既に LRU 常駐済みのモデルは再読込をスキップする
        let to_load: Vec<(String, PathBuf, u64)> = {
            let guard = self.ram_pinned_handles.lock().await;
            paths
                .into_iter()
                .filter(|(_, p, _)| !guard.iter().any(|(_, cp, _, _)| cp == p))
                .collect()
        };
        if to_load.is_empty() {
            return;
        }

        *self.ram_activity.write().await = "warming".to_string();
        let profile = self.detect_storage_profile(&to_load[0].1);
        let workers = profile.recommended_parallel_chunks();
        let names: Vec<String> = to_load.iter().map(|(n, _, _)| n.clone()).collect();
        let load_bytes: u64 = to_load.iter().map(|(_, _, sz)| *sz).sum();
        let t0 = Instant::now();

        let opened: Vec<(String, PathBuf, u64, File)> = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            for (name, p, sz) in to_load {
                prefetch_file_parallel(&p, sz, workers);
                if let Ok(f) = open_sequential_read(&p) {
                    out.push((name, p, sz, f));
                }
            }
            out
        })
        .await
        .unwrap_or_default();

        // 予算上限内で LRU 常駐ハンドルへ登録する
        {
            let mut guard = self.ram_pinned_handles.lock().await;
            for (name, p, sz, f) in opened {
                guard.retain(|(_, cp, _, _)| cp != &p);
                let mut cur_bytes: u64 = guard.iter().map(|(_, _, s, _)| *s).sum();
                while cur_bytes.saturating_add(sz) > ram_budget_bytes {
                    let Some((_, _, evicted_sz, _)) = guard.pop_front() else {
                        break;
                    };
                    cur_bytes = cur_bytes.saturating_sub(evicted_sz);
                }
                if cur_bytes.saturating_add(sz) <= ram_budget_bytes {
                    guard.push_back((name, p, sz, f));
                }
            }
        }
        *self.ram_activity.write().await = "idle".to_string();

        let elapsed_ms = t0.elapsed().as_millis().max(1);
        let mb_per_sec = ((load_bytes as f64) / (1024.0 * 1024.0)) / ((elapsed_ms as f64) / 1000.0);
        eprintln!(
            "[INFO] RAM プリウォームを完了しました models=[{}] total_mib={} elapsed_ms={} speed={:.1}MB/s profile={} workers={workers}",
            names.join(", "),
            load_bytes / (1024 * 1024),
            elapsed_ms,
            mb_per_sec,
            profile.as_str()
        );
    }

    /// 現在スーパーバイザーが起動中のモデル名（または Router モード表記）を返す
    pub async fn running_model(&self) -> Option<String> {
        let mut guard = self.proc_state.lock().await;
        if let Some(ref mut mp) = *guard {
            if mp.child.try_wait().ok().flatten().is_some() {
                *guard = None;
                return None;
            }
            return match &mp.mode {
                ProcessMode::Single { model_alias, .. } => Some(model_alias.clone()),
                ProcessMode::Router { models_max, .. } => {
                    Some(format!("router (max={models_max})"))
                }
            };
        }
        None
    }

    /// 管理中の `llama-server` 子プロセスを安全に停止する（アンロードおよび終了時用）
    pub async fn shutdown(&self) {
        self.router_loading.store(false, Ordering::Relaxed);
        let mut guard = self.proc_state.lock().await;
        if let Some(mut mp) = guard.take() {
            let label = match &mp.mode {
                ProcessMode::Single { model_alias, .. } => model_alias.clone(),
                ProcessMode::Router { .. } => "router".to_string(),
            };
            let _ = mp.child.kill().await;
            let _ = mp.child.wait().await;
            eprintln!(
                "[INFO] llama-server 子プロセスを停止しました mode={label} port={}",
                mp.port
            );
        }
        self.ram_pinned_handles.lock().await.clear();
    }

    /// 現在の接続先ベース URL と API キーを解決する
    async fn resolve_endpoint(&self) -> Option<(String, Option<String>)> {
        let cfg = self.cfg.read().await.clone();
        if let Some(ref mp) = *self.proc_state.lock().await {
            return Some((format!("http://127.0.0.1:{}", mp.port), cfg.api_key));
        }
        if let Some(ext) = cfg.external_base_url {
            return Some((ext, cfg.api_key));
        }
        None
    }

    /// 子プロセスの `stderr` および `stdout`（Router 子ワーカー出力）を非同期で吸い上げつつ GPU VRAM 実測値を追跡する
    fn spawn_stderr_collector(
        child: &mut Child,
        initial_model: Option<String>,
    ) -> (
        Arc<std::sync::Mutex<VecDeque<String>>>,
        Arc<std::sync::Mutex<LlamaVramTracker>>,
    ) {
        let buf = Arc::new(std::sync::Mutex::new(VecDeque::with_capacity(
            MAX_STDERR_LINES,
        )));
        let tracker = Arc::new(std::sync::Mutex::new(LlamaVramTracker::new(initial_model)));
        if let Some(stderr) = child.stderr.take() {
            let buf_clone = buf.clone();
            let tracker_clone = tracker.clone();
            tokio::spawn(async move {
                let mut reader = AsyncBufReader::new(stderr).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(mut t) = tracker_clone.lock() {
                        t.ingest_line(trimmed);
                    }
                    let clipped: String = trimmed.chars().take(MAX_STDERR_LINE_BYTES).collect();
                    if let Ok(mut g) = buf_clone.lock() {
                        if g.len() >= MAX_STDERR_LINES {
                            g.pop_front();
                        }
                        g.push_back(clipped);
                    }
                }
            });
        }
        // Router モードでは子ワーカーの `load_tensors` / `KV buffer size` およびエラー詳細が親の `stdout` へ流れるため同時に監視する
        if let Some(stdout) = child.stdout.take() {
            let tracker_clone = tracker.clone();
            let buf_clone = buf.clone();
            tokio::spawn(async move {
                let mut reader = AsyncBufReader::new(stdout).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(mut t) = tracker_clone.lock() {
                        t.ingest_line(trimmed);
                    }
                    if is_stdout_error_line(trimmed) {
                        let clipped: String = format!("[stdout] {trimmed}")
                            .chars()
                            .take(MAX_STDERR_LINE_BYTES)
                            .collect();
                        if let Ok(mut g) = buf_clone.lock() {
                            if g.len() >= MAX_STDERR_LINES {
                                g.pop_front();
                            }
                            g.push_back(clipped);
                        }
                    }
                }
            });
        }
        (buf, tracker)
    }

    /// Router モードでモデルをロード中かどうかを返す
    pub fn is_router_loading(&self) -> bool {
        self.router_loading.load(Ordering::Relaxed)
    }

    /// 現在管理中の `llama-server` 子プロセス PID を返す（`nvidia-smi` プロセス別実測の照合用）
    pub async fn managed_server_pid(&self) -> Option<u32> {
        let guard = self.proc_state.lock().await;
        guard.as_ref().and_then(|mp| mp.child.id())
    }

    /// 稼働中プロセスの `stderr` 実測トラッカーからモデル別 VRAM 情報を取得する
    async fn lookup_tracked_vram(&self, model: &str) -> Option<LlamaModelVramMetrics> {
        let tracker = {
            let guard = self.proc_state.lock().await;
            guard.as_ref().map(|mp| mp.vram_tracker.clone())
        }?;
        let guard = tracker.lock().ok()?;
        guard.lookup(model)
    }

    /// 稼働中プロセスの `stderr` トラッカーへロード対象モデル名を通知する
    async fn hint_tracked_vram_model(&self, model: &str) {
        let tracker = {
            let guard = self.proc_state.lock().await;
            guard.as_ref().map(|mp| mp.vram_tracker.clone())
        };
        if let Some(t) = tracker {
            if let Ok(mut g) = t.lock() {
                g.set_current_model(model);
            }
        }
    }

    /// 稼働中プロセスの `stderr` トラッカーからアンロード済みモデルの記録を除去する
    async fn clear_tracked_vram_model(&self, model: &str) {
        let tracker = {
            let guard = self.proc_state.lock().await;
            guard.as_ref().map(|mp| mp.vram_tracker.clone())
        };
        if let Some(t) = tracker {
            if let Ok(mut g) = t.lock() {
                g.remove_model(model);
            }
        }
    }

    /// 保持中の `stderr` 末尾最大 `max_lines` 行を 1 文字列へ整形して返す
    fn format_recent_stderr(
        buf: &Arc<std::sync::Mutex<VecDeque<String>>>,
        max_lines: usize,
    ) -> String {
        let Ok(g) = buf.lock() else {
            return String::new();
        };
        let skip = g.len().saturating_sub(max_lines);
        g.iter().skip(skip).cloned().collect::<Vec<_>>().join(" | ")
    }

    /// 共有モデルフォルダ用の Router プリセット INI を動的生成して署名文字列を返す
    fn generate_router_preset_ini(
        &self,
        shared_dir: &str,
        cfg: &LlamaCppRuntimeConfig,
        avail_vram_bytes: Option<u64>,
    ) -> SupervisorResult<Option<(PathBuf, String)>> {
        let models = scan_shared_gguf_models(Path::new(shared_dir));
        if models.is_empty() {
            return Ok(None);
        }
        let mut ini = String::new();
        for (alias, gguf_path) in &models {
            let eff_k = self
                .capability
                .as_ref()
                .map(|c| c.effective_quant_for("llama-cpp", alias, "kv_cache_k", &cfg.kv_cache_k))
                .unwrap_or_else(|| cfg.kv_cache_k.clone());
            let eff_v = self
                .capability
                .as_ref()
                .map(|c| c.effective_quant_for("llama-cpp", alias, "kv_cache_v", &cfg.kv_cache_v))
                .unwrap_or_else(|| cfg.kv_cache_v.clone());
            let sz = fs::metadata(gguf_path).map(|m| m.len()).unwrap_or(0);
            let meta = self.cached_gguf_metadata(gguf_path, alias);
            let is_moe = meta.is_moe.unwrap_or(false);
            // モデルごとの最大コンテキスト長を超えないようにクランプ（例: OLMoE の 4096）
            let model_ctx = meta
                .max_context_length
                .map(|m| cfg.default_ctx.min(m))
                .unwrap_or(cfg.default_ctx)
                .max(512);
            let base_ngl = if cfg.offload_mode == "auto" {
                compute_optimal_ngl(sz, avail_vram_bytes, model_ctx, &eff_k, cfg.n_gpu_layers)
            } else {
                cfg.n_gpu_layers
            };
            let (effective_ngl, moe_plan) =
                resolve_moe_offload_plan(is_moe, base_ngl, &cfg.moe_cache_mode, cfg.moe_cache_mib);
            let fa_on = cfg.flash_attn || eff_k != "f16" || eff_v != "f16";
            ini.push_str(&format!("[{alias}]\n"));
            ini.push_str(&format!("model = {}\n", gguf_path.display()));
            ini.push_str(&format!("n-gpu-layers = {effective_ngl}\n"));
            ini.push_str(&format!("ctx-size = {model_ctx}\n"));
            if let Some(t) = cfg.threads {
                ini.push_str(&format!("threads = {t}\n"));
            }
            // Windows の mmap コマ読み（25 MB/s 劣化）を回避し、OS RAM キャッシュの GB/s 帯域を活かす
            ini.push_str("load-mode = none\n");
            // モデル重み・KV キャッシュ・計算バッファの実測 VRAM ログ出力を有効化（verbosity 4）
            ini.push_str("log-verbosity = 4\n");
            if fa_on {
                ini.push_str("flash-attn = on\n");
            }
            if eff_k != "f16" {
                ini.push_str(&format!("cache-type-k = {eff_k}\n"));
            }
            if eff_v != "f16" {
                ini.push_str(&format!("cache-type-v = {eff_v}\n"));
            }
            match moe_plan {
                MoeOffloadPlan::AutoFit => {
                    ini.push_str("moe-cache-fit = true\n");
                }
                MoeOffloadPlan::ManualMib(mib) => {
                    ini.push_str("cpu-moe = true\n");
                    ini.push_str(&format!("moe-cache-mib = {mib}\n"));
                }
                MoeOffloadPlan::None => {}
            }
            ini.push('\n');
        }

        let base_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let preset_path = base_dir.join("data").join("llama_models_preset.ini");
        if let Some(parent) = preset_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(&preset_path, ini.as_bytes()).map_err(|e| {
            SupervisorError::Storage(format!(
                "llama.cpp Router プリセット INI の書き込みに失敗しました: {e}"
            ))
        })?;
        Ok(Some((preset_path, ini)))
    }

    /// Router 常駐モードで `llama-server` を起動（または稼働中プロセスを再利用）する
    ///
    /// Router 非対応バイナリを検知した場合は `Ok(None)` を返し、呼び出し元が単一モデルモードへフォールバックする。
    async fn try_ensure_router_running(
        &self,
        bin_path: &Path,
        cfg: &LlamaCppRuntimeConfig,
        mut cancel_rx: Option<watch::Receiver<bool>>,
    ) -> SupervisorResult<Option<(String, Option<String>)>> {
        if !self.router_supported.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let Some(ref shared_dir) = cfg.shared_models_dir else {
            return Ok(None);
        };
        // Router モードではモデル入替時に他モデルがアンロードされるため、瞬間空き VRAM ではなく
        // 総 VRAM 基準（models_max 分割）で安定したプリセットを生成し、切替時の不要な再起動を防ぐ
        let models_max = cfg.models_max.clamp(1, 8);
        let budget_vram_bytes = query_nvidia_smi_vram()
            .await
            .map(|(total, _)| total / (models_max as u64));
        let Some((preset_path, preset_sig)) =
            self.generate_router_preset_ini(shared_dir, cfg, budget_vram_bytes)?
        else {
            return Ok(None);
        };

        // すでに同一プリセット・同一ポート・同一 models_max で Router が稼働中なら再起動せず即再利用
        {
            let mut guard = self.proc_state.lock().await;
            if let Some(ref mut mp) = *guard {
                let exited = mp.child.try_wait().ok().flatten().is_some();
                if !exited && mp.port == cfg.port {
                    if let ProcessMode::Router {
                        preset_sig: ref sig,
                        models_max: cur_max,
                    } = mp.mode
                    {
                        if *sig == preset_sig && cur_max == models_max {
                            return Ok(Some((
                                format!("http://127.0.0.1:{}", mp.port),
                                cfg.api_key.clone(),
                            )));
                        }
                    }
                }
                let _ = mp.child.kill().await;
                let _ = mp.child.wait().await;
                *guard = None;
            }
        }

        let args = build_llama_router_args(&preset_path, cfg.port, models_max);
        eprintln!(
            "[INFO] llama-server Router 常駐モードを起動します bin={} port={} models_max={} preset={}",
            bin_path.display(),
            cfg.port,
            models_max,
            preset_path.display()
        );

        let mut cmd = Command::new(bin_path);
        cmd.args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if let Some(parent) = bin_path.parent().filter(|p| p.is_dir()) {
            cmd.current_dir(parent);
        }
        if let Some(child_path) = build_child_path_env(
            bin_path,
            cfg.binary_path.as_deref(),
            cfg.dll_dir.as_deref(),
            std::env::var_os("PATH").as_deref(),
        ) {
            cmd.env("PATH", child_path);
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return Err(SupervisorError::Backend(format!(
                    "llama-server Router の起動に失敗しました ({}): {e}",
                    bin_path.display()
                )));
            }
        };
        let job_guard = child.id().and_then(|pid| match ProcessJobGuard::attach_pid(pid) {
            Ok(g) => Some(g),
            Err(e) => {
                eprintln!("[WARN] llama-server Router の Job Object 紐づけをスキップしました: {e}");
                None
            }
        });
        let (stderr_lines, vram_tracker) = Self::spawn_stderr_collector(&mut child, None);

        {
            let mut guard = self.proc_state.lock().await;
            *guard = Some(ManagedProcess {
                mode: ProcessMode::Router {
                    preset_sig,
                    models_max,
                },
                port: cfg.port,
                child,
                _job_guard: job_guard,
                stderr_lines: stderr_lines.clone(),
                vram_tracker,
            });
        }

        let base_url = format!("http://127.0.0.1:{}", cfg.port);
        let health_url = format!("{base_url}/health");
        let models_url = format!("{base_url}/v1/models");
        let deadline = Instant::now() + Duration::from_secs(60);

        loop {
            if let Some(ref mut rx) = cancel_rx {
                if *rx.borrow() {
                    self.shutdown().await;
                    return Err(SupervisorError::Backend(
                        "llama-server Router 起動待機中にキャンセルされました".to_string(),
                    ));
                }
            }

            {
                let mut guard = self.proc_state.lock().await;
                if let Some(ref mut mp) = *guard {
                    if let Ok(Some(status)) = mp.child.try_wait() {
                        // stderr の吸い上げ完了を少し待つ
                        drop(guard);
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        let tail = Self::format_recent_stderr(&stderr_lines, 8);
                        *self.proc_state.lock().await = None;
                        eprintln!(
                            "[WARN] llama-server Router が起動直後に終了しました (exit={status}) stderr={tail}"
                        );
                        // Router 非対応バイナリの可能性が高いため単一モデルモードへフォールバック
                        self.router_supported.store(false, Ordering::Relaxed);
                        return Ok(None);
                    }
                }
            }

            if let Ok(resp) = self
                .http
                .get_text(&health_url, &[], Duration::from_secs(2))
                .await
            {
                if resp.is_success() {
                    return Ok(Some((base_url, cfg.api_key.clone())));
                }
            }
            if let Ok(resp) = self
                .http
                .get_text(&models_url, &[], Duration::from_secs(2))
                .await
            {
                if resp.is_success() {
                    return Ok(Some((base_url, cfg.api_key.clone())));
                }
            }

            if Instant::now() >= deadline {
                let tail = Self::format_recent_stderr(&stderr_lines, 8);
                eprintln!("[WARN] llama-server Router 起動タイムアウトのため単一モードへフォールバックします stderr={tail}");
                self.shutdown().await;
                self.router_supported.store(false, Ordering::Relaxed);
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// 指定モデルで `llama-server` が稼働している状態を保証する（Router 常駐優先、非対応時は単一モデル自動切替）
    async fn ensure_model_running(
        &self,
        model: &str,
        num_ctx_override: Option<u64>,
        mut cancel_rx: Option<watch::Receiver<bool>>,
    ) -> SupervisorResult<(String, Option<String>)> {
        let cfg = self.cfg.read().await.clone();

        // 明示指定 → PATH → WinGet/Programs の順で llama-server 実行ファイルを解決
        let detected_bin = resolve_llama_server_binary(cfg.binary_path.as_deref());
        let Some(bin_path) = detected_bin else {
            if let Some(ext) = cfg.external_base_url {
                return Ok((ext, cfg.api_key));
            }
            return Err(SupervisorError::Backend(
                "llama-server の実行ファイル（または LLAMA_CPP_BASE_URL）が見つかりません。オプション画面から設定してください。"
                    .to_string(),
            ));
        };

        let target_gguf = resolve_gguf_for_model(cfg.shared_models_dir.as_deref(), model)?;

        // RAM スワップ有効時はロード前にドライブ自動並列プリフェッチで OS RAM キャッシュへ乗せ、
        // 2回目以降の再切替を GB/s 帯域（数秒）で行う
        if cfg.enable_ram_swap {
            let budget = self.effective_ram_swap_budget_bytes().await;
            self.warmup_models_in_ram(&[model.to_string()], budget)
                .await;
        }

        // 共有フォルダ配下のモデルで特別な num_ctx 上書きがない場合は Router 常駐モードを最優先利用
        let can_use_router = cfg.shared_models_dir.is_some()
            && num_ctx_override
                .map(|c| c == cfg.default_ctx)
                .unwrap_or(true);
        if can_use_router {
            if let Some(router_ep) = self
                .try_ensure_router_running(&bin_path, &cfg, cancel_rx.clone())
                .await?
            {
                return Ok(router_ep);
            }
        }

        // 単一モデル起動モード（Router 非対応バイナリまたはカスタム num_ctx 指定時）
        let desired_k = cfg.kv_cache_k.clone();
        let desired_v = cfg.kv_cache_v.clone();
        let initial_k = self
            .capability
            .as_ref()
            .map(|c| c.effective_quant_for("llama-cpp", model, "kv_cache_k", &desired_k))
            .unwrap_or_else(|| desired_k.clone());
        let initial_v = self
            .capability
            .as_ref()
            .map(|c| c.effective_quant_for("llama-cpp", model, "kv_cache_v", &desired_v))
            .unwrap_or_else(|| desired_v.clone());

        // すでに同一モデル・同一 GGUF・同一 KV 量子化で稼働中なら再起動せずそのまま利用
        {
            let mut guard = self.proc_state.lock().await;
            if let Some(ref mut mp) = *guard {
                let exited = mp.child.try_wait().ok().flatten().is_some();
                if !exited && mp.port == cfg.port {
                    if let ProcessMode::Single {
                        ref gguf_path,
                        ref kv_k,
                        ref kv_v,
                        ..
                    } = mp.mode
                    {
                        if *gguf_path == target_gguf && *kv_k == initial_k && *kv_v == initial_v {
                            return Ok((format!("http://127.0.0.1:{}", mp.port), cfg.api_key));
                        }
                    }
                }
                // 別モデルまたは終了済みなら安全停止してから切替起動
                let _ = mp.child.kill().await;
                let _ = mp.child.wait().await;
                *guard = None;
            }
        }

        let ctx_len = num_ctx_override.unwrap_or(cfg.default_ctx).max(512);
        let gguf_size_bytes = fs::metadata(&target_gguf).map(|m| m.len()).unwrap_or(0);
        let avail_vram_bytes = query_nvidia_smi_vram().await.map(|(_, free)| free);

        // 非対応時の自動フォールバック候補ペア列（K/V を段階的に上位互換型へ緩和）
        let fallback_pairs = kv_cache_pair_fallback_chain(&initial_k, &initial_v);
        let mut last_err =
            SupervisorError::Backend("llama-server の起動に失敗しました".to_string());

        let is_moe_model = self
            .cached_gguf_metadata(&target_gguf, model)
            .is_moe
            .unwrap_or(false);
        for (kv_k_cand, kv_v_cand) in fallback_pairs {
            let base_ngl = if cfg.offload_mode == "auto" {
                compute_optimal_ngl(
                    gguf_size_bytes,
                    avail_vram_bytes,
                    ctx_len,
                    &kv_k_cand,
                    cfg.n_gpu_layers,
                )
            } else {
                cfg.n_gpu_layers
            };
            let (effective_ngl, moe_plan) = resolve_moe_offload_plan(
                is_moe_model,
                base_ngl,
                &cfg.moe_cache_mode,
                cfg.moe_cache_mib,
            );
            let args = build_llama_server_args(
                &target_gguf,
                cfg.port,
                effective_ngl,
                ctx_len,
                model,
                cfg.flash_attn,
                &kv_k_cand,
                &kv_v_cand,
                moe_plan,
                cfg.threads,
            );

            eprintln!(
                "[INFO] llama-server を自動起動します bin={} model={model} port={} ngl={effective_ngl} ctx={ctx_len} fa={} ctk={kv_k_cand} ctv={kv_v_cand} moe_plan={moe_plan:?}",
                bin_path.display(),
                cfg.port,
                cfg.flash_attn
            );

            let mut cmd = Command::new(&bin_path);
            cmd.args(&args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);
            if let Some(parent) = bin_path.parent().filter(|p| p.is_dir()) {
                cmd.current_dir(parent);
            }
            if let Some(child_path) = build_child_path_env(
                &bin_path,
                cfg.binary_path.as_deref(),
                cfg.dll_dir.as_deref(),
                std::env::var_os("PATH").as_deref(),
            ) {
                cmd.env("PATH", child_path);
            }
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    return Err(SupervisorError::Backend(format!(
                        "llama-server の起動に失敗しました ({}): {e}",
                        bin_path.display()
                    )));
                }
            };
            let job_guard = child.id().and_then(|pid| match ProcessJobGuard::attach_pid(pid) {
                Ok(g) => Some(g),
                Err(e) => {
                    eprintln!("[WARN] llama-server の Job Object 紐づけをスキップしました: {e}");
                    None
                }
            });
            let (stderr_lines, vram_tracker) =
                Self::spawn_stderr_collector(&mut child, Some(model.to_string()));

            {
                let mut guard = self.proc_state.lock().await;
                *guard = Some(ManagedProcess {
                    mode: ProcessMode::Single {
                        model_alias: model.to_string(),
                        gguf_path: target_gguf.clone(),
                        kv_k: kv_k_cand.clone(),
                        kv_v: kv_v_cand.clone(),
                    },
                    port: cfg.port,
                    child,
                    _job_guard: job_guard,
                    stderr_lines: stderr_lines.clone(),
                    vram_tracker,
                });
            }

            // `/health` が 200 OK を返すまで待機（最大 120 秒、キャンセル・異常終了検知付き）
            let base_url = format!("http://127.0.0.1:{}", cfg.port);
            let health_url = format!("{base_url}/health");
            let deadline = Instant::now() + Duration::from_secs(120);

            loop {
                if let Some(ref mut rx) = cancel_rx {
                    if *rx.borrow() {
                        self.shutdown().await;
                        return Err(SupervisorError::Backend(
                            "llama-server 起動待機中にキャンセルされました".to_string(),
                        ));
                    }
                }

                // 子プロセスが早期終了していないか確認
                {
                    let mut guard = self.proc_state.lock().await;
                    if let Some(ref mut mp) = *guard {
                        if let Ok(Some(status)) = mp.child.try_wait() {
                            drop(guard);
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            let tail = Self::format_recent_stderr(&stderr_lines, 6);
                            *self.proc_state.lock().await = None;
                            eprintln!(
                                "[ERROR] llama-server が起動直後に終了しました (model={model}, ctk={kv_k_cand}, ctv={kv_v_cand}, exit={status}) stderr={tail}"
                            );
                            last_err = SupervisorError::Backend(format!(
                                "llama-server が起動直後に終了しました (ctk={kv_k_cand}, ctv={kv_v_cand}, exit={status}): {tail}"
                            ));
                            break;
                        }
                    }
                }

                if let Ok(resp) = self
                    .http
                    .get_text(&health_url, &[], Duration::from_secs(2))
                    .await
                {
                    if resp.is_success() {
                        // フォールバックで成功した場合はそのモデルの項目別対応上限として記録（グローバル設定は変えない）
                        if let Some(ref cap) = self.capability {
                            if kv_k_cand != desired_k {
                                cap.record_model_quant_cap(
                                    "llama-cpp",
                                    model,
                                    "kv_cache_k",
                                    &kv_k_cand,
                                );
                            }
                            if kv_v_cand != desired_v {
                                cap.record_model_quant_cap(
                                    "llama-cpp",
                                    model,
                                    "kv_cache_v",
                                    &kv_v_cand,
                                );
                            }
                        }
                        if kv_k_cand != desired_k || kv_v_cand != desired_v {
                            eprintln!(
                                "[WARN] モデル '{model}' は希望 KV量子化 (K={desired_k}, V={desired_v}) 非対応のため (K={kv_k_cand}, V={kv_v_cand}) へ一時フォールバックして起動しました"
                            );
                        }
                        return Ok((base_url, cfg.api_key));
                    }
                }

                if Instant::now() >= deadline {
                    let tail = Self::format_recent_stderr(&stderr_lines, 6);
                    self.shutdown().await;
                    return Err(SupervisorError::Backend(format!(
                        "llama-server の起動待機がタイムアウトしました（120秒）: {tail}"
                    )));
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }

        Err(last_err)
    }

    /// 稼働中プロセスの直近 `stderr` 末尾を返す（推論・ロード失敗時の詳細ログ用）
    async fn recent_stderr_tail(&self, max_lines: usize) -> String {
        let buf_opt = {
            let guard = self.proc_state.lock().await;
            guard.as_ref().map(|mp| mp.stderr_lines.clone())
        };
        match buf_opt {
            Some(buf) => Self::format_recent_stderr(&buf, max_lines),
            None => String::new(),
        }
    }
}

/// Router 子ワーカーの `stdout` 行が UI へ伝えるべきエラー／失敗詳細かどうか判定する
pub fn is_stdout_error_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    if lower.contains(" e ")
        && (lower.contains("error") || lower.contains("failed") || lower.contains("wrong"))
    {
        return true;
    }
    lower.contains("error:")
        || lower.contains("failed to load")
        || lower.contains("failed to ")
        || lower.contains("has wrong ")
        || lower.contains("out of memory")
        || lower.contains("cuda error")
        || lower.contains("unsupported")
        || lower.contains("invalid ")
        || lower.contains("exception")
}

/// PowerShell `Get-Disk` の出力文字列からストレージ種別を分類する
pub fn classify_storage_profile_from_info(upper_info: &str) -> StoragePrefetchProfile {
    if upper_info.contains("NVME") {
        StoragePrefetchProfile::NvmeSsd
    } else if upper_info.contains("HDD") || upper_info.contains("USB") {
        StoragePrefetchProfile::HddOrUnknown
    } else if upper_info.contains("SSD") || upper_info.contains("SATA") {
        StoragePrefetchProfile::SataSsd
    } else {
        StoragePrefetchProfile::HddOrUnknown
    }
}

/// Windows の `FILE_FLAG_NO_BUFFERING` で対象ファイルを再オープンして即閉じ、OS キャッシュ解放を促す
fn hint_purge_file_cache(path: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let mut opts = fs::OpenOptions::new();
        opts.read(true).custom_flags(0x2000_0000);
        let _ = opts.open(path);
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
}

/// シーケンシャル先読みフラグ付きで読み取り専用ファイルを開く
fn open_sequential_read(path: &Path) -> std::io::Result<File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_SEQUENTIAL_SCAN (0x08000000)
        opts.custom_flags(0x0800_0000);
    }
    opts.open(path)
}

/// 指定ファイルを `workers` 並列の 16 MiB チャンクで一気に OS RAM キャッシュへプリフェッチする
fn prefetch_file_parallel(path: &Path, file_size: u64, workers: usize) {
    const CHUNK_SIZE: usize = 16 * 1024 * 1024;
    if file_size == 0 {
        return;
    }
    if workers <= 1 || file_size <= CHUNK_SIZE as u64 {
        if let Ok(mut f) = open_sequential_read(path) {
            let mut buf = vec![0u8; CHUNK_SIZE];
            while let Ok(n) = f.read(&mut buf) {
                if n == 0 {
                    break;
                }
            }
        }
        return;
    }

    let total_chunks = file_size.div_ceil(CHUNK_SIZE as u64);
    let next_chunk = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let actual_workers = workers.min(total_chunks as usize).clamp(1, 8);
    std::thread::scope(|s| {
        for _ in 0..actual_workers {
            let counter = next_chunk.clone();
            s.spawn(move || {
                let Ok(mut f) = open_sequential_read(path) else {
                    return;
                };
                let mut buf = vec![0u8; CHUNK_SIZE];
                loop {
                    let idx = counter.fetch_add(1, Ordering::Relaxed);
                    if idx >= total_chunks {
                        break;
                    }
                    let offset = idx.saturating_mul(CHUNK_SIZE as u64);
                    if f.seek(SeekFrom::Start(offset)).is_err() {
                        break;
                    }
                    let want = ((file_size - offset) as usize).min(CHUNK_SIZE);
                    let mut read_so_far = 0usize;
                    while read_so_far < want {
                        match f.read(&mut buf[read_so_far..want]) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => read_so_far += n,
                        }
                    }
                }
            });
        }
    });
}

/// 指定フォルダ直下および最大 `max_depth` 階層下から対象ファイル名を探索する
fn find_file_in_dir_bounded(dir: &Path, target_name: &str, max_depth: usize) -> Option<PathBuf> {
    let direct = dir.join(target_name);
    if direct.is_file() {
        return Some(direct);
    }
    if max_depth == 0 {
        return None;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return None;
    };
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() {
            if p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.eq_ignore_ascii_case(target_name))
                .unwrap_or(false)
            {
                return Some(p);
            }
        } else if p.is_dir() {
            subdirs.push(p);
        }
    }
    subdirs.sort();
    for sd in subdirs {
        if let Some(found) = find_file_in_dir_bounded(&sd, target_name, max_depth - 1) {
            return Some(found);
        }
    }
    None
}

/// 指定ルート配下（最大 `max_depth` 階層）から `cudart64_*.dll` / `cublas64_*.dll` を含むフォルダを自動検出する
fn find_cudart_dll_dir(root: &Path, max_depth: usize) -> Option<PathBuf> {
    if !root.is_dir() {
        return None;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return None;
    };
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() {
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                let lower = name.to_ascii_lowercase();
                if lower.ends_with(".dll")
                    && (lower.starts_with("cudart64_") || lower.starts_with("cublas64_"))
                {
                    return Some(root.to_path_buf());
                }
            }
        } else if p.is_dir() {
            subdirs.push(p);
        }
    }
    if max_depth == 0 {
        return None;
    }
    subdirs.sort();
    for sd in subdirs {
        if let Some(found) = find_cudart_dll_dir(&sd, max_depth - 1) {
            return Some(found);
        }
    }
    None
}

/// `llama-server` 実行ファイルを自動検出する
///
/// 優先順:
/// 1. 明示指定（ファイルパスまたはフォルダパス：フォルダ時は最大 2 階層下まで自動探索）
/// 2. 環境変数 `PATH` 配下
/// 3. Windows 既定配置先（WinGet Links / LocalAppData\Programs\llama.cpp）
pub fn resolve_llama_server_binary(override_path: Option<&str>) -> Option<PathBuf> {
    #[cfg(windows)]
    let bin_name = "llama-server.exe";
    #[cfg(not(windows))]
    let bin_name = "llama-server";

    if let Some(ov) = override_path.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(ov);
        if p.is_file() {
            return Some(p);
        }
        if p.is_dir() {
            if let Some(found) = find_file_in_dir_bounded(&p, bin_name, 4) {
                return Some(found);
            }
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(bin_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    #[cfg(windows)]
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let base = PathBuf::from(local_app);
        for rel in [
            PathBuf::from("Microsoft")
                .join("WinGet")
                .join("Links")
                .join(bin_name),
            PathBuf::from("Programs").join("llama.cpp").join(bin_name),
        ] {
            let cand = base.join(rel);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    None
}

/// 指定パス（フォルダまたは実行ファイル）から `llama-server` と `cudart` DLL フォルダを即時プローブ検出する
pub fn probe_llama_cpp_paths(
    root_or_bin: Option<&str>,
    dll_dir: Option<&str>,
) -> (Option<String>, Option<String>) {
    let detected_bin = resolve_llama_server_binary(root_or_bin);
    let mut detected_dll: Option<PathBuf> = None;

    if let Some(dd) = dll_dir.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(dd);
        if p.is_dir() {
            detected_dll = Some(p);
        }
    }
    if detected_dll.is_none() {
        if let Some(root_str) = root_or_bin.map(str::trim).filter(|s| !s.is_empty()) {
            let root_path = Path::new(root_str);
            if root_path.is_dir() {
                detected_dll = find_cudart_dll_dir(root_path, 4);
            }
        }
    }
    if detected_dll.is_none() {
        if let Some(ref bin) = detected_bin {
            if let Some(parent) = bin.parent() {
                detected_dll = find_cudart_dll_dir(parent, 1)
                    .or_else(|| parent.parent().and_then(|gp| find_cudart_dll_dir(gp, 2)));
            }
        }
    }

    (
        detected_bin.map(|p| p.display().to_string()),
        detected_dll.map(|p| p.display().to_string()),
    )
}

/// 子プロセス用の `PATH` 環境変数を構築する
///
/// 順: 実行ファイル親フォルダ → 任意 DLL フォルダ → 選択ルート配下で自動検出した cudart フォルダ → CUDA_PATH\bin → 既存 PATH
fn build_child_path_env(
    bin_path: &Path,
    configured_root: Option<&str>,
    dll_dir: Option<&str>,
    base_path: Option<&std::ffi::OsStr>,
) -> Option<OsString> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(parent) = bin_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        dirs.push(parent.to_path_buf());
    }
    if let Some(dd) = dll_dir.map(str::trim).filter(|s| !s.is_empty()) {
        dirs.push(PathBuf::from(dd));
    } else if let Some(root_str) = configured_root.map(str::trim).filter(|s| !s.is_empty()) {
        let root_path = Path::new(root_str);
        if root_path.is_dir() {
            if let Some(auto_dll) = find_cudart_dll_dir(root_path, 4) {
                if !dirs.contains(&auto_dll) {
                    dirs.push(auto_dll);
                }
            }
        }
    }
    if let Ok(cuda_path) = std::env::var("CUDA_PATH") {
        let cuda_bin = PathBuf::from(cuda_path.trim()).join("bin");
        if cuda_bin.is_dir() && !dirs.contains(&cuda_bin) {
            dirs.push(cuda_bin);
        }
    }
    if let Some(existing) = base_path {
        for p in std::env::split_paths(existing) {
            dirs.push(p);
        }
    }
    std::env::join_paths(dirs).ok()
}

/// 共有モデルディレクトリ配下の全 `.gguf` ファイルを走査し、`モデル名(拡張子除去) -> 絶対パス` マップを返す
pub fn scan_shared_gguf_models(shared_dir: &Path) -> BTreeMap<String, PathBuf> {
    let mut map = BTreeMap::new();
    if !shared_dir.is_dir() {
        return map;
    }
    fn walk(dir: &Path, out: &mut BTreeMap<String, PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.is_file() {
                let is_gguf = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("gguf"))
                    .unwrap_or(false);
                if is_gguf {
                    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                        out.entry(stem.to_string()).or_insert(p);
                    }
                }
            }
        }
    }
    walk(shared_dir, &mut map);
    map
}

/// モデル名から対象の `.gguf` パスを解決する
fn resolve_gguf_for_model(shared_dir: Option<&str>, model: &str) -> SupervisorResult<PathBuf> {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return Err(SupervisorError::Validation("モデル名が空です".to_string()));
    }

    // 共有フォルダ内の `.gguf` 一覧から一致検索（完全一致 → 拡張子除去一致 → 大文字小文字無視）
    if let Some(sd) = shared_dir.map(str::trim).filter(|s| !s.is_empty()) {
        let map = scan_shared_gguf_models(Path::new(sd));
        let clean_target = trimmed.strip_suffix(".gguf").unwrap_or(trimmed);
        if let Some(p) = map.get(clean_target) {
            return Ok(p.clone());
        }
        let lower_target = clean_target.to_ascii_lowercase();
        for (name, path) in map {
            if name.to_ascii_lowercase() == lower_target {
                return Ok(path);
            }
        }
    }

    // 絶対パスとして実在する `.gguf` が直接指定された場合のみフォールバック許可（`..` は禁止）
    let direct = Path::new(trimmed);
    let has_parent_dir = direct
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir));
    if !has_parent_dir
        && direct.is_absolute()
        && direct.is_file()
        && direct
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("gguf"))
            .unwrap_or(false)
    {
        return Ok(direct.to_path_buf());
    }

    Err(SupervisorError::Validation(format!(
        "共有モデルフォルダ内に '{trimmed}' に対応する .gguf ファイルが見つかりません"
    )))
}

/// KV キャッシュ量子化のフォールバック候補列を返す（互換テスト用: `q4_0` → `q8_0` → `f16`）
#[cfg(test)]
pub fn kv_cache_fallback_chain(start: &str) -> Vec<&'static str> {
    match crate::service::capability::normalize_kv_cache_type(start) {
        "q4_0" => vec!["q4_0", "q8_0", "f16"],
        "q8_0" => vec!["q8_0", "f16"],
        _ => vec!["f16"],
    }
}

/// K / V 個別量子化ペアの段階的フォールバック候補列を生成する
pub fn kv_cache_pair_fallback_chain(start_k: &str, start_v: &str) -> Vec<(String, String)> {
    let mut out = vec![(start_k.to_string(), start_v.to_string())];
    let rk = quant_compression_rank(start_k);
    let rv = quant_compression_rank(start_v);
    if rk > 1 || rv > 1 {
        let mid_k = if rk > 1 { "q8_0" } else { start_k };
        let mid_v = if rv > 1 { "q8_0" } else { start_v };
        let pair = (mid_k.to_string(), mid_v.to_string());
        if !out.contains(&pair) {
            out.push(pair);
        }
    }
    if rk > 0 || rv > 0 {
        let safe_k = if rk > 0 { "f16" } else { start_k };
        let safe_v = if rv > 0 { "f16" } else { start_v };
        let pair = (safe_k.to_string(), safe_v.to_string());
        if !out.contains(&pair) {
            out.push(pair);
        }
    }
    out
}

/// 実測空き VRAM・GGUF ファイルサイズ・コンテキスト長・KV 量子化から最高速度の `-ngl` を算出する
///
/// - VRAM 予算内にモデル＋KV＋安全マージンが収まる場合は `999`（全層 GPU・最速）を返す。
/// - 収まりきらない場合のみ、VRAM に乗る最大層数比率（想定標準 64 層ベース、上限 99）を安全算出する。
pub fn compute_optimal_ngl(
    gguf_bytes: u64,
    available_vram_bytes: Option<u64>,
    ctx_len: u64,
    kv_cache_type: &str,
    fallback_ngl: u32,
) -> u32 {
    let Some(vram) = available_vram_bytes else {
        return fallback_ngl;
    };
    if gguf_bytes == 0 {
        return fallback_ngl;
    }
    // KV キャッシュ概算（圧縮強度ランクに応じて保守係数を選択）
    let kv_bytes_per_tok: u64 = match quant_compression_rank(kv_cache_type) {
        0 => 131_072, // f32 / f16 / bf16
        3 => 36_864,  // q4_* / iq4_nl
        2 => 49_152,  // q5_*
        _ => 65_536,  // q8_0 / f8_e4m3
    };
    let est_kv = ctx_len.saturating_mul(kv_bytes_per_tok);
    // 安全マージン（CUDA ワークスペース + OS 余裕として 12% + 256 MiB）
    let usable_vram = ((vram as f64) * 0.88) as u64;
    let weight_budget = usable_vram
        .saturating_sub(est_kv)
        .saturating_sub(256 * 1024 * 1024);

    if gguf_bytes <= weight_budget {
        return 999;
    }
    if weight_budget == 0 {
        return 0;
    }
    let ratio = (weight_budget as f64 / gguf_bytes as f64).clamp(0.0, 0.98);
    // 一般的な LLM 層数（最大 64 層換算）で比率分の層を GPU へ割り当て
    ((64.0 * ratio).floor() as u32).min(99)
}

/// MoE エキスパート VRAM キャッシュ最適化プラン
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoeOffloadPlan {
    /// MoE 専用最適化なし（通常の `-ngl` のみ）
    None,
    /// `--moe-cache-fit`（Attention/KV 全層 GPU + よく使うエキスパートを自動 VRAM キャッシュ）
    AutoFit,
    /// `--cpu-moe` + `--moe-cache-mib <MiB>`（手動キャッシュ容量指定）
    ManualMib(u32),
}

/// モデルが MoE かどうかと VRAM 収容状況・設定から最終 `(effective_ngl, MoeOffloadPlan)` を決定する
pub fn resolve_moe_offload_plan(
    is_moe: bool,
    base_ngl: u32,
    moe_cache_mode: &str,
    moe_cache_mib: Option<u32>,
) -> (u32, MoeOffloadPlan) {
    if !is_moe {
        return (base_ngl, MoeOffloadPlan::None);
    }
    match moe_cache_mode.trim().to_ascii_lowercase().as_str() {
        "auto" => {
            // VRAM に丸ごと収まる小型 MoE（base_ngl == 999）は全層 GPU が最速のためそのまま維持
            if base_ngl < 999 {
                (999, MoeOffloadPlan::AutoFit)
            } else {
                (base_ngl, MoeOffloadPlan::None)
            }
        }
        "manual" => {
            let mib = moe_cache_mib.unwrap_or(2048).clamp(256, 65536);
            (999, MoeOffloadPlan::ManualMib(mib))
        }
        _ => (base_ngl, MoeOffloadPlan::None),
    }
}

/// `llama-server` Router 常駐モード起動用の引数配列を構築する（シェル非経由）
fn build_llama_router_args(preset_path: &Path, port: u16, models_max: usize) -> Vec<String> {
    vec![
        "--models-preset".to_string(),
        preset_path.display().to_string(),
        "--models-max".to_string(),
        models_max.clamp(1, 8).to_string(),
        "--models-autoload".to_string(),
        "--host".to_string(),
        "127.0.0.1".to_string(),
        "--port".to_string(),
        port.to_string(),
    ]
}

/// `llama-server` 単一モデル起動用の引数配列を構築する（シェル非経由）
#[allow(clippy::too_many_arguments)]
fn build_llama_server_args(
    gguf_path: &Path,
    port: u16,
    n_gpu_layers: u32,
    ctx_len: u64,
    alias: &str,
    flash_attn: bool,
    kv_cache_k: &str,
    kv_cache_v: &str,
    moe_plan: MoeOffloadPlan,
    threads: Option<u32>,
) -> Vec<String> {
    let mut args = vec![
        "-m".to_string(),
        gguf_path.display().to_string(),
        "--host".to_string(),
        "127.0.0.1".to_string(),
        "--port".to_string(),
        port.to_string(),
        "-ngl".to_string(),
        n_gpu_layers.to_string(),
        "-c".to_string(),
        ctx_len.to_string(),
        "--alias".to_string(),
        alias.to_string(),
        "--load-mode".to_string(),
        "none".to_string(),
        "-lv".to_string(),
        "4".to_string(),
    ];
    if let Some(t) = threads {
        args.push("-t".to_string());
        args.push(t.to_string());
    }
    let k_norm = kv_cache_k.trim().to_ascii_lowercase();
    let v_norm = kv_cache_v.trim().to_ascii_lowercase();
    if flash_attn || k_norm != "f16" || v_norm != "f16" {
        args.push("-fa".to_string());
        args.push("on".to_string());
    }
    if k_norm != "f16" {
        args.push("--cache-type-k".to_string());
        args.push(k_norm);
    }
    if v_norm != "f16" {
        args.push("--cache-type-v".to_string());
        args.push(v_norm);
    }
    match moe_plan {
        MoeOffloadPlan::AutoFit => {
            args.push("--moe-cache-fit".to_string());
        }
        MoeOffloadPlan::ManualMib(mib) => {
            args.push("--cpu-moe".to_string());
            args.push("--moe-cache-mib".to_string());
            args.push(mib.to_string());
        }
        MoeOffloadPlan::None => {}
    }
    args
}

/// `.gguf` ファイル名およびバイナリヘッダ先頭から量子化・MoE・アクティブパラメータを検出する
fn inspect_gguf_metadata(gguf_path: &Path, model_name: &str) -> DetectedModelMeta {
    let mut meta = extract_meta_from_filename(model_name);
    if let Some(hdr) = read_gguf_header_meta(gguf_path) {
        if hdr.quantization_level.is_some() {
            meta.quantization_level = hdr.quantization_level;
        }
        if hdr.is_moe.is_some() {
            meta.is_moe = hdr.is_moe;
        }
        if hdr.active_params.is_some() {
            meta.active_params = hdr.active_params;
        }
        if hdr.detected_think_mode.is_some() {
            meta.detected_think_mode = hdr.detected_think_mode;
        }
        if hdr.incompatible_reason.is_some() {
            meta.incompatible_reason = hdr.incompatible_reason;
        }
        if hdr.max_context_length.is_some() {
            meta.max_context_length = hdr.max_context_length;
        }
    }
    meta
}

fn extract_meta_from_filename(name: &str) -> DetectedModelMeta {
    let upper = name.to_ascii_uppercase();
    let quant_candidates = [
        "IQ4_XS", "IQ4_NL", "IQ3_XXS", "IQ3_XS", "IQ3_S", "IQ3_M", "IQ2_XXS", "IQ2_XS", "Q8_0",
        "Q6_K", "Q5_K_M", "Q5_K_S", "Q5_0", "Q5_1", "Q4_K_M", "Q4_K_S", "Q4_0", "Q4_1", "Q3_K_L",
        "Q3_K_M", "Q3_K_S", "Q2_K", "Q2_0", "MXFP4", "BF16", "F16",
    ];
    let quantization_level = quant_candidates
        .iter()
        .find(|q| upper.contains(*q))
        .map(|s| s.to_string());

    let active_params = extract_active_token_ci(name);
    let is_moe = if active_params.is_some() || upper.contains("MOE") {
        Some(true)
    } else {
        None
    };
    DetectedModelMeta {
        quantization_level,
        is_moe,
        active_params,
        detected_think_mode: None,
        incompatible_reason: None,
        max_context_length: None,
    }
}

/// GGUF の `tokenizer.chat_template` から思考対応モード（`"level"` / `"bool"` / `"none"`）を判定する
pub fn detect_think_mode_from_chat_template(template: &str) -> &'static str {
    let low = template.to_ascii_lowercase();
    if low.contains("reasoning_effort") {
        "level"
    } else if low.contains("<think>")
        || low.contains("enable_thinking")
        || low.contains("<|thought|>")
        || low.contains("<thought>")
    {
        "bool"
    } else {
        "none"
    }
}

fn extract_active_token_ci(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    for i in 0..len {
        if chars[i] != 'a' && chars[i] != 'A' {
            continue;
        }
        if i > 0 && chars[i - 1].is_ascii_alphanumeric() {
            continue;
        }
        let mut j = i + 1;
        let mut has_digit = false;
        let mut has_dot = false;
        while j < len {
            if chars[j].is_ascii_digit() {
                has_digit = true;
                j += 1;
            } else if chars[j] == '.' && has_digit && !has_dot {
                has_dot = true;
                j += 1;
            } else {
                break;
            }
        }
        if has_digit
            && j < len
            && (chars[j] == 'b' || chars[j] == 'B')
            && (j + 1 == len || !chars[j + 1].is_ascii_alphanumeric())
        {
            let num: String = chars[i + 1..j].iter().collect();
            return Some(format!("A{num}B"));
        }
    }
    None
}

/// GGUF v2/v3 ヘッダの KV メタデータから `general.file_type`, `*.expert_count`, `general.base_model.0.name` を軽量取得する
fn read_gguf_header_meta(path: &Path) -> Option<DetectedModelMeta> {
    let file = File::open(path).ok()?;
    let mut r = BufReader::with_capacity(64 * 1024, file);
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic).ok()?;
    if &magic != b"GGUF" {
        return None;
    }
    let version = read_u32_le(&mut r)?;
    if version < 2 || version > 3 {
        return None;
    }
    let _tensor_count = read_u64_le(&mut r)?;
    let kv_count = read_u64_le(&mut r)?.min(1024);

    let mut quantization_level: Option<String> = None;
    let mut is_moe: Option<bool> = None;
    let mut active_params: Option<String> = None;
    let mut detected_think_mode: Option<String> = None;
    let mut incompatible_reason: Option<String> = None;
    let mut max_context_length: Option<u64> = None;

    for _ in 0..kv_count {
        let key_len = read_u64_le(&mut r)?;
        if key_len > 512 {
            break;
        }
        let mut key_buf = vec![0u8; key_len as usize];
        r.read_exact(&mut key_buf).ok()?;
        let key = String::from_utf8_lossy(&key_buf);
        let val_type = read_u32_le(&mut r)?;

        // 配列（トークナイザ語彙等）は Seek で高速スキップし、後ろの expert_count 等まで読み切る
        if val_type == 9 {
            let elem_type = read_u32_le(&mut r)?;
            let arr_len = read_u64_le(&mut r)?;
            if key == "qwen35.rope.dimension_sections" && arr_len != 4 {
                incompatible_reason = Some(format!(
                    "GGUF 非互換: qwen35.rope.dimension_sections 配列長不一致 (実測 {arr_len} / 必要 4)"
                ));
            }
            if !skip_gguf_array(&mut r, elem_type, arr_len) {
                break;
            }
            continue;
        }

        match val_type {
            4 => {
                let v = read_u32_le(&mut r)?;
                if key == "general.file_type" {
                    quantization_level = map_gguf_file_type(v).map(ToString::to_string);
                } else if key.ends_with(".expert_count") {
                    is_moe = Some(v > 0);
                } else if key.ends_with(".context_length") && v > 0 {
                    max_context_length = Some(v as u64);
                }
            }
            8 => {
                let slen = read_u64_le(&mut r)?;
                if key == "tokenizer.chat_template" && slen <= 65_536 {
                    let mut sbuf = vec![0u8; slen as usize];
                    r.read_exact(&mut sbuf).ok()?;
                    let s = String::from_utf8_lossy(&sbuf);
                    detected_think_mode =
                        Some(detect_think_mode_from_chat_template(&s).to_string());
                } else if key == "general.base_model.0.name" && slen <= 4096 {
                    let mut sbuf = vec![0u8; slen as usize];
                    r.read_exact(&mut sbuf).ok()?;
                    let s = String::from_utf8_lossy(&sbuf);
                    if let Some(ap) = extract_active_token_ci(&s) {
                        active_params = Some(ap);
                    }
                } else {
                    // 読み取り不要な文字列は Seek で高速スキップする
                    r.seek(SeekFrom::Current(slen as i64)).ok()?;
                }
            }
            0 | 1 | 7 => {
                let mut b = [0u8; 1];
                r.read_exact(&mut b).ok()?;
            }
            2 | 3 => {
                let mut b = [0u8; 2];
                r.read_exact(&mut b).ok()?;
            }
            5 | 6 => {
                let mut b = [0u8; 4];
                r.read_exact(&mut b).ok()?;
            }
            10 => {
                let v = read_u64_le(&mut r)?;
                if key.ends_with(".context_length") && v > 0 {
                    max_context_length = Some(v);
                }
            }
            11 | 12 => {
                let mut b = [0u8; 8];
                r.read_exact(&mut b).ok()?;
            }
            _ => break,
        }
    }

    Some(DetectedModelMeta {
        quantization_level,
        is_moe,
        active_params,
        detected_think_mode,
        incompatible_reason,
        max_context_length,
    })
}

fn read_u32_le<R: Read>(r: &mut R) -> Option<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).ok()?;
    Some(u32::from_le_bytes(b))
}

fn read_u64_le<R: Read>(r: &mut R) -> Option<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b).ok()?;
    Some(u64::from_le_bytes(b))
}

fn skip_gguf_array<R: Read + Seek>(r: &mut R, elem_type: u32, len: u64) -> bool {
    let elem_size: Option<u64> = match elem_type {
        0 | 1 | 7 => Some(1),
        2 | 3 => Some(2),
        4 | 5 | 6 => Some(4),
        10 | 11 | 12 => Some(8),
        _ => None,
    };
    if let Some(sz) = elem_size {
        let Some(total) = len.checked_mul(sz) else {
            return false;
        };
        let Ok(offset) = i64::try_from(total) else {
            return false;
        };
        return r.seek(SeekFrom::Current(offset)).is_ok();
    }
    if elem_type == 8 {
        // 文字列配列（最大 2,000,000 要素まで安全に Seek スキップ）
        if len > 2_000_000 {
            return false;
        }
        for _ in 0..len {
            let Some(slen) = read_u64_le(r) else {
                return false;
            };
            let Ok(offset) = i64::try_from(slen) else {
                return false;
            };
            if r.seek(SeekFrom::Current(offset)).is_err() {
                return false;
            }
        }
        return true;
    }
    false
}

fn map_gguf_file_type(ft: u32) -> Option<&'static str> {
    match ft {
        0 => Some("F32"),
        1 => Some("F16"),
        2 => Some("Q4_0"),
        3 => Some("Q4_1"),
        7 => Some("Q8_0"),
        8 => Some("Q5_0"),
        9 => Some("Q5_1"),
        10 => Some("Q2_K"),
        11 => Some("Q3_K_S"),
        12 => Some("Q3_K_M"),
        13 => Some("Q3_K_L"),
        14 => Some("Q4_K_S"),
        15 => Some("Q4_K_M"),
        16 => Some("Q5_K_S"),
        17 => Some("Q5_K_M"),
        18 => Some("Q6_K"),
        19 => Some("IQ2_XXS"),
        20 => Some("IQ2_XS"),
        22 => Some("IQ3_XXS"),
        23 => Some("IQ1_S"),
        24 => Some("IQ4_NL"),
        25 => Some("IQ3_S"),
        26 => Some("IQ3_M"),
        27 => Some("IQ2_S"),
        28 => Some("IQ2_M"),
        29 => Some("IQ4_XS"),
        32 => Some("BF16"),
        _ => None,
    }
}

#[async_trait]
impl LlmBackend for LlamaCppManagedAdapter {
    fn supports_cancel(&self) -> bool {
        true
    }

    async fn chat_stream(
        &self,
        request: InferenceRequest,
        tx: mpsc::Sender<StreamChunk>,
        cancel_rx: watch::Receiver<bool>,
    ) -> SupervisorResult<StreamFinish> {
        let model_name = request.model.clone();
        let (base_url, api_key) = self
            .ensure_model_running(&request.model, request.num_ctx, Some(cancel_rx.clone()))
            .await?;
        self.hint_tracked_vram_model(&model_name).await;
        let inner = OpenAiCompatAdapter::with_dialect(base_url, api_key, CompatDialect::LlamaCpp);
        match inner.chat_stream(request, tx, cancel_rx).await {
            Ok(fin) => {
                if let Some(ref cap) = self.capability {
                    cap.clear_model_incompatibility("llama-cpp", &model_name);
                }
                Ok(fin)
            }
            Err(e) => {
                let tail = self.recent_stderr_tail(6).await;
                let combined = format!("{e} {tail}");
                let low = combined.to_ascii_lowercase();
                if low.contains("failed to load")
                    || low.contains("has wrong ")
                    || low.contains("unknown model architecture")
                    || low.contains("unsupported")
                {
                    if let Some(ref cap) = self.capability {
                        let reason = if tail.is_empty() {
                            e.to_string()
                        } else {
                            tail.clone()
                        };
                        cap.record_model_incompatibility("llama-cpp", &model_name, &reason);
                    }
                }
                if !tail.is_empty() {
                    eprintln!(
                        "[ERROR] llama-server 推論/ロードエラー (model={model_name}): {e} | stderr={tail}"
                    );
                    Err(SupervisorError::Backend(format!("{e} | stderr: {tail}")))
                } else {
                    Err(e)
                }
            }
        }
    }

    async fn list_loaded_models(&self) -> SupervisorResult<Vec<LoadedModelInfo>> {
        let Some((base_url, api_key)) = self.resolve_endpoint().await else {
            return Ok(Vec::new());
        };
        let is_router = {
            let guard = self.proc_state.lock().await;
            matches!(
                guard.as_ref().map(|mp| &mp.mode),
                Some(ProcessMode::Router { .. })
            )
        };
        if is_router {
            let shared_dir = self.cfg.read().await.shared_models_dir.clone();
            let default_ctx = self.cfg.read().await.default_ctx;
            let models_url = format!("{}/models", base_url.trim_end_matches('/'));
            if let Ok(resp) = self
                .http
                .get_text(&models_url, &[], Duration::from_secs(3))
                .await
            {
                if resp.is_success() {
                    if let Ok(val) = serde_json::from_str::<Value>(&resp.body) {
                        let mut loaded = Vec::new();
                        let mut any_loading = false;
                        if let Some(arr) = val.get("data").and_then(Value::as_array) {
                            for item in arr {
                                let status_val = item
                                    .get("status")
                                    .and_then(|s| s.get("value"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if status_val == "loading" {
                                    any_loading = true;
                                }
                                if status_val == "loaded" {
                                    if let Some(id) = item.get("id").and_then(Value::as_str) {
                                        let size_bytes =
                                            resolve_gguf_for_model(shared_dir.as_deref(), id)
                                                .ok()
                                                .and_then(|p| fs::metadata(p).ok())
                                                .map(|m| m.len())
                                                .unwrap_or(0);
                                        let tracked = self.lookup_tracked_vram(id).await;
                                        let size_vram_bytes = tracked
                                            .as_ref()
                                            .map(LlamaModelVramMetrics::total_vram_bytes)
                                            .unwrap_or(0);
                                        let kv_cache_bytes = tracked
                                            .as_ref()
                                            .filter(|m| m.kv_buffer_bytes > 0)
                                            .map(|m| m.kv_buffer_bytes);
                                        loaded.push(LoadedModelInfo {
                                            name: id.to_string(),
                                            size_bytes,
                                            size_vram_bytes,
                                            kv_cache_bytes,
                                            context_length: Some(default_ctx),
                                        });
                                    }
                                }
                            }
                        }
                        self.router_loading.store(any_loading, Ordering::Relaxed);
                        return Ok(loaded);
                    }
                }
            }
        } else {
            self.router_loading.store(false, Ordering::Relaxed);
        }
        let shared_dir = self.cfg.read().await.shared_models_dir.clone();
        let inner = OpenAiCompatAdapter::with_dialect(base_url, api_key, CompatDialect::LlamaCpp);
        match inner.list_loaded_models().await {
            Ok(mut list) => {
                for m in &mut list {
                    if m.size_bytes == 0 {
                        if let Ok(path) = resolve_gguf_for_model(shared_dir.as_deref(), &m.name) {
                            if let Ok(meta) = fs::metadata(path) {
                                m.size_bytes = meta.len();
                            }
                        }
                    }
                    if let Some(tracked) = self.lookup_tracked_vram(&m.name).await {
                        if m.size_vram_bytes == 0 {
                            m.size_vram_bytes = tracked.total_vram_bytes();
                        }
                        if m.kv_cache_bytes.is_none() && tracked.kv_buffer_bytes > 0 {
                            m.kv_cache_bytes = Some(tracked.kv_buffer_bytes);
                        }
                    }
                }
                Ok(list)
            }
            Err(_) => Ok(Vec::new()),
        }
    }

    async fn list_available_models(&self) -> SupervisorResult<Vec<String>> {
        let cfg = self.cfg.read().await.clone();
        let has_binary = resolve_llama_server_binary(cfg.binary_path.as_deref()).is_some();
        let mut names: Vec<String> = Vec::new();
        let mut reachable = false;

        if has_binary {
            if let Some(ref sd) = cfg.shared_models_dir {
                for k in scan_shared_gguf_models(Path::new(sd)).into_keys() {
                    names.push(k);
                }
                if !names.is_empty() {
                    reachable = true;
                }
            }
        }
        if let Some((base_url, api_key)) = self.resolve_endpoint().await {
            let inner =
                OpenAiCompatAdapter::with_dialect(base_url, api_key, CompatDialect::LlamaCpp);
            if let Ok(remote) = inner.list_available_models().await {
                reachable = true;
                for r in remote {
                    if !names.contains(&r) {
                        names.push(r);
                    }
                }
            }
        }
        if !reachable {
            return Err(SupervisorError::Backend(
                "llama.cpp バックエンドに接続または自動起動できません".to_string(),
            ));
        }
        Ok(names)
    }

    async fn preload_model(&self, model: &str) -> SupervisorResult<()> {
        let (base_url, _) = self.ensure_model_running(model, None, None).await?;
        let is_router = {
            let guard = self.proc_state.lock().await;
            matches!(
                guard.as_ref().map(|mp| &mp.mode),
                Some(ProcessMode::Router { .. })
            )
        };
        if is_router {
            self.hint_tracked_vram_model(model).await;
            let load_url = format!("{}/models/load", base_url.trim_end_matches('/'));
            let body = json!({ "model": model }).to_string();
            let _ = self
                .http
                .post_json_text(&load_url, &[], body.as_bytes(), Duration::from_secs(120))
                .await;
        }
        Ok(())
    }

    async fn unload_model(&self, model: &str) -> SupervisorResult<()> {
        let router_ep = {
            let guard = self.proc_state.lock().await;
            guard.as_ref().and_then(|mp| match mp.mode {
                ProcessMode::Router { .. } => Some(format!("http://127.0.0.1:{}", mp.port)),
                ProcessMode::Single { .. } => None,
            })
        };
        if let Some(base_url) = router_ep {
            let unload_url = format!("{}/models/unload", base_url.trim_end_matches('/'));
            let body = json!({ "model": model }).to_string();
            if let Ok(resp) = self
                .http
                .post_json_text(&unload_url, &[], body.as_bytes(), Duration::from_secs(15))
                .await
            {
                if resp.is_success() {
                    self.clear_tracked_vram_model(model).await;
                    return Ok(());
                }
            }
        }
        self.shutdown().await;
        Ok(())
    }

    async fn detect_model_metadata(&self, model: &str) -> DetectedModelMeta {
        let shared_dir = self.cfg.read().await.shared_models_dir.clone();
        if let Ok(path) = resolve_gguf_for_model(shared_dir.as_deref(), model) {
            return self.cached_gguf_metadata(&path, model);
        }
        extract_meta_from_filename(model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 共有フォルダからggufモデル一覧を走査しモデル名解決と引数構築ができること() {
        let base = PathBuf::from("target").join(format!(
            "supervisor_llama_cpp_test_{}",
            uuid::Uuid::new_v4()
        ));
        let sub = base.join("ollama-shared").join("Qwen3.5");
        fs::create_dir_all(&sub).unwrap();
        let gguf = sub.join("Qwen3.5-4B-Q4_K_M.gguf");
        fs::write(&gguf, b"GGUF").unwrap();

        let scanned = scan_shared_gguf_models(&base);
        assert_eq!(scanned.len(), 1);
        assert!(scanned.contains_key("Qwen3.5-4B-Q4_K_M"));

        let resolved = resolve_gguf_for_model(base.to_str(), "qwen3.5-4b-q4_k_m").unwrap();
        assert_eq!(resolved, gguf);

        // パストラバーサルは拒否されること
        assert!(resolve_gguf_for_model(None, "../evil.gguf").is_err());

        let args = build_llama_server_args(
            &resolved,
            8080,
            999,
            8192,
            "Qwen3.5-4B-Q4_K_M",
            true,
            "q8_0",
            "q4_0",
            MoeOffloadPlan::AutoFit,
            Some(8),
        );
        assert_eq!(args[0], "-m");
        assert!(args.contains(&"8080".to_string()));
        assert!(args.contains(&"999".to_string()));
        assert!(args.contains(&"-fa".to_string()));
        assert!(args.contains(&"--cache-type-k".to_string()));
        assert!(args.contains(&"q8_0".to_string()));
        assert!(args.contains(&"--cache-type-v".to_string()));
        assert!(args.contains(&"q4_0".to_string()));
        assert!(args.contains(&"--moe-cache-fit".to_string()));
        assert!(args.contains(&"-t".to_string()));
        assert!(args.contains(&"8".to_string()));

        // MoE VRAM キャッシュ最適化プラン判定（大型MoE / 小型MoE / 非MoE / manual / off）
        assert_eq!(
            resolve_moe_offload_plan(true, 19, "auto", None),
            (999, MoeOffloadPlan::AutoFit)
        );
        assert_eq!(
            resolve_moe_offload_plan(true, 999, "auto", None),
            (999, MoeOffloadPlan::None)
        );
        assert_eq!(
            resolve_moe_offload_plan(false, 19, "auto", None),
            (19, MoeOffloadPlan::None)
        );
        assert_eq!(
            resolve_moe_offload_plan(true, 19, "manual", Some(3072)),
            (999, MoeOffloadPlan::ManualMib(3072))
        );
        assert_eq!(
            resolve_moe_offload_plan(true, 19, "off", Some(3072)),
            (19, MoeOffloadPlan::None)
        );

        let router_args =
            build_llama_router_args(Path::new("data/llama_models_preset.ini"), 8080, 2);
        assert!(router_args.contains(&"--models-preset".to_string()));
        assert!(router_args.contains(&"--models-max".to_string()));
        assert!(router_args.contains(&"--models-autoload".to_string()));

        // K/V ペアフォールバック候補列
        assert_eq!(
            kv_cache_pair_fallback_chain("q5_0", "q4_0"),
            vec![
                ("q5_0".to_string(), "q4_0".to_string()),
                ("q8_0".to_string(), "q8_0".to_string()),
                ("f16".to_string(), "f16".to_string()),
            ]
        );

        // VRAM に収まるなら全層 GPU (999)、超過時は部分オフロード値が算出されること
        assert_eq!(
            compute_optimal_ngl(3_000_000_000, Some(8_000_000_000), 8192, "q8_0", 99),
            999
        );
        let partial = compute_optimal_ngl(16_000_000_000, Some(8_000_000_000), 8192, "q8_0", 99);
        assert!(partial > 0 && partial < 64);

        // KV フォールバック候補列
        assert_eq!(kv_cache_fallback_chain("q4_0"), vec!["q4_0", "q8_0", "f16"]);
        assert_eq!(kv_cache_fallback_chain("q8_0"), vec!["q8_0", "f16"]);
        assert_eq!(kv_cache_fallback_chain("f16"), vec!["f16"]);

        // ファイル名からの量子化・MoE 抽出
        let fn_meta = extract_meta_from_filename("Qwen3.5-35B-A3B-Q4_K_M");
        assert_eq!(fn_meta.quantization_level.as_deref(), Some("Q4_K_M"));
        assert_eq!(fn_meta.is_moe, Some(true));
        assert_eq!(fn_meta.active_params.as_deref(), Some("A3B"));

        // chat_template からの思考対応自動判定（level / bool / none）
        assert_eq!(
            detect_think_mode_from_chat_template("... reasoning_effort ... <think>"),
            "level"
        );
        assert_eq!(
            detect_think_mode_from_chat_template("... enable_thinking ... <think>"),
            "bool"
        );
        assert_eq!(
            detect_think_mode_from_chat_template(
                "{% for m in messages %}{{ m.content }}{% endfor %}"
            ),
            "none"
        );

        // ストレージ種別自動判定と並列チャンク数自動切換え
        assert_eq!(
            classify_storage_profile_from_info("NVME|SSD|SAMSUNG 990 PRO")
                .recommended_parallel_chunks(),
            8
        );
        assert_eq!(
            classify_storage_profile_from_info("SATA||TS2TSSD220Q-E").recommended_parallel_chunks(),
            8
        );
        assert_eq!(
            classify_storage_profile_from_info("SATA|HDD|WDC WD40EZAZ")
                .recommended_parallel_chunks(),
            1
        );
        assert_eq!(
            classify_storage_profile_from_info("USB|UNSPECIFIED|EXTERNAL")
                .recommended_parallel_chunks(),
            1
        );

        // フォルダ指定で別サブフォルダの llama-server と cudart DLL が両方自動検出されること
        let zip_root = base.join("llama_zips");
        let bin_dir = zip_root.join("llama-b9999-cuda");
        let cudart_dir = zip_root.join("cudart-llama-cuda");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&cudart_dir).unwrap();
        #[cfg(windows)]
        let fake_bin = bin_dir.join("llama-server.exe");
        #[cfg(not(windows))]
        let fake_bin = bin_dir.join("llama-server");
        fs::write(&fake_bin, b"BIN").unwrap();
        fs::write(cudart_dir.join("cudart64_12.dll"), b"DLL").unwrap();

        assert_eq!(
            resolve_llama_server_binary(zip_root.to_str()),
            Some(fake_bin.clone())
        );

        let joined = build_child_path_env(&fake_bin, zip_root.to_str(), None, None).unwrap();
        let parts: Vec<PathBuf> = std::env::split_paths(&joined).collect();
        assert_eq!(parts[0], bin_dir);
        assert_eq!(parts[1], cudart_dir);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn llama_stderrからgpuバッファ実測を抽出しcpuバッファを除外できること() {
        // GPU バッファ行の抽出（MiB / GiB）
        let m1 = parse_llama_stderr_vram_line(
            "load_tensors:        CUDA0 model buffer size =  4429.22 MiB",
        )
        .unwrap();
        assert_eq!(m1.0, "CUDA0");
        assert_eq!(m1.1, LlamaVramBufferKind::Model);
        assert!(m1.2 > 4_640_000_000 && m1.2 < 4_650_000_000);

        let kv = parse_llama_stderr_vram_line(
            "llama_kv_cache:      CUDA0 KV buffer size =   112.00 MiB",
        )
        .unwrap();
        assert_eq!(kv.1, LlamaVramBufferKind::Kv);
        assert_eq!(kv.2, 112 * 1024 * 1024);

        let comp = parse_llama_stderr_vram_line(
            "llama_context:       CUDA0 compute buffer size =   296.00 MiB",
        )
        .unwrap();
        assert_eq!(comp.1, LlamaVramBufferKind::Compute);
        assert_eq!(comp.2, 296 * 1024 * 1024);

        // CPU / CPU_Mapped / CUDA_Host などのホスト RAM バッファ行は除外されること
        assert!(parse_llama_stderr_vram_line(
            "load_tensors:   CPU_Mapped model buffer size = 14800.50 MiB"
        )
        .is_none());
        assert!(parse_llama_stderr_vram_line(
            "load_tensors:    CUDA_Host model buffer size = 18872.81 MiB"
        )
        .is_none());
        assert!(parse_llama_stderr_vram_line(
            "sched_reserve:  CUDA_Host compute buffer size =   448.50 MiB"
        )
        .is_none());
        assert!(parse_llama_stderr_vram_line(
            "llama_context:         CPU compute buffer size =   128.00 MiB"
        )
        .is_none());

        // MoE VRAM キャッシュ（--moe-cache-mib）と Recurrent State（RS buffer size）の抽出
        let moe = parse_llama_stderr_vram_line(
            "0.02.599.009 I common_moe_cache_fit:   --moe-cache-mib        : 2439 (7131 free - 1302 model)",
        )
        .unwrap();
        assert_eq!(moe.0, "MOE_CACHE");
        assert_eq!(moe.1, LlamaVramBufferKind::Model);
        assert_eq!(moe.2, 2439 * 1024 * 1024);

        let rs = parse_llama_stderr_vram_line(
            "0.13.012.183 I llama_memory_recurrent:      CUDA0 RS buffer size =   251.25 MiB",
        )
        .unwrap();
        assert_eq!(rs.0, "CUDA0_RS");
        assert_eq!(rs.1, LlamaVramBufferKind::Kv);
        assert_eq!(rs.2, (251.25 * 1024.0 * 1024.0_f64).round() as u64);

        // Router 複数モデル切替トラッキング
        let mut tracker = LlamaVramTracker::new(None);
        tracker.ingest_line("main: loading model 'K:\\llm-models\\Qwen2.5-coder-7B-Q4_K_M.gguf'");
        // 同一 GPU デバイスでフィッティング試行＋本番ロードが連続しても二重加算されないこと
        tracker.ingest_line("load_tensors:        CUDA0 model buffer size = 3800.00 MiB");
        tracker.ingest_line("load_tensors:        CUDA0 model buffer size = 4000.00 MiB");
        tracker.ingest_line("llama_kv_cache:      CUDA0 KV buffer size = 128.00 MiB");
        tracker.ingest_line("llama_context:       CUDA0 compute buffer size = 180.00 MiB");
        tracker.ingest_line("sched_reserve:       CUDA0 compute buffer size = 200.00 MiB");

        tracker.ingest_line("main: loading model 'K:\\llm-models\\Ornith-9B-Q4_K_M.gguf'");
        // マルチ GPU（CUDA0 + CUDA1）は別デバイスキーとして合算されること
        tracker.ingest_line("load_tensors:        CUDA0 model buffer size = 2000.00 MiB");
        tracker.ingest_line("load_tensors:        CUDA1 model buffer size = 500.00 MiB");
        tracker.ingest_line("llama_kv_cache:      CUDA0 KV buffer size = 64.00 MiB");

        let qwen = tracker.lookup("Qwen2.5-coder-7B-Q4_K_M").unwrap();
        assert_eq!(qwen.model_buffer_bytes, 4000 * 1024 * 1024);
        assert_eq!(qwen.kv_buffer_bytes, 128 * 1024 * 1024);
        assert_eq!(qwen.compute_buffer_bytes, 200 * 1024 * 1024);

        let ornith = tracker.lookup("Ornith-9B-Q4_K_M").unwrap();
        assert_eq!(ornith.model_buffer_bytes, 2500 * 1024 * 1024);
        assert_eq!(ornith.kv_buffer_bytes, 64 * 1024 * 1024);

        tracker.remove_model("Ornith-9B-Q4_K_M");
        // 残り 1 モデルのみの状態でも元モデルが正しく引けること
        assert_eq!(
            tracker
                .lookup("Qwen2.5-coder-7B-Q4_K_M")
                .unwrap()
                .kv_buffer_bytes,
            128 * 1024 * 1024
        );

        // Router 子ワーカー stdout のエラー詳細行判定
        assert!(is_stdout_error_line(
            "[52200] 0.01.200.000 E llama_model_load: error loading model: key qwen35.rope.dimension_sections has wrong array length; expected 4, got 3"
        ));
        assert!(is_stdout_error_line("CUDA error: out of memory"));
        assert!(!is_stdout_error_line(
            "[52200] 0.00.096.554 I srv    load_model: loading model 'K:\\llm-models\\Qwen.gguf'"
        ));
    }

    #[cfg(windows)]
    #[test]
    fn job_objectガードのdropで子プロセスが自動終了すること() {
        let mut child = std::process::Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("ダミー子プロセス起動に失敗");
        let pid = child.id();
        let guard = ProcessJobGuard::attach_pid(pid).expect("Job Object 紐づけに失敗");
        assert!(child.try_wait().unwrap().is_none());

        drop(guard);
        let mut exited = false;
        for _ in 0..40 {
            if child.try_wait().unwrap().is_some() {
                exited = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if !exited {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert!(exited, "Job Object Drop 後に子プロセスが自動終了しませんでした");
    }
}
