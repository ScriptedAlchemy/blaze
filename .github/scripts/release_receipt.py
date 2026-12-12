#!/usr/bin/env python3
"""Write the bootstrap-AOT build receipt for one release target."""
from __future__ import annotations

import hashlib
import json
import os
import subprocess
import sys
from pathlib import Path


def sha(path: Path) -> str:
    return hashlib.file_digest(path.open("rb"), "sha256").hexdigest()


def main() -> None:
    release, target, target_bin, dist = sys.argv[1:5]
    root = Path(__file__).resolve().parents[2]

    def git(*args: str) -> str:
        return subprocess.check_output(["git", "-C", str(root), *args], text=True).strip()

    binaries = {
        name: sha(Path(target_bin) / name)
        for name in ("blaze", "blaze-launcher", "blaze-fact-shim", "blaze-dist-local", "blaze-serve")
    }
    archives = {}
    for ext in ("tar.gz", "tar.xz"):
        name = f"blaze-v{release}-{target}.{ext}"
        archives[name] = sha(Path(dist) / name)
    pin = (root / "crates/blaze-toolchain/PINNED").read_text().strip()
    bootstrap = json.loads((root / ".github/blaze-bootstrap.json").read_text())
    receipt = {
        "schema": 1,
        "kind": "build",
        "complete": True,
        "contract": "blaze-bootstrap-aot-v1",
        "repository": "ScriptedAlchemy/blaze",
        "version": release,
        "target": target,
        "source": {"commit": git("rev-parse", "HEAD"), "tree": git("rev-parse", "HEAD^{tree}")},
        "toolchain_pin": pin,
        "bootstrap": {
            "version": bootstrap["version"],
            "sha256": bootstrap["targets"]["aarch64-unknown-linux-gnu"]["sha256"],
        },
        "host": {
            "system": os.uname().sysname,
            "release": os.uname().release,
            "version": os.uname().version,
            "machine": os.uname().machine,
        },
        "build": {"profile": "aot-experimental", "backend": "blaze-native", "features": []},
        "binaries": binaries,
        "archives": archives,
    }
    Path(dist, f"build-{target}.json").write_text(json.dumps(receipt, indent=2, sort_keys=True) + "\n")


if __name__ == "__main__":
    main()
