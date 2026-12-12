"""A filtered, incomplete, stale or failed migration run cannot satisfy the CI gate."""
import hashlib
import json
import tempfile
import unittest
from pathlib import Path

import forkfixes_acceptance as acceptance


class ForkMigrationReceipt(unittest.TestCase):
    def fixture(self):
        results = {}
        host = "aarch64-unknown-linux-gnu"
        pins = json.loads((acceptance.ROOT / "pins/clang.json").read_text())
        programs = pins["shelf_programs"][host]
        for case in acceptance.CASES:
            steps = []
            for index, step in enumerate(acceptance.steps_for(case)):
                receipt = {"index": index, "ok": True}
                if step.get("files"):
                    receipt["sources"] = {p: hashlib.sha256(s.encode()).hexdigest() for p, s in step["files"].items()}
                steps.append(receipt)
            results[case["name"]] = {"ok": True, "fixes": case["fixes"], "why": "as stated", "steps": steps}
            if case.get("build_scripts"):
                results[case["name"]]["clang"] = {
                    "host": host, "archive": pins["targets"][host]["sha256"], "sysroot": pins["sysroots"][host],
                    "members": {key: programs[key]["sha256"] for key in programs["names"].split()},
                }
        return {
            "run.json": {"input": {"only": []}, "errors": [], "complete": True},
            "results.json": results,
            "provenance.json": {"head": "source fixture", "binaries": {"blaze": "fixture digest"}},
            "provenance-after.json": {"head": "source fixture", "binaries": {"blaze": "fixture digest"}},
        }

    def verify(self, files):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name, content in files.items():
                (root / name).write_text(json.dumps(content))
            return acceptance.verify(root)

    def test_each_native_build_script_requires_the_verified_host_toolchain(self):
        for case in acceptance.CASES:
            if not case.get("build_scripts"):
                continue
            for field in ("host", "archive", "sysroot", "members"):
                with self.subTest(name=case["name"], missing=field):
                    files = self.fixture()
                    del files["results.json"][case["name"]]["clang"][field]
                    with self.assertRaisesRegex(ValueError, case["name"]):
                        self.verify(files)

    def test_warm_edits_each_need_their_own_passing_receipt(self):
        name = "caller-location-counts-display-width"
        for cause, change in (
            ("only cold", lambda steps: (steps.pop(), steps.pop())),
            ("duplicated", lambda steps: steps[1].update(steps[0])),
            ("boolean index", lambda steps: steps[1].update(index=True)),
            ("integer verdict", lambda steps: steps[1].update(ok=1)),
            ("failed", lambda steps: steps[1].update(ok=False)),
            ("unrecorded edit", lambda steps: steps[1].pop("sources")),
            ("wrong edit", lambda steps: steps[1].update(sources=steps[2]["sources"])),
        ):
            with self.subTest(cause=cause):
                files = self.fixture()
                steps = files["results.json"][name]["steps"]
                self.assertEqual(len(steps), 3)
                change(steps)
                with self.assertRaisesRegex(ValueError, name):
                    self.verify(files)

    def test_only_the_complete_successful_run_has_a_receipt(self):
        self.assertEqual(self.verify(self.fixture()), len(acceptance.CASES))
        for filename in self.fixture():
            with self.subTest(missing=filename):
                files = self.fixture()
                del files[filename]
                with self.assertRaises(OSError):
                    self.verify(files)
        name = acceptance.CASES[0]["name"]
        changes = (
            ("incomplete", lambda f: f["run.json"].update(complete=False)),
            ("cleanup failed", lambda f: f["run.json"].update(errors=["cleanup: daemon did not stop"])),
            ("filtered", lambda f: f["run.json"]["input"].update(only=[name])),
            ("missing case", lambda f: f["results.json"].pop(name)),
            ("unknown case", lambda f: f["results.json"].update(unrelated={"ok": True})),
            ("case failed", lambda f: f["results.json"][name].update(ok=False)),
            ("case not run", lambda f: f["results.json"][name].update(ok=False, why="not run")),
            ("integer verdict", lambda f: f["results.json"][name].update(ok=1)),
            ("mapping stale", lambda f: f["results.json"][name].update(fixes=["another commit"])),
            ("binary changed", lambda f: f["provenance-after.json"]["binaries"].update(blaze="changed")),
            ("source changed", lambda f: f["provenance-after.json"].update(head="another source")),
            ("empty identity", lambda f: f.update({"provenance.json": {}, "provenance-after.json": {}})),
        )
        for cause, change in changes:
            with self.subTest(cause=cause):
                files = self.fixture()
                change(files)
                with self.assertRaises(ValueError):
                    self.verify(files)


if __name__ == "__main__":
    unittest.main()
