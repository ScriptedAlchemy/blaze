"""Refuse incomplete or filtered fork migration evidence before CI issues its receipt.

One typed JSON object, inline, a file, or stdin (`-`): {"scratch": "/path/to/run"}.
The harness owns execution and provenance. This checks that its successful run covered
every case in this checkout, including each case's exact migration mapping.
"""
from __future__ import annotations

import hashlib
import json
import sys
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / "harness/forkfixes"), str(ROOT / "tools/typed-input/src")]
from cases import CASES, steps_for
from typed_input import parse


@dataclass(frozen=True)
class Input:
    scratch: str


def verify(scratch: Path) -> int:
    report = json.loads((scratch / "run.json").read_text())
    results = json.loads((scratch / "results.json").read_text())
    if not isinstance(report, dict) or report.get("complete") is not True or report.get("errors") != []:
        raise ValueError("migration run did not complete without setup, execution, provenance or cleanup errors")
    given = report.get("input")
    if not isinstance(given, dict) or given.get("only") != []:
        raise ValueError("migration acceptance requires the full suite, with no case filter")
    expected = {case["name"]: case for case in CASES}
    if not isinstance(results, dict) or set(results) != set(expected):
        raise ValueError("migration results do not contain exactly this checkout's complete fixture set")
    # These receipts are issued by the Linux ARM64 production job. Each native
    # build script requires the same pinned runner, including Rust-only scripts.
    host = "aarch64-unknown-linux-gnu"
    pins = json.loads((ROOT / "pins/clang.json").read_text())
    programs = pins["shelf_programs"][host]
    native = {
        "host": host, "archive": pins["targets"][host]["sha256"], "sysroot": pins["sysroots"][host],
        "members": {key: programs[key]["sha256"] for key in programs["names"].split()},
    }
    for name, case in expected.items():
        result = results[name]
        if not isinstance(result, dict) or result.get("ok") is not True or result.get("fixes") != case["fixes"]:
            raise ValueError(f"migration fixture {name} did not pass for its declared fork commits")
        if case.get("build_scripts") and result.get("clang") != native:
            raise ValueError(f"migration fixture {name} lacks its pinned native build toolchain")
        steps = steps_for(case)
        receipts = result.get("steps")
        if not isinstance(receipts, list) or len(receipts) != len(steps) or not steps:
            raise ValueError(f"migration fixture {name} requires {len(steps)} step receipts")
        for index, (step, receipt) in enumerate(zip(steps, receipts, strict=True)):
            if (not isinstance(receipt, dict) or type(receipt.get("index")) is not int
                    or receipt["index"] != index or receipt.get("ok") is not True):
                raise ValueError(f"migration fixture {name} lacks a passing step at index {index}")
            changed = {path: hashlib.sha256(text.encode()).hexdigest() for path, text in step.get("files", {}).items()}
            if receipt.get("sources", {}) != changed:
                raise ValueError(f"migration fixture {name} has different source edits at step {index}")
    before = json.loads((scratch / "provenance.json").read_text())
    after = json.loads((scratch / "provenance-after.json").read_text())
    if not isinstance(before, dict) or not before or before != after:
        raise ValueError("migration source, harness or binary identity is missing or changed")
    return len(expected)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    try:
        given = parse(Input, sys.argv[1], "forkfixes_acceptance.py")
        count = verify(Path(given.scratch))
        print(f"forkfixes acceptance: all {count} cases passed with unchanged source and binaries")
    except (OSError, ValueError) as error:
        sys.exit(f"forkfixes acceptance: {error}")
