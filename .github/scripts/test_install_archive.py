"""Complete release round trips and hostile/incorrect handoffs, without a Rust build."""
import importlib.util
import io
import json
import os
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from test_install_channels import INSTALL

SCRIPT = Path(__file__).with_name("install_archive.py")
SPEC = importlib.util.spec_from_file_location("install_archive", SCRIPT)
assert SPEC and SPEC.loader
archive = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = archive
SPEC.loader.exec_module(archive)

REPOSITORY = "ScriptedAlchemy/blaze"
VERSION = "0.20261129.1"
TARGET = "aarch64-unknown-linux-gnu"
SOURCE = {"commit": "1" * 40, "tree": "2" * 40}
PIN = "3" * 64


def native_header(target):
    data = bytearray(64)
    if target == "aarch64-apple-darwin":
        data[:4] = b"\xcf\xfa\xed\xfe"
        data[4:8] = (0x100000C).to_bytes(4, "little")
    else:
        data[:6] = b"\x7fELF\x02\x01"
        data[16:18] = (2).to_bytes(2, "little")
        data[18:20] = (183 if target == TARGET else 62).to_bytes(2, "little")
    return bytes(data)


class ArchiveTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.source = self.root / "source"
        (self.source / "crates/blaze-toolchain").mkdir(parents=True)
        (self.source / "crates/blaze-toolchain/PINNED").write_text(PIN + "\n")
        for name in archive.DOCUMENTS:
            (self.source / name).write_text(name + "\n")
        self.binaries, self.shelf = self.root / "binaries", self.root / "shelf"
        self.binaries.mkdir()
        self.shelf.mkdir()
        (self.shelf / PIN).write_bytes(b"canonical manifest fixture")
        (self.shelf / ("4" * 64)).write_bytes(b"canonical pack fixture")
        self.write_binaries(TARGET)
        for target, value in (("ROOT", self.source), ("source", lambda: dict(SOURCE))):
            patched = patch.object(archive, target, value)
            patched.start()
            self.addCleanup(patched.stop)

    def write_binaries(self, target):
        for name in archive.BINARIES:
            path = self.binaries / name
            path.write_bytes(native_header(target) + name.encode())
            path.chmod(0o755)
        self.identity = {"schema": 2, "source": SOURCE,
                         "binaries": {name: archive.digest(self.binaries / name) for name in archive.BINARIES}}
        (self.binaries / "blaze-build.json").write_bytes(archive.encoded(self.identity))

    def configuration(self, name="out", target=TARGET):
        return archive.Package("package", REPOSITORY, VERSION, target, str(self.binaries), str(self.shelf), str(self.root / name))

    def package(self, name="out", target=TARGET):
        config = self.configuration(name, target)
        receipt = archive.package(config)
        path = Path(config.out) / (archive.archive_stem(VERSION, target) + ".tar.gz")
        return path, receipt

    def verify(self, path, **overrides):
        settings = {"repository": REPOSITORY, "version": VERSION, "target": TARGET, "expected_source": SOURCE}
        settings.update(overrides)
        return archive.verify_archive(path, **settings)

    def rewrite(self, path, transform):
        # Model an authenticated but malformed producer, not only a broken sidecar.
        with tarfile.open(path) as tar:
            entries = [(member, tar.extractfile(member).read() if member.isfile() else None) for member in tar]
        changed = transform(entries)
        with tarfile.open(path, "w:gz", format=tarfile.USTAR_FORMAT) as tar:
            for member, contents in changed:
                if contents is not None:
                    member.size = len(contents)
                tar.addfile(member, None if contents is None else io.BytesIO(contents))
        path.with_name(path.name + ".sha256").write_text(f"{archive.digest(path)}  {path.name}\n")

    def test_all_native_targets_round_trip_with_every_payload_bound(self):
        for target in archive.TARGETS:
            with self.subTest(target=target):
                self.write_binaries(target)
                path, receipt = self.package(target, target)
                record = self.verify(path, target=target)
                self.assertEqual(receipt["binaries"], self.identity["binaries"])
                self.assertEqual(record["source"], SOURCE)
                self.assertEqual(record["toolchain_pin"], PIN)
                self.assertEqual(record["files"]["blaze-build.json"]["sha256"], archive.digest(self.binaries / "blaze-build.json"))
                self.assertEqual(set(receipt["archives"]), {path.name, path.name.replace(".tar.gz", ".tar.xz")})
                for name, digest in receipt["archives"].items():
                    candidate = path.with_name(name)
                    self.assertEqual(archive.digest(candidate), digest)
                    self.verify(candidate, target=target)
        with self.assertRaisesRegex(ValueError, "unsupported release target"):
            archive.package(self.configuration("unsupported-x86", "x86_64-unknown-linux-gnu"))
        self.assertFalse((self.root / "unsupported-x86").exists())

    def test_canonical_shelf_keeps_ci_targets_beyond_native_release_targets(self):
        canonical = json.loads((SCRIPT.parents[2] / "pins/toolchain-targets.json").read_text())
        self.assertIn("x86_64-unknown-linux-gnu", canonical)
        self.assertIn("wasm64-blaze-wasip1", canonical)
        pins = self.source / "pins"
        pins.mkdir()
        path = pins / "toolchain-targets.json"
        path.write_text(json.dumps(canonical))
        self.assertEqual(archive.toolchain_targets(), canonical)
        invalid = [None, {}, TARGET, [], [*canonical, canonical[0]],
                   [value for value in canonical if value != TARGET], [*canonical, True],
                   [*canonical, "../other"], [*canonical, "a" * 128 + "-none"],
                   [*canonical, *(f"extra-{i}-none" for i in range(archive.MAX_TOOLCHAIN_TARGETS))]]
        for value in invalid:
            with self.subTest(value=value), self.assertRaisesRegex(ValueError, "pins/toolchain-targets.json"):
                path.write_text(json.dumps(value))
                archive.toolchain_targets()

    def test_build_establishes_its_explicit_cargo_cache_before_fetch_and_refuses_unsafe_paths(self):
        pins = self.source / "pins"
        pins.mkdir()
        (pins / "toolchain").write_text("nightly-2026-10-27\n")
        (pins / "toolchain-targets.json").write_text(json.dumps(list(archive.TARGETS)))
        scripts = self.root / "cached-scripts"
        scripts.mkdir()
        (scripts / "KEY").write_text("restored-script-cache\n")
        (scripts / "toolchain_cut").write_bytes(b"unused fixture: stop at Cargo fetch")
        (scripts / "toolchain_cut").chmod(0o755)
        host = {"system": "Linux", "release": "7.3.0", "version": "#1 fixture", "machine": "aarch64"}

        def config(name, cache):
            return archive.Build("build", REPOSITORY, VERSION, TARGET, str(self.root / ("work-" + name)),
                                 str(self.root / ("out-" + name)), str(scripts), str(cache), str(self.root / "target"))

        # Exercise the real build entry with a restored scripts artifact. No Rust or
        # network operation runs: the control ends at its configured Cargo fetch.
        for name in ("absent", "existing"):
            cache = self.root / name / "cargo"
            if name == "existing":
                cache.mkdir(parents=True)
                (cache / "kept.crate").write_bytes(b"existing dependency bytes")
            calls = []

            def reached_fetch(step, argv, *, env, expected=cache, seen=calls, **_):
                self.assertTrue(expected.is_dir())
                self.assertEqual(env["CARGO_HOME"], str(expected.resolve()))
                seen.append(step)
                if step == "fetch pinned LLVM":
                    return ""
                self.assertEqual(step, "fetch locked source dependencies")
                self.assertEqual(argv, ["cargo", "+nightly-2026-10-27", "fetch", "--locked", "--quiet"])
                raise RuntimeError("reached configured Cargo fetch boundary")

            with (self.subTest(cache=name), patch.object(archive, "check_host", return_value=host),
                  patch.object(archive, "run", side_effect=reached_fetch),
                  self.assertRaisesRegex(RuntimeError, "reached configured Cargo fetch boundary")):
                archive.build(config(name, cache))
            self.assertEqual(calls, ["fetch pinned LLVM", "fetch locked source dependencies"])
            expected_files = {"kept.crate": b"existing dependency bytes"} if name == "existing" else {}
            self.assertEqual({path.name: path.read_bytes() for path in cache.iterdir()}, expected_files)

        regular = self.root / "cache-file"
        regular.write_bytes(b"preserve file")
        link = self.root / "cache-link"
        link.symlink_to(self.root / "existing/cargo", target_is_directory=True)
        source_alias = self.root / "source-alias"
        source_alias.symlink_to(self.source, target_is_directory=True)
        refused = (("relative", "cargo"), ("traversal", self.root / "missing/../cargo"),
                   ("checkout", self.source / "cargo"), ("file", regular), ("link", link),
                   ("checkout-alias", source_alias / "cargo"))
        for name, cache in refused:
            given = config(name, cache)
            with (self.subTest(refused=name), patch.object(archive, "check_host", return_value=host),
                  patch.object(archive, "run") as run, self.assertRaises(ValueError)):
                archive.build(given)
            run.assert_not_called()
            self.assertFalse(Path(given.work).exists())
        self.assertEqual(regular.read_bytes(), b"preserve file")
        self.assertTrue(link.is_symlink())
        self.assertFalse((self.source / "cargo").exists())

    def test_preview_and_release_versions_share_the_canonical_numeric_triple(self):
        for version in ("0.0.123", "0.20261129.1", "0.1.0"):
            with self.subTest(version=version):
                archive.validate_release(REPOSITORY, version, TARGET)
        for version in ("0.00.1", "0.20261129.01", "v0.20261129.1", "1.20261129.1",
                        "0.1", "0.1.2/../other", "0.-1.2", "0.1.2\n"):
            with self.subTest(version=version), self.assertRaisesRegex(ValueError, "invalid release version"):
                archive.validate_release(REPOSITORY, version, TARGET)
        version = "0.0.123"
        given = archive.Package("package", REPOSITORY, version, TARGET, str(self.binaries),
                                str(self.shelf), str(self.root / "preview"))
        receipt = archive.package(given)
        path = Path(given.out) / (archive.archive_stem(version, TARGET) + ".tar.gz")
        manifest = archive.verify_archive(path, REPOSITORY, version, TARGET, SOURCE)
        self.assertEqual(receipt["version"], version)
        self.assertEqual(manifest["version"], version)

    def test_archives_are_identical_across_paths_and_source_mtimes(self):
        first, first_receipt = self.package("first")
        for path in (*self.binaries.iterdir(), *self.shelf.iterdir()):
            os.utime(path, (10, 20))
        second, second_receipt = self.package("second")
        self.assertEqual(first_receipt["archives"], second_receipt["archives"])
        self.assertEqual(first.read_bytes(), second.read_bytes())
        with tarfile.open(first) as tar:
            self.assertTrue(all(member.uid == member.gid == member.mtime == 0 for member in tar))

    def test_packager_output_reaches_real_preflight_without_activating_fixture_bytes(self):
        target = "aarch64-apple-darwin" if sys.platform == "darwin" else TARGET
        self.write_binaries(target)
        path, _ = self.package(target=target)
        home = self.root / "install-home"
        home.mkdir()
        env = {k: v for k, v in os.environ.items() if not k.startswith("BLAZE_")}
        env.update(HOME=str(home), CARGO_HOME=str(home / ".cargo"), BLAZE_REPO=REPOSITORY, BLAZE_ARCHIVE=str(path))
        # This ARM64 archive fixture has correct headers, not a runnable compiler.
        # Exercise the actual unpack/transaction boundary without making a false
        # native-runtime claim or depending on this test machine's kernel policy.
        given = INSTALL.options(["--version", VERSION], env)
        bundle = self.root / "unpacked-installer"
        manifest = INSTALL.unpack(path, bundle, given, target, VERSION)
        record = self.verify(path, target=target)
        self.assertEqual(manifest, record)
        with self.assertRaises(OSError):
            INSTALL.install(bundle, manifest, given, archive.digest(path))
        self.assertFalse((home / ".cargo/bin/blaze").exists())
        self.assertFalse((home / ".cargo/lib/blaze/current").is_symlink())
        self.assertEqual(list((home / ".cargo/lib/blaze/releases").iterdir()), [])

    def test_missing_service_changed_bytes_wrong_source_and_symlinks_are_refused_before_output(self):
        for failure in ("missing", "changed", "source", "symlink", "wrong-target", "shelf"):
            with self.subTest(failure=failure):
                self.write_binaries(TARGET)
                serve = self.binaries / "blaze-serve"
                shelf_entry = self.shelf / ("4" * 64)
                if failure == "missing":
                    serve.unlink()
                elif failure == "changed":
                    serve.write_bytes(b"different executable")
                elif failure == "source":
                    record = json.loads((self.binaries / "blaze-build.json").read_text())
                    record["source"] = dict(SOURCE, commit="5" * 40)
                    (self.binaries / "blaze-build.json").write_bytes(archive.encoded(record))
                elif failure == "symlink":
                    serve.unlink()
                    serve.symlink_to(self.binaries / "blaze")
                elif failure == "wrong-target":
                    self.write_binaries("x86_64-unknown-linux-gnu")
                else:
                    shelf_entry.unlink()
                with self.assertRaises(ValueError):
                    archive.package(self.configuration("refused-" + failure))
                self.assertFalse((self.root / ("refused-" + failure)).exists())
                if serve.is_symlink():
                    serve.unlink()
                shelf_entry.write_bytes(b"canonical pack fixture")

    def test_archive_checksum_provenance_inventory_and_byte_failures_are_closed(self):
        path, _ = self.package()
        for field, value in (("repository", "another/fork"), ("expected_source", dict(SOURCE, tree="6" * 40))):
            with self.subTest(field=field), self.assertRaises(ValueError):
                self.verify(path, **{field: value})
        original = path.read_bytes()
        sidecar = path.with_name(path.name + ".sha256")
        sidecar.write_text(f"{'0' * 64}  {path.name}\n")
        with self.assertRaisesRegex(ValueError, "checksum"):
            self.verify(path)
        for mode in ("corrupt", "missing", "extra", "duplicate", "traversal", "symlink", "setuid"):
            with self.subTest(mode=mode):
                path.write_bytes(original)

                def change(entries, mode=mode):
                    index = next(i for i, (m, _) in enumerate(entries) if m.name.endswith("/blaze"))
                    member, contents = entries[index]
                    if mode == "corrupt":
                        entries[index] = (member, contents[:-1] + b"!")
                    elif mode == "missing":
                        del entries[index]
                    elif mode == "duplicate":
                        entries.append(entries[index])
                    elif mode == "extra":
                        extra = tarfile.TarInfo(archive.archive_stem(VERSION, TARGET) + "/unlisted")
                        extra.mode = 0o644
                        entries.append((extra, b"unlisted bytes"))
                    elif mode == "traversal":
                        member.name = archive.archive_stem(VERSION, TARGET) + "/../escaped"
                    elif mode == "symlink":
                        member.type, member.linkname, member.size = tarfile.SYMTYPE, "/bin/sh", 0
                        entries[index] = (member, None)
                    else:
                        member.mode = 0o4755
                    return entries

                self.rewrite(path, change)
                with self.assertRaises(ValueError):
                    self.verify(path)
        self.assertFalse((self.root / "escaped").exists())

    def test_typed_input_rejects_unknown_fields_bool_jobs_and_duplicate_fields(self):
        given = {"command": "verify", "repository": REPOSITORY, "version": VERSION,
                 "target": TARGET, "archive": "/release.tar.gz"}
        self.assertIsInstance(archive.load(json.dumps(given)), archive.Verify)
        with self.assertRaises(SystemExit):
            archive.load(json.dumps(dict(given, ignore_checksum=True)))
        with self.assertRaisesRegex(ValueError, "occurs twice"):
            archive.load('{"command":"verify","command":"build"}')
        build = {"command": "build", "repository": REPOSITORY, "version": VERSION, "target": TARGET,
                 "work": "/work", "out": "/out", "scripts": "/scripts", "cargo_home": "/cargo", "cargo_target": "/target", "jobs": True}
        with self.assertRaises(SystemExit):
            archive.load(json.dumps(build))

    def test_failed_command_is_not_retried_and_preserves_its_diagnostics(self):
        log = self.root / "failed.log"
        with self.assertRaisesRegex(ValueError, "exited 7"):
            archive.run("fixture failure", [sys.executable, "-c", "print('retained failure'); raise SystemExit(7)"],
                        cwd=self.root, env=dict(os.environ), log=log, limit=10)
        self.assertEqual(log.read_text(), "retained failure\n")

    def test_failed_runtime_smoke_retains_actual_host_without_claiming_kernel_support(self):
        path, _ = self.package()
        scripts = self.root / "scripts"
        scripts.mkdir()
        (scripts / "smoke").write_text("unused: installation fails before canonical smoke\n")
        (scripts / "smoke").chmod(0o755)
        for index, release in enumerate(("6.8.0-1045-azure", "7.0.0-1020-azure")):
            with self.subTest(release=release):
                work = self.root / f"failed-smoke-{index}"
                host = {"system": "Linux", "release": release, "version": "#1 fixture kernel", "machine": "aarch64"}
                given = archive.Smoke("smoke", REPOSITORY, VERSION, TARGET, str(path), str(work), str(scripts))
                with (patch.object(archive.platform, "uname", return_value=SimpleNamespace(**host, node="excluded-hostname")),
                      patch.object(archive.sys, "platform", "linux"),
                      patch.object(archive.shutil, "which", return_value=None),
                      patch.object(archive, "run", side_effect=archive.Refused("host refused its wait region")) as run,
                      self.assertRaisesRegex(ValueError, "host refused its wait region")):
                    archive.smoke(given)
                self.assertEqual(run.call_count, 1)
                receipt = json.loads((work / "receipt.json").read_text())
                self.assertEqual(receipt["host"], host)
                self.assertFalse(receipt["complete"])
                self.assertEqual(receipt["error"], "host refused its wait region")
                self.assertNotIn("quote", receipt)

    def test_native_image_controls_require_both_named_passes_and_nonzero_summary(self):
        # Parser fixture only; the release build must run the real macOS tests.
        output = ("running 2 tests\n" + "".join(f"test {name} ... ok\n" for name in archive.IMAGE_PATH_TESTS)
                  + "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out\n")
        log = self.root / "image-path.log"
        log.write_text(output)
        result = archive.image_path_result(output, log)
        self.assertEqual(result, {"tests": list(archive.IMAGE_PATH_TESTS), "passed": 2,
                                  "log_sha256": archive.digest(log)})
        missing_name = output.replace(f"test {archive.IMAGE_PATH_TESTS[0]} ... ok\n", "")
        for invalid in (missing_name, output.replace("... ok", "... FAILED", 1),
                        output.replace("2 passed; 0 failed", "0 passed; 0 failed"),
                        output.replace("2 passed; 0 failed", "2 passed; 1 failed")):
            with self.subTest(output=invalid), self.assertRaisesRegex(ValueError, "native image-path"):
                archive.image_path_result(invalid, log)

    def test_llvm_libcall_control_requires_the_exact_single_pass_without_ignored_cases(self):
        # Parser fixture only: build() executes the real pinned LLVM test on macOS.
        name = archive.LLVM_LIBCALL_TESTS[0]
        output = (f"running 1 test\ntest {name} ... ok\n"
                  "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out\n")
        log = self.root / "llvm-libcall.log"
        log.write_text(output)
        self.assertEqual(archive.llvm_libcall_result(output, log), {
            "tests": [name], "passed": 1, "ignored": 0, "log_sha256": archive.digest(log)})
        for invalid in (output.replace(name, "unrelated_test"), output.replace("... ok", "... ignored"),
                        output.replace("1 passed", "0 passed"), output.replace("1 passed", "2 passed"),
                        output.replace("0 failed", "1 failed"), output.replace("0 ignored", "1 ignored"),
                        output + output, output.replace("test result: ok.", "test result: FAILED.")):
            with self.subTest(output=invalid), self.assertRaisesRegex(ValueError, "LLVM libcall control"):
                archive.llvm_libcall_result(invalid, log)

    def test_source_change_during_packaging_does_not_report_a_pass(self):
        with (patch.object(archive, "source", side_effect=[SOURCE, dict(SOURCE, commit="9" * 40)]),
              self.assertRaisesRegex(ValueError, "source identity moved")):
            archive.package(self.configuration())


if __name__ == "__main__":
    unittest.main()
