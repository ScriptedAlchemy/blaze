"""real_smoke.py's own wiring. Synthetic executables are never run; no Blaze process is started.

The controls hold the harness to what it promises: blaze compiles proc-macro and build-script
crates natively (no D52 bootstrap builder), the pinned C toolchain's shelf is copied into the
fresh home and refused when a member is missing or differs, the blaze-edition member's manifest
contract, and the input it refuses.
"""

import contextlib
import io
import json
import shutil
import tempfile
import typing
import unittest
from typing import Any
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import real_smoke as rs


class RealSmokeTests(unittest.TestCase):
    def setUp(self) -> None:
        self.enterContext(patch.object(rs.platform, "system", return_value="Darwin"))
        self.enterContext(patch.object(rs.platform, "machine", return_value="arm64"))
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.bin = self.root / "bin"
        self.bin.mkdir()
        for name in ("blaze", "blaze-launcher", "blaze-fact-shim"):
            path = self.bin / name
            path.write_text(f"synthetic {name}; never executed\n")
            path.chmod(0o700)
        self.shelf = self.root / "shelf"
        self.shelf.mkdir()
        (self.shelf / "manifest-record").write_text("synthetic shelf\n")
        self.clang = self.shelf / "clang"
        self.pin = typing.cast(dict[str, Any], json.loads((rs.TREE / "pins/clang.json").read_text()))
        self.clang_digest = typing.cast(dict[str, Any], self.pin["targets"])[rs.HOST]["sha256"]
        self.programs = {
            name: value
            for name, value in typing.cast(dict[str, Any], self.pin["shelf_programs"])[rs.HOST].items()
            if isinstance(value, dict)
        }
        self.make_clang_shelf()
        self.given = rs.Input(
            str(self.bin),
            str(self.root / "work"),
            "",
            shelf=str(self.shelf),
            clang_shelf=str(self.clang),
        )

    def make_clang_shelf(self) -> Path:
        """A synthetic C toolchain's shelf under `self.clang`, named by the pin's archive digest and
        holding every member the native runs start or load (none is executed)."""
        shelf = self.clang / self.clang_digest
        for member in rs.CLANG_MEMBERS:
            (shelf / member).parent.mkdir(parents=True, exist_ok=True)
            (shelf / member).write_text(f"synthetic {member}; never executed\n")
        return shelf

    def digests(self, differ: dict[str, str] | None = None) -> Any:
        """`hashlib.file_digest` as the harness reads it: a program's file hashes to its row's
        SHA-256, so the shelf is what the pin table rows, except for a path in `differ`."""
        rows = {
            str(self.clang / self.clang_digest / program["member"].split("/", 1)[1]): program["sha256"]
            for program in self.programs.values()
        }
        rows.update(differ or {})

        def file_digest(held: Any, algorithm: str) -> Any:
            self.assertEqual(algorithm, "sha256")
            digest = rows[held.name]
            return SimpleNamespace(hexdigest=lambda: digest)

        return patch.object(rs.hashlib, "file_digest", side_effect=file_digest)

    def invoke(
        self, given: rs.Input | None = None, code: int = 1, differ: dict[str, str] | None = None
    ) -> None:
        given = given or self.given
        from dataclasses import asdict
        with (
            self.digests(differ),
            contextlib.redirect_stdout(io.StringIO()),
            self.assertRaises(SystemExit) as ended,
        ):
            rs.main(["real_smoke.py", json.dumps(asdict(given))])
        self.assertEqual(ended.exception.code, code)

    def test_blaze_compiles_the_fixture_directly_in_each_step(self) -> None:
        """Without the D52 bootstrap builder, blaze runs directly for all four steps."""
        rows = []

        def ran(command, proof):
            self.assertEqual(command.args[1:3], ("run", "-p"))
            rows.append((command.args[3], command.env, proof.stdout, command.exit))
            return rs.ran.Ran(1.0, 0, proof.stdout, "")

        with patch.object(rs.ran, "run", side_effect=ran):
            self.invoke(code=0)
        self.assertEqual([name for name, _, _, _ in rows], ["smoke", "smoke", "smoke", "smoke-edition"])
        self.assertEqual([stdout for _, _, stdout, _ in rows], [rs.line(1), rs.line(1), rs.line(7), rs.EDITION])
        home = self.root / "work" / "home" / ".blaze" / "v2"
        self.assertTrue((home / "toolchain" / "manifest-record").is_file())
        for _, env, _, status in rows:
            self.assertEqual(status, 0)
            self.assertEqual(env["HOME"], str(self.root / "work" / "home"))
            self.assertEqual(env["RUST_BACKTRACE"], "0")
            self.assertNotIn("CARGO_TARGET_DIR", env)
        for step in ("cold", "noop", "edit", "edition"):
            self.assertTrue((self.root / "work" / "logs" / f"{step}.stdout").is_file())

    def test_the_c_toolchain_shelf_is_copied_into_the_home_beside_the_rust_one(self) -> None:
        def ran(command, proof):
            return rs.ran.Ran(1.0, 0, proof.stdout, "")

        with patch.object(rs.ran, "run", side_effect=ran):
            self.invoke(code=0)
        home = self.root / "work" / "home" / ".blaze" / "v2" / "toolchain"
        self.assertEqual((home / "manifest-record").read_text(), "synthetic shelf\n")
        for member in rs.CLANG_MEMBERS:
            self.assertTrue((home / "clang" / self.clang_digest / member).is_file(), member)

    def refuse(self, said: str, differ: dict[str, str] | None = None) -> None:
        """`main` with `self.given` stops before any row runs, saying `said`."""
        from dataclasses import asdict
        with self.digests(differ), self.assertRaisesRegex(SystemExit, said):
            rs.main(["real_smoke.py", json.dumps(asdict(self.given))])
        self.assertFalse((self.root / "work").exists())

    def test_the_full_smoke_refuses_a_host_without_the_pinned_c_backend(self) -> None:
        with patch.object(rs.platform, "system", return_value="Linux"):
            self.refuse("require the macOS ARM64 pinned native C backend")

    def test_a_partial_stdout_line_cannot_satisfy_a_row(self) -> None:
        from dataclasses import replace
        with patch.object(rs.ran, "run", return_value=rs.ran.Ran(1.0, 0, f"extra {rs.line(1)}\n", "")):
            self.invoke(replace(self.given, steps=("cold",)), code=1)

    def test_a_c_toolchain_shelf_that_lacks_a_member_or_differs_is_refused_by_name(self) -> None:
        from dataclasses import replace
        shelf = self.clang / self.clang_digest
        (shelf / "bin/llvm-nm").unlink()
        self.refuse("holds no `bin/llvm-nm`")
        self.make_clang_shelf()
        name, program = next(iter(self.programs.items()))
        path = shelf / program["member"].split("/", 1)[1]
        self.refuse(f"is not `{name}`", differ={str(path): "0" * 64})
        shutil.rmtree(self.clang / self.clang_digest)
        self.refuse("is not unpacked there")
        self.make_clang_shelf()
        # Whole again: the check passes and the rows run (and refuse: no Blaze process is real).
        with patch.object(
                rs.ran, "run", return_value=rs.ran.Ran(1.0, 125, "", "refused", "exit 125, not 0")
            ) as run:
            self.invoke(replace(self.given, steps=("cold",)), code=1)
        self.assertEqual(run.call_count, 1)

    def test_the_edition_member_names_nothing_of_its_standard_library(self) -> None:
        manifest = (rs.SOURCE / "edition" / "Cargo.toml").read_text()
        self.assertIn('edition = "blaze-2026.11"', manifest)
        self.assertNotIn("bstd", manifest.split("[package]")[1])
        self.assertNotIn("blaze-std", manifest.split("[package]")[1])
        main = (rs.SOURCE / "edition" / "src" / "main.rs").read_text()
        self.assertIn("fn main(cx: &Cx, out: Out) -> Result<(), Error>", main)
        self.assertNotIn("io: Io", main)
        self.assertIn(rs.EDITION, main)

    def test_the_lock_holds_the_workspace_roots_and_no_bstd_copy(self) -> None:
        lock = (rs.SOURCE / "Cargo.lock").read_text()
        self.assertIn('name = "smoke-edition"\nversion = "0.1.0"\n\n', lock)
        self.assertNotIn("blaze-std", lock)
        for name in ("serde_derive", "crossbeam-utils", "getrandom", "parking_lot_core"):
            self.assertIn(f'name = "{name}"', lock)

    def test_the_input_is_refused(self) -> None:
        base = {"blaze": str(self.bin), "work": str(self.root / "w"), "tmpfs": ""}
        for name, value, said in (
            ("bogus", 1, "no field bogus"),
            ("workers", 0, "positive"),
            ("workers", "4", "is a int"),
            ("steps", ["edit"], "needs `cold`"),
            ("steps", ["noop", "cold"], "in that order"),
        ):
            with self.subTest(name=name, value=value), self.assertRaisesRegex(SystemExit, said):
                rs.main(["real_smoke.py", json.dumps({**base, name: value})])
        for name in ("blaze", "blaze-launcher", "blaze-fact-shim"):
            with self.subTest(name=name):
                path = self.bin / name
                path.unlink()
                with self.assertRaisesRegex(SystemExit, f"holds no `{name}`"):
                    rs.main(["real_smoke.py", json.dumps(base)])
                path.write_text("synthetic\n")
                path.chmod(0o700)

    def test_input_refuses_module_builder_field(self) -> None:
        """With native proc macros, the input schema refuses the old D52 fields."""
        from dataclasses import fields
        import real_smoke as rs
        # Input has no modules or toolchain_home fields
        names = {f.name for f in fields(rs.Input)}
        self.assertNotIn("modules", names)
        self.assertNotIn("toolchain_home", names)
        # The parser refuses them with "no field"
        base = {"blaze": str(self.bin), "work": str(self.root / "w"), "tmpfs": ""}
        for field in ("modules", "toolchain_home"):
            with self.subTest(field=field), self.assertRaisesRegex(SystemExit, f"no field {field}"):
                rs.main(["real_smoke.py", json.dumps({**base, field: "/some/path"})])

    def test_blaze_compile_failure_stops_every_row(self) -> None:
        """If blaze itself reports compile errors (non-zero exit), the harness exits non-zero."""
        def ran(command, proof):
            return rs.ran.Ran(1.0, 1, "", "compile error", "exit 1")
        with patch.object(rs.ran, "run", side_effect=ran):
            self.invoke(code=1)  # expects exit 1


if __name__ == "__main__":
    unittest.main()
