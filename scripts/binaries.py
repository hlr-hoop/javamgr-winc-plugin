#!/usr/bin/env python3
"""把 GitHub Release 的六个平台 ZIP 的 url / sha256 / size 回填到 plugin.json 的 main.binaries。

用法（在仓库根目录执行）：
    python3 scripts/binaries.py v0.3.0 --dist dist
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MANIFEST = ROOT / "plugins" / "javamgr" / "plugin.json"
TARGETS = [
    "macos-arm64",
    "macos-x64",
    "linux-arm64",
    "linux-x64",
    "windows-arm64",
    "windows-x64",
]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag", help="Release tag，必须等于 v<manifest.version>，如 v0.3.0")
    parser.add_argument("--dist", type=Path, default=ROOT / "dist", help="包含六个 zip 的目录")
    parser.add_argument("--manifest", type=Path, default=MANIFEST)
    parser.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", "hlr-hoop/javamgr-winc-plugin"))
    args = parser.parse_args()

    manifest = json.loads(args.manifest.read_text(encoding="utf-8"))
    version = manifest.get("version")
    if args.tag != f"v{version}":
        print(f"error: tag {args.tag!r} 与清单 version {version!r} 不一致（应为 v{version}）", file=sys.stderr)
        return 1

    binaries = {}
    for target in TARGETS:
        archive = args.dist / f"javamgr-{target}.zip"
        if not archive.is_file():
            print(f"error: 缺少压缩包 {archive}", file=sys.stderr)
            return 1
        data = archive.read_bytes()
        binaries[target] = {
            "url": f"https://github.com/{args.repo}/releases/download/{args.tag}/{archive.name}",
            "sha256": hashlib.sha256(data).hexdigest(),
            "size": len(data),
        }

    main_block = manifest.setdefault("main", {})
    main_block["binaries"] = binaries
    args.manifest.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"updated {args.manifest} with {len(binaries)} platform binaries for {args.tag}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
