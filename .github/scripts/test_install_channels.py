#!/usr/bin/env python3
"""Exercise the shipped installer offline, including untrusted archives and failed activation."""

from __future__ import annotations

import hashlib
import io
import json
import os
import signal
import subprocess
import sys
import tarfile
import tempfile
import unittest
from collections.abc import Callable
from contextlib import ExitStack
from pathlib import Path
from types import ModuleType
from typing import Any, cast
from unittest.mock import patch

INSTALLER = Path(__file__).resolve().parents[2] / "site/install.sh"
STABLE = "0.20261129.1"
CANARY = "0.20261129.2"
REPOSITORY = "ScriptedAlchemy/blaze"
ORIGIN = "https://github.com/" + REPOSITORY + "/releases/download"
TARGET = "aarch64-apple-darwin"
PROGRAMS = ("blaze", "blaze-launcher", "blaze-fact-shim", "blaze-dist-local", "blaze-serve")
SOURCE = {"commit": "1" * 40, "tree": "2" * 40}
Json = dict[str, Any]
Payload = dict[str, bytes]


def installer_module() -> Any:
    """Use the exact embedded program for deterministic filesystem fault injection."""
    script = INSTALLER.read_text().split("<<'BLAZE_INSTALL_PY'\n", 1)[1].rsplit("\nBLAZE_INSTALL_PY", 1)[0]
    module = ModuleType("installer_under_test")
    sys.modules[module.__name__] = module
    exec(compile(script, str(INSTALLER), "exec"), module.__dict__)  # noqa: S102 -- Execute only this checkout's shipped installer, so faults test its actual transaction.
    return cast(Any, module)


INSTALL = installer_module()


def digest(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def encoded(value: Json) -> bytes:
    return (json.dumps(value, sort_keys=True, separators=(",", ":")) + "\n").encode()


def bind_checksums(payload: Payload) -> None:
    payload["SHA256SUMS"] = "".join(
        digest(data) + "  " + name + "\n" for name, data in sorted(payload.items()) if name != "SHA256SUMS"
    ).encode()


def release_payload(version: str, repository: str = REPOSITORY, blaze_program: bytes | None = None) -> Payload:
    pin = digest(("manifest " + version).encode())
    payload = {
        name: ("#!/bin/sh\nprintf '%s\\n' '" + name + " " + version + "'\n").encode()
        for name in PROGRAMS
    }
    payload["blaze"] = blaze_program if blaze_program is not None else (
        '#!/bin/sh\nset -eu\nif [ "${1-}" = host-check ]; then\n'
        '  [ "$#" = 1 ] && [ "${HOME+x}" != x ] && [ "${CARGO_HOME+x}" != x ]\n'
        '  [ "${__BLAZE_SANDBOXED+x}" != x ]\n'
        '  for tool in cargo rustc rustup; do if command -v "$tool" >/dev/null; then exit 98; fi; done\n'
        "  printf '%s\\n' 'blaze host-check ok'\nelse\n"
        "  printf '%s\\n' 'blaze " + version + "'\nfi\n"
    ).encode()
    pack = digest(("pack " + version).encode())
    payload.update({
        "VERSION": (version + "\n").encode(),
        "LICENSE-APACHE": b"license Apache\n",
        "LICENSE-MIT": b"license MIT\n",
        "README.md": b"Verified release fixture.\n",
        "toolchain/" + pin: ("manifest " + version).encode(),
        "toolchain/" + pack: ("pack " + version).encode(),
        "blaze-build.json": encoded({
            "schema": 2, "source": SOURCE,
            "binaries": {name: digest(payload[name]) for name in PROGRAMS},
        }),
    })
    payload["release.json"] = encoded({
        "schema": 1, "repository": repository, "version": version, "target": TARGET,
        "source": SOURCE, "toolchain_pin": pin,
        "files": {
            name: {"sha256": digest(data), "size": len(data), "mode": 0o755 if name in PROGRAMS else 0o644}
            for name, data in payload.items()
        },
    })
    bind_checksums(payload)
    return payload


def mutate_manifest(payload: Payload, change: Callable[[Json], None]) -> None:
    manifest: Json = json.loads(payload["release.json"])
    change(manifest)
    payload["release.json"] = encoded(manifest)
    bind_checksums(payload)


def write_archive(path: Path, payload: Payload, version: str = STABLE,
                  extras: tuple[tuple[tarfile.TarInfo, bytes], ...] = (),
                  member_change: Callable[[tarfile.TarInfo], None] | None = None) -> None:
    root = "blaze-v" + version + "-" + TARGET
    with tarfile.open(path, "w:gz", format=tarfile.PAX_FORMAT) as archive:
        for directory in (root, root + "/toolchain"):
            info = tarfile.TarInfo(directory)
            info.type, info.mode = tarfile.DIRTYPE, 0o755
            archive.addfile(info)
        for name, data in sorted(payload.items()):
            info = tarfile.TarInfo(root + "/" + name)
            info.mode, info.size = (0o755 if name in PROGRAMS else 0o644), len(data)
            if member_change is not None:
                member_change(info)
            archive.addfile(info, io.BytesIO(data))
        for info, data in extras:
            archive.addfile(info, io.BytesIO(data))
    checksum = digest(path.read_bytes()) + "  " + path.name + "\n"
    Path(str(path) + ".sha256").write_text(checksum)
    (path.parent / "SHA256SUMS").write_text(checksum)


class InstallerFixture(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.home = self.root / "home"
        self.home.mkdir()
        self.cargo = self.root / "cargo"
        self.service = self.root / "releases"
        self.tools = self.root / "tools"
        self.tools.mkdir()
        self.requests = self.root / "requests"
        self.requests.write_text("")
        channels = self.service / "channels"
        channels.mkdir(parents=True)
        self.payloads = {version: release_payload(version) for version in (STABLE, CANARY)}
        for channel, version in (("stable", STABLE), ("canary", CANARY)):
            (channels / channel).write_text(version + "\n")
            release = self.service / ("v" + version)
            release.mkdir()
            write_archive(self.archive(version), self.payloads[version], version)
        for name, body in {
            "uname": 'case "$1" in -s) echo "${TEST_SYSTEM:-Darwin}";; -m) echo "${TEST_MACHINE:-arm64}";; '
                     '-r) echo "${TEST_KERNEL:-7.3.0}";; -v) echo "${TEST_KERNEL_VERSION:-#1 fixture kernel}";; *) exit 2;; esac',
            "sw_vers": 'echo "${TEST_MACOS:-15.0}"',
            "getconf": 'echo "${TEST_GLIBC:-glibc 2.35}"',
            "sysctl": 'echo "${TEST_TRANSLATED:-0}"',
            "curl": '''while [ "$1" != -o ]; do shift; done
out=$2; url=$3
printf '%s\\n' "$url" >> "$TEST_REQUESTS"
case "$url" in "$TEST_ORIGIN"/*) cp "$TEST_SERVICE/${url#"$TEST_ORIGIN"/}" "$out";; *) exit 22;; esac''',
            "cargo": 'echo unexpected-cargo >&2; exit 99',
            "rustc": 'echo unexpected-rustc >&2; exit 99',
            "rustup": 'echo unexpected-rustup >&2; exit 99',
        }.items():
            program = self.tools / name
            program.write_text("#!/bin/sh\nset -eu\n" + body + "\n")
            program.chmod(0o755)
        self.env = {key: value for key, value in os.environ.items() if not key.startswith("BLAZE_")}
        self.env.update(HOME=str(self.home), CARGO_HOME=str(self.cargo),
                        PATH=str(self.tools) + os.pathsep + self.env["PATH"],
                        TEST_ORIGIN=ORIGIN, TEST_SERVICE=str(self.service), TEST_REQUESTS=str(self.requests))

    def archive(self, version: str = STABLE) -> Path:
        return self.service / ("v" + version) / ("blaze-v" + version + "-" + TARGET + ".tar.gz")

    def install(self, *args: str, **settings: str) -> subprocess.CompletedProcess[str]:
        self.requests.write_text("")
        return subprocess.run(["sh", str(INSTALLER), *args], check=False, env=dict(self.env, **settings),
                              capture_output=True, text=True, timeout=15)

    def assert_installed(self, version: str) -> None:
        payload = self.payloads[version]
        for name in PROGRAMS:
            program = self.cargo / "bin" / name
            self.assertTrue(program.is_symlink(), str(program))
            self.assertEqual(program.read_bytes(), payload[name])
            self.assertEqual(program.stat().st_mode & 0o777, 0o755)
        shelf = self.home / ".blaze/toolchain"
        for name, data in payload.items():
            if name.startswith("toolchain/"):
                self.assertEqual((shelf / Path(name).name).read_bytes(), data)
        self.assertTrue((self.cargo / "lib/blaze/current").is_symlink())

    def assert_clean(self) -> None:
        for path in self.root.rglob("*"):
            self.assertFalse(path.name.startswith((".blaze-stage-", ".blaze-bin-", ".blaze-record-")), str(path))


class ChannelTests(InstallerFixture):
    def test_runtime_shelf_is_independent_of_an_existing_v2_install(self) -> None:
        old = self.home / ".blaze/v2/toolchain"
        old.mkdir(parents=True)
        (old / "previous").write_bytes(b"previous release")
        result = self.install("--verbose")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("toolchain shelf: " + str(self.home / ".blaze/toolchain"), result.stdout)
        self.assert_installed(STABLE)
        self.assertEqual({p.name: p.read_bytes() for p in old.iterdir()}, {"previous": b"previous release"})

    def test_refuse_a_redirected_shelf_before_activation(self) -> None:
        other = self.root / "unrelated"
        other.mkdir()
        shelf = self.home / ".blaze/toolchain"
        shelf.parent.mkdir()
        shelf.symlink_to(other, target_is_directory=True)
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("toolchain shelf is a symlink", result.stderr)
        self.assertEqual(list(other.iterdir()), [])
        self.assertFalse((self.cargo / "lib/blaze/current").exists())

    def test_default_fork_channels_and_pins(self) -> None:
        cases: list[tuple[list[str], dict[str, str], str, str | None]] = [
            ([], {}, STABLE, "stable"), (["--channel", "stable", "--yes"], {}, STABLE, "stable"),
            (["--version", "stable"], {}, STABLE, "stable"), (["--channel", "canary"], {}, CANARY, "canary"),
            ([], {"BLAZE_CHANNEL": "canary"}, CANARY, "canary"), (["--version", "canary"], {}, CANARY, "canary"),
            (["--channel", "canary", "--version", "v" + STABLE], {}, STABLE, None),
            ([], {"BLAZE_VERSION": CANARY}, CANARY, None),
        ]
        for args, env, version, channel in cases:
            with self.subTest(args=args, env=env):
                result = self.install(*args, **env)
                self.assertEqual(result.returncode, 0, result.stderr)
                label = " (canary)" if channel == "canary" else ""
                self.assertIn("blaze " + version + label + " is installed.", result.stdout)
                self.assert_installed(version)
                paths = (["/channels/" + channel] if channel else []) + [
                    "/v" + version + "/SHA256SUMS", "/v" + version + "/" + self.archive(version).name]
                self.assertEqual(self.requests.read_text().splitlines(), [ORIGIN + path for path in paths])
                self.assert_clean()

    def test_repository_and_https_base_overrides_are_consistent(self) -> None:
        repository = "Example/blaze-fork"
        payload = release_payload(STABLE, repository)
        write_archive(self.archive(), payload)
        for base in ("https://github.com/" + repository + "/releases/download", "https://release.example.test/blaze"):
            result = self.install("--repo", repository, BLAZE_RELEASES=base + "/", TEST_ORIGIN=base)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(self.requests.read_text().splitlines()[0], base + "/channels/stable")
            self.assert_installed(STABLE)

    def test_local_archive_requires_checksum_and_never_downloads(self) -> None:
        for args in ([], ["--version", STABLE]):
            result = self.install(*args, BLAZE_ARCHIVE=str(self.archive()), BLAZE_HOME=str(self.root / "wrong-home"))
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(self.requests.read_text(), "")
            self.assert_installed(STABLE)
            self.assertFalse((self.root / "wrong-home").exists())
        Path(str(self.archive()) + ".sha256").unlink()
        refused = self.install(BLAZE_ARCHIVE=str(self.archive()))
        self.assertIn("adjacent .sha256", refused.stderr)
        result = self.install(BLAZE_ARCHIVE=str(self.archive()), BLAZE_ARCHIVE_SHA256=digest(self.archive().read_bytes()))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.requests.read_text(), "")

    def test_old_and_new_toolchain_records_coexist_across_upgrade(self) -> None:
        self.assertEqual(self.install("--version", STABLE).returncode, 0)
        before = os.readlink(self.cargo / "lib/blaze/current")
        result = self.install("--version", CANARY)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_installed(CANARY)
        self.assertNotEqual(os.readlink(self.cargo / "lib/blaze/current"), before)
        for version in (STABLE, CANARY):
            for name, data in self.payloads[version].items():
                if name.startswith("toolchain/"):
                    self.assertEqual((self.home / ".blaze" / name).read_bytes(), data)

    def test_legacy_executables_are_replaced_and_unrelated_programs_preserved(self) -> None:
        bindir = self.cargo / "bin"
        bindir.mkdir(parents=True)
        for name in PROGRAMS:
            (bindir / name).write_bytes(b"old " + name.encode())
        (bindir / "unrelated").write_bytes(b"keep")
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_installed(STABLE)
        self.assertEqual((bindir / "unrelated").read_bytes(), b"keep")
        self.assert_clean()

    def test_bad_pointers_and_download_failures_stop_before_install(self) -> None:
        for value in ("", "not-a-version\n", "v0.1.2\n", "0.1.2\n0.1.3\n", "0.1.2/../../escape"):
            with self.subTest(value=value):
                (self.service / "channels/stable").write_text(value)
                result = self.install()
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(self.requests.read_text().splitlines(), [ORIGIN + "/channels/stable"])
                self.assertFalse(self.cargo.exists())
        (self.service / "channels/stable").unlink()
        self.assertNotEqual(self.install().returncode, 0)
        self.assertFalse(self.cargo.exists())

    def test_invalid_options_platforms_and_retired_flags_fail_before_network(self) -> None:
        cases: list[tuple[list[str], dict[str, str], str]] = [
            (["--channel", "nightly"], {}, "no channel nightly"),
            (["--version", "../escape"], {}, "invalid release version"),
            (["--no-toolchain"], {}, "no longer supported"),
            ([], {"BLAZE_NO_TOOLCHAIN": "1"}, "no longer supported"),
            ([], {"BLAZE_RELEASES": "http://release.example.test"}, "not an https:// address"),
            ([], {"BLAZE_RELEASES": "https://user:password@release.example.test"}, "not an https:// address"),
            ([], {"BLAZE_REPO": "owner/../other"}, "owner/repository"),
            ([], {"TEST_MACOS": "14.9"}, "macOS 15"),
            ([], {"TEST_SYSTEM": "Linux", "TEST_GLIBC": "glibc 2.34"}, "glibc 2.35"),
            ([], {"TEST_SYSTEM": "Linux", "TEST_GLIBC": "musl 1.2.5"}, "glibc 2.35"),
            ([], {"TEST_SYSTEM": "FreeBSD"}, "no Blaze release target"),
        ]
        for args, settings, diagnostic in cases:
            with self.subTest(args=args, settings=settings):
                result = self.install(*args, **settings)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(diagnostic, result.stderr)
                self.assertEqual(self.requests.read_text(), "")

    def test_linux_kernel_qualification_is_stable_or_the_exact_verified_backport(self) -> None:
        accepted = (("7.3.0", "#1 mainline"), ("7.4.2-custom", "#2 mainline"), ("8.0.0", "#3 mainline"),
                    ("7.0.0-1020-azure", "#21~24.04.2-Ubuntu SMP PREEMPT Tue Nov 10 01:19:17 UTC 2026"))
        for release, version in accepted:
            answers = {("uname", "-s"): "Linux", ("uname", "-m"): "aarch64",
                       ("getconf", "GNU_LIBC_VERSION"): "glibc 2.35", ("uname", "-r"): release, ("uname", "-v"): version}

            def read(args: list[str] | tuple[str, ...], fixture: dict[tuple[str, ...], str] = answers, **_: Any) -> str:
                return fixture[tuple(args)]

            with self.subTest(release=release, version=version), patch.object(INSTALL.subprocess, "check_output", side_effect=read):
                self.assertEqual(INSTALL.host_target(), "aarch64-unknown-linux-gnu")
        rejected = (("6.8.0-1073-azure", "#73-Ubuntu"), ("6.18.49", "#1 unverified backport"),
                    ("7.2.99", "#1 mainline"), ("7.3.0-rc1", "#1 prerelease"), ("8.0-rc2+", "#1 prerelease"),
                    ("7.3.0-0.rc1.fcXX", "#1 prerelease"), ("7.3.0-060300rc1-generic", "#1 prerelease"),
                    ("7.0.0-1020-azure", "#22~24.04.2-Ubuntu SMP"),
                    ("7.0.0-1021-azure", "#21~24.04.2-Ubuntu SMP"),
                    ("7.0.0-1020-azure", "#21~24.04.2-Ubuntu-unverified SMP"),
                    ("7.3garbage", "#1 mainline"))
        for release, version in rejected:
            with self.subTest(release=release, version=version):
                result = self.install(TEST_SYSTEM="Linux", TEST_MACHINE="aarch64", TEST_KERNEL=release, TEST_KERNEL_VERSION=version)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("stable Linux 7.3+", result.stderr)
                self.assertIn(repr(release), result.stderr)
                self.assertIn(repr(version), result.stderr)
                self.assertEqual(self.requests.read_text(), "")
                self.assertFalse(self.cargo.exists())

    def test_x86_refusal_precedes_download_and_preserves_installs_while_rosetta_works(self) -> None:
        for installed in (False, True):
            if installed:
                self.assertEqual(self.install().returncode, 0)
                before = os.readlink(self.cargo / "lib/blaze/current")
            for machine in ("x86_64", "amd64"):
                with self.subTest(installed=installed, machine=machine):
                    result = self.install(TEST_SYSTEM="Linux", TEST_MACHINE=machine, TEST_GLIBC="not glibc")
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("native run, test and export require ARM64 Linux or ARM64 macOS", result.stderr)
                    self.assertEqual(self.requests.read_text(), "")
                    if installed:
                        self.assert_installed(STABLE)
                        self.assertEqual(os.readlink(self.cargo / "lib/blaze/current"), before)
                    else:
                        self.assertFalse(self.cargo.exists())
                        self.assertFalse((self.home / ".blaze").exists())
                    self.assert_clean()
        translated = self.install(TEST_SYSTEM="Darwin", TEST_MACHINE="x86_64", TEST_TRANSLATED="1")
        self.assertEqual(translated.returncode, 0, translated.stderr)
        self.assert_installed(STABLE)

    def test_release_must_have_target_and_an_unambiguous_external_checksum(self) -> None:
        sums = self.archive().parent / "SHA256SUMS"
        good = sums.read_text()
        for text, diagnostic in (("0" * 64 + "  wrong.tar.gz\n", "has no build"),
                                 (good + good, "duplicate SHA256SUMS"), (good.upper(), "malformed"),
                                 ("0" * 64 + "  " + self.archive().name + "\n", "archive SHA256 mismatch")):
            with self.subTest(diagnostic=diagnostic):
                sums.write_text(text)
                result = self.install()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(diagnostic, result.stderr)
                self.assertFalse(self.cargo.exists())

    def test_archive_members_cannot_escape_or_alias_paths(self) -> None:
        root = "blaze-v" + STABLE + "-" + TARGET
        names = ("/absolute", root + "/../escape", root + "/./blaze", root + "//blaze",
                 root + "/bad\\name", "another/blaze", root + "/unknown", root + "/blaze")
        for name in names:
            with self.subTest(name=name):
                info = tarfile.TarInfo(name)
                info.size, info.mode = 1, 0o644
                write_archive(self.archive(), self.payloads[STABLE], extras=((info, b"x"),))
                result = self.install(BLAZE_ARCHIVE=str(self.archive()))
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertFalse(self.cargo.exists())
                self.assertFalse((self.root / "escape").exists())
        for kind in (tarfile.SYMTYPE, tarfile.LNKTYPE, tarfile.CHRTYPE, tarfile.FIFOTYPE):
            with self.subTest(kind=kind):
                info = tarfile.TarInfo(root + "/toolchain/" + "e" * 64)
                info.type, info.linkname = kind, "../../escape"
                write_archive(self.archive(), self.payloads[STABLE], extras=((info, b""),))
                result = self.install(BLAZE_ARCHIVE=str(self.archive()))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("only regular files", result.stderr)
                self.assertFalse(self.cargo.exists())

    def test_archive_inventory_provenance_and_modes_are_verified_before_mutation(self) -> None:
        def changed_source(manifest: Json) -> None:
            manifest["source"] = {"commit": "3" * 40, "tree": "4" * 40}

        edits: list[tuple[str, Callable[[Payload], object]]] = [
            ("repository", lambda p: mutate_manifest(p, lambda m: m.update(repository="upstream/blaze"))),
            ("version", lambda p: mutate_manifest(p, lambda m: m.update(version=CANARY))),
            ("target", lambda p: mutate_manifest(p, lambda m: m.update(target="x86_64-unknown-linux-gnu"))),
            ("source", lambda p: mutate_manifest(p, changed_source)),
            ("pin", lambda p: mutate_manifest(p, lambda m: m.update(toolchain_pin="f" * 64))),
            ("mode", lambda p: mutate_manifest(p, lambda m: m["files"]["blaze"].update(mode=0o644))),
            ("size", lambda p: mutate_manifest(p, lambda m: m["files"]["blaze"].update(size=1))),
            ("checksum", lambda p: p.update(blaze=b"X" + p["blaze"][1:])),
            ("VERSION", lambda p: p.update(VERSION=b"0.0.0\n")),
            ("missing-binary", lambda p: p.pop("blaze-serve")),
            ("missing-shelf", lambda p: p.pop(next(n for n in p if n.startswith("toolchain/")))),
            ("extra-field", lambda p: mutate_manifest(p, lambda m: m.update(extra=True))),
        ]
        for label, change in edits:
            with self.subTest(label=label):
                payload = dict(self.payloads[STABLE])
                change(payload)
                write_archive(self.archive(), payload)
                result = self.install("--version", STABLE, BLAZE_ARCHIVE=str(self.archive()))
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertFalse(self.cargo.exists())
        for mode in (0o777, 0o4755):
            with self.subTest(mode=mode):
                def change_mode(member: tarfile.TarInfo, mode: int = mode) -> None:
                    if member.name.endswith("/blaze"):
                        member.mode = mode
                write_archive(self.archive(), self.payloads[STABLE], member_change=change_mode)
                self.assertNotEqual(self.install(BLAZE_ARCHIVE=str(self.archive())).returncode, 0)
                self.assertFalse(self.cargo.exists())

    def test_corrupt_existing_release_is_not_repaired_in_place(self) -> None:
        self.assertEqual(self.install().returncode, 0)
        selector = self.cargo / "lib/blaze/current"
        before = os.readlink(selector)
        (selector / "blaze").write_bytes(b"changed")
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("immutable release differs", result.stderr)
        self.assertEqual(os.readlink(selector), before)
        self.assertEqual((selector / "blaze").read_bytes(), b"changed")
        self.assert_clean()

    def test_busy_installation_is_a_named_refusal(self) -> None:
        with ExitStack() as stack:
            INSTALL.lock(stack, self.cargo)
            result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("another installer holds", result.stderr)
        self.assertFalse((self.cargo / "bin/blaze").exists())

    def test_existing_toolchain_record_collision_preserves_every_byte(self) -> None:
        self.assertEqual(self.install().returncode, 0)
        shelf = self.home / ".blaze/toolchain"
        record = next(shelf.iterdir())
        record.write_bytes(b"unexpected existing record")
        before = {file.name: file.read_bytes() for file in shelf.iterdir()}
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("existing toolchain record differs", result.stderr)
        self.assertEqual({file.name: file.read_bytes() for file in shelf.iterdir()}, before)
        for name in PROGRAMS:
            self.assertEqual((self.cargo / "bin" / name).read_bytes(), self.payloads[STABLE][name])
        self.assert_clean()

    def test_duplicate_json_fields_and_manifest_inventory_omissions_are_refused(self) -> None:
        payload = dict(self.payloads[STABLE])
        payload["release.json"] = payload["release.json"].replace(b'"schema":1', b'"schema":1,"schema":1')
        bind_checksums(payload)
        write_archive(self.archive(), payload)
        result = self.install(BLAZE_ARCHIVE=str(self.archive()))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("duplicate JSON field", result.stderr)
        self.assertFalse(self.cargo.exists())
        payload = dict(self.payloads[STABLE])
        mutate_manifest(payload, lambda manifest: manifest["files"].pop("README.md"))
        write_archive(self.archive(), payload)
        result = self.install(BLAZE_ARCHIVE=str(self.archive()))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("inventory differs", result.stderr)
        self.assertFalse(self.cargo.exists())


class RollbackTests(InstallerFixture):
    def prepared(self, version: str) -> tuple[Path, Any, Json, str]:
        given = INSTALL.options([], self.env)
        archive = self.archive(version)
        bundle = self.root / ("unpacked-" + version)
        manifest = INSTALL.unpack(archive, bundle, given, TARGET, version)
        return bundle, given, manifest, digest(archive.read_bytes())

    def test_preflight_refusal_and_wrong_output_preserve_the_previous_installation(self) -> None:
        self.assertEqual(self.install("--version", STABLE).returncode, 0)
        before = os.readlink(self.cargo / "lib/blaze/current")
        for status, output, reason in ((73, "worker startup failed", "exited 73"),
                                       (0, "wrong host receipt", "produced unexpected output")):
            with self.subTest(status=status):
                program = ("#!/bin/sh\nprintf '%s\\n' '" + output
                           + "'\nprintf '%s\\n' 'native wait refused' >&2\nexit " + str(status) + "\n").encode()
                payload = release_payload(CANARY, blaze_program=program)
                write_archive(self.archive(CANARY), payload, CANARY)
                result = self.install("--version", CANARY)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Blaze host preflight " + reason, result.stderr)
                self.assertIn(output, result.stderr)
                self.assertIn("native wait refused", result.stderr)
                self.assertEqual(os.readlink(self.cargo / "lib/blaze/current"), before)
                self.assert_installed(STABLE)
                self.assertEqual(len(list((self.cargo / "lib/blaze/releases").iterdir())), 1)
                self.assert_clean()

    def test_preflight_reaps_normal_exit_and_stops_the_group_on_timeout(self) -> None:
        self.assertEqual(self.install("--version", STABLE).returncode, 0)
        before = os.readlink(self.cargo / "lib/blaze/current")
        for hangs in (False, True):
            with self.subTest(hangs=hangs):
                observed = self.root / ("child-" + str(hangs))
                program = ("#!" + sys.executable + "\nimport os, time\nfrom pathlib import Path\n"
                           + ("child = os.fork()\nif child == 0:\n    time.sleep(60)\n    os._exit(0)\n" if hangs else "child = 0\n")
                           + "Path(" + repr(str(observed)) + ").write_text(str(child) + '\\n' + os.getcwd())\n"
                           "print('blaze host-check ok', flush=True)\n"
                           + ("time.sleep(60)\n" if hangs else "")).encode()
                payload = release_payload(CANARY, blaze_program=program)
                write_archive(self.archive(CANARY), payload, CANARY)
                unpacked = self.root / ("unpacked-" + CANARY)
                if unpacked.exists():
                    INSTALL.shutil.rmtree(unpacked)
                bundle, given, manifest, checksum = self.prepared(CANARY)
                started: list[subprocess.Popen[bytes]] = []
                popen = subprocess.Popen
                killpg = os.killpg

                def start(*args: Any, original: Any = popen,
                          captured: list[subprocess.Popen[bytes]] = started, **kwargs: Any) -> subprocess.Popen[bytes]:
                    child = original(*args, **kwargs)
                    captured.append(child)
                    return cast(subprocess.Popen[bytes], child)

                try:
                    with (patch.object(INSTALL.subprocess, "Popen", side_effect=start),
                          patch.object(INSTALL.os, "killpg", wraps=killpg) as stopped,
                          patch.object(INSTALL, "PREFLIGHT_SECONDS", 0.5),
                          patch.object(INSTALL, "PREFLIGHT_REAP_SECONDS", 2)):
                        if hangs:
                            with self.assertRaisesRegex(ValueError, "preflight exceeded 0.5s") as refused:
                                INSTALL.install(bundle, manifest, given, checksum)
                            self.assertIn("blaze host-check ok", str(refused.exception))
                        else:
                            INSTALL.install(bundle, manifest, given, checksum)
                        self.assertEqual(len(started), 1)
                        if hangs:
                            stopped.assert_called_once_with(started[0].pid, signal.SIGKILL)
                        else:
                            stopped.assert_not_called()
                    child = started[0]
                    self.assertEqual(child.returncode, -signal.SIGKILL if hangs else 0)
                    with self.assertRaises(ChildProcessError):
                        os.waitpid(child.pid, os.WNOHANG)
                    worker, private_work = observed.read_text().splitlines()
                    if hangs:
                        state = subprocess.run(["ps", "-o", "stat=", "-p", worker], check=False, capture_output=True, text=True, timeout=5)
                        self.assertTrue(not state.stdout.strip() or state.stdout.strip().startswith("Z"), state.stdout)
                    self.assertFalse(Path(private_work).exists())
                    self.assert_clean()
                    if hangs:
                        self.assertEqual(os.readlink(self.cargo / "lib/blaze/current"), before)
                        self.assert_installed(STABLE)
                    else:
                        self.assertNotEqual(os.readlink(self.cargo / "lib/blaze/current"), before)
                        # Restore the baseline for the timeout's preservation oracle.
                        self.assertEqual(self.install("--version", STABLE).returncode, 0)
                finally:
                    for child in started:
                        if child.poll() is None:
                            killpg(child.pid, signal.SIGKILL)
                            child.wait(timeout=5)

    def test_preflight_owns_the_child_before_delivering_a_launch_interrupt(self) -> None:
        self.assertEqual(self.install("--version", STABLE).returncode, 0)
        before = os.readlink(self.cargo / "lib/blaze/current")
        program = ("#!" + sys.executable + "\nimport time\ntime.sleep(60)\n").encode()
        write_archive(self.archive(CANARY), release_payload(CANARY, blaze_program=program), CANARY)
        bundle, given, manifest, checksum = self.prepared(CANARY)
        popen, sigmask = subprocess.Popen, signal.pthread_sigmask
        original_mask = sigmask(signal.SIG_BLOCK, set())
        for signum in (signal.SIGINT, signal.SIGTERM):
            for omit_launch_mask in (False, True):
                with self.subTest(signum=signum, omit_launch_mask=omit_launch_mask):
                    started: list[subprocess.Popen[bytes]] = []
                    working: list[Path] = []
                    calls = 0

                    def start(*args: Any, delivered: signal.Signals = signum,
                              captured: list[subprocess.Popen[bytes]] = started,
                              directories: list[Path] = working, **kwargs: Any) -> subprocess.Popen[bytes]:
                        self.assertEqual(args[0][1:], ["host-check"])
                        # Rollback removes the candidate script. Use -c so that the
                        # planted leak cannot race Python opening that deleted file.
                        child = popen([sys.executable, "-c", "import time; time.sleep(60)"], **kwargs)
                        captured.append(child)
                        directories.append(Path(kwargs["cwd"]))
                        # Deliver the real signal after exec creation, before Popen's
                        # result reaches the installer's child-ownership assignment.
                        os.kill(os.getpid(), delivered)
                        return cast(subprocess.Popen[bytes], child)

                    def mask(how: int, blocked: set[signal.Signals],
                             omit: bool = omit_launch_mask) -> set[signal.Signals]:
                        nonlocal calls
                        calls += 1
                        if omit and calls == 1:
                            # Planted bug: erase only the launch protection. The child
                            # then remains alive, proving the cleanup oracle is causal.
                            return original_mask
                        return sigmask(how, blocked)

                    handler = signal.signal(signum, INSTALL.interrupted)
                    try:
                        with (patch.object(INSTALL.subprocess, "Popen", side_effect=start),
                              patch.object(INSTALL.signal, "pthread_sigmask", side_effect=mask),
                              patch.object(INSTALL, "PREFLIGHT_REAP_SECONDS", 2),
                              self.assertRaisesRegex(ValueError, "interrupted")):
                            INSTALL.install(bundle, manifest, given, checksum)
                        self.assertEqual(len(started), 1)
                        child = started[0]
                        if omit_launch_mask:
                            self.assertIsNone(child.poll(), "the planted bug must leave the launched probe alive")
                        else:
                            self.assertEqual(child.returncode, -signal.SIGKILL)
                            with self.assertRaises(ChildProcessError):
                                os.waitpid(child.pid, os.WNOHANG)
                            self.assertFalse(working[0].exists())
                        self.assertEqual(sigmask(signal.SIG_BLOCK, set()), original_mask)
                        self.assertEqual(os.readlink(self.cargo / "lib/blaze/current"), before)
                        self.assert_installed(STABLE)
                        self.assertEqual(len(list((self.cargo / "lib/blaze/releases").iterdir())), 1)
                        self.assert_clean()
                    finally:
                        sigmask(signal.SIG_SETMASK, original_mask)
                        signal.signal(signum, handler)
                        for child in started:
                            if child.poll() is None:
                                os.killpg(child.pid, signal.SIGKILL)
                                child.wait(timeout=5)
        with (patch.object(INSTALL.subprocess, "Popen", side_effect=OSError("spawn refused")),
              self.assertRaisesRegex(OSError, "spawn refused")):
            INSTALL.install(bundle, manifest, given, checksum)
        self.assertEqual(sigmask(signal.SIG_BLOCK, set()), original_mask)
        self.assertEqual(os.readlink(self.cargo / "lib/blaze/current"), before)
        self.assert_installed(STABLE)
        self.assert_clean()

    def test_failure_before_or_after_every_rename_restores_legacy_executables(self) -> None:
        bundle, given, manifest, checksum = self.prepared(STABLE)
        # 1 immutable directory rename, 2 renames per legacy executable, 1 selector flip.
        for after in (False, True):
            for fail_at in range(1, 13):
                with self.subTest(after=after, fail_at=fail_at):
                    bindir = self.cargo / "bin"
                    bindir.mkdir(parents=True, exist_ok=True)
                    expected = {name: ("legacy " + name).encode() for name in PROGRAMS}
                    for name, data in expected.items():
                        (bindir / name).write_bytes(data)
                    calls = 0
                    replace = os.replace

                    def fail_once(source: Any, target: Any, *args: Any, at: int = fail_at,
                                  after_call: bool = after, original: Callable[..., None] = replace,
                                  **kwargs: Any) -> None:
                        nonlocal calls
                        calls += 1
                        if calls == at and not after_call:
                            raise OSError("injected activation failure")
                        original(source, target, *args, **kwargs)
                        if calls == at and after_call:
                            raise OSError("injected post-rename interruption")

                    with patch.object(INSTALL.os, "replace", fail_once), self.assertRaisesRegex(OSError, "injected"):
                        INSTALL.install(bundle, manifest, given, checksum)
                    for name, data in expected.items():
                        self.assertFalse((bindir / name).is_symlink())
                        self.assertEqual((bindir / name).read_bytes(), data)
                    self.assertFalse((self.cargo / "lib/blaze/current").is_symlink())
                    self.assertEqual(list((self.cargo / "lib/blaze/releases").iterdir()), [])
                    self.assertEqual(list((self.home / ".blaze/toolchain").iterdir()), [])
                    self.assert_clean()

    def test_failed_upgrade_restores_previous_selector_and_records(self) -> None:
        self.assertEqual(self.install("--version", STABLE).returncode, 0)
        before = os.readlink(self.cargo / "lib/blaze/current")
        shelf = self.home / ".blaze/toolchain"
        records = {file.name: file.read_bytes() for file in shelf.iterdir()}
        bundle, given, manifest, checksum = self.prepared(CANARY)
        for after in (False, True):
            for fail_at in (1, 2):
                with self.subTest(after=after, fail_at=fail_at):
                    calls = 0
                    replace = os.replace

                    def fail_once(source: Any, target: Any, *args: Any, at: int = fail_at,
                                  after_call: bool = after, original: Callable[..., None] = replace,
                                  **kwargs: Any) -> None:
                        nonlocal calls
                        calls += 1
                        if calls == at and not after_call:
                            raise OSError("injected upgrade failure")
                        original(source, target, *args, **kwargs)
                        if calls == at and after_call:
                            raise OSError("injected upgrade interruption")

                    with patch.object(INSTALL.os, "replace", fail_once), self.assertRaisesRegex(OSError, "injected"):
                        INSTALL.install(bundle, manifest, given, checksum)
                    self.assert_installed(STABLE)
                    self.assertEqual(os.readlink(self.cargo / "lib/blaze/current"), before)
                    self.assertEqual({file.name: file.read_bytes() for file in shelf.iterdir()}, records)
                    self.assertEqual(len(list((self.cargo / "lib/blaze/releases").iterdir())), 1)
                    self.assert_clean()

    def test_shelf_link_failure_removes_only_new_records(self) -> None:
        bundle, given, manifest, checksum = self.prepared(STABLE)
        shelf = self.home / ".blaze/toolchain"
        shelf.mkdir(parents=True)
        unrelated = shelf / ("f" * 64)
        unrelated.write_bytes(b"existing compiler record")
        for after in (False, True):
            calls = 0
            link = os.link

            def fail_once(source: Any, target: Any, *args: Any, after_call: bool = after,
                          original: Callable[..., None] = link, **kwargs: Any) -> None:
                nonlocal calls
                calls += 1
                if calls == 2 and not after_call:
                    raise OSError("injected shelf link failure")
                original(source, target, *args, **kwargs)
                if calls == 2 and after_call:
                    raise OSError("injected shelf link interruption")

            with self.subTest(after=after), patch.object(INSTALL.os, "link", fail_once), self.assertRaisesRegex(OSError, "injected"):
                INSTALL.install(bundle, manifest, given, checksum)
            self.assertEqual({file.name: file.read_bytes() for file in shelf.iterdir()}, {unrelated.name: unrelated.read_bytes()})
            self.assertFalse((self.cargo / "bin/blaze").exists())
            self.assert_clean()

    def test_copy_and_sync_failures_leave_the_old_installation_intact(self) -> None:
        self.assertEqual(self.install("--version", STABLE).returncode, 0)
        bundle, given, manifest, checksum = self.prepared(CANARY)
        for owner, operation in ((INSTALL.shutil, "copytree"), (INSTALL.os, "fsync")):
            with (self.subTest(operation=operation),
                  patch.object(owner, operation, side_effect=OSError("injected " + operation)),
                  self.assertRaisesRegex(OSError, "injected")):
                INSTALL.install(bundle, manifest, given, checksum)
            self.assert_installed(STABLE)
            self.assertEqual(len(list((self.cargo / "lib/blaze/releases").iterdir())), 1)
            self.assert_clean()

    def test_rollback_refusal_retains_backups_and_names_the_recovery_directory(self) -> None:
        bundle, given, manifest, checksum = self.prepared(STABLE)
        bindir = self.cargo / "bin"
        bindir.mkdir(parents=True)
        (bindir / "blaze").write_bytes(b"original executable")
        calls = 0
        replace = os.replace

        def fail_activation_and_restore(source: Any, target: Any, *args: Any, **kwargs: Any) -> None:
            nonlocal calls
            calls += 1
            if calls in (3, 4):
                raise OSError("filesystem refuses replacement")
            replace(source, target, *args, **kwargs)

        with (patch.object(INSTALL.os, "replace", fail_activation_and_restore),
              self.assertRaisesRegex(INSTALL.Refused, "rollback failed") as caught):
            INSTALL.install(bundle, manifest, given, checksum)
        backups = list(bindir.glob(".blaze-bin-*"))
        self.assertEqual(len(backups), 1)
        self.assertIn(str(backups[0]), str(caught.exception))
        self.assertEqual((backups[0] / "blaze").read_bytes(), b"original executable")

    def test_selector_oracle_detects_a_planted_missing_restore(self) -> None:
        self.assertEqual(self.install("--version", STABLE).returncode, 0)
        expected = os.readlink(self.cargo / "lib/blaze/current")
        bundle, given, manifest, checksum = self.prepared(CANARY)
        replace = os.replace

        def omit_restore(source: Any, target: Any, *args: Any, **kwargs: Any) -> None:
            if Path(source).name == "restore-current":
                return  # Planted bug: drop the rollback operation after an interrupted commit.
            replace(source, target, *args, **kwargs)
            if Path(source).name == "current":
                raise OSError("injected post-commit interruption")

        with patch.object(INSTALL.os, "replace", omit_restore), self.assertRaisesRegex(OSError, "injected"):
            INSTALL.install(bundle, manifest, given, checksum)
        self.assertNotEqual(os.readlink(self.cargo / "lib/blaze/current"), expected)
        with self.assertRaises((AssertionError, FileNotFoundError)):
            self.assert_installed(STABLE)


if __name__ == "__main__":
    unittest.main()
