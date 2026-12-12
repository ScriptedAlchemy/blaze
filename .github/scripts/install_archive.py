#!/usr/bin/env python3
"""Package and exercise the exact native release, from one typed JSON input.

The release executables are built by `release-build.sh` with a release blaze.
`package` takes repository, version, target, binaries, shelf and out. Supply scripts
to bind the target smoke driver and verified bootstrap identity in a build receipt.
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
MAX_MEMBERS = 4096
MAX_ARCHIVE_BYTES = 2 * 1024**3
MAX_MEMBER_BYTES = 2 * 1024**3
MAX_TOTAL_BYTES = 12 * 1024**3
MAX_METADATA_BYTES = 2 * 1024**2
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
class Package:
    command: Literal["package"]
    repository: str
    version: str
    target: str
    binaries: str
    shelf: str
    out: str
    scripts: str | None = None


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


Request = Package | Verify | Smoke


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
    kinds = {"package": Package, "verify": Verify, "smoke": Smoke}
    command = raw.get("command")
    kind = kinds.get(command) if isinstance(command, str) else None
    if kind is None:
        raise Refused("command must be package, verify or smoke")
    given = typed_input.parse(kind, json.dumps(raw), __file__)
    validate_release(given.repository, given.version, given.target)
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
    diagnostics = log.with_suffix(".stderr.log")
    with log.open("wb") as output, diagnostics.open("wb") as errors:
        child = subprocess.Popen(argv, cwd=cwd, env=env, stdout=output, stderr=errors,
                                 start_new_session=True)
        try:
            status = child.wait(timeout=limit)
        except subprocess.TimeoutExpired as error:
            os.killpg(child.pid, signal.SIGKILL)
            child.wait(timeout=30)
            raise Refused(f"{step} exceeded {limit}s; process group stopped; evidence: {log}") from error
    if status:
        tail = ""
        for file in (log, diagnostics):
            with file.open("rb") as stream:
                stream.seek(max(0, file.stat().st_size - 3000))
                tail += stream.read().decode(errors="replace")
        raise Refused(f"{step} exited {status}; evidence: {log}\n{tail}")
    return log.read_text()


def file_row(path: Path, mode: int) -> FileRecord:
    regular(path)
    return {"sha256": digest(path), "size": path.stat().st_size, "mode": mode}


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
    result: dict[str, Any] = {"schema": 1, "kind": "package", "complete": True, "repository": given.repository,
                              "version": given.version, "target": given.target, "source": origin, "toolchain_pin": pin,
                              "binaries": actual["binaries"], "archives": archives}
    if given.scripts is not None:
        driver = Path(given.scripts) / "smoke"
        regular(driver, True)
        with driver.open("rb") as stream:
            binary_target(stream.read(64), "smoke", given.target)
        bootstrap = json_value((ROOT / ".github/blaze-bootstrap.json").read_text())
        builder = "aarch64-unknown-linux-gnu"
        if (os.getenv("BLAZE_BOOTSTRAP_VERSION") != bootstrap["version"]
                or os.getenv("BLAZE_BOOTSTRAP_SHA256") != bootstrap["targets"][builder]["sha256"]):
            raise Refused("installed bootstrap identity differs from the source pin")
        build: dict[str, Any] = {**result, "kind": "build", "contract": "blaze-bootstrap-aot-v1",
                 "host": check_host(builder), "smoke_driver": digest(driver),
                 "bootstrap": {"version": bootstrap["version"], "sha256": bootstrap["targets"][builder]["sha256"]},
                 "build": {"profile": "aot-experimental", "backend": "blaze-native", "features": []}}
        write_json(out / f"build-{given.target}.json", build)
    return result


def installed_files(home: Path, cargo_home: Path, manifest: ReleaseManifest) -> dict[str, str]:
    observed: dict[str, str] = {}
    for name, row in manifest["files"].items():
        if name in BINARIES:
            path = cargo_home / "bin" / name
            if not path.is_file() or not os.access(path, os.X_OK):
                raise Refused(f"installed release binary is missing or nonexecutable: {path}")
        elif name.startswith("toolchain/"):
            path = home / ".blaze" / name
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
    driver = scripts / "smoke"
    regular(driver, True)
    build_path = archive.with_name(f"build-{given.target}.json")
    regular(build_path)
    if build_path.stat().st_size > MAX_METADATA_BYTES:
        raise Refused("oversized build receipt")
    build = json_value(build_path.read_text())
    receipt: dict[str, Any] = {"schema": 1, "kind": "smoke", "complete": False,
        "contract": "blaze-bootstrap-aot-v1", "smoke_driver": digest(driver),
        "repository": given.repository, "version": given.version, "target": given.target, "source": origin,
        "toolchain_pin": manifest["toolchain_pin"], "binaries": {name: manifest["files"][name]["sha256"] for name in BINARIES},
        "archive": {"name": archive.name, "sha256": digest(archive)}, "host": host}
    home, cargo_home = work / "home", work / "home/.cargo"
    home.mkdir()
    path = os.pathsep.join(dict.fromkeys((str(Path(sys.executable).parent), "/usr/bin", "/bin", "/usr/sbin", "/sbin")))
    env = {"HOME": str(home), "CARGO_HOME": str(cargo_home), "PATH": path, "TERM": "dumb", "LANG": "C.UTF-8",
           "RUST_BACKTRACE": "0", "BLAZE_REPO": given.repository, "BLAZE_ARCHIVE": str(archive)}
    try:
        if (build.get("kind") != "build" or build.get("complete") is not True
                or any(build.get(key) != receipt[key] for key in (
                    "schema", "contract", "repository", "version", "target", "source", "toolchain_pin", "binaries", "smoke_driver"))
                or build.get("archives", {}).get(archive.name) != receipt["archive"]["sha256"]):
            raise Refused("archive or smoke driver differs from the target build receipt")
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
        if not re.fullmatch(rf"blaze {re.escape(given.version)} \(src-[0-9a-f]{{8}}, {re.escape(tc)}\)\n", output):
            raise Refused(f"installed release version differs from its requested version: {output!r}")
        receipt["version_output"] = output.strip()
        host_output = run("installed host check", [str(blaze), "host-check"],
                          cwd=work, env=env, log=work / "host-check.log", limit=INSTALL_PREFLIGHT_SECONDS)
        if host_output != "blaze host-check ok\n":
            raise Refused(f"installed host check produced wrong output: {host_output!r}")
        receipt["host_check"] = host_output.strip()
        hello = work / "hello"
        (hello / "src").mkdir(parents=True)
        for name in ("Cargo.toml", "Cargo.lock"):
            shutil.copyfile(ROOT / "harness/versus/hello" / name, hello / name)
        (hello / "src/main.rs").write_text('fn main() { println!("blaze-release-smoke-ok"); }\n')
        hello_output = run("installed offline hello", [str(blaze), "run", "-q", "--offline"],
                           cwd=hello, env=env, log=work / "hello.log", limit=180)
        if hello_output != "blaze-release-smoke-ok\n":
            raise Refused(f"installed offline hello produced wrong output: {hello_output!r}")
        receipt["hello_output"] = hello_output.strip()
        run("canonical fresh-home run/edit/check/test smoke", [str(driver),
            json.dumps({"blaze": str(blaze), "work": str(work / "canonical"), "tree": str(ROOT)})],
            cwd=ROOT, env=env, log=work / "canonical.log", limit=600)
        quote = (work / "canonical/quote.txt").read_text()
        verify = {"quote": quote, "tree": origin["tree"], "binary": manifest["files"]["blaze"]["sha256"]}
        verdict = run("verify canonical quote", [str(driver), json.dumps({"verify": verify})],
                      cwd=ROOT, env=env, log=work / "canonical-verify.log", limit=30)
        if verdict != "ok\n":
            raise Refused(f"canonical verifier did not confirm the installed binary: {verdict!r}")
        receipt["quote"] = quote
        project = work / "export"
        shutil.copytree(ROOT / "harness/blaze_cli/hello", project)
        executable = work / "hello-release"
        run("release export from installed archive", [str(blaze), "export", "--aot-experimental", "-p", "source-hello", "-o", str(executable)],
            cwd=project, env=env, log=work / "export.log", limit=300)
        regular(executable, True)
        exported = run("execute standalone release export", [str(executable)], cwd=work, env=env,
                       log=work / "standalone.log", limit=30)
        if exported != "hello from source: 1\n":
            raise Refused(f"release export produced wrong output: {exported!r}")
        receipt["release_export"] = {"sha256": digest(executable), "stdout": exported}
        if installed_files(home, cargo_home, manifest) != before or source() != origin or digest(driver) != receipt["smoke_driver"]:
            raise Refused("installed release, smoke driver or source identity moved during smoke")
        verify_archive(archive, given.repository, given.version, given.target, origin)
        if digest(archive) != receipt["archive"]["sha256"]:
            raise Refused("release archive changed during smoke")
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
    if isinstance(given, Package):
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
