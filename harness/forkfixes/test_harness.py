"""Lightweight harness checks: synthetic processes only; never starts Blaze or a compiler.

    python3 -m unittest discover -s harness/forkfixes -p 'test_*.py'
"""
from __future__ import annotations

import fcntl
import importlib.util
import json
import os
import signal
import subprocess
import sys
import tempfile
import time
import tomllib
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

HARNESS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HARNESS))
spec = importlib.util.spec_from_file_location("forkfixes_runner", HARNESS / "forkfixes.py")
runner = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = runner
spec.loader.exec_module(runner)


EXPECTED_CASES = [
    "raw-duplicate-import",
    "unresolved-paths",
    "unresolved-bare-value",
    "attribute-impl-in-function",
    "object-default-in-body",
    "borrowed-object-keeps-its-lifetime",
    "borrowed-objects-stay-independent",
    "borrowed-object-is-not-static",
    "elided-object-through-a-call",
    "column-counts-scalars",
    "caller-location-counts-display-width",
    "track-caller-through-function-pointers",
    "empty-array-promoted-through-iter-mut",
    "implied-bounds-through-fields",
    "self-of-an-impl-for-dyn",
    "cdylib-allocates",
    "a-required-feature-of-a-dependency",
    "a-test-sees-the-library-beside-its-bin",
    "a-script-searches-where-its-build-dependencys-script-said",
    "caller-environment-changes-and-becomes-unset",
    "two-derived-clones-with-no-debug-info",
    "an-async-fn-and-polling-it-again",
    "packages-own-same-named-native-archives",
]


class ForkfixHarness(unittest.TestCase):
    def fixture_input(self, root: Path) -> dict:
        blaze = root / "blaze"
        blaze.write_text("#!/bin/sh\nexit 0\n")
        blaze.chmod(0o755)
        shelf = root / "shelf"
        shelf.mkdir(exist_ok=True)
        (shelf / ("0" * 64)).write_bytes(b"manifest")
        return {"blaze": str(blaze), "scratch": str(root / "scratch"), "shelf": str(shelf),
                "timeout": 90, "stall_bound": 300, "workers": 2}

    def test_input_accepts_the_ci_shape_and_reports_legacy_stall_bound(self):
        with tempfile.TemporaryDirectory() as directory:
            given = runner.parse(runner.Input, json.dumps(self.fixture_input(Path(directory))), "test")
            checked = runner.validate(given, directory)
            self.assertEqual(checked.timeout, 90)
            self.assertEqual(checked.stall_bound, 300)
            self.assertEqual(checked.workers, 2)
            self.assertEqual(checked.only, ())

    def test_input_refuses_unknown_cases_and_nonempty_scratch(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            raw = self.fixture_input(root)
            raw["only"] = ["not-a-fixture"]
            with self.assertRaisesRegex(ValueError, "unknown case"):
                runner.validate(runner.parse(runner.Input, json.dumps(raw), "test"), directory)
            raw = self.fixture_input(root)
            scratch = Path(raw["scratch"])
            scratch.mkdir()
            (scratch / "kept-evidence").write_text("do not erase")
            with self.assertRaisesRegex(ValueError, "must be new or empty"):
                runner.validate(runner.parse(runner.Input, json.dumps(raw), "test"), directory)

    def test_all_original_cases_and_their_step_oracles_are_preserved(self):
        self.assertEqual([case["name"] for case in runner.CASES], EXPECTED_CASES)
        self.assertEqual(len(runner.CASES), 23)
        self.assertTrue(all(isinstance(case["fixes"], list) for case in runner.CASES))
        for case in runner.CASES:
            with self.subTest(case=case["name"]):
                steps = runner.steps_for(case)
                self.assertTrue(steps)
                if "steps" not in case:
                    self.assertEqual(len(steps), 1)
                    expected = {key: case[key] for key in ("prints", "diagnostic", "error", "test") if key in case}
                    self.assertEqual(steps[0], expected)
        cdylib = next(case for case in runner.CASES if case["name"] == "cdylib-allocates")
        self.assertEqual([bool(step.get("replay")) for step in cdylib["steps"]], [False, True])
        self.assertTrue(runner.case_exports_artifacts(cdylib))
        feature = next(case for case in runner.CASES if case["name"] == "a-required-feature-of-a-dependency")
        self.assertFalse(runner.case_exports_artifacts(feature))
        self.assertEqual(sum("needs" in step.get("absent", ()) for step in feature["steps"]), 3)
        environment = next(case for case in runner.CASES if case["name"] == "caller-environment-changes-and-becomes-unset")
        self.assertEqual([step.get("env", {}).get("FORKFIXES_CALLER_VALUE") for step in environment["steps"]],
                         [None, "first", "second", None, "first"])

    def test_target_selection_uses_package_and_binary_from_the_retained_manifest(self):
        case = next(case for case in runner.CASES if case["name"] == "a-required-feature-of-a-dependency")
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            runner.write_files(root, runner.initial_files(case))
            self.assertEqual(runner.choose_target(root, case, {}), ("app", "app"))
            self.assertEqual(runner.choose_target(root, case, {"program": "host-needs"}), ("app", "host-needs"))
            self.assertEqual(runner.choose_target(root, case, {"args": ["--bin", "needs"]}), ("app", "needs"))
            args = runner.target_args(root, case, {"args": ["--bin", "needs", "--features", "dep/extra"]})
            self.assertEqual(args, ["-p", "app", "--bin", "needs", "--features", "dep/extra"])

    def test_check_json_requires_one_complete_summary_and_preserves_e_codes(self):
        record = {"stdout": '{"severity":"error","code":"types","message":"cannot find value `x` in this scope (E0425 UnresolvedPath)"}\n'
                            '{"errors":1,"warnings":0,"fixes":0,"command":"blaze check","not_checked":[]}\n'}
        rows, summary = runner.check_rows(record)
        self.assertEqual(summary["errors"], 1)
        self.assertTrue(runner.diagnostic_matches(rows, "E0425"))
        self.assertFalse(runner.diagnostic_matches(rows, "E0252"))
        reported = [{"severity": "error", "code": "borrows", "diagnostic_code": "E0515", "message": "reference to local data returned"}]
        self.assertTrue(runner.diagnostic_matches(reported, "E0515"))
        self.assertFalse(runner.diagnostic_matches(reported, "E0597"))
        self.assertFalse(runner.diagnostic_matches([dict(rows[0], diagnostic_code="E0308")], "E0425"))
        message = ("found `u32`, about `value` (E0599 NoMethod), at expression #5 "
                   "(a method call; its range is shared by 7 nodes): `{integer}.value()`")
        self.assertTrue(runner.diagnostic_matches([dict(rows[0], message=message)], "E0599"))
        self.assertFalse(runner.diagnostic_matches([dict(rows[0], message=message + " E0252")], "E0252"))
        incomplete = {"stdout": '{"errors":1,"not_checked":["types"]}\n'}
        rows, summary = runner.check_rows(incomplete)
        self.assertEqual(summary["not_checked"], ["types"])
        malformed = {"stdout": "not json\n"}
        with self.assertRaisesRegex(ValueError, "only JSON"):
            runner.check_rows(malformed)

    def test_cdylib_export_uses_explicit_lib_and_replay_diffs_are_exact(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            given = runner.parse(runner.Input, json.dumps(self.fixture_input(root)), "test")
            args = runner.export_args(given, "exported", None, root / "libexported.dylib", [], library=True)
            self.assertEqual(args[:6], [given.blaze, "export", "--aot-experimental", "-p", "exported", "--lib"])
            self.assertNotIn("--bin", args)
            program = runner.export_args(given, "app", "app", root / "program", [])
            self.assertEqual(program[:7], [given.blaze, "export", "--aot-experimental", "-p", "app", "--bin", "app"])
            self.assertNotIn("--lib", program)
        diff = runner.artifact_identity_diff({"program": "a", "libx.dylib": "b"},
                                                {"program": "c", "other": "d"})
        self.assertIn("missing ['libx.dylib']", diff)
        self.assertIn("extra ['other']", diff)
        self.assertIn("changed bytes ['program']", diff)
        self.assertEqual(runner.artifact_identity_diff({"program": "a"}, {"program": "a"}), "")

    def test_replay_store_clone_verifies_cas_bytes_as_independent_copies(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            initial = root / "initial"
            replay = root / "replay"
            cas = initial / ".blaze/store/f6s3"
            cas.mkdir(parents=True)
            (cas / "seg-one").write_bytes(b"cas bytes")
            (initial / ".blaze/store/CACHEDIR.TAG").write_bytes(b"tag")
            evidence = runner.clone_store(initial, replay, 5)
            copied = replay / ".blaze/store/f6s3/seg-one"
            self.assertEqual(copied.read_bytes(), b"cas bytes")
            self.assertFalse(os.path.samefile(cas / "seg-one", copied))
            self.assertEqual(evidence["cas_files"], 1)
            self.assertEqual(evidence["cas_format"], "f6s3")
            self.assertEqual(evidence["store_files"], 3)
            self.assertEqual(len(evidence["cas_sha256"]), 64)
            broken = root / "broken"
            (broken / ".blaze/store").mkdir(parents=True)
            with self.assertRaisesRegex(ValueError, "must have one CAS format"):
                runner.clone_store(broken, root / "other-replay", 5)
            (cas.parent / "f5s3").mkdir()
            with self.assertRaisesRegex(ValueError, "f5s3.*f6s3"):
                runner.clone_store(initial, root / "ambiguous-replay", 5)

    def test_replay_store_clone_waits_for_gc_before_snapshotting(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            initial = root / "initial"
            source = initial / ".blaze/store"
            cas = source / "f6s3"
            cas.mkdir(parents=True)
            (cas / "head").write_bytes(b"old head")
            (cas / "manifests-one").write_bytes(b"old manifest")
            replay = root / "replay"
            lock_path = source / "gc.lock"
            lock_path.write_bytes(b"lock bytes")
            with lock_path.open("r+b") as gc:
                fcntl.flock(gc, fcntl.LOCK_EX | fcntl.LOCK_NB)
                with patch.object(runner.time, "monotonic", side_effect=(0, 2)), \
                        self.assertRaisesRegex(runner.CaseFailed, r"timed out waiting for .*gc\.lock"):
                    runner.clone_store(initial, replay, 1)
                self.assertFalse(replay.exists())

                def finish_gc(_seconds):
                    (cas / "head").write_bytes(b"new head")
                    (cas / "manifests-one").write_bytes(b"new manifest")
                    fcntl.flock(gc, fcntl.LOCK_UN)

                tree_hashes = runner.tree_hashes

                def hash_under_lock(path):
                    with self.assertRaises(BlockingIOError):
                        fcntl.flock(gc, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    return tree_hashes(path)

                # Schedule the writer's completion at the first contention wait.
                with patch.object(runner.time, "sleep", side_effect=finish_gc) as wait, \
                        patch.object(runner, "tree_hashes", side_effect=hash_under_lock):
                    evidence = runner.clone_store(initial, replay, 5)
                wait.assert_called_once()
                fcntl.flock(gc, fcntl.LOCK_EX | fcntl.LOCK_NB)

            snapshot = replay / ".blaze/store"
            self.assertEqual(evidence["store_files"], 3)
            for relative, data in {"gc.lock": b"lock bytes", "f6s3/head": b"new head",
                                   "f6s3/manifests-one": b"new manifest"}.items():
                self.assertEqual((snapshot / relative).read_bytes(), data)
                self.assertFalse(os.path.samefile(source / relative, snapshot / relative))

    def test_required_feature_absence_is_a_machine_note(self):
        rows = [{"note": "bin `needs` of package `app` is not built: its required feature is off; 2 file(s) not checked"}]
        self.assertTrue(runner.skipped_target_note(rows, "needs", "app"))
        self.assertFalse(runner.skipped_target_note(rows, "host-needs", "app"))
        self.assertFalse(runner.skipped_target_note(rows, "needs", "other"))
        self.assertFalse(runner.skipped_target_note([{"note": "something else"}], "needs", "app"))

    def test_export_stats_and_step_environment_are_exact(self):
        record = {"stderr": "noise\nexport stats: functions=3 folded=1 stubs=0 data=2 tls=0 compiled=0 cached=3 unkeyed=0 bytes=9 wall=4ms\n"}
        self.assertEqual(runner.parse_export_stats(record)["compiled"], 0)
        self.assertEqual(runner.parse_export_stats(record)["cached"], 3)
        with self.assertRaisesRegex(ValueError, "no `export stats:`"):
            runner.parse_export_stats({"stderr": ""})
        env = runner.step_environment({"KEEP": "yes", "FORKFIXES_CALLER_VALUE": "old"},
                                         {"env": {"FORKFIXES_CALLER_VALUE": None}})
        self.assertNotIn("FORKFIXES_CALLER_VALUE", env)
        self.assertEqual(env["KEEP"], "yes")
        env = runner.step_environment({}, {"env": {"FORKFIXES_CALLER_VALUE": "first"}})
        self.assertEqual(env["FORKFIXES_CALLER_VALUE"], "first")

    def test_commands_write_exact_bounded_evidence(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            record = runner.run_command(["/bin/sh", "-c", "printf out; printf err >&2"], root,
                                           {"PATH": "/usr/bin:/bin"}, 10, root / "evidence.json", "probe")
            self.assertEqual((record["returncode"], record["stdout"], record["stderr"], record["timed_out"]),
                             (0, "out", "err", False))
            loaded = json.loads((root / "evidence.json").read_text())
            self.assertEqual(loaded["argv"], ["/bin/sh", "-c", "printf out; printf err >&2"])
            timed = runner.run_command(["/bin/sh", "-c", "sleep 5"], root, {"PATH": "/usr/bin:/bin"},
                                          1, root / "timeout.json", "timeout-probe")
            self.assertTrue(timed["timed_out"])


    def test_fixture_manifests_and_scalar_positions(self):
        for case in runner.CASES:
            for name, text in case["files"].items():
                if name.endswith("Cargo.toml"):
                    with self.subTest(case=case["name"], file=name):
                        tomllib.loads(text)
        columns = next(case for case in runner.CASES if case["name"] == "column-counts-scalars")
        source = columns["files"]["src/main.rs"].splitlines()
        expected = [line.index("column!()") + 1 for line in source[:4]]
        expected.append(source[6].index("outer!()") + 1)
        self.assertEqual(columns["prints"], [" ".join(map(str, expected))])
        pointer = next(case for case in runner.CASES if case["name"] == "track-caller-through-function-pointers")
        lines = pointer["files"]["src/main.rs"].splitlines()
        spans = ("tracked());", "fn tracked()", "0u8.m());", "d.m());", "trait T", "fn n(&self)", "0u8.n());")
        for location, source in zip(pointer["prints"], spans, strict=True):
            self.assertIn(source, lines[int(location) - 1])

    def test_typed_input_rejects_unknown_names_types_and_nonpositive_bounds(self):
        for extra in ({"only": ["typo"]}, {"timeout": 0}, {"stall_bound": -1}, {"workers": 0}):
            with self.subTest(extra=extra), self.assertRaises(ValueError):
                runner.parse(runner.Input, json.dumps({"blaze": "blaze", "scratch": "scratch", **extra}), "test")
        for extra in ({"unknown": True}, {"only": "raw-duplicate-import"}, {"timeout": True}):
            with self.subTest(extra=extra), self.assertRaises(SystemExit):
                runner.parse(runner.Input, json.dumps({"blaze": "blaze", "scratch": "scratch", **extra}), "test")

    def test_scratch_evidence_is_never_removed(self):
        with tempfile.TemporaryDirectory() as directory:
            given = runner.Input(**self.fixture_input(Path(directory)))
            scratch = Path(given.scratch)
            scratch.mkdir()
            evidence = scratch / "results.json"
            evidence.write_text("kept")
            with self.assertRaisesRegex(ValueError, "new or empty"):
                runner.main(given)
            self.assertEqual(evidence.read_text(), "kept")

    def test_environment_preserves_library_and_assigned_resources_without_delegation(self):
        assigned = {"BLAZE_LIBRARY": "/library", "BLAZE_CORES": "12", "BLAZE_DAEMON_MEMORY_GB": "64", "BLAZE_HUGE_PAGES": "off"}
        foreign = {"BLAZE_DIST_SOCKET": "foreign", "RUSTC": "foreign", "CARGO_TARGET_DIR": "foreign"}
        with patch.dict(runner.os.environ, {**assigned, **foreign, "BLAZE_LOCK": "locked"}, clear=True):
            actual = runner.environment(Path("/isolated"))
        self.assertEqual({k: actual[k] for k in assigned}, assigned)
        self.assertEqual(actual["BLAZE_LOCK"], "write")
        self.assertFalse(foreign.keys() & actual.keys())

    def test_timeout_keeps_full_output_and_bounds_kill_and_reap(self):
        process = Mock(pid=123, returncode=-9)
        process.wait.side_effect = [subprocess.TimeoutExpired("fake", 1), subprocess.TimeoutExpired("fake", 5), -9]
        def spawn(*args, **kwargs):
            kwargs["stdout"].write(b"all output\n" * 1000)
            kwargs["stderr"].write(b"the cause\n")
            return process
        with tempfile.TemporaryDirectory() as directory, patch.object(runner.subprocess, "Popen", side_effect=spawn), patch.object(runner.os, "killpg") as kill:
            root = Path(directory)
            log = runner.CommandLog(root, "timeout")
            with self.assertRaisesRegex(runner.Failed, "timed out"):
                log(["fake"], root, {}, 1, "build")
            evidence = log.directory / "001-build.json"
            self.assertEqual(evidence.with_suffix(".stdout").read_text(), "all output\n" * 1000)
            self.assertEqual(evidence.with_suffix(".stderr").read_text(), "the cause\n")
            self.assertTrue(json.loads(evidence.read_text())["timed_out"])
            self.assertEqual(kill.call_args_list, [unittest.mock.call(123, signal.SIGTERM), unittest.mock.call(123, signal.SIGKILL)])
            self.assertTrue(all(call.kwargs["timeout"] <= 5 for call in process.wait.call_args_list))

    @unittest.skipUnless(sys.platform == "linux", "Linux subreaper ownership")
    def test_subreaper_refuses_existing_children_without_consuming_their_status(self):
        for outcome in (None, Mock(si_pid=41)):
            owner = runner.LinuxChildren()
            with self.subTest(existing=outcome), patch.object(runner.os, "waitid", return_value=outcome) as probe, \
                    patch.object(runner.os, "waitpid") as reap, patch.object(owner, "prctl") as prctl:
                with self.assertRaisesRegex(runner.Failed, "existing child"):
                    owner.start()
                self.assertTrue(probe.call_args.args[2] & os.WNOWAIT)
                reap.assert_not_called()
                prctl.assert_not_called()

    @unittest.skipUnless(sys.platform == "linux", "Linux subreaper ownership")
    def test_descendant_timeout_keeps_ownership_until_every_child_is_reaped(self):
        for drained in (False, True):
            owner = runner.LinuxChildren()
            owner.started = True
            statuses = [(0, 0), (0, 0)]
            times = [0, 30, 30, 35]
            if drained:
                statuses += [(41, signal.SIGKILL), ChildProcessError()]
                times[-1] = 30
            with self.subTest(drained=drained), patch.object(runner.os, "waitpid", side_effect=statuses), \
                    patch.object(runner.time, "monotonic", side_effect=times), patch.object(runner.time, "sleep"), \
                    patch.object(Path, "read_text", return_value="41"), patch.object(runner.os, "kill") as kill, \
                    patch.object(runner.os, "waitid", return_value=None) as probe, \
                    patch.object(owner, "prctl") as prctl:
                failure = owner.finish(900)
            self.assertIn("drain deadline", failure)
            self.assertEqual(owner.report["complete"], drained)
            self.assertEqual(owner.report["killed"], [41])
            kill.assert_called_once_with(41, signal.SIGKILL)
            probe.assert_called_once_with(os.P_PID, 41, os.WEXITED | os.WNOHANG | os.WNOWAIT)
            if drained:
                prctl.assert_called_once_with(36, 0)
                self.assertEqual(owner.report["reaped"], [{"pid": 41, "returncode": -signal.SIGKILL}])
            else:
                prctl.assert_not_called()
                self.assertIn("cleanup is incomplete", failure)

    def test_incomplete_descendant_cleanup_keeps_aliases_and_original_command_failure(self):
        containers = []
        logical_home = runner.logical_home
        def remember_home(target):
            home, container = logical_home(target)
            containers.append(container)
            return home, container
        record = {"returncode": 23, "timed_out": False,
                  "descendants": {"complete": False}, "cleanup_error": "owned descendants still live"}
        with tempfile.TemporaryDirectory() as directory:
            given = runner.Input(**self.fixture_input(Path(directory)))
            try:
                with patch.object(runner, "logical_home", side_effect=remember_home), \
                        patch.object(runner, "run_command", return_value=record), \
                        patch.object(runner, "cleanup_logical_home") as cleanup:
                    result = runner.run_case(runner.CASES[0], given, Path(given.scratch))
                cleanup.assert_not_called()
                self.assertFalse(result["ok"])
                self.assertIn("exit=23 timed_out=False", result["why"])
                self.assertIn("owned descendants still live", result["why"])
                self.assertTrue(any("aliases retained" in error for error in result["errors"]))
                self.assertTrue(all((container / "h").is_symlink() for container in containers))
            finally:
                for container in containers:
                    runner.cleanup_logical_home(container)

    @unittest.skipUnless(sys.platform == "linux", "Linux subreaper ownership")
    def test_descendant_cleanup_refuses_unowned_procfs_pids(self):
        owner = runner.LinuxChildren()
        owner.started = True
        with patch.object(runner.os, "waitpid", return_value=(0, 0)), \
                patch.object(runner.time, "monotonic", side_effect=[0, 30, 30]), \
                patch.object(Path, "read_text", return_value="41"), \
                patch.object(runner.os, "waitid", side_effect=ChildProcessError()), \
                patch.object(runner.os, "kill") as kill, patch.object(owner, "prctl") as prctl:
            failure = owner.finish(900)
        self.assertIn("PID 41 outside the owned command tree", failure)
        self.assertFalse(owner.report["complete"])
        kill.assert_not_called()
        prctl.assert_not_called()

    @unittest.skipUnless(sys.platform == "linux", "Linux subreaper ownership")
    def test_interrupted_descendant_drain_records_incomplete_cleanup(self):
        owner = runner.LinuxChildren()
        owner.started = True
        process = Mock(returncode=0)
        with tempfile.TemporaryDirectory() as directory, patch.object(runner, "LinuxChildren", return_value=owner), \
                patch.object(owner, "start"), patch.object(owner, "wait", side_effect=KeyboardInterrupt()), \
                patch.object(owner, "prctl") as prctl, patch.object(runner.subprocess, "Popen", return_value=process):
            root = Path(directory)
            log = runner.CommandLog(root, "interrupted")
            with self.assertRaises(KeyboardInterrupt):
                log(["fixture"], root, {}, 10, "command")
            saved = json.loads((log.directory / "001-command.json").read_text())
            self.assertEqual(saved["returncode"], 0)
            self.assertFalse(saved["descendants"]["complete"])
            self.assertFalse(log.cleanup_complete)
            prctl.assert_not_called()

    @unittest.skipUnless(sys.platform == "linux", "Linux subreaper ownership")
    def test_command_exception_requires_readable_descendant_completion_proof(self):
        complete = '{"descendants":{"scope":"linux-subreaper","complete":true}}'
        cases = [
            ("missing", None, True, False),
            ("unreadable", complete, True, False),
            ("truncated", '{"descendants":', True, False),
            ("wrong-shape", '[]', True, False),
            ("missing-descendants", '{}', True, False),
            ("missing-scope", '{"descendants":{"complete":true}}', True, False),
            ("integer-verdict", '{"descendants":{"scope":"linux-subreaper","complete":1}}', True, False),
            ("complete", complete, True, True),
            ("earlier-incomplete", complete, False, False),
        ]
        real_read = Path.read_text
        def check_proof(name, proof, previous, expected):
            original = OSError("original command failure")
            def failed(_argv, _cwd, _env, _timeout, evidence, _label):
                if proof is not None:
                    evidence.write_text(proof)
                raise original
            def read(path, *args, **kwargs):
                if name == "unreadable":
                    raise OSError("completion evidence unreadable")
                return real_read(path, *args, **kwargs)
            with self.subTest(proof=name), tempfile.TemporaryDirectory() as directory, \
                    patch.object(runner, "run_command", side_effect=failed), patch.object(Path, "read_text", new=read):
                root = Path(directory)
                log = runner.CommandLog(root, name)
                log.cleanup_complete = previous
                with self.assertRaises(OSError) as raised:
                    log(["fixture"], root, {}, 10, "command")
                self.assertIs(raised.exception, original, "proof failure must not replace the command failure")
                self.assertEqual(log.cleanup_complete, expected)

        for case in cases:
            check_proof(*case)

    def detached_home_probe(self, plant_parent_only: bool) -> None:
        """A pipe fixes the schedule: the detached helper cannot finish before foreground exit.

        This kernel check is needed for setsid/reparenting; neither a mocked Popen nor a
        process-group test proves Linux adopts a detached grandchild. No timing sleeps.
        """
        script = '''import os, select, sys
from pathlib import Path
release = int(sys.argv[1])
ready_read, ready_write = os.pipe()
child = os.fork()
if child:
    os.close(ready_write)
    os.close(release)
    assert os.read(ready_read, 1) == b"r"
    os._exit(0)
os.close(ready_read)
os.setsid()
os.write(ready_write, b"r")
os.close(ready_write)
if not select.select([release], [], [], 5)[0]:
    os._exit(91)
assert os.read(release, 1) == b"x"
(Path(os.environ["HOME"]) / "late-helper-output").write_text("finished")
os._exit(0)
'''
        release_read, release_write = os.pipe()
        real_popen = runner.subprocess.Popen
        real_wait = runner.LinuxChildren.wait
        owners = []
        released = False
        def spawn(*args, **kwargs):
            return real_popen(*args, **kwargs, pass_fds=(release_read,))
        def wait(owner, deadline, *, kill=False):
            nonlocal released
            owners.append(owner)
            if plant_parent_only:
                return True  # the old proof: foreground exit alone permits cleanup
            self.assertFalse(marker.exists())
            os.write(release_write, b"x")
            released = True
            return real_wait(owner, deadline, kill=kill)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            physical = root / "home-files"
            physical.mkdir()
            home, container = runner.logical_home(physical)
            marker = physical / "late-helper-output"
            try:
                with patch.object(runner.subprocess, "Popen", side_effect=spawn), \
                        patch.object(runner.LinuxChildren, "wait", new=wait):
                    record = runner.run_command([sys.executable, "-c", script, str(release_read)], root,
                                                {"HOME": str(home)}, 10, root / "evidence.json", "detached-helper")
                self.assertEqual(record["returncode"], 0)
                self.assertTrue(marker.exists(), "foreground exit left a live HOME user")
                self.assertTrue(record["descendants"]["complete"], "foreground exit left a live HOME user")
                self.assertEqual(len(record["descendants"]["reaped"]), 1)
                self.assertEqual(record["descendants"]["reaped"][0]["returncode"], 0)
                self.assertEqual(marker.read_text(), "finished")
                runner.cleanup_logical_home(container)
                self.assertFalse(container.exists())
                self.assertEqual(marker.read_text(), "finished", "physical HOME evidence remains")
            finally:
                if not released:
                    os.write(release_write, b"x")
                for owner in owners:
                    if not owner.report["complete"]:
                        self.assertTrue(real_wait(owner, time.monotonic() + 5))
                        owner.prctl(36, owner.previous.value)
                os.close(release_read)
                os.close(release_write)
                if container.exists():
                    runner.cleanup_logical_home(container)

    @unittest.skipUnless(sys.platform == "linux", "Linux setsid and child adoption")
    def test_command_drains_detached_home_users_before_alias_cleanup(self):
        self.detached_home_probe(False)

    @unittest.skipUnless(sys.platform == "linux", "Linux setsid and child adoption")
    def test_the_oracle_catches_foreground_exit_used_as_descendant_completion(self):
        with self.assertRaisesRegex(AssertionError, "live HOME user"):
            self.detached_home_probe(True)

    def test_non_linux_commands_retain_the_process_group_path(self):
        process = Mock(returncode=0)
        with tempfile.TemporaryDirectory() as directory, patch.object(runner.sys, "platform", "darwin"), \
                patch.object(runner, "LinuxChildren") as owner, patch.object(runner.subprocess, "Popen", return_value=process):
            root = Path(directory)
            result = runner.run_command(["fixture"], root, {}, 10, root / "command.json", "mac-command")
        owner.assert_not_called()
        self.assertEqual(result["returncode"], 0)
        self.assertNotIn("descendants", result)

    def test_setup_failure_and_cleanup_failure_are_checkpointed(self):
        with tempfile.TemporaryDirectory() as directory:
            given = runner.Input(**self.fixture_input(Path(directory)))
            with patch.object(runner, "write_files", side_effect=runner.Failed("setup refused")), \
                    patch.object(runner, "cleanup_logical_home", side_effect=OSError("cleanup refused")) as cleanup, \
                    patch.object(runner, "perform_step") as step, patch.object(runner, "provenance", return_value={"id": "same"}):
                self.assertEqual(runner.main(given), 1)
            step.assert_not_called()
            cleanup.assert_called_once()
            scratch = Path(given.scratch)
            report = json.loads((scratch / "run.json").read_text())
            self.assertFalse(report["complete"])
            self.assertEqual(report["errors"], ["setup refused", "cleanup logical HOME: cleanup refused"])
            results = json.loads((scratch / "results.json").read_text())
            self.assertEqual(results[runner.CASES[1]["name"]]["why"], "not run")

    def test_timeout_aborts_later_cases_and_keeps_failure(self):
        with tempfile.TemporaryDirectory() as directory:
            given = runner.Input(**self.fixture_input(Path(directory)))
            with patch.object(runner, "provenance", return_value={"id": "same"}), \
                    patch.object(runner, "run_command", return_value={"timed_out": True}) as command:
                self.assertEqual(runner.main(given), 1)
            command.assert_called_once()
            results = json.loads((Path(given.scratch) / "results.json").read_text())
            self.assertIn("timed out", results[runner.CASES[0]["name"]]["why"])
            self.assertEqual(results[runner.CASES[1]["name"]]["why"], "not run")

    def test_binary_or_source_drift_invalidates_an_otherwise_passing_run(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "source"
            source.mkdir()
            def git(*args):
                subprocess.run(["git", "-C", str(source), *args], check=True, capture_output=True, timeout=5)
            git("init")
            tracked = source / "tracked.rs"
            tracked.write_text("before")
            git("add", ".")
            git("-c", "user.name=fixture", "-c", "user.email=fixture@example.invalid", "commit", "-m", "fixture")
            for plant in ("tracked", "untracked", "executable"):
                with self.subTest(plant=plant):
                    inputs = self.fixture_input(root)
                    scratch = root / plant
                    given = runner.Input(**{**inputs, "source": str(source), "scratch": str(scratch), "only": ("raw-duplicate-import",)})
                    def edit(case, given, scratch, plant=plant):
                        path = {"tracked": tracked, "untracked": source / "new.rs", "executable": Path(given.blaze)}[plant]
                        path.write_text("after")
                        return {"ok": True, "why": "as stated", "fixes": case["fixes"]}
                    with patch.object(runner, "run_case", side_effect=edit):
                        self.assertEqual(runner.main(given), 1)
                    self.assertIn("changed during acceptance", (scratch / "run.json").read_text())
                    self.assertTrue(json.loads((scratch / "results.json").read_text())["raw-duplicate-import"]["ok"])

    def test_compiler_rejection_requires_an_error_diagnostic_and_failed_verdict(self):
        row = {"severity": "error", "code": "E0252", "message": "duplicate import"}
        summary = {"errors": 1, "not_checked": []}
        for rows, code, ok in ((["E0252", summary], 1, False), ([{**row, "severity": "warning"}, summary], 1, False),
                ([{**row, "code": "E0425", "message": "unknown name E0252"}, summary], 1, False),
                ([row], 1, False), ([row, {**summary, "errors": 0}], 1, False), ([row, summary], 0, False),
                ([row, summary, summary], 1, False), ([summary, row], 1, False),
                ([row, summary, {"note": "the check is incomplete: blaze could not check 1 item"}], 1, False),
                ([row, summary, {"note": "a note following the summary"}], 1, True),
                ([row, summary], 1, True)):
            record = {"returncode": code, "stdout": "\n".join(map(json.dumps, rows)), "timed_out": False}
            with self.subTest(rows=rows, code=code):
                log = Mock(return_value=record)
                if ok:
                    runner.perform_diagnostic(runner.Input("fake", "scratch"), Path("."), {}, log, "E0252")
                else:
                    with self.assertRaises(runner.CaseFailed):
                        runner.perform_diagnostic(runner.Input("fake", "scratch"), Path("."), {}, log, "E0252")

    def test_all_blaze_commands_use_selected_binary_and_fresh_fixtures_can_write_locks(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            given = runner.Input(**self.fixture_input(root), only=("raw-duplicate-import",))
            commands = []
            def command(argv, cwd, env, timeout, evidence, label):
                commands.append([str(a) for a in argv])
                self.assertEqual(str(argv[0]), given.blaze)
                self.assertEqual(env["BLAZE_LOCK"], "write")
                code = 0
                if "check" in argv:
                    self.assertIn("use b::x;", (cwd / "src/main.rs").read_text())
                    code = 1
                    stdout = '{"code":"E0252","severity":"error"}\n{"errors":1,"not_checked":[]}'
                else:
                    if "run" in argv:
                        self.assertNotIn("use b::x;", (cwd / "src/main.rs").read_text())
                    stdout = ""
                return {"returncode": code, "stdout": stdout, "stderr": "", "timed_out": False}
            with patch.dict(os.environ, {"CI": "true", "BLAZE_LOCK": "locked"}), \
                    patch.object(runner, "run_command", side_effect=command):
                result = runner.run_case(runner.CASES[0], given, root)
            self.assertTrue(result["ok"], result)
            self.assertEqual([call[1] for call in commands], ["check", "run", "check"])

    def test_path_only_edit_detects_reuse_of_a_previous_caller_filename(self):
        case = next(case for case in runner.CASES if case["name"] == "caller-location-counts-display-width")
        def check_paths(stale):
            with self.subTest(stale=stale), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                given = runner.Input(**self.fixture_input(root))
                seen = []

                def command(argv, cwd, env, timeout, evidence, label):
                    self.assertEqual(argv[:2], [given.blaze, "run"])
                    left = (cwd / "src/left.rs").read_bytes()
                    self.assertEqual(left, (cwd / "src/right.rs").read_bytes())
                    self.assertIn(b"super::here().file()", left)
                    self.assertIn(b"file!()", left)
                    selection = (cwd / "src/main.rs").read_text().splitlines()[0]
                    name = {'#[path = "left.rs"] mod selected;': "src/left.rs",
                            '#[path = "right.rs"] mod selected;': "src/right.rs"}[selection]
                    seen.append((env["HOME"], name))
                    caller = seen[0][1] if stale else name
                    return {"returncode": 0, "stdout": f"22 21\ntrue\n{caller} {name}\n", "stderr": "", "timed_out": False}

                with patch.object(runner, "run_command", side_effect=command):
                    result = runner.run_case(case, given, root)
                self.assertEqual(len({home for home, _ in seen}), 1)
                expected = ["src/left.rs", "src/right.rs"]
                if not stale:
                    expected.append("src/left.rs")
                self.assertEqual([name for _, name in seen], expected)
                self.assertEqual(result["ok"], not stale, result)
                if stale:
                    self.assertIn("src/left.rs src/right.rs", result["why"])

        check_paths(stale=False)
        check_paths(stale=True)

    def test_caller_environment_changes_and_unsets_for_each_command(self):
        case = next(case for case in runner.CASES if case["name"] == "caller-environment-changes-and-becomes-unset")
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            given = runner.Input(**self.fixture_input(root))
            observed = []
            def command(argv, cwd, env, timeout, evidence, label):
                # With native proc macros there is no separate module-builder subprocess;
                # every invocation goes directly to blaze.
                value = env.get("FORKFIXES_CALLER_VALUE", "unset")
                self.assertEqual(argv, [given.blaze, "run", "-p", "caller_environment_changes_and_becomes_unset",
                                        "--bin", "caller_environment_changes_and_becomes_unset", "--build-env",
                                        "FORKFIXES_CALLER_VALUE", "--workers", "2"])
                self.assertNotIn(f"FORKFIXES_CALLER_VALUE={value}", argv)
                observed.append(value)
                return {"returncode": 0, "stdout": f"{value} {value}\n", "stderr": "", "timed_out": False}
            with patch.dict(os.environ, {"FORKFIXES_CALLER_VALUE": "ambient"}), \
                    patch.object(runner, "copy_clang", return_value={"host": "fixture"}) as stage, \
                    patch.object(runner, "run_command", side_effect=command):
                result = runner.run_case(case, given, root)
            self.assertTrue(result["ok"], result)
            stage.assert_called_once()
            self.assertEqual(result["clang"], {"host": "fixture"})
            self.assertEqual(observed, ["unset", "first", "second", "unset", "first"])

    def test_case_with_build_script_steps_runs_each_via_blaze(self):
        """Previously exercised D52 prepare_modules; now blaze compiles build scripts natively."""
        case = next(c for c in runner.CASES if c["name"] == "a-script-searches-where-its-build-dependencys-script-said")
        expected_per_step = [s.get("prints", [])[0] for s in case["steps"] if s.get("prints")]
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory)
            root = base / "project"
            runner.write_files(root, runner.initial_files(case))
            given = runner.Input(**self.fixture_input(base))
            blaze_calls = []
            run_idx = [0]
            def command(argv, *args):
                blaze_calls.append(argv[0] == given.blaze)
                if "run" in argv:
                    i = min(run_idx[0], len(expected_per_step) - 1)
                    run_idx[0] += 1
                    return {"returncode": 0, "stdout": expected_per_step[i] + "\n", "stderr": "", "timed_out": False}
                if "check" in argv:
                    return {"returncode": 0, "stdout": json.dumps({"errors":0,"not_checked":[]}) + "\n", "stderr": "", "timed_out": False}
                return {"returncode": 0, "stdout": "", "stderr": "", "timed_out": False}
            with patch.object(runner, "copy_clang", return_value={"host": "fixture"}) as stage, \
                    patch.object(runner, "run_command", side_effect=command):
                result = runner.run_case(case, given, root)
            self.assertTrue(result["ok"], result)
            stage.assert_called_once()
            self.assertTrue(blaze_calls)
            self.assertTrue(all(blaze_calls))

    def test_archive_fixture_locks_real_cc_and_its_registry_dependencies(self):
        case = next(c for c in runner.CASES if c["name"] == "packages-own-same-named-native-archives")
        lock = tomllib.loads(runner.initial_files(case)["Cargo.lock"])
        packages = {p["name"]: p for p in lock["package"]}
        self.assertEqual(packages["cc"]["version"], "1.4.3")
        self.assertEqual(packages["cc"]["checksum"], "509591b7bcd67f4ef775afad7662703b4935daaa6ec0e5605cfb1090b32a2b6d")
        self.assertEqual(packages["cc"]["dependencies"], ["find-msvc-tools", "shlex"])
        for name in ("package_a", "package_b"):
            self.assertEqual(packages[name]["dependencies"], ["cc"])
        for name in ("cc", *packages["cc"]["dependencies"]):
            self.assertEqual(packages[name]["source"], "registry+https://github.com/rust-lang/crates.io-index")
            self.assertRegex(packages[name]["checksum"], r"^[a-f0-9]{64}$")

    def test_clang_copies_the_verified_host_pin_and_internal_links_only(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            given = runner.Input(**self.fixture_input(root), source=str(root))
            archive = Path(given.shelf) / "clang" / ("a" * 64)
            clang = archive / "bin/clang-23"
            clang.parent.mkdir(parents=True)
            clang.write_text("pinned clang")
            link = archive / "bin/clang"
            link.symlink_to("clang-23")
            host = "aarch64-apple-darwin"
            linux = "aarch64-unknown-linux-gnu"
            pins = {"targets": {host: {"sha256": archive.name}}, "sysroots": {host: "macos-sdk"}, "shelf_programs": {host: {
                "names": "clang-23", "clang-23": {"member": "LLVM/bin/clang-23", "sha256": runner.digest(clang)}}}}
            (root / "pins").mkdir()
            sysroot = Path(given.shelf) / "sysroot" / ("b" * 64)
            sysroot.mkdir(parents=True)
            (sysroot / "stdlib.h").write_text("library")
            pins["targets"][linux] = pins["targets"][host]
            pins["shelf_programs"][linux] = pins["shelf_programs"][host]
            pins["sysroots"][linux] = sysroot.name
            (root / "pins/clang.json").write_text(json.dumps(pins))
            with patch.object(runner.platform, "machine", return_value="aarch64"), patch.object(sys, "platform", "linux"):
                for case in runner.CASES:
                    home = root / case["name"]
                    toolchain = home / ".blaze/toolchain"
                    staged = runner.prepare_case_shelf(case, given, home)
                    scripts = [path for path in case["files"] if Path(path).name == "build.rs"]
                    self.assertEqual(len(scripts), len(case.get("build_scripts", [])), case["name"])
                    if scripts:
                        self.assertEqual(staged["sysroot"], sysroot.name)
                        self.assertEqual((toolchain / "sysroot" / sysroot.name / "stdlib.h").read_text(), "library")
                        self.assertEqual((toolchain / "clang" / archive.name / "bin/clang").read_text(), "pinned clang")
                    else:
                        self.assertIsNone(staged)
                        self.assertFalse((toolchain / "clang").exists())
                        self.assertFalse((toolchain / "sysroot").exists())
                sysroot.rename(root / "missing-sysroot")
                script = next(c for c in runner.CASES if c["name"] == "a-required-feature-of-a-dependency")
                with patch.object(runner, "run_command") as command:
                    result = runner.run_case(script, given, root)
                    command.assert_not_called()
                self.assertFalse(result["ok"])
                self.assertIn("unpacked pinned C toolchain is missing", result["why"])
            with patch.object(runner.platform, "machine", return_value="arm64"), patch.object(sys, "platform", "darwin"):
                runner.validate(given, directory)
                home = root / "home"
                runner.copy_shelf(Path(given.shelf), home)
                self.assertFalse((home / ".blaze/toolchain/clang").exists())
                installed = runner.copy_clang(given, home)
                self.assertEqual(installed["members"], {"clang-23": runner.digest(clang)})
                copied = home / ".blaze/toolchain/clang" / archive.name / "bin/clang"
                self.assertEqual(copied.readlink(), Path("clang-23"))
                self.assertEqual(copied.read_text(), "pinned clang")
                link.unlink()
                link.symlink_to(root / "blaze")
                with self.assertRaisesRegex(runner.CaseFailed, "escapes its pinned directory"):
                    runner.copy_clang(given, root / "escape")
                link.unlink()
                clang.write_text("different compiler")
                with self.assertRaisesRegex(runner.CaseFailed, "differs from pins/clang.json"):
                    runner.copy_clang(given, root / "changed")
                archive.rename(archive.with_name("wrong-host"))
                with self.assertRaisesRegex(runner.CaseFailed, "missing at"):
                    runner.copy_clang(given, root / "missing")

    def test_replay_requires_independent_store_homes_complete_identical_artifacts_and_cache_hits(self):
        case = next(case for case in runner.CASES if case["name"] == "cdylib-allocates")
        def check_replay(plant):
            with self.subTest(plant=plant), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                given = runner.Input(**self.fixture_input(root))
                homes = []
                executions = []
                exports = []
                def see_home(physical):
                    if physical in homes:
                        self.assertEqual(physical, homes[-1])
                        return
                    cas = physical / ".blaze/store/f5s3/pack"
                    if homes:
                        self.assertEqual({p.name for p in (physical / ".blaze").iterdir()}, {"toolchain", "store"})
                        self.assertEqual(cas.read_bytes(), b"seed")
                        for earlier in homes:
                            self.assertFalse(cas.samefile(earlier / ".blaze/store/f5s3/pack"))
                    else:
                        cas.parent.mkdir(parents=True)
                        cas.write_bytes(b"seed")
                    homes.append(physical)
                def command(argv, cwd, env, timeout, evidence, label):
                    see_home(Path(env["HOME"]).resolve())
                    stdout = stderr = ""
                    if argv[0] == given.blaze:
                        self.assertEqual(argv[1], "export")
                        out = Path(argv[argv.index("-o") + 1])
                        library = "--lib" in argv
                        if library:
                            self.assertEqual(out.name, "libexported.dylib" if sys.platform == "darwin" else "libexported.so")
                        exports.append(label)
                        replay = len(homes) != 1
                        missing = replay and plant == ("missing-library" if library else "missing-program")
                        if not missing:
                            out.write_bytes(b"corrupt" if library and replay and plant == "library-bytes" else out.name.encode())
                            out.chmod(0o755)
                        if replay and plant == "extra":
                            (out.parent / "unexpected").write_bytes(b"extra")
                        compiled = int(not replay or plant == ("compiled-library" if library else "compiled-program"))
                        if not replay or plant != "no-stats":
                            stderr = f"export stats: compiled={compiled} cached={int(replay and plant != 'zero-hits')}\n"
                        if not (replay and not library and plant == "stale-profile"):
                            profile = cwd / ".blaze" / "start.txt"
                            profile.parent.mkdir(exist_ok=True)
                            frozen = 4 if replay and plant == "lost-freeze" else 3
                            profile.write_text(
                                "export       heads: 1 taken, 3 lowered, 0 lowered for constants, 4 attempts\n"
                                f"export       head publication: {frozen} frozen, 1 put, 0 duplicate; "
                                "1 local, 1 open, 0 unlisted, 0 without names; 1 retained, 0 past root cap\n"
                            )
                    else:
                        executions.append(Path(argv[0]))
                        stdout = "12\n"
                    return {"returncode": 0, "stdout": stdout, "stderr": stderr, "timed_out": False}
                with patch.object(runner, "run_command", side_effect=command):
                    repeated = plant == "repeated"
                    steps = case["steps"] + ([case["steps"][-1]] if repeated else [])
                    result = runner.run_case({**case, "steps": steps}, given, root)
                self.assertEqual(result["ok"], plant in (None, "repeated"), result)
                self.assertEqual(len(homes), 5 if repeated else 3)
                self.assertEqual(len(set(homes)), len(homes))
                self.assertEqual(sum(label.endswith("-initial") for label in exports), 2)
                self.assertEqual(len(executions), len(homes) if result["ok"] else 1)
                if plant is None:
                    self.assertEqual(executions[0], executions[2])
                    self.assertNotEqual(executions[0], executions[1])

        for plant in (None, "missing-library", "missing-program", "library-bytes", "extra", "compiled-library",
                      "compiled-program", "zero-hits", "no-stats", "stale-profile", "lost-freeze", "repeated"):
            check_replay(plant)


if __name__ == "__main__":
    unittest.main()
