//! Ollama → 共有フォルダ ハードリンクモデル同期サービス
//!
//! Ollama の `manifests/` 配下から GGUF モデル実体（`blobs/sha256-...`）を特定し、
//! LM Studio および `llama.cpp` がそのまま認識できる階層へ **ハードリンク**（追加容量 0 バイト・
//! 同一ドライブ限定・Windows 管理者権限不要）を作成する。
//!
//! - Ollama の存在チェックは毎回動的に行い、途中インストール／アンインストールに再起動不要で追従する。
//! - 既存ファイルは上書きしない（非破壊）。
//! - Ollama 側からモデルが削除されても共有フォルダ側の `.gguf` は自動削除せず、孤立ファイルとして報告する。

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::error::{SupervisorError, SupervisorResult};

/// 同期対象として解決された Ollama モデル情報
#[derive(Debug, Clone, Serialize)]
pub struct SyncActionItem {
    /// Ollama モデル名（例: `qwen3.5:4b`）
    pub model: String,
    /// `sha256:...` ダイジェスト
    pub digest: String,
    /// リンク元 blob パス
    pub source_blob: String,
    /// 共有フォルダ内の出力先 `.gguf` パス
    pub target_path: String,
    /// 状態（`"created"` / `"would_create"` / `"skipped_existing"` / `"error"`）
    pub status: String,
    /// 補足・エラー理由（任意）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// ハードリンク同期の実行レポート
#[derive(Debug, Clone, Serialize)]
pub struct ModelSyncReport {
    /// ドライラン（プレビュー）実行かどうか
    pub dry_run: bool,
    /// Ollama モデルディレクトリが検出されたか
    pub ollama_detected: bool,
    /// 検出された Ollama モデルルートパス
    pub ollama_models_dir: Option<String>,
    /// 共有フォルダパス
    pub shared_models_dir: String,
    /// 同期作成（または作成予定）件数
    pub created_count: usize,
    /// 既存ファイルのためスキップした件数
    pub skipped_count: usize,
    /// 同一 sha256 の別タグとして重複抑止した件数
    pub deduplicated_tags_count: usize,
    /// エラー件数（クロスドライブ等）
    pub error_count: usize,
    /// 各モデルごとの処理結果一覧
    pub items: Vec<SyncActionItem>,
    /// Ollama 側には存在しない共有フォルダ内の既存 `.gguf` 一覧（非破壊のため自動削除しない）
    pub orphaned_files: Vec<String>,
}

/// 内部用：マニフェストから抽出した Ollama モデル実体候補
#[derive(Debug, Clone)]
struct DiscoveredBlob {
    model_name: String,
    tag: String,
    digest: String,
    blob_path: PathBuf,
}

/// Ollama の `server.log` 1 行から `OLLAMA_MODELS:<path>` を抽出する
fn parse_ollama_models_from_log_line(line: &str) -> Option<String> {
    let idx = line.find("OLLAMA_MODELS:")?;
    let rest = &line[idx + "OLLAMA_MODELS:".len()..];
    let end = rest
        .find(|c: char| c.is_whitespace() || c == ']' || c == '"')
        .unwrap_or(rest.len());
    let raw = rest[..end].trim();
    if raw.is_empty() {
        return None;
    }
    Some(raw.replace("\\\\", "\\"))
}

/// `%LOCALAPPDATA%\Ollama\server.log` から最新の `OLLAMA_MODELS` パスを軽量走査で取得する
fn detect_ollama_dir_from_server_log() -> Option<PathBuf> {
    let local_app_data = std::env::var("LOCALAPPDATA").ok()?;
    let trimmed = local_app_data.trim();
    if trimmed.is_empty() {
        return None;
    }
    let log_path = PathBuf::from(trimmed).join("Ollama").join("server.log");
    let file = File::open(&log_path).ok()?;
    let reader = BufReader::new(file);
    let mut latest: Option<String> = None;
    for line in reader.lines().map_while(Result::ok) {
        if line.contains("OLLAMA_MODELS:") {
            if let Some(found) = parse_ollama_models_from_log_line(&line) {
                latest = Some(found);
            }
        }
    }
    latest.map(PathBuf::from)
}

/// 指定ディレクトリ配下の `manifests/` または `manifests-v2/` に 1 件でもマニフェストファイルが存在するか確認する
fn has_any_manifest_file(dir: &Path) -> bool {
    fn walk(d: &Path) -> bool {
        let Ok(entries) = fs::read_dir(d) else {
            return false;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                return true;
            }
            if p.is_dir() && walk(&p) {
                return true;
            }
        }
        false
    }
    ["manifests", "manifests-v2"]
        .iter()
        .map(|sub| dir.join(sub))
        .any(|p| p.is_dir() && walk(&p))
}

/// 候補ディレクトリ群から「マニフェスト実在フォルダ」を優先して最適な 1 件を選ぶ
fn select_best_ollama_dir(candidates: &[PathBuf]) -> Option<PathBuf> {
    let mut fallback: Option<PathBuf> = None;
    for dir in candidates {
        if !dir.is_dir() {
            continue;
        }
        if has_any_manifest_file(dir) {
            return Some(dir.clone());
        }
        if fallback.is_none()
            && (dir.join("manifests").is_dir()
                || dir.join("manifests-v2").is_dir()
                || dir.join("blobs").is_dir())
        {
            fallback = Some(dir.clone());
        }
    }
    fallback
}

/// Ollama モデルディレクトリを毎回動的に探索・解決する
///
/// 優先順:
/// 1. 明示指定（UI 設定 / CLI `--ollama-dir`）※実在する場合はそのまま最優先
/// 2. 環境変数 `OLLAMA_MODELS`
/// 3. `%LOCALAPPDATA%\Ollama\server.log` の最新 `OLLAMA_MODELS:`
/// 4. `%USERPROFILE%\.ollama\models`（Unix は `$HOME/.ollama/models`）
///
/// 自動探索候補（2〜4）が複数存在する場合は、実際にマニフェストファイルが存在するフォルダを優先する。
pub fn resolve_ollama_models_dir(override_dir: Option<&str>) -> Option<PathBuf> {
    if let Some(ov) = override_dir.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(ov);
        if p.is_dir()
            && (p.join("manifests").is_dir()
                || p.join("manifests-v2").is_dir()
                || p.join("blobs").is_dir())
        {
            return Some(p);
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(env_dir) = std::env::var("OLLAMA_MODELS") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }
    if let Some(log_dir) = detect_ollama_dir_from_server_log() {
        candidates.push(log_dir);
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed).join(".ollama").join("models"));
        }
    }

    select_best_ollama_dir(&candidates)
}

/// パストラバーサル（`..`）を含まない安全な共有ディレクトリ指定か検証する
fn validate_shared_dir(shared_dir: &Path) -> SupervisorResult<()> {
    if shared_dir.as_os_str().is_empty() {
        return Err(SupervisorError::Validation(
            "共有モデルディレクトリ（shared_models_dir）を指定してください".to_string(),
        ));
    }
    for comp in shared_dir.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(SupervisorError::Validation(
                "共有モデルディレクトリに '..' は指定できません".to_string(),
            ));
        }
    }
    Ok(())
}

/// ファイル名・フォルダ名として安全な ASCII/Unicode 文字列へサニタイズする
fn sanitize_path_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || ch.is_control() {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim_matches(['.', ' ']).to_string();
    if trimmed.is_empty() {
        "model".to_string()
    } else {
        trimmed
    }
}

/// マニフェスト JSON から `application/vnd.ollama.image.model` のダイジェスト一覧を抽出する
///
/// 通常の単一マニフェスト（`layers[]`）だけでなく、Ollama 新形式の
/// `application/vnd.ollama.manifest.list.v2+json`（`manifests[]` の `format == "gguf"` が
/// `blobs/sha256-...` 内のサブマニフェストを指す形式）にも対応する。
fn extract_model_digests_from_manifest(val: &Value, blobs_root: &Path) -> Vec<String> {
    let mut digests = Vec::new();
    if let Some(layers) = val.get("layers").and_then(Value::as_array) {
        for layer in layers {
            let media = layer.get("mediaType").and_then(Value::as_str).unwrap_or("");
            if media != "application/vnd.ollama.image.model" {
                continue;
            }
            if let Some(digest) = layer.get("digest").and_then(Value::as_str) {
                digests.push(digest.to_string());
            }
        }
        return digests;
    }

    if let Some(manifests) = val.get("manifests").and_then(Value::as_array) {
        for entry in manifests {
            let format = entry.get("format").and_then(Value::as_str).unwrap_or("");
            let runner = entry.get("runner").and_then(Value::as_str).unwrap_or("");
            if !format.eq_ignore_ascii_case("gguf") && !runner.eq_ignore_ascii_case("llamacpp") {
                continue;
            }
            let Some(sub_digest) = entry.get("digest").and_then(Value::as_str) else {
                continue;
            };
            let sub_path = blobs_root.join(sub_digest.replace(':', "-"));
            let Ok(sub_text) = fs::read_to_string(&sub_path) else {
                continue;
            };
            let Ok(sub_val) = serde_json::from_str::<Value>(&sub_text) else {
                continue;
            };
            if let Some(layers) = sub_val.get("layers").and_then(Value::as_array) {
                for layer in layers {
                    let media = layer.get("mediaType").and_then(Value::as_str).unwrap_or("");
                    if media != "application/vnd.ollama.image.model" {
                        continue;
                    }
                    if let Some(digest) = layer.get("digest").and_then(Value::as_str) {
                        digests.push(digest.to_string());
                    }
                }
            }
        }
    }
    digests
}

/// `manifests/` および `manifests-v2/` 配下を再帰走査して Ollama の GGUF モデル実体を収集する
fn discover_ollama_blobs(ollama_root: &Path) -> Vec<DiscoveredBlob> {
    let blobs_root = ollama_root.join("blobs");
    if !blobs_root.is_dir() {
        return Vec::new();
    }

    let mut discovered = Vec::new();
    // `manifests/` と `manifests-v2/` の両方に同一モデル定義がある場合の重複を除去する
    let mut seen_entries: BTreeSet<(String, String, String)> = BTreeSet::new();

    for sub_dir in ["manifests", "manifests-v2"] {
        let manifests_root = ollama_root.join(sub_dir);
        if !manifests_root.is_dir() {
            continue;
        }

        let mut files = Vec::new();
        collect_files_recursive(&manifests_root, &mut files);
        files.sort();

        for file_path in files {
            let Ok(rel) = file_path.strip_prefix(&manifests_root) else {
                continue;
            };
            let parts: Vec<String> = rel
                .components()
                .filter_map(|c| match c {
                    Component::Normal(os) => os.to_str().map(ToString::to_string),
                    _ => None,
                })
                .collect();
            if parts.len() < 2 {
                continue;
            }
            let tag = parts[parts.len() - 1].clone();
            let model_name = parts[parts.len() - 2].clone();

            let Ok(text) = fs::read_to_string(&file_path) else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let digests = extract_model_digests_from_manifest(&val, &blobs_root);
            for digest in digests {
                let blob_filename = digest.replace(':', "-");
                let blob_path = blobs_root.join(&blob_filename);
                if blob_path.is_file()
                    && seen_entries.insert((model_name.clone(), tag.clone(), digest.clone()))
                {
                    discovered.push(DiscoveredBlob {
                        model_name: model_name.clone(),
                        tag: tag.clone(),
                        digest,
                        blob_path,
                    });
                }
            }
        }
    }
    discovered
}

fn collect_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files_recursive(&path, out);
        } else if path.is_file() {
            out.push(path);
        }
    }
}

/// Ollama の GGUF blob を共有フォルダへハードリンク同期する（非破壊・同一 sha256 重複抑止）
///
/// `dry_run == true` の場合は `shared_dir == None` でもプレビュー可能（仮想出力先パスで一覧表示）。
/// `dry_run == false`（実同期）の場合は `shared_dir` の指定が必須。
#[cfg(test)]
pub fn sync_ollama_to_shared(
    ollama_dir_override: Option<&str>,
    shared_dir: Option<&Path>,
    dry_run: bool,
) -> SupervisorResult<ModelSyncReport> {
    sync_ollama_to_shared_with_names(ollama_dir_override, shared_dir, dry_run, None)
}

/// 表示名リゾルバ付きで Ollama の GGUF blob を共有フォルダへハードリンク同期する
///
/// `display_name_resolver` が与えられた場合、解決された表示名（例: `Qwen3.5:35B:A3B:Q4_K_M`）の
/// `:` を `-` に変換した安全なファイル名（例: `Qwen3.5-35B-A3B-Q4_K_M.gguf`）を出力名として使用する。
pub fn sync_ollama_to_shared_with_names(
    ollama_dir_override: Option<&str>,
    shared_dir: Option<&Path>,
    dry_run: bool,
    display_name_resolver: Option<&dyn Fn(&str) -> String>,
) -> SupervisorResult<ModelSyncReport> {
    if let Some(sd) = shared_dir {
        validate_shared_dir(sd)?;
    } else if !dry_run {
        return Err(SupervisorError::Validation(
            "共有モデルディレクトリ（shared_models_dir）を指定してください".to_string(),
        ));
    }

    let shared_display = shared_dir
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<共有フォルダ未指定>".to_string());
    let shared_root = shared_dir.map(|p| p.join("ollama-shared"));

    let Some(ollama_root) = resolve_ollama_models_dir(ollama_dir_override) else {
        let orphaned_files = shared_root
            .as_deref()
            .map(|r| collect_existing_ggufs(r, &BTreeSet::new()))
            .unwrap_or_default();
        return Ok(ModelSyncReport {
            dry_run,
            ollama_detected: false,
            ollama_models_dir: None,
            shared_models_dir: shared_display,
            created_count: 0,
            skipped_count: 0,
            deduplicated_tags_count: 0,
            error_count: 0,
            items: Vec::new(),
            orphaned_files,
        });
    };

    let raw_blobs = discover_ollama_blobs(&ollama_root);

    // 同一 sha256 ダイジェストを指す複数タグは代表 1 件に集約（非 latest を優先）
    let mut by_digest: BTreeMap<String, DiscoveredBlob> = BTreeMap::new();
    let mut deduplicated_tags_count = 0usize;
    for b in raw_blobs {
        match by_digest.get(&b.digest) {
            None => {
                by_digest.insert(b.digest.clone(), b);
            }
            Some(existing) => {
                deduplicated_tags_count += 1;
                if existing.tag == "latest" && b.tag != "latest" {
                    by_digest.insert(b.digest.clone(), b);
                }
            }
        }
    }

    let mut items = Vec::new();
    let mut expected_targets: BTreeSet<PathBuf> = BTreeSet::new();
    let mut created_count = 0usize;
    let mut skipped_count = 0usize;
    let mut error_count = 0usize;

    for blob in by_digest.into_values() {
        let full_model = format!("{}:{}", blob.model_name, blob.tag);
        let (model_dir_seg, file_name) = if let Some(resolver) = display_name_resolver {
            let resolved = resolver(&full_model);
            let stem = sanitize_path_segment(&resolved.replace(':', "-"));
            let folder_base = resolved.split(':').next().unwrap_or(&blob.model_name);
            let dir_seg = sanitize_path_segment(folder_base);
            (dir_seg, format!("{stem}.gguf"))
        } else {
            let dir_seg = sanitize_path_segment(&blob.model_name);
            let tag_seg = sanitize_path_segment(&blob.tag);
            (dir_seg.clone(), format!("{dir_seg}-{tag_seg}.gguf"))
        };

        let Some(ref root) = shared_root else {
            // 共有フォルダ未指定の Dry-run プレビュー
            created_count += 1;
            items.push(SyncActionItem {
                model: full_model,
                digest: blob.digest,
                source_blob: blob.blob_path.display().to_string(),
                target_path: format!("<共有フォルダ>/ollama-shared/{model_dir_seg}/{file_name}"),
                status: "would_create".to_string(),
                message: None,
            });
            continue;
        };

        let dest_dir = root.join(&model_dir_seg);
        let dest_path = dest_dir.join(&file_name);
        expected_targets.insert(dest_path.clone());

        if dest_path.exists() {
            skipped_count += 1;
            items.push(SyncActionItem {
                model: full_model,
                digest: blob.digest,
                source_blob: blob.blob_path.display().to_string(),
                target_path: dest_path.display().to_string(),
                status: "skipped_existing".to_string(),
                message: Some("既存ファイルのため上書きせずスキップしました".to_string()),
            });
            continue;
        }

        if dry_run {
            created_count += 1;
            items.push(SyncActionItem {
                model: full_model,
                digest: blob.digest,
                source_blob: blob.blob_path.display().to_string(),
                target_path: dest_path.display().to_string(),
                status: "would_create".to_string(),
                message: None,
            });
            continue;
        }

        if let Err(e) = fs::create_dir_all(&dest_dir) {
            error_count += 1;
            items.push(SyncActionItem {
                model: full_model,
                digest: blob.digest,
                source_blob: blob.blob_path.display().to_string(),
                target_path: dest_path.display().to_string(),
                status: "error".to_string(),
                message: Some(format!("出力先フォルダの作成に失敗: {e}")),
            });
            continue;
        }

        match fs::hard_link(&blob.blob_path, &dest_path) {
            Ok(()) => {
                created_count += 1;
                items.push(SyncActionItem {
                    model: full_model,
                    digest: blob.digest,
                    source_blob: blob.blob_path.display().to_string(),
                    target_path: dest_path.display().to_string(),
                    status: "created".to_string(),
                    message: None,
                });
            }
            Err(e) => {
                error_count += 1;
                items.push(SyncActionItem {
                    model: full_model,
                    digest: blob.digest,
                    source_blob: blob.blob_path.display().to_string(),
                    target_path: dest_path.display().to_string(),
                    status: "error".to_string(),
                    message: Some(format!(
                        "ハードリンク作成に失敗しました（別ドライブの場合は同一ドライブを指定してください）: {e}"
                    )),
                });
            }
        }
    }

    let orphaned_files = shared_root
        .as_deref()
        .map(|r| collect_existing_ggufs(r, &expected_targets))
        .unwrap_or_default();

    Ok(ModelSyncReport {
        dry_run,
        ollama_detected: true,
        ollama_models_dir: Some(ollama_root.display().to_string()),
        shared_models_dir: shared_display,
        created_count,
        skipped_count,
        deduplicated_tags_count,
        error_count,
        items,
        orphaned_files,
    })
}

/// 共有フォルダ内の `ollama-shared/` にある `.gguf` のうち、現行マニフェストに無い孤立ファイルを列挙する
fn collect_existing_ggufs(shared_root: &Path, expected: &BTreeSet<PathBuf>) -> Vec<String> {
    if !shared_root.is_dir() {
        return Vec::new();
    }
    let mut existing = Vec::new();
    collect_files_recursive(shared_root, &mut existing);
    existing.sort();
    existing
        .into_iter()
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("gguf"))
                .unwrap_or(false)
                && !expected.contains(p)
        })
        .map(|p| p.display().to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ollamaマニフェストからハードリンク同期でき元blob削除後もggufが残ること() {
        let base = PathBuf::from("target").join(format!(
            "supervisor_model_sync_test_{}",
            uuid::Uuid::new_v4()
        ));
        let ollama_root = base.join("ollama_models");
        let shared_root = base.join("shared_models");

        let blobs_dir = ollama_root.join("blobs");
        let manifest_dir = ollama_root
            .join("manifests")
            .join("registry.ollama.ai")
            .join("library")
            .join("qwen3.5");
        fs::create_dir_all(&blobs_dir).unwrap();
        fs::create_dir_all(&manifest_dir).unwrap();

        let digest = "sha256:1111222233334444";
        let blob_path = blobs_dir.join("sha256-1111222233334444");
        fs::write(&blob_path, b"GGUF_FAKE_BINARY_CONTENT").unwrap();

        let manifest_json = format!(
            r#"{{"layers":[{{"mediaType":"application/vnd.ollama.image.model","digest":"{digest}"}}]}}"#
        );
        // 同一 sha256 に対する 2 タグ（latest と 4b）を配置 -> 4b が優先され 1 リンクに集約されること
        fs::write(manifest_dir.join("latest"), &manifest_json).unwrap();
        fs::write(manifest_dir.join("4b"), &manifest_json).unwrap();

        // 0. 共有フォルダ未指定でも Dry-run プレビューができること
        let dry_no_dir = sync_ollama_to_shared(
            Some(ollama_root.to_str().unwrap()),
            None,
            true,
        )
        .unwrap();
        assert!(dry_no_dir.ollama_detected);
        assert_eq!(dry_no_dir.created_count, 1);
        assert!(dry_no_dir.items[0].target_path.contains("qwen3.5-4b.gguf"));
        // 共有フォルダ未指定の実同期はエラーになること
        assert!(sync_ollama_to_shared(Some(ollama_root.to_str().unwrap()), None, false).is_err());

        // 1. Dry-run
        let dry = sync_ollama_to_shared(
            Some(ollama_root.to_str().unwrap()),
            Some(shared_root.as_path()),
            true,
        )
        .unwrap();
        assert!(dry.ollama_detected);
        assert_eq!(dry.created_count, 1);
        assert_eq!(dry.deduplicated_tags_count, 1);
        assert_eq!(dry.items[0].model, "qwen3.5:4b");
        assert_eq!(dry.items[0].status, "would_create");
        assert!(!Path::new(&dry.items[0].target_path).exists());

        // 2. 実同期（ハードリンク作成）
        let real = sync_ollama_to_shared(
            Some(ollama_root.to_str().unwrap()),
            Some(shared_root.as_path()),
            false,
        )
        .unwrap();
        assert_eq!(real.created_count, 1, "sync items={:?}", real.items);
        assert_eq!(real.error_count, 0);
        let linked_path = PathBuf::from(&real.items[0].target_path);
        assert!(linked_path.is_file());

        // 3. 再実行時は既存ファイルが上書きされずスキップされること
        let again = sync_ollama_to_shared(
            Some(ollama_root.to_str().unwrap()),
            Some(shared_root.as_path()),
            false,
        )
        .unwrap();
        assert_eq!(again.created_count, 0);
        assert_eq!(again.skipped_count, 1);

        // 4. Ollama 側の元 blob とマニフェストを削除しても共有側 .gguf は実体ごと残り、孤立ファイルとして報告されること
        fs::remove_file(&blob_path).unwrap();
        fs::remove_file(manifest_dir.join("4b")).unwrap();
        fs::remove_file(manifest_dir.join("latest")).unwrap();
        assert_eq!(
            fs::read(&linked_path).unwrap(),
            b"GGUF_FAKE_BINARY_CONTENT"
        );

        let after_rm = sync_ollama_to_shared(
            Some(ollama_root.to_str().unwrap()),
            Some(shared_root.as_path()),
            true,
        )
        .unwrap();
        assert_eq!(after_rm.orphaned_files.len(), 1);
        assert!(linked_path.is_file());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn ollama未検出時は安全に空レポートを返しパストラバーサルを拒否すること() {
        let base = std::env::temp_dir().join(format!(
            "supervisor_model_sync_none_{}",
            uuid::Uuid::new_v4()
        ));
        let non_exist = base.join("no_ollama_here");
        let shared = base.join("shared");

        let rep = sync_ollama_to_shared(
            Some(non_exist.to_str().unwrap()),
            Some(shared.as_path()),
            true,
        )
        .unwrap();
        // 注意: 環境に実機 Ollama が存在する場合はフォールバック検出され得るため、
        // ここではクラッシュせず正常返却されることとパストラバーサル拒否を検証する
        assert_eq!(rep.error_count, 0);

        let err = sync_ollama_to_shared(None, Some(Path::new("../evil")), true);
        assert!(err.is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn server_logからollama_modelsパスを抽出し空フォルダより実在フォルダを優先すること() {
        let sample = r#"time=2026-12-16T09:08:59.661+09:00 level=INFO msg="server config" env="map[CUDA_VISIBLE_DEVICES: OLLAMA_MODELS:J:\\Ollama OLLAMA_ORIGINS:[]]""#;
        assert_eq!(
            parse_ollama_models_from_log_line(sample).as_deref(),
            Some(r"J:\Ollama")
        );
        assert_eq!(
            parse_ollama_models_from_log_line("env=\"map[OLLAMA_MODELS: OLLAMA_ORIGINS:[]]\""),
            None
        );

        let base = PathBuf::from("target").join(format!(
            "supervisor_ollama_select_test_{}",
            uuid::Uuid::new_v4()
        ));
        let empty_dir = base.join("empty_ollama");
        let populated_dir = base.join("real_ollama");
        fs::create_dir_all(empty_dir.join("manifests")).unwrap();
        fs::create_dir_all(empty_dir.join("blobs")).unwrap();
        let man_dir = populated_dir.join("manifests").join("library").join("m1");
        fs::create_dir_all(&man_dir).unwrap();
        fs::write(man_dir.join("latest"), "{}").unwrap();

        // 先頭が空フォルダでもマニフェスト実在フォルダが優先されること
        let selected = select_best_ollama_dir(&[empty_dir.clone(), populated_dir.clone()]);
        assert_eq!(selected, Some(populated_dir));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn manifests_v2の直接形式とmanifest_list形式からggufモデルを漏れなく検出し重複排除すること() {
        let base = PathBuf::from("target").join(format!(
            "supervisor_manifests_v2_test_{}",
            uuid::Uuid::new_v4()
        ));
        let ollama_root = base.join("ollama");
        let blobs_dir = ollama_root.join("blobs");
        let v1_dir = ollama_root
            .join("manifests")
            .join("registry.ollama.ai")
            .join("library")
            .join("qwen3.5");
        let v2_qwen_dir = ollama_root
            .join("manifests-v2")
            .join("ollama.com")
            .join("library")
            .join("qwen3.5");
        let v2_lfm_dir = ollama_root
            .join("manifests-v2")
            .join("ollama.com")
            .join("library")
            .join("lfm2.5-8b-a1b");
        fs::create_dir_all(&blobs_dir).unwrap();
        fs::create_dir_all(&v1_dir).unwrap();
        fs::create_dir_all(&v2_qwen_dir).unwrap();
        fs::create_dir_all(&v2_lfm_dir).unwrap();

        let digest_qwen = "sha256:aaaa1111";
        let digest_sub_manifest = "sha256:bbbb2222";
        let digest_lfm = "sha256:cccc3333";

        fs::write(blobs_dir.join("sha256-aaaa1111"), b"GGUF_QWEN").unwrap();
        fs::write(blobs_dir.join("sha256-cccc3333"), b"GGUF_LFM").unwrap();
        // v1 と v2(manifest.list.v2+json) の両方に同一モデル qwen3.5:35b を配置
        let qwen_sub_manifest = serde_json::json!({
            "schemaVersion": 2,
            "layers": [
                {
                    "mediaType": "application/vnd.ollama.image.model",
                    "digest": digest_qwen,
                    "size": 9
                }
            ]
        })
        .to_string();
        fs::write(v1_dir.join("35b"), &qwen_sub_manifest).unwrap();
        fs::write(blobs_dir.join("sha256-bbbb2222"), &qwen_sub_manifest).unwrap();
        let manifest_list = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.ollama.manifest.list.v2+json",
            "manifests": [
                {
                    "mediaType": "application/vnd.ollama.manifest.v2+json",
                    "digest": "sha256:ignored_mlx",
                    "format": "mlx"
                },
                {
                    "mediaType": "application/vnd.ollama.manifest.v2+json",
                    "digest": digest_sub_manifest,
                    "format": "gguf",
                    "runner": "llamacpp"
                }
            ]
        })
        .to_string();
        fs::write(v2_qwen_dir.join("35b"), &manifest_list).unwrap();

        // manifests-v2 のみに存在する lfm2.5-8b-a1b:q4_k_m
        let lfm_manifest = serde_json::json!({
            "schemaVersion": 2,
            "layers": [
                {
                    "mediaType": "application/vnd.ollama.image.model",
                    "digest": digest_lfm,
                    "size": 8
                }
            ]
        })
        .to_string();
        fs::write(v2_lfm_dir.join("q4_k_m"), &lfm_manifest).unwrap();

        let dry = sync_ollama_to_shared(Some(ollama_root.to_str().unwrap()), None, true).unwrap();
        assert_eq!(dry.created_count, 2, "items={:?}", dry.items);
        assert_eq!(dry.deduplicated_tags_count, 0);
        let models: Vec<&str> = dry.items.iter().map(|i| i.model.as_str()).collect();
        assert!(models.contains(&"qwen3.5:35b"), "models={:?}", models);
        assert!(models.contains(&"lfm2.5-8b-a1b:q4_k_m"), "models={:?}", models);

        let _ = fs::remove_dir_all(&base);
    }
}
