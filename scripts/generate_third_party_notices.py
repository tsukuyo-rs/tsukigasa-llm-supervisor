#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
Cargo.lock の全依存クレートを監査し、THIRD_PARTY_NOTICES.txt を自動生成するスクリプト。
Python 標準ライブラリのみ使用（外部依存ゼロ）。
"""

from __future__ import annotations

import os
import re
import sys
import tomllib
from pathlib import Path

ROOT_DIR = Path(__file__).resolve().parent.parent
CARGO_LOCK = ROOT_DIR / "Cargo.lock"
OUTPUT_FILE = ROOT_DIR / "THIRD_PARTY_NOTICES.txt"
SELF_CRATE_NAME = "tsukigasa-llm-supervisor"

# 商用安全・パーミッシブな許可ライセンス（SPDX トークン単位で判定）
ALLOWED_SPDX_TOKENS = {
    "MIT",
    "Apache-2.0",
    "Apache-2.0 WITH LLVM-exception",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "ISC",
    "Zlib",
    "Unlicense",
    "CC0-1.0",
    "Unicode-3.0",
    "Unicode-DFS-2016",
    "BSL-1.0",
    "0BSD",
}

# 禁止ライセンスの危険キーワード（OR 条件でパーミッシブが選べない場合に拒否）
FORBIDDEN_KEYWORDS = ("GPL", "AGPL", "LGPL", "MPL", "CC-BY-NC", "SSPL", "BUSL")

LICENSE_FILE_PATTERNS = (
    "LICENSE",
    "LICENSE-MIT",
    "LICENSE-APACHE",
    "LICENSE-BSD",
    "LICENSE-UNLICENSE",
    "LICENSE.md",
    "LICENSE.txt",
    "LICENSE-MIT.txt",
    "LICENSE-APACHE.txt",
    "UNLICENSE",
    "COPYING",
)

NOTICE_FILE_PATTERNS = (
    "NOTICE",
    "NOTICE.txt",
    "NOTICE.md",
)


def find_cargo_registry_roots() -> list[Path]:
    """ローカル Cargo レジストリの src ディレクトリ候補を列挙する。"""
    candidates: list[Path] = []
    cargo_home = os.environ.get("CARGO_HOME")
    if cargo_home:
        candidates.append(Path(cargo_home) / "registry" / "src")
    candidates.append(Path.home() / ".cargo" / "registry" / "src")
    roots: list[Path] = []
    for base in candidates:
        if base.is_dir():
            for child in sorted(base.iterdir()):
                if child.is_dir():
                    roots.append(child)
    return roots


def is_permissive_spdx(expr: str) -> bool:
    """SPDX ライセンス式がパーミッシブな選択可能ライセンスのみで構成されるか判定する。"""
    if not expr or not expr.strip():
        return False
    # `OR` 選択肢のいずれかが 100% パーミッシブ（AND の全要素が許可済み）なら商用安全とみなす
    or_branches = re.split(r"\s+OR\s+|\s*/\s*", expr.strip())
    for branch in or_branches:
        cleaned_branch = branch.strip().strip("()")
        if not cleaned_branch:
            continue
        and_terms = re.split(r"\s+AND\s+", cleaned_branch)
        all_ok = True
        for term in and_terms:
            t = term.strip().strip("()")
            if t not in ALLOWED_SPDX_TOKENS:
                all_ok = False
                break
        if all_ok and and_terms:
            return True
    return False


def locate_crate_dir(roots: list[Path], name: str, version: str) -> Path | None:
    """レジストリ内から `name-version` ディレクトリを探す。"""
    folder = f"{name}-{version}"
    for r in roots:
        p = r / folder
        if p.is_dir():
            return p
    return None


def collect_text_files(crate_dir: Path, patterns: tuple[str, ...]) -> list[tuple[str, str]]:
    """クレート直下からライセンス／NOTICE テキストを収集する。"""
    found: list[tuple[str, str]] = []
    seen_lower: set[str] = set()
    for entry in sorted(crate_dir.iterdir(), key=lambda x: x.name.lower()):
        if not entry.is_file():
            continue
        upper = entry.name.upper()
        matched = any(
            upper == pat.upper()
            or upper.startswith("LICENSE")
            or upper.startswith("UNLICENSE")
            or upper.startswith("COPYING")
            for pat in patterns
            if pat.upper().startswith(("LICENSE", "UNLICENSE", "COPYING"))
        ) if patterns is LICENSE_FILE_PATTERNS else any(
            upper == pat.upper() or upper.startswith("NOTICE") for pat in patterns
        )
        if matched and entry.name.lower() not in seen_lower:
            seen_lower.add(entry.name.lower())
            try:
                text = entry.read_text(encoding="utf-8", errors="replace").strip()
                if text:
                    found.append((entry.name, text))
            except OSError:
                pass
    return found


def main() -> int:
    if not CARGO_LOCK.is_file():
        print(f"[ERROR] Cargo.lock が見つかりません: {CARGO_LOCK}", file=sys.stderr)
        return 1

    lock_data = tomllib.loads(CARGO_LOCK.read_text(encoding="utf-8"))
    packages = lock_data.get("package", [])
    deps = [
        (p["name"], p["version"])
        for p in packages
        if p.get("name") and p.get("name") != SELF_CRATE_NAME
    ]
    deps.sort(key=lambda x: (x[0].lower(), x[1]))

    registry_roots = find_cargo_registry_roots()
    if not registry_roots:
        print("[ERROR] ローカル Cargo レジストリディレクトリが見つかりません", file=sys.stderr)
        return 1

    records: list[dict] = []
    violations: list[str] = []

    for name, version in deps:
        crate_dir = locate_crate_dir(registry_roots, name, version)
        if crate_dir is None:
            violations.append(f"{name} {version}: ローカル Cargo レジストリにソースが見つかりません")
            continue

        cargo_toml_path = crate_dir / "Cargo.toml"
        license_expr = ""
        repository = ""
        authors: list[str] = []
        if cargo_toml_path.is_file():
            try:
                meta = tomllib.loads(cargo_toml_path.read_text(encoding="utf-8", errors="replace"))
                pkg = meta.get("package", {})
                license_expr = str(pkg.get("license", "") or "").strip()
                repository = str(pkg.get("repository", "") or pkg.get("homepage", "") or "").strip()
                raw_authors = pkg.get("authors", [])
                if isinstance(raw_authors, list):
                    authors = [str(a) for a in raw_authors]
            except Exception as exc:
                violations.append(f"{name} {version}: Cargo.toml パース失敗 ({exc})")
                continue

        lic_files = collect_text_files(crate_dir, LICENSE_FILE_PATTERNS)
        notice_files = collect_text_files(crate_dir, NOTICE_FILE_PATTERNS)

        # license-file 指定のみのクレート（license フィールド空）で、本文が MIT/Apache/BSD/Unlicense の場合のフォールバック判定
        if not license_expr and lic_files:
            joined = "\n".join(txt for _, txt in lic_files)
            if "Permission is hereby granted, free of charge" in joined:
                license_expr = "MIT"
            elif "Apache License" in joined and "Version 2.0" in joined:
                license_expr = "Apache-2.0"
            elif "unencumbered software released into the public domain" in joined:
                license_expr = "Unlicense"
            elif "Redistribution and use in source and binary forms" in joined:
                license_expr = "BSD-3-Clause"

        if not is_permissive_spdx(license_expr):
            violations.append(
                f"{name} {version}: 非パーミッシブまたは未確認ライセンス '{license_expr}'"
            )

        records.append(
            {
                "name": name,
                "version": version,
                "license": license_expr or "UNKNOWN",
                "repository": repository,
                "authors": authors,
                "license_files": lic_files,
                "notice_files": notice_files,
            }
        )

    if violations:
        print("[ERROR] ライセンス監査違反が検出されました:", file=sys.stderr)
        for v in violations:
            print(f"  - {v}", file=sys.stderr)
        return 1

    lines: list[str] = []
    lines.append("================================================================================")
    lines.append("THIRD-PARTY SOFTWARE NOTICES AND INFORMATION")
    lines.append("Tsukigasa LLM Supervisor — Third-Party Rust Crate Attribution")
    lines.append("================================================================================")
    lines.append("")
    lines.append(
        "This software incorporates the following open-source Rust crates under their respective"
    )
    lines.append(
        "permissive licenses (MIT, Apache-2.0, BSD, ISC, Zlib, Unlicense, Unicode-3.0, etc.)."
    )
    lines.append(f"Total audited third-party crates: {len(records)}")
    lines.append("")
    lines.append("--------------------------------------------------------------------------------")
    lines.append("SUMMARY TABLE")
    lines.append("--------------------------------------------------------------------------------")
    for rec in records:
        lines.append(f"- {rec['name']} {rec['version']}  [{rec['license']}]")
    lines.append("")

    for rec in records:
        lines.append("================================================================================")
        lines.append(f"Crate:   {rec['name']} {rec['version']}")
        lines.append(f"License: {rec['license']}")
        if rec["repository"]:
            lines.append(f"URL:     {rec['repository']}")
        if rec["authors"]:
            lines.append(f"Authors: {', '.join(rec['authors'])}")
        lines.append("--------------------------------------------------------------------------------")
        if rec["license_files"]:
            for fname, txt in rec["license_files"]:
                lines.append(f"--- {fname} ---")
                lines.append(txt)
                lines.append("")
        else:
            lines.append(f"(License text declared in Cargo.toml SPDX: {rec['license']})")
            lines.append("")
        if rec["notice_files"]:
            for fname, txt in rec["notice_files"]:
                lines.append(f"--- {fname} ---")
                lines.append(txt)
                lines.append("")

    OUTPUT_FILE.write_text("\n".join(lines), encoding="utf-8")
    print(f"[OK] {len(records)} クレートのライセンス監査に合格し、{OUTPUT_FILE.name} を生成しました。")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
