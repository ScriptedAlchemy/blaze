#!/bin/sh
# Install a verified, complete Blaze release without Rust or Cargo.
# Requires Python 3.9+, and curl when downloading rather than using BLAZE_ARCHIVE.
#   sh install.sh --channel stable
#   sh install.sh --version 0.20261129.1
# BLAZE_REPO selects owner/repository (default ScriptedAlchemy/blaze).
# BLAZE_RELEASES overrides the HTTPS releases/download base, preserving its layout.
# BLAZE_ARCHIVE selects a local archive with an adjacent .sha256 checksum file.
set -eu
command -v python3 >/dev/null 2>&1 || {
    printf '%s\n' 'error: installing Blaze requires Python 3.9 or newer; no Rust installation is needed.' >&2
    exit 1
}
exec python3 - "$@" <<'BLAZE_INSTALL_PY'
from __future__ import annotations

import argparse
from contextlib import ExitStack
from dataclasses import dataclass
import fcntl
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
from urllib.parse import urlsplit


PROGRAMS = ("blaze", "blaze-launcher", "blaze-fact-shim", "blaze-dist-local", "blaze-serve")
HOME_SHELF = ".blaze/toolchain"
FIXED = set(PROGRAMS) | {"blaze-build.json", "VERSION", "LICENSE-APACHE", "LICENSE-MIT", "README.md"}
META = {"release.json", "SHA256SUMS"}
HEX = re.compile(r"[0-9a-f]{64}\Z")
VERSION = re.compile(r"[0-9]+\.[0-9]+\.[0-9]+\Z")
MAX_ARCHIVE = 2 * 1024 ** 3
MAX_UNPACKED = 12 * 1024 ** 3
MAX_FILE = 2 * 1024 ** 3
MAX_MEMBERS = 4096
MAX_METADATA = 2 * 1024 ** 2
# The native command exercises bounded waits without compiling or starting helpers.
PREFLIGHT_SECONDS = 10
PREFLIGHT_REAP_SECONDS = 30
PREFLIGHT_OUTPUT = b"blaze host-check ok\n"


class Refused(ValueError):
    pass


@dataclass(frozen=True)
class Options:
    repository: str
    base: str
    version: str
    channel: str
    archive: str
    archive_sha256: str
    home: Path
    cargo_home: Path
    verbose: bool


def options(args, env):
    parser = argparse.ArgumentParser(description="Install Blaze and its matching toolchain shelf; Python 3.9+ and curl are required, Rust is not.")
    parser.add_argument("--version", default=env.get("BLAZE_VERSION", ""))
    parser.add_argument("--channel", default=env.get("BLAZE_CHANNEL", "stable"))
    parser.add_argument("--repo", default=env.get("BLAZE_REPO", "ScriptedAlchemy/blaze"))
    parser.add_argument("--archive", default=env.get("BLAZE_ARCHIVE", ""))
    parser.add_argument("--verbose", "-v", action="store_true")
    parser.add_argument("--yes", "-y", action="store_true", help="accepted; installation never prompts")
    parser.add_argument("--no-toolchain", action="store_true", help=argparse.SUPPRESS)
    given = parser.parse_args(args)
    if given.no_toolchain or env.get("BLAZE_NO_TOOLCHAIN") not in (None, "", "0"):
        raise Refused("--no-toolchain/BLAZE_NO_TOOLCHAIN is no longer supported: this compiler requires the matching shelf bundled with its release")
    version = given.version
    channel = given.channel or "stable"
    if version in ("stable", "canary"):
        channel, version = version, ""
    if channel not in ("stable", "canary"):
        raise Refused("Blaze has no channel " + channel + "; choose stable or canary")
    if version.startswith("v"):
        version = version[1:]
    if version and (len(version) > 80 or not VERSION.fullmatch(version)):
        raise Refused("invalid release version: " + repr(version))
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,99}/[A-Za-z0-9][A-Za-z0-9_.-]{0,99}", given.repo):
        raise Refused("BLAZE_REPO/--repo must name owner/repository")
    base = env.get("BLAZE_RELEASES", "https://github.com/" + given.repo + "/releases/download").rstrip("/")
    url = urlsplit(base)
    if url.scheme != "https" or not url.hostname or url.username or url.password or url.query or url.fragment or any(c.isspace() for c in base):
        raise Refused("BLAZE_RELEASES is not an https:// address without credentials, query or fragment: " + base)
    digest = env.get("BLAZE_ARCHIVE_SHA256", "")
    if digest and not HEX.fullmatch(digest):
        raise Refused("BLAZE_ARCHIVE_SHA256 must be 64 lowercase hexadecimal digits")
    if digest and not given.archive:
        raise Refused("BLAZE_ARCHIVE_SHA256 requires BLAZE_ARCHIVE or --archive")
    home = env.get("HOME", "")
    cargo = env.get("CARGO_HOME", str(Path(home) / ".cargo"))
    if not home or not Path(home).is_absolute() or not Path(cargo).is_absolute():
        raise Refused("HOME and CARGO_HOME must be absolute installation paths")
    return Options(given.repo, base, version, channel, given.archive, digest, Path(home), Path(cargo), given.verbose)


def host_target():
    def read(*args):
        return subprocess.check_output(args, text=True, timeout=10, stderr=subprocess.DEVNULL).strip()
    system, machine = read("uname", "-s"), read("uname", "-m")
    if system == "Darwin" and machine == "x86_64":
        translated = subprocess.run(["sysctl", "-n", "sysctl.proc_translated"], text=True, capture_output=True, timeout=10)
        if translated.returncode == 0 and translated.stdout.strip() == "1":
            machine = "arm64"
    targets = {("Darwin", "arm64"): "aarch64-apple-darwin", ("Darwin", "aarch64"): "aarch64-apple-darwin",
               ("Linux", "aarch64"): "aarch64-unknown-linux-gnu", ("Linux", "arm64"): "aarch64-unknown-linux-gnu"}
    target = targets.get((system, machine))
    if target is None:
        raise Refused("no Blaze release target for " + system + " " + machine
                      + "; native run, test and export require ARM64 Linux or ARM64 macOS")
    if system == "Linux":
        libc = read("getconf", "GNU_LIBC_VERSION")
        match = re.fullmatch(r"glibc ([0-9]+)\.([0-9]+)", libc)
        if match is None or (int(match[1]), int(match[2])) < (2, 35):
            raise Refused("Linux releases require glibc 2.35 or newer; this system reports " + repr(libc))
        release, version = read("uname", "-r"), read("uname", "-v")
        numbered = re.fullmatch(r"([0-9]+)\.([0-9]+)(?:\.[0-9]+)?(?:[-+][A-Za-z0-9._+-]+)?", release)
        prerelease = "-rc" in release.lower() or re.search(r"rc[0-9]+", release, re.IGNORECASE) is not None
        stable = numbered is not None and (int(numbered[1]), int(numbered[2])) >= (7, 3) and not prerelease
        backport = release == "7.0.0-1020-azure" and version.startswith("#21~24.04.2-Ubuntu ")
        if not (stable or backport):
            raise Refused("Linux runtime requires stable Linux 7.3+ or the source-verified Ubuntu kernel "
                          "7.0.0-1020-azure (#21~24.04.2-Ubuntu); detected release " + repr(release)
                          + ", version " + repr(version) + ". See https://github.com/ScriptedAlchemy/blaze/blob/main/docs/install.md#what-you-need")
    elif system == "Darwin":
        release = read("sw_vers", "-productVersion")
        if not re.fullmatch(r"[0-9]+(?:\.[0-9]+){0,2}", release) or int(release.split(".")[0]) < 15:
            raise Refused("macOS releases require macOS 15 or newer; this system reports " + repr(release))
    return target


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as file:
        for part in iter(lambda: file.read(1024 * 1024), b""):
            digest.update(part)
    return digest.hexdigest()


def checksums(text):
    rows = {}
    for line in text.splitlines():
        match = re.fullmatch(r"([0-9a-f]{64}) [ *]([^\r\n]+)", line)
        if not match or match[2] in rows:
            raise Refused("malformed or duplicate SHA256SUMS entry: " + repr(line))
        rows[match[2]] = match[1]
    if not rows:
        raise Refused("empty SHA256SUMS")
    return rows


def fetch(url, destination, limit):
    if shutil.which("curl") is None:
        raise Refused("downloading Blaze needs curl; a verified BLAZE_ARCHIVE works without network access")
    result = subprocess.run(["curl", "--proto", "=https", "--proto-redir", "=https", "--tlsv1.2", "-fsSL",
                             "--connect-timeout", "15", "--max-time", "300", "--max-filesize", str(limit),
                             "-o", str(destination), url], text=True, capture_output=True, timeout=310)
    if result.returncode:
        raise Refused("download failed for " + url + ": " + result.stderr.strip())
    if not destination.is_file() or destination.stat().st_size > limit:
        raise Refused("download exceeds its size limit: " + url)


def download(given, target, temporary):
    version = given.version
    archive = temporary / "release.tar"
    if given.archive:
        source = Path(given.archive)
        if not source.is_file() or source.stat().st_size > MAX_ARCHIVE:
            raise Refused("BLAZE_ARCHIVE is absent or exceeds 2 GiB: " + str(source))
        wanted = given.archive_sha256
        if not wanted:
            sidecar = Path(str(source) + ".sha256")
            if not sidecar.is_file() or sidecar.stat().st_size > MAX_METADATA:
                raise Refused("local archive needs its adjacent .sha256 file or BLAZE_ARCHIVE_SHA256: " + str(source))
            rows = checksums(sidecar.read_text())
            if set(rows) != {source.name}:
                raise Refused("local archive checksum must name exactly " + source.name)
            wanted = rows[source.name]
        shutil.copyfile(source, archive)
    else:
        if not version:
            pointer = temporary / "channel"
            fetch(given.base + "/channels/" + given.channel, pointer, 1024)
            text = pointer.read_text()
            if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+\r?\n?", text) or len(text) > 82:
                raise Refused("the " + given.channel + " channel does not name one release version")
            version = text.strip()
        base = given.base + "/v" + version
        listing = temporary / "SHA256SUMS"
        fetch(base + "/SHA256SUMS", listing, MAX_METADATA)
        rows = checksums(listing.read_text())
        asset = "blaze-v" + version + "-" + target + ".tar.gz"
        if asset not in rows:
            raise Refused("release v" + version + " has no build for " + target)
        wanted = rows[asset]
        fetch(base + "/" + asset, archive, MAX_ARCHIVE)
    actual = sha256(archive)
    if actual != wanted:
        raise Refused("archive SHA256 mismatch: expected " + wanted + ", received " + actual)
    return archive, actual, version


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise Refused("duplicate JSON field: " + key)
        result[key] = value
    return result


def unpack(archive, destination, given, target, version):
    with tarfile.open(archive, "r:*") as tar:
        files, seen = {}, set()
        root, total = None, 0
        for count, item in enumerate(tar, 1):
            if count > MAX_MEMBERS:
                raise Refused("release archive has too many entries")
            name = item.name.rstrip("/") if item.isdir() else item.name
            path = PurePosixPath(name)
            if not name or name.startswith("/") or "\\" in name or any(c.isspace() or ord(c) < 32 for c in name) or any(p in ("", ".", "..") for p in name.split("/")):
                raise Refused("unsafe archive path: " + repr(item.name))
            if name in seen:
                raise Refused("duplicate archive path: " + name)
            seen.add(name)
            if root is None:
                root = path.parts[0]
            if path.parts[0] != root:
                raise Refused("release archive must contain exactly one root directory")
            if item.isdir():
                if len(path.parts) > 2 or (len(path.parts) == 2 and path.parts[1] != "toolchain"):
                    raise Refused("unexpected archive directory: " + name)
                continue
            if not item.isfile() or item.issparse() or item.mode & 0o7000:
                raise Refused("release archive allows only regular files and directories: " + name)
            if len(path.parts) < 2 or item.size <= 0 or item.size > MAX_FILE:
                raise Refused("invalid archive file or size: " + name)
            relative = "/".join(path.parts[1:])
            if relative not in FIXED | META and not re.fullmatch(r"toolchain/[0-9a-f]{64}", relative):
                raise Refused("unexpected release file: " + relative)
            total += item.size
            if total > MAX_UNPACKED:
                raise Refused("release archive expands past 12 GiB")
            files[relative] = item
        if not (FIXED | META).issubset(files):
            raise Refused("incomplete release archive; missing " + ", ".join(sorted((FIXED | META) - set(files))))

        def metadata(name):
            item = files[name]
            if item.size > MAX_METADATA:
                raise Refused("release metadata is too large: " + name)
            with tar.extractfile(item) as file:
                return file.read()

        raw_manifest = metadata("release.json")
        manifest = json.loads(raw_manifest, object_pairs_hook=unique_object)
        fields = {"schema", "repository", "version", "target", "source", "toolchain_pin", "files"}
        if not isinstance(manifest, dict) or set(manifest) != fields or type(manifest["schema"]) is not int or manifest["schema"] != 1:
            raise Refused("unsupported or malformed release.json schema")
        if not isinstance(manifest["repository"], str) or manifest["repository"].lower() != given.repository.lower():
            raise Refused("release repository differs from " + given.repository)
        resolved = manifest["version"]
        if not isinstance(resolved, str) or len(resolved) > 80 or not VERSION.fullmatch(resolved) or (version and version != resolved):
            raise Refused("release version does not match the requested version")
        if manifest["target"] != target or root != "blaze-v" + resolved + "-" + target:
            raise Refused("release target or archive root does not match " + target)
        source = manifest["source"]
        if not isinstance(source, dict) or set(source) != {"commit", "tree"} or any(not isinstance(v, str) or not re.fullmatch(r"[0-9a-f]{40}", v) for v in source.values()):
            raise Refused("release source provenance must name an exact commit and tree")
        pin = manifest["toolchain_pin"]
        shelf = {name for name in files if name.startswith("toolchain/")}
        if not isinstance(pin, str) or not HEX.fullmatch(pin) or "toolchain/" + pin not in shelf or len(shelf) < 2:
            raise Refused("release is missing its pinned toolchain manifest or packs")
        inventory = manifest["files"]
        if not isinstance(inventory, dict) or set(inventory) != set(files) - META:
            raise Refused("release.json inventory differs from the archive")
        summed = checksums(metadata("SHA256SUMS").decode("ascii"))
        if set(summed) != set(files) - {"SHA256SUMS"} or summed.get("release.json") != hashlib.sha256(raw_manifest).hexdigest():
            raise Refused("release SHA256SUMS does not bind its exact inventory and manifest")
        identity = json.loads(metadata("blaze-build.json"), object_pairs_hook=unique_object)
        if not isinstance(identity, dict) or set(identity) != {"schema", "source", "binaries"} or type(identity["schema"]) is not int or identity["schema"] != 2 or identity["source"] != source:
            raise Refused("original compiler provenance differs from release source")
        if not isinstance(identity["binaries"], dict) or set(identity["binaries"]) != set(PROGRAMS):
            raise Refused("original compiler provenance must bind all five executables")
        if metadata("VERSION") != (resolved + "\n").encode("ascii"):
            raise Refused("VERSION differs from release.json")
        destination.mkdir(mode=0o700)
        for name, item in files.items():
            mode = 0o755 if name in PROGRAMS else 0o644
            if name not in META:
                row = inventory[name]
                if not isinstance(row, dict) or set(row) != {"sha256", "size", "mode"} or not isinstance(row["sha256"], str) or not HEX.fullmatch(row["sha256"]):
                    raise Refused("malformed inventory record for " + name)
                if type(row["size"]) is not int or row["size"] != item.size or type(row["mode"]) is not int or row["mode"] != mode or item.mode & 0o7777 != mode:
                    raise Refused("release size or mode differs for " + name)
                if summed[name] != row["sha256"] or (name in PROGRAMS and identity["binaries"][name] != row["sha256"]):
                    raise Refused("release checksum or compiler provenance differs for " + name)
            output = destination / name
            output.parent.mkdir(parents=True, exist_ok=True)
            with tar.extractfile(item) as incoming, output.open("xb") as outgoing:
                shutil.copyfileobj(incoming, outgoing, 1024 * 1024)
            if name != "SHA256SUMS" and sha256(output) != summed[name]:
                raise Refused("release payload SHA256 mismatch: " + name)
            output.chmod(mode)
    return manifest


def lock(stack, directory):
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / ".blaze-install.lock"
    if path.is_symlink():
        raise Refused("installer lock is a symlink: " + str(path))
    file = stack.enter_context(path.open("a+b"))
    try:
        fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError as error:
        raise Refused("another installer holds " + str(path)) from error


def preflight(destination):
    """Exercise actual native waits before any installed executable changes."""
    work = Path(tempfile.mkdtemp(prefix="blaze-host-check-"))
    reaped = True
    try:
        native_bin = work / "bin"
        native_bin.mkdir()
        # No home, toolchain, user configuration, sandbox marker, or external
        # compiler enters this check. The command creates no child processes.
        env = {"PATH": str(native_bin), "TERM": "dumb", "LANG": "C.UTF-8", "RUST_BACKTRACE": "0"}
        stdout, stderr = work / "stdout.log", work / "stderr.log"

        def diagnostics():
            def tail(path):
                with path.open("rb") as stream:
                    stream.seek(max(0, path.stat().st_size - 6000))
                    return stream.read(6000).decode(errors="replace")
            return "\nstdout:\n" + tail(stdout) + "\nstderr:\n" + tail(stderr)

        print("Checking this host with the verified Blaze release before activation...", flush=True)
        with stdout.open("wb") as out, stderr.open("wb") as err:
            # Defer installer interrupts until this process has an owned child and
            # the cleanup handler is active. An interrupt inside Popen's return
            # boundary must not lose the only handle to the native probe.
            launch_mask = signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT, signal.SIGTERM})
            try:
                child = subprocess.Popen([str(destination / "blaze"), "host-check"], cwd=work, env=env,
                                         stdin=subprocess.DEVNULL, stdout=out, stderr=err, start_new_session=True)
            except BaseException:
                signal.pthread_sigmask(signal.SIG_SETMASK, launch_mask)
                raise
            reaped, failure = False, None
            try:
                signal.pthread_sigmask(signal.SIG_SETMASK, launch_mask)
                status = child.wait(timeout=PREFLIGHT_SECONDS)
                reaped = True
            except BaseException as error:
                failure = error
                old_mask = signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT, signal.SIGTERM})
                try:
                    try:
                        os.killpg(child.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    status = child.wait(timeout=PREFLIGHT_REAP_SECONDS)
                    reaped = True
                except BaseException as cleanup_error:
                    raise Refused("Blaze host preflight could not stop and reap its process group; evidence retained at "
                                  + str(work) + ": " + str(cleanup_error) + diagnostics()) from cleanup_error
                finally:
                    signal.pthread_sigmask(signal.SIG_SETMASK, old_mask)
        reason = None
        if isinstance(failure, subprocess.TimeoutExpired):
            reason = "exceeded " + str(PREFLIGHT_SECONDS) + "s"
        elif failure is not None:
            reason = "was interrupted: " + str(failure)
        elif status != 0:
            reason = "exited " + str(status)
        elif stdout.stat().st_size != len(PREFLIGHT_OUTPUT) or stdout.read_bytes() != PREFLIGHT_OUTPUT:
            reason = "produced unexpected output"
        if reason is not None:
            raise Refused("Blaze host preflight " + reason + "; the current installation was not activated." + diagnostics()) from failure
    finally:
        if reaped:
            shutil.rmtree(work)


def install(bundle, manifest, given, archive_digest):
    bin_dir = given.cargo_home / "bin"
    library = given.cargo_home / "lib/blaze"
    shelf = given.home / HOME_SHELF
    with ExitStack() as stack:
        lock(stack, given.cargo_home)
        lock(stack, given.home / ".blaze")
        bin_dir.mkdir(parents=True, exist_ok=True)
        releases = library / "releases"
        releases.mkdir(parents=True, exist_ok=True)
        if shelf.is_symlink():
            raise Refused("toolchain shelf is a symlink: " + str(shelf))
        shelf.mkdir(parents=True, exist_ok=True)
        destination = releases / ("v" + manifest["version"] + "-" + manifest["target"] + "-" + archive_digest)
        current = library / "current"
        if current.exists() and not current.is_symlink():
            raise Refused("release selector must be a symlink: " + str(current))
        previous = os.readlink(current) if current.is_symlink() else None
        selector_target = os.path.relpath(destination, library)
        with tempfile.TemporaryDirectory(prefix=".blaze-stage-", dir=str(releases)) as staging:
            stage = Path(staging)
            # Keep old executables if rollback itself is refused by the filesystem.
            backup = Path(tempfile.mkdtemp(prefix=".blaze-bin-", dir=str(bin_dir)))
            added_shelf, changed, new_release = [], [], False
            try:
                if destination.exists() or destination.is_symlink():
                    if destination.is_symlink() or not destination.is_dir():
                        raise Refused("stored release is not a directory: " + str(destination))
                    expected = set(manifest["files"]) | META
                    actual = set()
                    for file in destination.rglob("*"):
                        name = file.relative_to(destination).as_posix()
                        if file.is_symlink() or (file.is_dir() and name != "toolchain"):
                            raise Refused("stored immutable release has an unsafe path: " + str(file))
                        if not file.is_dir():
                            actual.add(name)
                    if actual != expected:
                        raise Refused("stored immutable release inventory differs: " + str(destination))
                    for name in expected:
                        file = destination / name
                        if not file.is_file() or file.stat().st_mode & 0o7777 != (bundle / name).stat().st_mode & 0o7777 or sha256(file) != sha256(bundle / name):
                            raise Refused("stored immutable release differs: " + str(file))
                else:
                    shutil.copytree(bundle, stage / "release")
                    # Record intent before each mutation, so an interruption immediately
                    # after its syscall still has enough information to roll back.
                    new_release = True
                    os.replace(stage / "release", destination)
                preflight(destination)
                for path in sorted((bundle / "toolchain").iterdir()):
                    target = shelf / path.name
                    if target.exists() or target.is_symlink():
                        if target.is_symlink() or not target.is_file() or sha256(target) != manifest["files"]["toolchain/" + path.name]["sha256"]:
                            raise Refused("existing toolchain record differs: " + str(target))
                    else:
                        # Exclusive hard-link insertion never overwrites a record already in use.
                        with tempfile.NamedTemporaryFile(prefix=".blaze-record-", dir=str(shelf), delete=False) as file:
                            pending = Path(file.name)
                            try:
                                with path.open("rb") as incoming:
                                    shutil.copyfileobj(incoming, file, 1024 * 1024)
                                file.flush()
                                os.fchmod(file.fileno(), 0o644)
                                os.fsync(file.fileno())
                                inode = os.fstat(file.fileno())
                                added_shelf.append((target, (inode.st_dev, inode.st_ino)))
                                os.link(pending, target)
                            finally:
                                pending.unlink()
                for name in PROGRAMS:
                    target = bin_dir / name
                    link = os.path.relpath(current / name, bin_dir)
                    if target.is_symlink() and os.readlink(target) == link:
                        continue
                    if target.exists() and not target.is_file() and not target.is_symlink():
                        raise Refused("cannot replace non-file executable path: " + str(target))
                    staged = backup / (name + ".new")
                    staged.symlink_to(link)
                    old = backup / name
                    had_old = target.exists() or target.is_symlink()
                    changed.append((target, old, had_old))
                    if had_old:
                        os.replace(target, old)
                    os.replace(staged, target)
                selector = stage / "current"
                selector.symlink_to(selector_target)
                # Existing installations switch all five executable links together here.
                os.replace(selector, current)
            except BaseException as error:
                failures = []
                # Finish restoration before handling a second interrupt. No download or
                # long-running subprocess occurs in this critical section.
                old_mask = signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT, signal.SIGTERM})
                try:
                    try:
                        if current.is_symlink() and os.readlink(current) == selector_target and previous != selector_target:
                            if previous is None:
                                current.unlink()
                            else:
                                restored = stage / "restore-current"
                                restored.symlink_to(previous)
                                os.replace(restored, current)
                    except OSError as refused:
                        failures.append(str(refused))
                    for target, old, had_old in reversed(changed):
                        try:
                            if old.exists() or old.is_symlink():
                                os.replace(old, target)
                            elif not had_old and (target.exists() or target.is_symlink()):
                                target.unlink()
                        except OSError as refused:
                            failures.append(str(refused))
                    # If restoration failed, preserve everything a remaining executable
                    # might need, and retain backups for a named manual recovery.
                    if not failures:
                        for path, inode in reversed(added_shelf):
                            if path.exists() and not path.is_symlink():
                                current_inode = path.stat()
                                if (current_inode.st_dev, current_inode.st_ino) == inode:
                                    path.unlink()
                        if new_release and destination.exists():
                            shutil.rmtree(destination)
                        shutil.rmtree(backup)
                    else:
                        raise Refused("installation failed: " + str(error) + "; rollback failed: " + "; ".join(failures) + "; previous executables retained in " + str(backup)) from error
                finally:
                    signal.pthread_sigmask(signal.SIG_SETMASK, old_mask)
                raise
            try:
                shutil.rmtree(backup)
            except OSError as error:
                raise Refused("Blaze was installed, but old executable cleanup failed at " + str(backup) + ": " + str(error)) from error
    return bin_dir


def main():
    if sys.version_info < (3, 9):
        raise Refused("Python 3.9 or newer is required; no Rust installation is needed")
    given = options(sys.argv[1:], os.environ)
    target = host_target()
    with tempfile.TemporaryDirectory(prefix="blaze-download-") as temporary:
        temporary = Path(temporary)
        archive, digest, version = download(given, target, temporary)
        bundle = temporary / "unpacked"
        manifest = unpack(archive, bundle, given, target, version)
        print("Installing blaze " + manifest["version"] + " for " + target + " from " + given.repository + "...")
        bin_dir = install(bundle, manifest, given, digest)
    label = " (canary)" if not given.version and not given.archive and given.channel == "canary" else ""
    print("blaze " + manifest["version"] + label + " is installed.")
    if given.verbose:
        print("source " + manifest["source"]["commit"] + " (tree " + manifest["source"]["tree"] + ")")
        print("toolchain shelf: " + str(given.home / HOME_SHELF))
    if str(bin_dir) not in os.environ.get("PATH", "").split(os.pathsep):
        print("Add " + str(bin_dir) + " to PATH, then run blaze run in a Rust project.")
    else:
        print("In a Rust project, run: blaze run")


def interrupted(signum, _frame):
    raise Refused("installation interrupted by signal " + str(signum))


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, interrupted)
    signal.signal(signal.SIGINT, interrupted)
    try:
        main()
    except (OSError, ValueError, tarfile.TarError, subprocess.SubprocessError) as error:
        print("error: " + str(error), file=sys.stderr)
        sys.exit(1)
BLAZE_INSTALL_PY
