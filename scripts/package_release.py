#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
Tsukigasa LLM Supervisor リリース配布パッケージ組み立てスクリプト（Windows x64 向け）。

処理フロー:
1. scripts/generate_third_party_notices.py によるライセンス監査＆THIRD_PARTY_NOTICES.txt 最新化
2. cargo build --release --offline による本体 exe + ネイティブトレイ exe の最適化ビルド
3. scripts/build_vsix.py による .vsix 拡張機能パッケージ生成
4. dist/tsukigasa-llm-supervisor-v<version>-win-x64.zip 生成
5. Inno Setup (ISCC.exe) が利用可能な場合は dist/TsukigasaLlmSupervisor-Setup-<version>.exe も自動生成
6. dist/SHA256SUMS.txt の生成
"""

from __future__ import annotations

import hashlib
import shutil
import subprocess
import sys
import tomllib
import zipfile
from pathlib import Path

ROOT_DIR = Path(__file__).resolve().parent.parent
DIST_DIR = ROOT_DIR / "dist"


def run_step(cmd: list[str], label: str) -> None:
    print(f"[STEP] {label}: {' '.join(cmd)}")
    res = subprocess.run(cmd, cwd=str(ROOT_DIR))
    if res.returncode != 0:
        raise RuntimeError(f"{label} が失敗しました (exit={res.returncode})")


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def find_iscc() -> str | None:
    found = shutil.which("ISCC") or shutil.which("iscc")
    if found:
        return found
    for cand in (
        Path(r"C:\Program Files (x86)\Inno Setup 6\ISCC.exe"),
        Path(r"C:\Program Files\Inno Setup 6\ISCC.exe"),
    ):
        if cand.is_file():
            return str(cand)
    return None


def main() -> int:
    cargo_toml = tomllib.loads((ROOT_DIR / "Cargo.toml").read_text(encoding="utf-8"))
    version = cargo_toml["package"]["version"]

    # 1. ライセンス監査 & THIRD_PARTY_NOTICES.txt 更新
    run_step(
        [sys.executable, "scripts/generate_third_party_notices.py"],
        "ライセンス監査・帰属表示生成",
    )

    # 2. リリースバイナリビルド（本体 exe + ネイティブトレイ exe）
    run_step(["cargo", "build", "--release", "--offline"], "リリースバイナリビルド")

    # 3. .vsix 生成（公開版で拡張機能ソースが含まれている場合のみ実行）
    vsix_script = ROOT_DIR / "scripts" / "build_vsix.py"
    vsix_path = DIST_DIR / f"tsukigasa-llm-supervisor-{version}.vsix"
    include_vsix = False
    if vsix_script.is_file():
        run_step([sys.executable, "scripts/build_vsix.py"], "VSIX 拡張機能生成")
        include_vsix = vsix_path.is_file()
    else:
        print("[INFO] build_vsix.py 未同梱のため .vsix 拡張機能生成をスキップしました")

    core_exe = ROOT_DIR / "target" / "release" / "tsukigasa-llm-supervisor.exe"
    tray_exe = ROOT_DIR / "target" / "release" / "tsukigasa-llm-supervisor-tray.exe"
    lic_path = ROOT_DIR / "LICENSE"
    notices_path = ROOT_DIR / "THIRD_PARTY_NOTICES.txt"
    readme_path = ROOT_DIR / "README.md"

    for p in (core_exe, tray_exe, lic_path, notices_path):
        if not p.is_file():
            print(f"[ERROR] 配布必須ファイルが見つかりません: {p}", file=sys.stderr)
            return 1

    DIST_DIR.mkdir(parents=True, exist_ok=True)
    zip_name = f"tsukigasa-llm-supervisor-v{version}-win-x64.zip"
    zip_path = DIST_DIR / zip_name
    prefix = f"tsukigasa-llm-supervisor-v{version}-win-x64"

    with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.write(core_exe, f"{prefix}/tsukigasa-llm-supervisor.exe")
        zf.write(tray_exe, f"{prefix}/tsukigasa-llm-supervisor-tray.exe")
        zf.write(lic_path, f"{prefix}/LICENSE")
        zf.write(notices_path, f"{prefix}/THIRD_PARTY_NOTICES.txt")
        if include_vsix:
            zf.write(vsix_path, f"{prefix}/{vsix_path.name}")
        if readme_path.is_file():
            zf.write(readme_path, f"{prefix}/README.md")

    artifacts: list[Path] = [zip_path]
    if include_vsix:
        artifacts.append(vsix_path)

    # 5. Inno Setup インストーラー生成（ISCC.exe 検出時）
    iss_path = ROOT_DIR / "installer" / "setup.iss"
    iscc = find_iscc()
    if iscc and iss_path.is_file():
        run_step([iscc, str(iss_path)], "Inno Setup インストーラー生成")
        setup_exe = DIST_DIR / f"TsukigasaLlmSupervisor-Setup-{version}.exe"
        if setup_exe.is_file():
            artifacts.append(setup_exe)
            print(
                f"[OK] インストーラーを生成しました: {setup_exe} "
                f"({setup_exe.stat().st_size / (1024*1024):.2f} MiB)"
            )
    else:
        print(
            "[INFO] Inno Setup (ISCC.exe) 未検出のためインストーラー .exe 生成をスキップしました"
            "（installer/setup.iss を Inno Setup 6 でコンパイルすると生成できます）"
        )

    # 6. SHA256SUMS.txt 生成
    sums = [f"{sha256_file(p)}  {p.name}" for p in artifacts]
    sums_path = DIST_DIR / "SHA256SUMS.txt"
    sums_path.write_text("\n".join(sums) + "\n", encoding="utf-8")

    print(
        f"[OK] リリース ZIP を生成しました: {zip_path} "
        f"({zip_path.stat().st_size / (1024*1024):.2f} MiB)"
    )
    print(f"[OK] SHA-256 チェックサムを出力しました: {sums_path}")
    for line in sums:
        print(f"     {line}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except RuntimeError as exc:
        print(f"[ERROR] {exc}", file=sys.stderr)
        raise SystemExit(1)
