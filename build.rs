//! ビルドスクリプト: `web/src/` 配下の分割ソース（HTML / CSS / JS）を
//! ビルド時に単一 HTML へ結合し、`OUT_DIR/index.html` へ出力する（外部依存ゼロ維持）。

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;

fn fail(msg: &str) -> ! {
    eprintln!("build.rs error: {msg}");
    process::exit(1);
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn read_utf8(path: &Path) -> String {
    match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => fail(&format!("ファイル読込失敗 ({}): {e}", path.display())),
    }
}

fn main() {
    let manifest_dir = match env::var("CARGO_MANIFEST_DIR") {
        Ok(v) => PathBuf::from(v),
        Err(e) => fail(&format!("CARGO_MANIFEST_DIR 取得失敗: {e}")),
    };
    let out_dir = match env::var("OUT_DIR") {
        Ok(v) => PathBuf::from(v),
        Err(e) => fail(&format!("OUT_DIR 取得失敗: {e}")),
    };

    let web_src = manifest_dir.join("web").join("src");
    let template_path = web_src.join("index.template.html");
    let css_path = web_src.join("styles.css");
    let js_dir = web_src.join("js");

    println!("cargo:rerun-if-changed={}", template_path.display());
    println!("cargo:rerun-if-changed={}", css_path.display());
    println!("cargo:rerun-if-changed={}", js_dir.display());

    let template = read_utf8(&template_path);
    let css = read_utf8(&css_path);

    let mut js_files: Vec<PathBuf> = Vec::new();
    let entries = match fs::read_dir(&js_dir) {
        Ok(rd) => rd,
        Err(e) => fail(&format!("web/src/js 読込失敗: {e}")),
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("js") {
            println!("cargo:rerun-if-changed={}", p.display());
            js_files.push(p);
        }
    }
    js_files.sort();

    let mut js_combined = String::new();
    for p in &js_files {
        js_combined.push_str(&read_utf8(p));
    }

    let with_css = if template.contains("/* __INLINE_CSS__ */\r\n") {
        template.replacen("/* __INLINE_CSS__ */\r\n", &css, 1)
    } else if template.contains("/* __INLINE_CSS__ */\n") {
        template.replacen("/* __INLINE_CSS__ */\n", &css, 1)
    } else {
        fail("index.template.html に /* __INLINE_CSS__ */ プレースホルダがありません");
    };

    let bundled = if with_css.contains("/* __INLINE_JS__ */\r\n") {
        with_css.replacen("/* __INLINE_JS__ */\r\n", &js_combined, 1)
    } else if with_css.contains("/* __INLINE_JS__ */\n") {
        with_css.replacen("/* __INLINE_JS__ */\n", &js_combined, 1)
    } else {
        fail("index.template.html に /* __INLINE_JS__ */ プレースホルダがありません");
    };

    // アイコン PNG を data URI として HTML へ直接埋め込む（外部依存ゼロ維持）
    let icon_path = manifest_dir.join("assets").join("tsukigasa.png");
    println!("cargo:rerun-if-changed={}", icon_path.display());
    let bundled = if icon_path.is_file() {
        let icon_bytes = match fs::read(&icon_path) {
            Ok(b) => b,
            Err(e) => fail(&format!("アイコン読込失敗 ({}): {e}", icon_path.display())),
        };
        let icon_data_uri = format!("data:image/png;base64,{}", base64_encode(&icon_bytes));
        bundled.replace("__INLINE_ICON_DATA_URI__", &icon_data_uri)
    } else {
        bundled.replace("__INLINE_ICON_DATA_URI__", "")
    };

    let out_html = out_dir.join("index.html");
    if let Err(e) = fs::write(&out_html, bundled.as_bytes()) {
        fail(&format!("OUT_DIR/index.html 書込失敗: {e}"));
    }

    // バージョン・ビルド情報をコンパイル時環境変数へ埋め込む（外部依存ゼロ）
    let profile = env::var("PROFILE").unwrap_or_else(|_| "unknown".to_string());
    println!("cargo:rustc-env=SUPERVISOR_BUILD_PROFILE={profile}");

    let git_head = process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    let git_commit = match git_head {
        Some(hash) => {
            let is_dirty = process::Command::new("git")
                .args(["status", "--porcelain"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| !String::from_utf8_lossy(&o.stdout).trim().is_empty())
                .unwrap_or(false);
            if is_dirty {
                format!("{hash}-dirty")
            } else {
                hash
            }
        }
        None => "unknown".to_string(),
    };
    println!("cargo:rustc-env=SUPERVISOR_GIT_COMMIT={git_commit}");
    println!("cargo:rerun-if-changed=.git/HEAD");
}
