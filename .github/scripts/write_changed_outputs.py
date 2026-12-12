#!/usr/bin/env python3
"""Convert scripts/src/bin/changed.rs github-output rows to GitHub outputs."""
from __future__ import annotations

import os
import sys
from pathlib import Path


def main() -> None:
    report_path = Path(os.environ["RUNNER_TEMP"]) / "changed.out"
    report = sys.stdin.read() if not report_path.exists() else report_path.read_text()
    values: dict[str, str] = {}
    for line in report.splitlines():
        if "=" in line:
            key, value = line.split("=", 1)
            values[key] = value
    mode = values.get("mode", "full")
    tier = {"none": "none", "scoped": "gate", "full": "warm"}.get(mode, "warm")
    output_path = Path(os.environ["GITHUB_OUTPUT"])
    with output_path.open("a") as output:
        output.write(f"mode={mode}\ntier={tier}\n")
        for key in ("args", "packages", "direct", "affected_count", "total_count"):
            output.write(f"{key}={values.get(key, '')}\n")


if __name__ == "__main__":
    main()
