#!/usr/bin/env python3
"""Build, package and exercise the exact native release, from one typed JSON input.

`build` takes repository, version, target, work, out, scripts, cargo_home, cargo_target
and jobs. `package` takes repository, version, target, binaries, shelf and out.
`verify` takes repository, version, target and archive. `smoke` also takes work and
scripts. Work/output directories are explicit, outside the clean source checkout.

The archive is a complete installation: five release executables, their original
source identity, the canonical pinned shelf, version, licenses and a file manifest.
Packaging is deterministic. Verification never extracts or executes archive members.
Only the target-host smoke runs the installed programs, with a new home and no Rust
toolchain on PATH. A failed command leaves its evidence and is never retried.
"""
from __future__ import annotations

import gzip
import hashlib
import json
import lzma
import os
import platform
import re
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
from dataclasses import dataclass
from pathlib import Path, PurePosixPath
from typing import IO, Any, Literal, TypedDict, cast

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/typed-input/src"))
sys.path.insert(0, str(Path(__file__).resolve().parent))
import dist_build_identity
import typed_input

# Native run/test/export support. The canonical shelf also keeps targets used by CI.
TARGETS = ("aarch64-apple-darwin", "aarch64-unknown-linux-gnu")
BINARIES = ("blaze", "blaze-launcher", "blaze-fact-shim", "blaze-dist-local", "blaze-serve")
DOCUMENTS = ("LICENSE-APACHE", "LICENSE-MIT", "README.md")
IMAGE_PATH_TESTS = ("rt::image::tests::the_kernel_image_path_symbol_exists",
                    "rt::image::tests::executable_identity_survives_atomic_symlink_switch")
LLVM_LIBCALL_TESTS = ("llvm::emit_tests::release_record_names_synthesized_libcalls_and_requires_metadata_for_input_externs",)
MAX_MEMBERS = 4096
MAX_ARCHIVE_BYTES = 2 * 1024**3
MAX_MEMBER_BYTES = 2 * 1024**3
MAX_TOTAL_BYTES = 12 * 1024**3
MAX_METADATA_BYTES = 2 * 1024**2
MAX_TOOLCHAIN_TARGETS = 64
INSTALL_FILES_SECONDS = 180
# Additional installer work: the native host-check phase and its bounded child reap.
INSTALL_PREFLIGHT_SECONDS = 10
INSTALL_PREFLIGHT_REAP_SECONDS = 30


class Refused(ValueError):
    """A release obligation that has not been proved, with its offending input."""


class FileRecord(TypedDict):
    sha256: str
    size: int
    mode: int


class ReleaseManifest(TypedDict):
    schema: Literal[1]
    repository: str
    version: str
    target: str
    source: dict[str, str]
    toolchain_pin: str
    files: dict[str, FileRecord]


@dataclass(frozen=True)
class Build:
    command: Literal["build"]
    repository: str
    version: str
    target: str
    work: str
    out: str
    scripts: str
    cargo_home: str
    cargo_target: str
    jobs: int = 2


@dataclass(frozen=True)
class Package:
    command: Literal["package"]
    repository: str
    version: str
    target: str
    binaries: str
    shelf: str
    out: str


@dataclass(frozen=True)
class Verify:
    command: Literal["verify"]
    repository: str
    version: str
    target: str
    archive: str


@dataclass(frozen=True)
class Smoke:
    command: Literal["smoke"]
    repository: str
    version: str
    target: str
    archive: str
    work: str
    scripts: str


Request = Build | Package | Verify | Smoke


def no_duplicates(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for name, value in pairs:
        if name in result:
            raise Refused(f"JSON field {name!r} occurs twice")
        result[name] = value
    return result


def json_value(text: str) -> Any:
    return json.loads(text, object_pairs_hook=no_duplicates)


def load(text: str) -> Request:
    raw = json_value(sys.stdin.read() if text == "-" else (
        text if text.lstrip().startswith("{") else Path(text).read_text()))
    if not isinstance(raw, dict):
        raise Refused("input must be one JSON object")
    raw = cast(dict[str, Any], raw)
    kinds = {"build": Build, "package": Package, "verify": Verify, "smoke": Smoke}
    command = raw.get("command")
    kind = kinds.get(command) if isinstance(command, str) else None
    if kind is None:
        raise Refused("command must be build, package, verify or smoke")
    given = typed_input.parse(kind, json.dumps(raw), __file__)
    validate_release(given.repository, given.version, given.target)
    if isinstance(given, Build) and not 1 <= given.jobs <= 128:
        raise Refused("jobs must be between 1 and 128")
    return given


def validate_release(repository: str, version: str, target: str) -> None:
    if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repository):
        raise Refused(f"invalid release repository {repository!r}")
    # The planner reserves 0.0.RUN_ID for read-only PR rehearsals; published canaries
    # use 0.YYYYMMDD.RUN_ID. Both travel through exactly the same archive/install path.
    if not re.fullmatch(r"0\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)", version):
        raise Refused(f"invalid release version {version!r}; expected canonical 0.<number>.<number>")
    if target not in TARGETS:
        raise Refused(f"unsupported release target {target!r}")


def archive_stem(version: str, target: str) -> str:
    return f"blaze-v{version}-{target}"


def stream_digest(stream: IO[bytes]) -> str:
    result = hashlib.sha256()
    for block in iter(lambda: stream.read(1024 * 1024), b""):
        result.update(block)
    return result.hexdigest()


def digest(path: Path) -> str:
    with path.open("rb") as stream:
        return stream_digest(stream)


def encoded(value: Any) -> bytes:
    return (json.dumps(value, indent=2, sort_keys=True) + "\n").encode()


def write_json(path: Path, value: Any) -> None:
    path.write_bytes(encoded(value))


def source() -> dict[str, str]:
    return dist_build_identity.source()


def outside_source(value: str) -> Path:
    path = Path(value)
    if not path.is_absolute() or ".." in path.parts or "\0" in value:
        raise Refused(f"release path must be absolute without traversal: {value!r}")
    resolved = path.resolve()
    if resolved.is_relative_to(ROOT.resolve()):
        raise Refused(f"release outputs must be outside the source checkout: {path}")
    if path.is_symlink():
        raise Refused(f"release directory must not be a symlink: {path}")
    return resolved


def fresh(value: str) -> Path:
    path = outside_source(value)
    if path.exists() and (not path.is_dir() or any(path.iterdir())):
        raise Refused(f"release directory must be absent or empty: {path}")
    path.mkdir(parents=True, exist_ok=True)
    return path


def regular(path: Path, executable: bool = False) -> None:
    if path.is_symlink() or not path.is_file():
        raise Refused(f"release input must be a regular file, not a link: {path}")
    if executable and not os.access(path, os.X_OK):
        raise Refused(f"release binary is not executable: {path}")


def check_host(target: str) -> dict[str, str]:
    observed = platform.uname()
    machine = observed.machine.lower()
    host = {("darwin", "arm64"): "aarch64-apple-darwin",
            ("linux", "aarch64"): "aarch64-unknown-linux-gnu"}.get((sys.platform, machine))
    if host != target:
        raise Refused(f"release target {target} must run natively; this host is {sys.platform}/{machine}")
    # The ABI build host and installed-runtime host may differ. Keep their actual
    # kernel identities in separate receipts; neither label asserts runtime support.
    return {"system": observed.system, "release": observed.release,
            "version": observed.version, "machine": observed.machine}


def run(step: str, argv: list[str], *, cwd: Path, env: dict[str, str], log: Path, limit: int) -> str:
    """One bounded process group; retain diagnostics on failure instead of retrying."""
    print(f"release: {step} (log: {log})", flush=True)
    with log.open("wb") as output:
        child = subprocess.Popen(argv, cwd=cwd, env=env, stdout=output, stderr=subprocess.STDOUT,
                                 start_new_session=True)
        try:
            status = child.wait(timeout=limit)
        except subprocess.TimeoutExpired as error:
            os.killpg(child.pid, signal.SIGKILL)
            child.wait(timeout=30)
            raise Refused(f"{step} exceeded {limit}s; process group stopped; evidence: {log}") from error
    if status:
        with log.open("rb") as output:
            output.seek(max(0, log.stat().st_size - 6000))
            tail = output.read().decode(errors="replace")
        raise Refused(f"{step} exited {status}; evidence: {log}\n{tail}")
    return log.read_text()


def file_row(path: Path, mode: int) -> FileRecord:
    regular(path)
    return {"sha256": digest(path), "size": path.stat().st_size, "mode": mode}


def image_path_result(output: str, log: Path) -> dict[str, object]:
    """A Mac release must execute both native image-path controls, not an empty filter."""
    for name in IMAGE_PATH_TESTS:
        if not re.search(r"^test " + re.escape(name) + r" \.\.\. ok$", output, re.MULTILINE):
            raise Refused(f"macOS release did not pass native image-path control {name}; evidence: {log}")
    summary = re.search(r"^test result: ok\. ([1-9][0-9]*) passed; 0 failed;", output, re.MULTILINE)
    if summary is None or int(summary[1]) < len(IMAGE_PATH_TESTS):
        raise Refused(f"macOS native image-path controls have no nonzero passing summary; evidence: {log}")
    return {"tests": list(IMAGE_PATH_TESTS), "passed": int(summary[1]), "log_sha256": digest(log)}


def llvm_libcall_result(output: str, log: Path) -> dict[str, object]:
    """The real LLVM origin controls must execute exactly once, with no ignored case."""
    passed = re.findall(r"^test ([^\r\n]+) \.\.\. ok$", output, re.MULTILINE)
    summaries = re.findall(r"^test result: ok\. ([0-9]+) passed; ([0-9]+) failed; ([0-9]+) ignored;", output, re.MULTILINE)
    if passed != list(LLVM_LIBCALL_TESTS) or summaries != [("1", "0", "0")]:
        raise Refused(f"macOS LLVM libcall control needs its exact named pass and 1 passed/0 failed/0 ignored; evidence: {log}")
    return {"tests": list(LLVM_LIBCALL_TESTS), "passed": 1, "ignored": 0, "log_sha256": digest(log)}


def payload_name(name: str) -> bool:
    return name in (*BINARIES, *DOCUMENTS, "blaze-build.json", "VERSION") or bool(
        re.fullmatch(r"toolchain/[0-9a-f]{64}", name))


def binary_target(header: bytes, name: str, target: str) -> None:
    """The native executable format must agree with the archive's requested target."""
    if target == "aarch64-apple-darwin":
        valid = len(header) >= 32 and header[:4] == b"\xcf\xfa\xed\xfe" and int.from_bytes(header[4:8], "little") == 0x100000C
    elif target == "aarch64-unknown-linux-gnu":
        valid = (len(header) >= 64 and header[:6] == b"\x7fELF\x02\x01"
                 and int.from_bytes(header[16:18], "little") in (2, 3)
                 and int.from_bytes(header[18:20], "little") == 183)
    else:
        valid = False
    if not valid:
        raise Refused(f"release binary {name} is not a native executable for {target}")


def validate_manifest(record: Any, repository: str, version: str, target: str,
                      expected_source: dict[str, str] | None = None) -> ReleaseManifest:
    fields = {"schema", "repository", "version", "target", "source", "toolchain_pin", "files"}
    if not isinstance(record, dict):
        raise Refused("release.json must have the exact schema 1 fields")
    record = cast(dict[str, Any], record)
    if set(record) != fields or type(record["schema"]) is not int or record["schema"] != 1:
        raise Refused("release.json must have the exact schema 1 fields")
    if (record["repository"], record["version"], record["target"]) != (repository, version, target):
        raise Refused("release.json repository/version/target differs from the requested release")
    origin = record["source"]
    if not isinstance(origin, dict):
        raise Refused("release.json source must name a full commit and tree")
    origin = cast(dict[str, Any], origin)
    if (set(origin) != {"commit", "tree"}
            or any(not isinstance(v, str) or not re.fullmatch(r"[0-9a-f]{40}", v) for v in origin.values())):
        raise Refused("release.json source must name a full commit and tree")
    if expected_source is not None and origin != expected_source:
        raise Refused(f"release.json source {origin!r} differs from the expected source {expected_source!r}")
    pin = record["toolchain_pin"]
    if not isinstance(pin, str) or not re.fullmatch(r"[0-9a-f]{64}", pin):
        raise Refused("release.json toolchain_pin is not a content digest")
    files = record["files"]
    required = {*BINARIES, *DOCUMENTS, "blaze-build.json", "VERSION", f"toolchain/{pin}"}
    if not isinstance(files, dict):
        raise Refused("release.json is missing required executables, metadata or the pinned shelf")
    files = cast(dict[str, Any], files)
    if not required.issubset(files) or len(files) > MAX_MEMBERS:
        raise Refused("release.json is missing required executables, metadata or the pinned shelf")
    if sum(name.startswith("toolchain/") for name in files) < 2:
        raise Refused("release.json shelf has no packs beside its manifest")
    for name, row in files.items():
        if not payload_name(name) or not isinstance(row, dict):
            raise Refused(f"release.json has an unsupported file or row: {name!r}")
        row = cast(dict[str, Any], row)
        if set(row) != {"sha256", "size", "mode"}:
            raise Refused(f"release.json has an unsupported file or row: {name!r}")
        if not isinstance(row["sha256"], str) or not re.fullmatch(r"[0-9a-f]{64}", row["sha256"]):
            raise Refused(f"release.json has no SHA256 for {name}")
        if type(row["size"]) is not int or not 0 < row["size"] <= MAX_MEMBER_BYTES:
            raise Refused(f"release.json has an invalid size for {name}")
        if type(row["mode"]) is not int or row["mode"] != (0o755 if name in BINARIES else 0o644):
            raise Refused(f"release.json has an invalid mode for {name}")
    return cast(ReleaseManifest, record)


def checksum_bytes(files: dict[str, FileRecord], manifest: bytes) -> bytes:
    sums = {name: row["sha256"] for name, row in files.items()}
    sums["release.json"] = hashlib.sha256(manifest).hexdigest()
    return "".join(f"{sums[name]}  {name}\n" for name in sorted(sums)).encode()


def verify_archive(path: Path, repository: str, version: str, target: str,
                   expected_source: dict[str, str] | None = None) -> ReleaseManifest:
    """Check safe members, exact inventory, provenance and all bytes without extraction."""
    validate_release(repository, version, target)
    regular(path)
    if path.stat().st_size > MAX_ARCHIVE_BYTES:
        raise Refused(f"release archive {path} exceeds the 2 GiB download bound")
    stem = archive_stem(version, target)
    if path.name not in (stem + ".tar.gz", stem + ".tar.xz"):
        raise Refused(f"release archive name differs from the requested target/version: {path.name}")
    sidecar = path.with_name(path.name + ".sha256")
    regular(sidecar)
    expected = f"{digest(path)}  {path.name}\n"
    if sidecar.read_text() != expected:
        raise Refused(f"archive checksum differs from {sidecar}")
    with tarfile.open(path, "r:*") as archive:
        members: dict[str, tarfile.TarInfo] = {}
        total = 0
        for member in archive:
            parts = member.name.split("/")
            if (not member.name or member.name.startswith("/") or "\\" in member.name
                    or any(part in ("", ".", "..") for part in parts) or parts[0] != stem
                    or member.name in members or member.pax_headers or not (member.isdir() or member.isfile())):
                raise Refused(f"unsafe, duplicate or unsupported archive member: {member.name!r}")
            if member.mode != (0o755 if member.isdir() or parts[-1] in BINARIES else 0o644):
                raise Refused(f"archive member has unsafe or wrong mode: {member.name}")
            total += member.size
            if member.size < 0 or member.size > MAX_MEMBER_BYTES or total > MAX_TOTAL_BYTES or len(members) >= MAX_MEMBERS:
                raise Refused(f"archive member/total size or count limit exceeded at {member.name}")
            members[member.name] = member

        def read_metadata(name: str) -> bytes:
            member = members.get(stem + "/" + name)
            if member is None or not member.isfile() or member.size > MAX_METADATA_BYTES:
                raise Refused(f"archive has no bounded regular {name}")
            stream = archive.extractfile(member)
            if stream is None:
                raise Refused(f"archive cannot read {name}")
            with stream:
                return stream.read(MAX_METADATA_BYTES + 1)

        manifest_bytes = read_metadata("release.json")
        manifest = validate_manifest(json_value(manifest_bytes.decode()), repository, version, target, expected_source)
        files = manifest["files"]
        expected_names = {stem, stem + "/toolchain"} | {stem + "/" + name for name in (*files, "release.json", "SHA256SUMS")}
        if set(members) != expected_names or not members[stem].isdir() or not members[stem + "/toolchain"].isdir():
            raise Refused("archive inventory differs from the complete release manifest")
        for name, row in files.items():
            member = members[stem + "/" + name]
            if not member.isfile() or member.size != row["size"] or member.mode != row["mode"]:
                raise Refused(f"archive size/mode differs from the manifest for {name}")
            stream = archive.extractfile(member)
            if stream is None:
                raise Refused(f"archive cannot read {name}")
            with stream:
                if name in BINARIES:
                    binary_target(stream.read(64), name, target)
                    stream.seek(0)
                actual = stream_digest(stream)
            if actual != row["sha256"]:
                raise Refused(f"archive SHA256 differs from the manifest for {name}")
        if read_metadata("SHA256SUMS") != checksum_bytes(files, manifest_bytes):
            raise Refused("archive SHA256SUMS differs from the exact payload and manifest")
        if read_metadata("VERSION") != (version + "\n").encode():
            raise Refused("archive VERSION differs from its requested release")
        identity = json_value(read_metadata("blaze-build.json").decode())
        actual_identity: dict[str, object] = {"schema": 2, "source": manifest["source"],
                           "binaries": {name: files[name]["sha256"] for name in BINARIES}}
        dist_build_identity.verify(identity, actual_identity)
        return manifest


def write_archive(directory: Path, destination: Path) -> None:
    """Stable ordering, metadata and gzip header; no host paths, timestamps or owners."""
    with (
        destination.open("wb") as raw,
        (gzip.GzipFile(filename="", mode="wb", fileobj=raw, compresslevel=6, mtime=0)
         if destination.name.endswith(".gz") else lzma.LZMAFile(raw, "wb", preset=6)) as compression,
        tarfile.open(fileobj=compression, mode="w|", format=tarfile.USTAR_FORMAT) as archive,
    ):
        for path in (directory, *sorted(directory.rglob("*"))):
            info = tarfile.TarInfo(str(PurePosixPath(directory.name, *path.relative_to(directory).parts)))
            info.uid = info.gid = info.mtime = 0
            info.uname = info.gname = ""
            if path.is_dir():
                info.type, info.mode = tarfile.DIRTYPE, 0o755
                archive.addfile(info)
            else:
                regular(path)
                info.type, info.size = tarfile.REGTYPE, path.stat().st_size
                info.mode = 0o755 if path.name in BINARIES else 0o644
                with path.open("rb") as stream:
                    archive.addfile(info, stream)


def package(given: Package) -> dict[str, Any]:
    validate_release(given.repository, given.version, given.target)
    origin = source()
    binaries, shelf = Path(given.binaries).resolve(), Path(given.shelf).resolve()
    manifest_file = binaries / dist_build_identity.MANIFEST
    regular(manifest_file)
    identity = json_value(manifest_file.read_text())
    actual: dict[str, object] = {"schema": 2, "source": origin, "binaries": dist_build_identity.binaries(binaries, True)}
    dist_build_identity.verify(identity, actual)
    for name in BINARIES:
        with (binaries / name).open("rb") as stream:
            binary_target(stream.read(64), name, given.target)
    pin = (ROOT / "crates/blaze-toolchain/PINNED").read_text().strip()
    if not re.fullmatch(r"[0-9a-f]{64}", pin):
        raise Refused("source toolchain pin is not a content digest")
    regular(shelf / pin)
    packs = sorted(shelf.iterdir())
    if len(packs) < 2:
        raise Refused(f"canonical shelf {shelf} has no crate packs")
    for path in packs:
        regular(path)
        if not re.fullmatch(r"[0-9a-f]{64}", path.name):
            raise Refused(f"canonical shelf has a non-content-addressed entry: {path}")
    out = fresh(given.out)
    stem = archive_stem(given.version, given.target)
    with tempfile.TemporaryDirectory(prefix=".package-", dir=out) as temporary:
        stage = Path(temporary) / stem
        (stage / "toolchain").mkdir(parents=True)
        for name in BINARIES:
            shutil.copyfile(binaries / name, stage / name)
            (stage / name).chmod(0o755)
        shutil.copyfile(manifest_file, stage / "blaze-build.json")
        for name in DOCUMENTS:
            regular(ROOT / name)
            shutil.copyfile(ROOT / name, stage / name)
        for path in packs:
            shutil.copyfile(path, stage / "toolchain" / path.name)
        (stage / "VERSION").write_text(given.version + "\n")
        files = {path.relative_to(stage).as_posix(): file_row(path, 0o755 if path.name in BINARIES else 0o644)
                 for path in sorted(stage.rglob("*")) if path.is_file()}
        manifest: ReleaseManifest = {"schema": 1, "repository": given.repository, "version": given.version,
                    "target": given.target, "source": origin, "toolchain_pin": pin, "files": files}
        validate_manifest(manifest, given.repository, given.version, given.target, origin)
        raw = encoded(manifest)
        (stage / "release.json").write_bytes(raw)
        (stage / "SHA256SUMS").write_bytes(checksum_bytes(files, raw))
        archives: dict[str, str] = {}
        for suffix in (".tar.gz", ".tar.xz"):
            archive = out / (stem + suffix)
            write_archive(stage, archive)
            archives[archive.name] = digest(archive)
            archive.with_name(archive.name + ".sha256").write_text(f"{archives[archive.name]}  {archive.name}\n")
            verify_archive(archive, given.repository, given.version, given.target, origin)
    if source() != origin:
        raise Refused("source identity moved while packaging the release")
    return {"schema": 1, "kind": "package", "complete": True, "repository": given.repository,
            "version": given.version, "target": given.target, "source": origin, "toolchain_pin": pin,
            "binaries": actual["binaries"], "archives": archives}


def toolchain_targets() -> list[str]:
    """Keep the pinned shelf's full target set, including targets used only by CI."""
    targets = json_value((ROOT / "pins/toolchain-targets.json").read_text())
    if not isinstance(targets, list):
        raise Refused("pins/toolchain-targets.json must be a bounded list of target triples")
    values = cast(list[object], targets)
    if not 1 <= len(values) <= MAX_TOOLCHAIN_TARGETS:
        raise Refused(f"pins/toolchain-targets.json must name 1..{MAX_TOOLCHAIN_TARGETS} targets")
    if not all(isinstance(value, str) and len(value) <= 128
               and re.fullmatch(r"[a-z0-9_]+(?:-[a-z0-9_]+)+", value) for value in values):
        raise Refused("pins/toolchain-targets.json must contain bounded target triple strings")
    checked = cast(list[str], values)
    if len(set(checked)) != len(checked) or not set(TARGETS).issubset(checked):
        raise Refused("pins/toolchain-targets.json must name each target once and include every native release target")
    return checked


def build(given: Build) -> dict[str, Any]:
    validate_release(given.repository, given.version, given.target)
    host = check_host(given.target)
    origin = source()
    cargo_home = outside_source(given.cargo_home)
    if cargo_home.exists() and not cargo_home.is_dir():
        raise Refused(f"Cargo cache path must be a directory: {cargo_home}")
    work = fresh(given.work)
    outside_source(given.out)
    target = outside_source(given.cargo_target)
    scripts = Path(given.scripts).resolve(strict=True)
    regular(scripts / "toolchain_cut", True)
    regular(scripts / "KEY")
    (work / "script-cache-key.txt").write_bytes((scripts / "KEY").read_bytes())
    tc = (ROOT / "pins/toolchain").read_text().strip()
    targets = toolchain_targets()
    # A restored scripts artifact does not initialize Cargo's cache. This build owns
    # that explicit directory; preserve existing downloaded crates when it is reused.
    cargo_home.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ)
    for name in tuple(env):
        if name in {"RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTC", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER",
                    "CARGO_BUILD_TARGET", "CARGO_INCREMENTAL"} or name.startswith(("CARGO_PROFILE_", "CARGO_TARGET_", "BLAZE_")):
            del env[name]
    llvm = work / "llvm"
    env.update(CARGO_HOME=str(cargo_home), CARGO_TARGET_DIR=str(target), CARGO_BUILD_JOBS=str(given.jobs),
               BLAZE_RELEASE=given.version, LLVM_SYS_231_PREFIX=str(llvm), RUST_BACKTRACE="0")
    if sys.platform == "darwin":
        env["MACOSX_DEPLOYMENT_TARGET"] = "15.0"
    run("fetch pinned LLVM", [sys.executable, str(ROOT / ".github/scripts/llvm.py"),
        json.dumps({"command": "fetch", "target": given.target, "dir": str(llvm)})],
        cwd=ROOT, env=env, log=work / "llvm.log", limit=900)
    run("fetch locked source dependencies", ["cargo", f"+{tc}", "fetch", "--locked", "--quiet"],
        cwd=ROOT, env=env, log=work / "fetch.log", limit=600)
    registries = sorted((cargo_home / "registry/cache").glob("index.crates.io-*"))
    if len(registries) != 1:
        raise Refused(f"canonical shelf needs exactly one crates.io cache; found {len(registries)}")
    shelf = work / "toolchain"
    cut: dict[str, object] = {"tree": str(ROOT), "targets": targets, "registry": str(registries[0]), "shelf": str(shelf),
           "write_pin": False, "check": False, "macro_side": True}
    for check in (False, True):
        cut["check"] = check
        run("verify canonical shelf" if check else "generate canonical shelf", [str(scripts / "toolchain_cut"), json.dumps(cut)],
            cwd=ROOT, env=env, log=work / ("shelf-verify.log" if check else "shelf-generate.log"), limit=900)
    argv = ["cargo", f"+{tc}", "build", "--release", "--locked", "--keep-going", "--bins", "--target", given.target,
            "-p", "blaze-cli", "-p", "blaze-launcher", "-p", "blaze-fact-shim", "-p", "blaze-dist-local", "-p", "blaze-serve",
            "--features", "blaze-cli/llvm"]
    run("build five LLVM-enabled release executables", argv, cwd=ROOT, env=env, log=work / "build.log", limit=5400)
    image_tests = None
    libcall_tests = None
    if given.target == "aarch64-apple-darwin":
        image_log = work / "image-path.log"
        output = run("native macOS executable identity controls", ["cargo", f"+{tc}", "test", "--color", "never",
            "--release", "--locked", "--target", given.target, "-p", "blaze-std", "--lib", "rt::image::tests::",
            "--", "--test-threads=1"], cwd=ROOT, env=env, log=image_log, limit=1800)
        image_tests = image_path_result(output, image_log)
        libcall_log = work / "llvm-libcall.log"
        output = run("native macOS LLVM synthesized libcall controls", ["cargo", f"+{tc}", "test", "--color", "never",
            "--release", "--locked", "--target", given.target, "-p", "blaze-emit", "--features", "llvm", "--lib",
            LLVM_LIBCALL_TESTS[0], "--", "--exact", "--test-threads=1", "--nocapture"],
            cwd=ROOT, env=env, log=libcall_log, limit=1800)
        libcall_tests = llvm_libcall_result(output, libcall_log)
    if source() != origin:
        raise Refused("source identity moved during release compilation")
    binaries = work / "binaries"
    binaries.mkdir()
    for name in BINARIES:
        built = target / given.target / "release" / name
        regular(built, True)
        shutil.copyfile(built, binaries / name)
        (binaries / name).chmod(0o755)
    write_json(binaries / "blaze-build.json", dist_build_identity.identity(binaries, True))
    output = run("check compiled release version", [str(binaries / "blaze"), "--version"],
                 cwd=ROOT, env=env, log=work / "version.log", limit=30)
    if output.strip() != f"blaze {given.version} ({tc})":
        raise Refused(f"compiled release version differs from its requested version: {output!r}")
    receipt = package(Package("package", given.repository, given.version, given.target, str(binaries), str(shelf), given.out))
    llvm_pin = json_value((ROOT / "pins/llvm.json").read_text())
    build_info: dict[str, object] = {"profile": "release", "features": ["blaze-cli/llvm"],
                                   "rust_toolchain": tc, "llvm_sha256": llvm_pin["targets"][given.target]["sha256"]}
    if image_tests is not None:
        build_info["image_path_tests"] = image_tests
    if libcall_tests is not None:
        build_info["llvm_libcall_tests"] = libcall_tests
    receipt.update(kind="build", version_output=output.strip(), build=build_info, host=host)
    write_json(Path(given.out) / f"build-{given.target}.json", receipt)
    return receipt


def installed_files(home: Path, cargo_home: Path, manifest: ReleaseManifest) -> dict[str, str]:
    observed: dict[str, str] = {}
    for name, row in manifest["files"].items():
        if name in BINARIES:
            path = cargo_home / "bin" / name
            if not path.is_file() or not os.access(path, os.X_OK):
                raise Refused(f"installed release binary is missing or nonexecutable: {path}")
        elif name.startswith("toolchain/"):
            path = home / ".blaze/v2" / name
            regular(path)
        else:
            continue
        observed[name] = digest(path)
        if observed[name] != row["sha256"]:
            raise Refused(f"installed release bytes differ from the archive: {path}")
    return observed


def smoke(given: Smoke) -> dict[str, Any]:
    host = check_host(given.target)
    origin = source()
    archive = Path(given.archive).resolve(strict=True)
    manifest = verify_archive(archive, given.repository, given.version, given.target, origin)
    work = fresh(given.work)
    scripts = Path(given.scripts).resolve(strict=True)
    regular(scripts / "smoke", True)
    receipt: dict[str, Any] = {"schema": 1, "kind": "smoke", "complete": False,
        "repository": given.repository, "version": given.version, "target": given.target, "source": origin,
        "toolchain_pin": manifest["toolchain_pin"], "binaries": {name: manifest["files"][name]["sha256"] for name in BINARIES},
        "archive": {"name": archive.name, "sha256": digest(archive)}, "host": host}
    home, cargo_home = work / "home", work / "home/.cargo"
    home.mkdir()
    path = os.pathsep.join(dict.fromkeys((str(Path(sys.executable).parent), "/usr/bin", "/bin", "/usr/sbin", "/sbin")))
    env = {"HOME": str(home), "CARGO_HOME": str(cargo_home), "PATH": path, "TERM": "dumb", "LANG": "C.UTF-8",
           "RUST_BACKTRACE": "0", "BLAZE_REPO": given.repository, "BLAZE_ARCHIVE": str(archive)}
    try:
        for tool in ("cargo", "rustc", "rustup"):
            if shutil.which(tool, path=path):
                raise Refused(f"clean installer smoke PATH unexpectedly contains {tool}")
        run("install complete local release into a fresh home", ["sh", str(ROOT / "site/install.sh"), "--version", given.version],
            cwd=work, env=env, log=work / "install.log",
            limit=INSTALL_FILES_SECONDS + INSTALL_PREFLIGHT_SECONDS + INSTALL_PREFLIGHT_REAP_SECONDS)
        before = installed_files(home, cargo_home, manifest)
        blaze = cargo_home / "bin/blaze"
        output = run("installed version", [str(blaze), "--version"], cwd=work, env=env, log=work / "version.log", limit=30)
        tc = (ROOT / "pins/toolchain").read_text().strip()
        if output.strip() != f"blaze {given.version} ({tc})":
            raise Refused(f"installed release version differs from its requested version: {output!r}")
        receipt["version_output"] = output.strip()
        run("canonical fresh-home run/edit/check/test smoke", [str(scripts / "smoke"),
            json.dumps({"blaze": str(blaze), "work": str(work / "canonical"), "tree": str(ROOT)})],
            cwd=ROOT, env=env, log=work / "canonical.log", limit=600)
        quote = (work / "canonical/quote.txt").read_text()
        run("verify canonical quote", [str(scripts / "smoke"), json.dumps({"verify": {"quote": quote, "tree": origin["tree"]}})],
            cwd=ROOT, env=env, log=work / "canonical-verify.log", limit=30)
        if f"\nbinary {manifest['files']['blaze']['sha256']}\n" not in quote:
            raise Refused("canonical quote does not name the installed release executable")
        receipt["quote"] = quote
        project = work / "export"
        shutil.copytree(ROOT / "harness/blaze_cli/hello", project)
        executable = work / "hello-release"
        run("LLVM release export from installed archive", [str(blaze), "export", "--release", "-p", "source-hello", "-o", str(executable)],
            cwd=project, env=env, log=work / "export.log", limit=300)
        regular(executable, True)
        exported = run("execute standalone release export", [str(executable)], cwd=work, env=env,
                       log=work / "standalone.log", limit=30)
        if exported != "hello from source: 1\n":
            raise Refused(f"release export produced wrong output: {exported!r}")
        receipt["release_export"] = {"sha256": digest(executable), "stdout": exported}
        if installed_files(home, cargo_home, manifest) != before or source() != origin:
            raise Refused("installed release or source identity moved during smoke")
        verify_archive(archive, given.repository, given.version, given.target, origin)
        receipt["complete"] = True
        return receipt
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        receipt["error"] = str(error)
        raise
    finally:
        write_json(work / "receipt.json", receipt)


def main() -> None:
    if len(sys.argv) != 2:
        raise Refused("usage: install_archive.py CONFIG (one typed JSON object)")
    given = load(sys.argv[1])
    if isinstance(given, Build):
        result = build(given)
    elif isinstance(given, Package):
        result = package(given)
    elif isinstance(given, Smoke):
        result = smoke(given)
    else:
        result = verify_archive(Path(given.archive), given.repository, given.version, given.target, source())
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.SubprocessError, tarfile.TarError, lzma.LZMAError) as error:
        sys.exit(f"release package: {error}")
