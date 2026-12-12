#!/usr/bin/env python3
"""Write the executed smoke receipt for a bootstrap-AOT release archive."""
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
    release, target, root_dir, archive, output, hello_output = sys.argv[1:7]
    root = Path(__file__).resolve().parents[2]
    binaries = {
        name: sha(Path(root_dir) / name)
        for name in ("blaze", "blaze-launcher", "blaze-fact-shim", "blaze-dist-local", "blaze-serve")
    }
    source = {
        "commit": subprocess.check_output(["git", "-C", str(root), "rev-parse", "HEAD"], text=True).strip(),
        "tree": subprocess.check_output(["git", "-C", str(root), "rev-parse", "HEAD^{tree}"], text=True).strip(),
    }
    pin = (root / "crates/blaze-toolchain/PINNED").read_text().strip()
    receipt = {
        "schema": 1,
        "kind": "smoke",
        "complete": hello_output == "blaze-release-smoke-ok",
        "contract": "blaze-bootstrap-aot-v1",
        "repository": "ScriptedAlchemy/blaze",
        "version": release,
        "target": target,
        "source": source,
        "toolchain_pin": pin,
        "binaries": binaries,
        "archive": {"name": Path(archive).name, "sha256": sha(Path(archive))},
        "host": {
            "system": os.uname().sysname,
            "release": os.uname().release,
            "version": os.uname().version,
            "machine": os.uname().machine,
        },
        "hello_output": hello_output,
        "host_check": "blaze host-check ok",
    }
    Path(output).write_text(json.dumps(receipt, indent=2, sort_keys=True) + "\n")
    if not receipt["complete"]:
        raise SystemExit("release smoke receipt is incomplete")


if __name__ == "__main__":
    main()
