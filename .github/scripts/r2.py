#!/usr/bin/env python3
"""GitHub compiler releases and the retained legacy R2 native-asset planner.

Compiler releases use GitHub only. Each command takes one typed JSON object:
    {"kind":"plan","repository":"owner/repo","event_name":"pull_request",
     "event_file":"/event.json","workflow_sha":"<40 hex>","workflow_ref":"refs/pull/1/merge",
     "run_id":123,"outputs":"/github-output","token_env":"GH_TOKEN"}
    {"kind":"verify"|"publish","plan":{...},"dir":"/downloaded-assets",
     "result":"/result.json","token_env":"GH_TOKEN"}
    {"kind":"selftest"}

The plan distinguishes a PR synthetic merge from its API head SHA, or binds a publishing
source to its exact tag and complete successful main CI. Verification treats artifacts only
as data. Immutable assets are uploaded to a draft before publication. The channels release
body records the desired generation BEFORE a pointer asset changes; an interrupted upload
is repaired from that record without letting a delayed older run move the channel backward.
All channel writers are serialized by release.yaml. The selfcheck injects crashes at each
publication write and must catch the planted reversed commit order.

The old R2 commands remain for independent native asset workflows; release.yaml never uses
these or Cloudflare secrets:
    {"kind":"native","dir":"llvm"}
    {"kind":"release","tag":"v0.20261105.1","dir":"out"}
    {"kind":"channels","dir":"channels"}
    {"kind":"native","dir":"llvm","run":true}
Without run they print bounded wrangler plans for the legacy blaze-releases bucket; with
run they execute those plans. Input is inline JSON, a file path, or stdin (-). Python 3.13+.
"""

from __future__ import annotations

import asyncio
import copy
import hashlib
import importlib.util
import json
import os
import re
import shlex
import subprocess
import sys
import tarfile
import time
import typing
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from collections.abc import Callable
from dataclasses import asdict, dataclass, fields, replace
from datetime import datetime
from pathlib import Path, PurePosixPath
from typing import Any, BinaryIO, Protocol, cast

import dist_build_identity
from install_archive import LLVM_LIBCALL_TESTS, TARGETS, binary_target

Json = dict[str, Any]
ArchiveVerifier = Callable[[Path, str, str, str, dict[str, str] | None], Json]


class Api(Protocol):
    repository: str

    def get(self, path: str, missing: bool = False) -> Any: ...
    def pages(self, path: str, key: str | None = None) -> list[Json]: ...
    def write(self, method: str, path: str, payload: Json | None = None) -> Any: ...
    def upload(self, release_id: int, file: Path) -> Json: ...
    def download(self, asset: Json, limit: int = 8 * 1024 * 1024) -> bytes: ...

BUCKET = "blaze-releases"
IMMUTABLE = "public,max-age=31536000,immutable"
FRESH = "public,max-age=60"
TAG = re.compile(r"v\d+\.\d+\.\d+")
# What a release publishes (release.yaml's `publish`), by name: nothing else in its directory is put.
RELEASE_ASSET = re.compile(r"blaze-v\d+\.\d+\.\d+-[a-z0-9_]+-[a-z0-9_-]+\.tar\.(gz|xz)(\.sha256)?|SHA256SUMS|B3SUMS|library-[0-9a-f]{64}\.tar\.xz")
# A native archive's name ends in its sha256's first 16 hex digits (llvm.py archive_stem).
NATIVE = re.compile(r"[A-Za-z0-9._-]+-[0-9a-f]{16}\.tar\.xz")
CHANNELS = ("stable", "canary")
# versions.rs's B3SUMS_SINCE: the first date of releases that all publish B3SUMS.
B3SUMS_SINCE = 20261031


class Failed(Exception):
    """A put that failed, its message naming the object, the command and what it said."""


@dataclass(frozen=True)
class Input:
    kind: typing.Literal["release", "native", "channels"]
    dir: str
    tag: str = ""
    run: bool = False


@dataclass(frozen=True)
class Put:
    key: str
    file: Path
    cache: str
    type: str

    def command(self) -> list[str]:
        return ["r2", "object", "put", f"{BUCKET}/{self.key}", f"--file={self.file}",
                f"--content-type={self.type}", f"--cache-control={self.cache}", "--remote"]


def typed(text: str) -> Input:
    """The input from JSON `text` (inline, a path, or `-`); exits naming the field that is wrong."""
    if text == "-":
        text = sys.stdin.read()
    elif not text.lstrip().startswith("{"):
        text = Path(text).read_text()
    try:
        value = object_value(json.loads(text), "legacy input")
    except json.JSONDecodeError as e:
        sys.exit(f"r2.py: the input is not JSON: {e}")
    known = {f.name for f in fields(Input)}
    if unknown := sorted(set(value) - known):
        sys.exit(f"r2.py: no field {', '.join(unknown)} (fields: {', '.join(sorted(known))})")
    hints = typing.get_type_hints(Input)
    for name, given in value.items():
        hint = hints[name]
        if typing.get_origin(hint) is typing.Literal:
            if given not in typing.get_args(hint):
                sys.exit(f"r2.py: field {name} is one of {', '.join(map(repr, typing.get_args(hint)))}, not {given!r}")
        elif not isinstance(given, hint):
            sys.exit(f"r2.py: field {name} is a {hint.__name__}, not {given!r}")
    try:
        return Input(**value)
    except TypeError as e:
        sys.exit(f"r2.py: {e}")


def content_type(name: str) -> str:
    if name.endswith(".tar.gz"):
        return "application/gzip"
    if name.endswith(".tar.xz"):
        return "application/x-xz"
    return "text/plain"


def planned(it: Input) -> list[Put]:
    """The objects `it` puts, sorted by key; exits naming what is missing or not one of them."""
    root = Path(it.dir)
    puts: list[Put]
    if not root.is_dir():
        sys.exit(f"r2.py: {root} is no directory")
    if it.kind == "release":
        if not TAG.fullmatch(it.tag):
            sys.exit(f"r2.py: a release's tag is v0.YYYYMMDD.N, not {it.tag!r}")
        files = sorted(p for p in root.iterdir() if p.is_file() and RELEASE_ASSET.fullmatch(p.name))
        names = {p.name for p in files}
        # Every release publishes SHA256SUMS, and those dated B3SUMS_SINCE or later B3SUMS too
        # (versions.rs refuses one of them without it).
        sums = ("SHA256SUMS", "B3SUMS") if int(it.tag.split(".")[1]) >= B3SUMS_SINCE else ("SHA256SUMS",)
        if missing := [n for n in sums if n not in names]:
            sys.exit(f"r2.py: {root} has no {' or '.join(missing)} of {it.tag}")
        if wrong := [n for n in names if n.startswith("blaze-") and not n.startswith(f"blaze-{it.tag}-")]:
            sys.exit(f"r2.py: {root} has {', '.join(sorted(wrong))}, which are not {it.tag}'s")
        puts = [Put(f"{it.tag}/{p.name}", p, IMMUTABLE, content_type(p.name)) for p in files]
    elif it.kind == "native":
        files = sorted(root.rglob("*.tar.xz"))
        if not files:
            sys.exit(f"r2.py: {root} has no native archive (*.tar.xz)")
        if wrong := [p.name for p in files if not NATIVE.fullmatch(p.name)]:
            sys.exit(f"r2.py: {', '.join(wrong)} do not end in their sha256's 16 hex digits, so they are no native archive")
        puts = [Put(f"native/{p.name}", p, IMMUTABLE, content_type(p.name)) for p in files]
    else:
        puts = []
        for channel in CHANNELS:
            p = root / channel
            if not p.is_file() or not re.fullmatch(r"\d+\.\d+\.\d+\n", p.read_text()):
                sys.exit(f"r2.py: {p} is not the version the {channel} channel names and a newline")
            puts.append(Put(f"channels/{channel}", p, FRESH, content_type(channel)))
    keys = [p.key for p in puts]
    if len(set(keys)) != len(keys):
        sys.exit(f"r2.py: two files for one key among {keys}")
    return sorted(puts, key=lambda p: p.key)


async def put(one: Put, gate: asyncio.Semaphore) -> None:
    cmd = ["wrangler", *one.command()]
    async with gate:
        print(f"r2.py: {one.key} ({one.file.stat().st_size} bytes)", flush=True)
        proc = await asyncio.create_subprocess_exec(*cmd, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
        try:
            async with asyncio.timeout(1800):
                out, err = await proc.communicate()
        except TimeoutError:
            proc.kill()
            raise Failed(f"r2.py: putting {one.key}: `{shlex.join(cmd)}` took over 30 minutes") from None
    if proc.returncode:
        tail = (err or out).decode(errors="replace")[-2000:]
        raise Failed(f"r2.py: putting {one.key}: `{shlex.join(cmd)}` exited {proc.returncode}:\n{tail}")


async def run(puts: list[Put]) -> None:
    gate = asyncio.Semaphore(4)
    async with asyncio.TaskGroup() as group:
        for one in puts:
            group.create_task(put(one, gate))


# Compiler releases use GitHub only. This historical filename retains the independent R2
# native planner above for llvm.yaml; no release workflow needs Cloudflare credentials.
SMOKE_HOSTS = dict(zip(TARGETS, ("macos-aarch64", "linux-aarch64"), strict=True))
RECEIPT_HOSTS = dict(zip(TARGETS, (("Darwin", "arm64"), ("Linux", "aarch64")), strict=True))
MAC_IMAGE_TESTS = (
    "rt::image::tests::the_kernel_image_path_symbol_exists",
    "rt::image::tests::executable_identity_survives_atomic_symlink_switch",
)
BINARIES = ("blaze", "blaze-launcher", "blaze-fact-shim", "blaze-dist-local", "blaze-serve")
CI_WORKFLOW = ".github/workflows/blaze.yaml"
RELEASE_WORKFLOW = ".github/workflows/release.yaml"
FMT_WORKFLOW = ".github/workflows/fmt.yaml"
FORMATTER_ARTIFACT = "source-formatter"
FORMATTER_ARCHIVE = "source-formatter.tar.gz"
FORMATTER_MANIFEST = "formatter-build.json"
FORMATTER_PROOF = "formatter-smoke.json"
FORMATTER_TARGET = "aarch64-unknown-linux-gnu"
FORMATTER_CHECKS = (("dirty", 1), ("formatted", 0), ("fixed", 0), ("clean", 0), ("usage", 2), ("parse", 1))
SHA = re.compile(r"[0-9a-f]{40}")
SHA256 = re.compile(r"[0-9a-f]{64}")
VERSION = re.compile(r"0\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)")
REPOSITORY = re.compile(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+")
REQUIRED_JOBS = frozenset((
    "changes", "harness imports, rustc sites", "lean proofs", "actionlint",
    "distributed library controls with pinned Cargo (partial)",
    "source CLI, real hello and exact build identity",
    "source compiler distributed and migration acceptance", "ci",
    *(f"cargo check and test, linux arm64 ({n}/9)" for n in range(9)),
))
MAX_JSON = 8 * 1024 * 1024
MAX_PAGES = 20
MAX_SOURCE_ARCHIVE = 2 * 1024**3
MAX_FMT_PATCH = 64 * 1024**2
MAX_FMT_LOG = 16 * 1024**2


class Refused(ValueError):
    """A named source, artifact or publication invariant was not satisfied."""


class NotFullCI(Refused):
    """A successful docs-only run deliberately did not run the full release gates."""


class SupersededFormat(Refused):
    """An automatic formatter event no longer names the current main source."""


def require(condition: bool, why: str) -> None:
    if not condition:
        raise Refused(why)


def object_value(value: object, where: str) -> Json:
    require(isinstance(value, dict), f"{where} must be a JSON object")
    return cast(Json, value)


def record[Record](cls: type[Record], value: object) -> Record:
    raw = object_value(value, cls.__name__)
    allowed = {field.name for field in fields(cast(Any, cls))}
    require(not (set(raw) - allowed), f"{cls.__name__}: unknown fields {sorted(set(raw) - allowed)}")
    try:
        return cls(**raw)
    except TypeError as error:
        raise Refused(f"{cls.__name__}: {error}") from error


def positive(value: object, where: str) -> int:
    require(type(value) is int and value > 0, f"{where} must be a positive integer")
    return cast(int, value)


def hex_value(value: object, pattern: re.Pattern[str], where: str) -> str:
    require(isinstance(value, str) and pattern.fullmatch(value) is not None, f"{where} is invalid: {value!r}")
    return cast(str, value)


@dataclass(frozen=True)
class Source:
    commit: str
    tree: str

    def __post_init__(self) -> None:
        hex_value(self.commit, SHA, "source commit")
        hex_value(self.tree, SHA, "source tree")


@dataclass(frozen=True)
class ReleasePlan:
    schema: int
    repository: str
    source: Source
    tag: str
    channel: str
    publish: bool
    source_run: int
    source_attempt: int
    release_run: int
    control_commit: str
    event_name: str
    run_head_commit: str
    head_repository: str
    pr_base_commit: str

    def __post_init__(self) -> None:
        require(type(self.schema) is int and self.schema == 1, "unsupported release plan schema")
        hex_value(self.repository, REPOSITORY, "repository")
        require(type(self.source) is Source, "plan source must be validated")
        require(type(self.tag) is str and self.tag.startswith("v"), "tag must start with v")
        hex_value(self.tag[1:], VERSION, "version")
        require(self.channel in ("stable", "canary", "preview"), "unknown release channel")
        require(type(self.publish) is bool, "publish must be boolean")
        require(self.publish == (self.channel != "preview"), "preview cannot publish")
        positive(self.release_run, "release run")
        hex_value(self.control_commit, SHA, "control commit")
        hex_value(self.run_head_commit, SHA, "workflow run head")
        hex_value(self.head_repository, REPOSITORY, "workflow head repository")
        require(self.event_name in ("push", "workflow_run", "workflow_dispatch", "pull_request"),
                "unsupported release event")
        if self.publish:
            positive(self.source_run, "source CI run")
            positive(self.source_attempt, "source CI attempt")
            require(self.event_name != "pull_request", "a pull request cannot publish")
        else:
            require(self.source_run == 0 and self.source_attempt == 0,
                    "preview must not claim successful main CI")
        if self.event_name == "pull_request":
            hex_value(self.pr_base_commit, SHA, "synthetic merge base")
            require(self.source.commit == self.control_commit, "PR source differs from its control merge")
        else:
            require(self.pr_base_commit == "" and self.head_repository == self.repository
                    and self.run_head_commit == self.control_commit, "non-PR workflow source differs")

    @property
    def version(self) -> str:
        return self.tag[1:]


def release_plan(raw: object) -> ReleasePlan:
    raw = dict(object_value(raw, "release plan"))
    raw["source"] = record(Source, raw.get("source"))
    return record(ReleasePlan, raw)


@dataclass(frozen=True)
class PlanInput:
    kind: str
    repository: str
    event_name: str
    event_file: str
    workflow_sha: str
    workflow_ref: str
    run_id: int
    outputs: str
    token_env: str


@dataclass(frozen=True)
class AssetsInput:
    kind: str
    plan: Json
    dir: str
    result: str
    token_env: str


@dataclass(frozen=True)
class SourceArtifact:
    id: int
    size: int
    digest: str

    def __post_init__(self) -> None:
        positive(self.id, "source artifact ID")
        require(0 < positive(self.size, "source artifact size") <= MAX_SOURCE_ARCHIVE,
                "source artifact exceeds its size bound")
        hex_value(self.digest, SHA256, "source artifact SHA-256")


@dataclass(frozen=True)
class FormatPlan:
    schema: int
    repository: str
    source: Source
    source_run: int
    source_attempt: int
    formatter_run: int
    event_name: str
    artifact: SourceArtifact

    def __post_init__(self) -> None:
        require(type(self.schema) is int and self.schema == 1, "unsupported formatter plan schema")
        hex_value(self.repository, REPOSITORY, "formatter repository")
        require(type(self.source) is Source and type(self.artifact) is SourceArtifact,
                "formatter source and artifact must be validated")
        for name in ("source_run", "source_attempt", "formatter_run"):
            positive(getattr(self, name), "formatter " + name)
        require(self.event_name in ("workflow_run", "workflow_dispatch"), "unsupported formatter event")


@dataclass(frozen=True)
class FormatInput:
    kind: str
    plan: Json
    work: str
    out: str
    outputs: str
    token_env: str


@dataclass(frozen=True)
class FormatToolInput:
    kind: str
    dir: str


def format_plan(raw: object) -> FormatPlan:
    raw = dict(object_value(raw, "formatter plan"))
    raw["source"] = record(Source, raw.get("source"))
    raw["artifact"] = record(SourceArtifact, raw.get("artifact"))
    return record(FormatPlan, raw)


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req: urllib.request.Request, fp: Any, code: int, msg: str,
                         headers: Any, newurl: str) -> None:
        # An authenticated request must never forward its token to another host.
        return None


class GitHub:
    def __init__(self, repository: str, token_env: str) -> None:
        hex_value(repository, REPOSITORY, "repository")
        require(re.fullmatch(r"[A-Z][A-Z0-9_]*", token_env) is not None, "token_env is not an environment name")
        require(bool(os.environ.get(token_env)), f"token environment {token_env} is empty")
        self.repository = repository
        self.token = os.environ[token_env]
        self.opener = urllib.request.build_opener(NoRedirect)

    def request(self, method: str, path: str, payload: Json | None = None,
                file: Path | None = None, missing: bool = False) -> Any:
        host = "uploads.github.com" if file is not None else "api.github.com"
        require(path.startswith("/repos/" + self.repository + "/"), "API path left the selected repository")
        headers = {"Authorization": f"Bearer {self.token}", "Accept": "application/vnd.github+json",
                   "X-GitHub-Api-Version": "2022-11-28", "User-Agent": "blaze-release"}
        data: Any = json.dumps(payload).encode() if payload is not None else None
        opened: BinaryIO | None = None
        if file is not None:
            require(file.is_file() and not file.is_symlink(), f"upload {file} must be a regular file")
            require(file.stat().st_size < 2 * 1024**3, f"upload {file} exceeds GitHub's asset size limit")
            opened = file.open("rb")
            data = opened
            headers["Content-Type"] = "application/octet-stream"
            headers["Content-Length"] = str(file.stat().st_size)
        elif data is not None:
            headers["Content-Type"] = "application/json"
        try:
            request = urllib.request.Request("https://" + host + path, data=data, headers=headers, method=method)
            with self.opener.open(request, timeout=120) as response:
                body = response.read(MAX_JSON + 1)
                require(len(body) <= MAX_JSON, f"{method} {path}: JSON response exceeds bound")
                return json.loads(body) if body else None
        except urllib.error.HTTPError as error:
            if missing and error.code == 404:
                return None
            raise Refused(f"GitHub {method} {path}: HTTP {error.code}") from error
        finally:
            if opened is not None:
                opened.close()

    def get(self, path: str, missing: bool = False) -> Any:
        return self.request("GET", self.path(path), missing=missing)

    def path(self, suffix: str) -> str:
        return f"/repos/{self.repository}/{suffix}"

    def write(self, method: str, path: str, payload: Json | None = None) -> Any:
        return self.request(method, self.path(path), payload)

    def upload(self, release_id: int, file: Path) -> Json:
        return self.request("POST", self.path(
            f"releases/{release_id}/assets?name={urllib.parse.quote(file.name, safe='')}"), file=file)

    def pages(self, path: str, key: str | None = None) -> list[Json]:
        rows: list[Json] = []
        join = "&" if "?" in path else "?"
        for page in range(1, MAX_PAGES + 1):
            result = self.get(f"{path}{join}per_page=100&page={page}")
            batch = result[key] if key else result
            require(isinstance(batch, list), f"{path}: expected a list")
            rows.extend(cast(list[Json], batch))
            if len(batch) < 100:
                return rows
        raise Refused(f"{path}: exceeds {MAX_PAGES} pages")

    def download(self, asset: Json, limit: int = MAX_JSON) -> bytes:
        # Public asset redirects use no credentials, including the first request.
        url = asset.get("browser_download_url", "")
        require(url.startswith(f"https://github.com/{self.repository}/releases/download/"),
                "asset download URL left the selected public repository")
        with urllib.request.urlopen(url, timeout=120) as response:
            require(response.geturl().startswith("https://"), "asset redirect left HTTPS")
            data = response.read(limit + 1)
        require(len(data) <= limit and len(data) == asset["size"], "release metadata asset size differs")
        require(asset.get("digest") == "sha256:" + hashlib.sha256(data).hexdigest(),
                "release metadata digest differs from API")
        return data

    def artifact_archive(self, artifact: SourceArtifact, destination: Path) -> None:
        """Download the authenticated API redirect without forwarding its credential."""
        path = self.path(f"actions/artifacts/{artifact.id}/zip")
        request = urllib.request.Request("https://api.github.com" + path, headers={
            "Authorization": f"Bearer {self.token}", "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28", "User-Agent": "blaze-fmt",
        })
        try:
            with self.opener.open(request, timeout=120):
                raise Refused("artifact API must return its unauthenticated download redirect")
        except urllib.error.HTTPError as error:
            require(error.code == 302, f"artifact {artifact.id}: expected HTTP 302, got {error.code}")
            location = error.headers.get("Location", "")
        parsed = urllib.parse.urlsplit(location)
        require(parsed.scheme == "https" and bool(parsed.hostname) and parsed.username is None
                and parsed.password is None, "artifact redirect must be an HTTPS download URL")
        # No Authorization header is attached to this request or any redirect from it.
        opener = urllib.request.build_opener(NoRedirect)
        try:
            with opener.open(location, timeout=120) as response, destination.open("xb") as output:
                deadline, size = time.monotonic() + 600, 0
                while chunk := response.read(1024 * 1024):
                    size += len(chunk)
                    require(size <= artifact.size and time.monotonic() <= deadline,
                            "artifact download exceeded its size or time bound")
                    output.write(chunk)
        except urllib.error.HTTPError as error:
            raise Refused(f"artifact {artifact.id}: unauthenticated download HTTP {error.code}") from error
        verify_archive_transport(destination, artifact)


def ancestor(api: Api, older: str, newer: str) -> bool:
    hex_value(older, SHA, "older commit")
    hex_value(newer, SHA, "newer commit")
    return older == newer or api.get(f"compare/{older}...{newer}")["status"] in ("ahead", "identical")


def source_at(api: Api, sha: str) -> Source:
    hex_value(sha, SHA, "source SHA")
    commit = api.get(f"commits/{sha}")
    require(commit["sha"] == sha, "GitHub commit response does not match requested source")
    return Source(sha, commit["commit"]["tree"]["sha"])


def verify_pr_merge(api: Api, merge: str, base: str, head: str) -> None:
    commit = api.get(f"commits/{merge}")
    require(commit.get("sha") == merge
            and [parent.get("sha") for parent in commit.get("parents", [])] == [base, head],
            "preview source is not the exact synthetic merge of the event's base and head")


def tag_commit(api: Api, tag: str, missing: bool = False) -> str | None:
    require(tag == "channels" or tag.startswith("v") and VERSION.fullmatch(tag[1:]) is not None,
            "unsupported release tag")
    ref = api.get(f"git/ref/tags/{tag}", missing=missing)
    if ref is None:
        return None
    obj = ref["object"]
    for _ in range(8):
        sha = hex_value(obj.get("sha"), SHA, "tag object")
        if obj.get("type") == "commit":
            return sha
        require(obj.get("type") == "tag", f"tag {tag} does not name a commit")
        obj = api.get(f"git/tags/{sha}")["object"]
    raise Refused(f"tag {tag} exceeds eight annotated tag objects")


def full_main_run(api: Api, run_id: int, source: str, expected_attempt: int | None = None) -> Json:
    positive(run_id, "source CI run")
    run = api.get(f"actions/runs/{run_id}")
    workflow = api.get("actions/workflows/blaze.yaml")
    require(run.get("id") == run_id and run.get("workflow_id") == workflow.get("id")
            and workflow.get("path") == CI_WORKFLOW and run.get("path") == CI_WORKFLOW,
            "source CI did not execute the repository's blaze workflow")
    require(run.get("repository", {}).get("full_name") == api.repository
            and run.get("head_repository", {}).get("full_name") == api.repository,
            "source CI came from another repository")
    require(run.get("event") == "push" and run.get("head_branch") == "main"
            and run.get("head_sha") == source,
            "source CI must be an exact-SHA main push, never a PR or dispatch")
    require(run.get("status") == "completed" and run.get("conclusion") == "success",
            "source CI has not completed successfully")
    attempt = positive(run.get("run_attempt"), "source CI attempt")
    if expected_attempt is not None:
        require(attempt == expected_attempt, "source CI attempt changed since preparation")
    jobs = api.pages(f"actions/runs/{run_id}/jobs?filter=latest", "jobs")
    outcomes: dict[str, Any] = {}
    for job in jobs:
        require(job["name"] not in outcomes, f"source CI has duplicate job {job['name']}")
        outcomes[job["name"]] = job["conclusion"]
    failed = {name: outcomes.get(name) for name in REQUIRED_JOBS if outcomes.get(name) != "success"}
    if failed and all(result in (None, "skipped") for result in failed.values()):
        raise NotFullCI(f"source CI omitted full release gates: {failed}")
    require(not failed, f"source CI required jobs did not succeed: {failed}")
    return run


def find_main_run(api: Api, source: str) -> Json:
    runs = api.pages(f"actions/workflows/blaze.yaml/runs?event=push&status=success&head_sha={source}",
                     "workflow_runs")
    matches = sorted((run for run in runs if run.get("head_sha") == source and run.get("head_branch") == "main"),
                     key=lambda run: run["id"], reverse=True)
    require(bool(matches), f"source {source} has no successful main push CI run")
    return full_main_run(api, matches[0]["id"], source)


def named_artifact(api: Api, run: Json, name: str) -> SourceArtifact:
    rows = api.pages(f"actions/runs/{positive(run.get('id'), 'artifact run')}/artifacts", "artifacts")
    matched = [row for row in rows if row.get("name") == name]
    require(len(matched) == 1, f"{name}: expected exactly one artifact in the qualified run")
    row = matched[0]
    origin = object_value(row.get("workflow_run"), f"{name} origin")
    repository = object_value(run.get("repository"), "run repository")
    head_repository = object_value(run.get("head_repository"), "run head repository")
    require(row.get("expired") is False and origin.get("id") == run["id"]
            and origin.get("head_sha") == run["head_sha"]
            and origin.get("repository_id") == positive(repository.get("id"), "repository ID")
            and origin.get("head_repository_id") == positive(head_repository.get("id"), "head repository ID")
            and origin.get("head_branch") == "main", f"{name}: artifact provenance differs from the run")
    digest = row.get("digest", "")
    require(isinstance(digest, str) and digest.startswith("sha256:"), f"{name}: SHA-256 digest is missing")
    return SourceArtifact(positive(row.get("id"), "artifact ID"),
                          positive(row.get("size_in_bytes"), "artifact size"), digest.removeprefix("sha256:"))


def formatter_run(plan: FormatPlan, api: Api) -> Json:
    run = api.get(f"actions/runs/{plan.formatter_run}")
    workflow = api.get("actions/workflows/fmt.yaml")
    require(run.get("id") == plan.formatter_run and run.get("workflow_id") == workflow.get("id")
            and run.get("path") == FMT_WORKFLOW and workflow.get("path") == FMT_WORKFLOW
            and run.get("repository", {}).get("full_name") == plan.repository
            and run.get("head_repository", {}).get("full_name") == plan.repository
            and run.get("head_branch") == "main" and run.get("head_sha") == plan.source.commit
            and run.get("event") == plan.event_name, "formatter workflow provenance differs from its plan")
    return run


def validate_format_plan(plan: FormatPlan, api: Api) -> Json:
    require(api.repository == plan.repository, "formatter repository differs from API")
    require(source_at(api, plan.source.commit) == plan.source, "formatter source tree differs from GitHub")
    source_run = full_main_run(api, plan.source_run, plan.source.commit, plan.source_attempt)
    require(named_artifact(api, source_run, FORMATTER_ARTIFACT) == plan.artifact,
            "source formatter artifact differs from the formatter plan")
    return formatter_run(plan, api)


def plan_format(given: PlanInput, api: Api) -> FormatPlan:
    require(given.kind == "fmt-plan", "expected formatter plan request")
    require(given.repository == api.repository and given.workflow_ref == "refs/heads/main",
            "formatter control must execute on the selected repository's main branch")
    source = hex_value(given.workflow_sha, SHA, "formatter source")
    event = object_value(json.loads(Path(given.event_file).read_text()), "formatter event")
    require(event.get("repository", {}).get("full_name") == api.repository,
            "formatter event repository differs")
    current_main = api.get("branches/main")["commit"]["sha"]
    if current_main != source:
        require(given.event_name == "workflow_run", "manual formatter source is not the current main")
        raise SupersededFormat("formatter source has been superseded on main")
    if given.event_name == "workflow_run":
        advertised = object_value(event.get("workflow_run"), "formatter trigger")
        trigger_source = hex_value(advertised.get("head_sha"), SHA, "formatter trigger source")
        run = full_main_run(api, positive(advertised.get("id"), "formatter trigger run"), trigger_source)
        for key in ("id", "head_sha", "head_branch", "event", "workflow_id", "run_attempt", "conclusion"):
            require(advertised.get(key) == run.get(key), f"formatter event differs from API field {key}")
        if trigger_source != source:
            require(ancestor(api, trigger_source, current_main), "formatter trigger is outside main history")
            raise SupersededFormat("qualified formatter trigger was superseded on main")
    else:
        require(given.event_name == "workflow_dispatch", "formatter accepts only main CI or manual main runs")
        run = find_main_run(api, source)
    plan = FormatPlan(1, api.repository, source_at(api, source), run["id"], run["run_attempt"],
                      given.run_id, given.event_name, named_artifact(api, run, FORMATTER_ARTIFACT))
    formatter_run(plan, api)
    return plan


def verify_archive_transport(path: Path, artifact: SourceArtifact) -> None:
    require(path.is_file() and not path.is_symlink() and path.stat().st_size == artifact.size,
            "artifact download size differs from GitHub")
    require(file_sha(path) == artifact.digest, "artifact download SHA-256 differs from GitHub")


def copy_bounded(source: typing.IO[bytes], destination: Path, size: int, *, allow_empty: bool = False) -> None:
    require((0 if allow_empty else 1) <= size <= MAX_SOURCE_ARCHIVE,
            f"{destination.name}: invalid extracted size")
    copied = 0
    with destination.open("xb") as output:
        while chunk := source.read(min(1024 * 1024, size - copied + 1)):
            copied += len(chunk)
            require(copied <= size, f"{destination.name}: extracted size exceeds its inventory")
            output.write(chunk)
    require(copied == size, f"{destination.name}: extracted size differs from its inventory")


def artifact_members(archive: Path, names: set[str], destination: Path) -> None:
    limits = {FORMATTER_ARCHIVE: MAX_SOURCE_ARCHIVE,
              "receipt.json": MAX_JSON, "format.patch": MAX_FMT_PATCH,
              "first.log": MAX_FMT_LOG, "second.log": MAX_FMT_LOG}
    require(names <= set(limits), "artifact extraction requested an unknown inventory")
    with zipfile.ZipFile(archive) as zipped:
        rows = zipped.infolist()
        require(len(rows) == len(names) and {row.filename for row in rows} == names,
                "artifact ZIP inventory differs")
        require(sum(row.file_size for row in rows) <= MAX_SOURCE_ARCHIVE, "artifact ZIP exceeds size bound")
        for row in rows:
            empty = row.filename in ("format.patch", "first.log", "second.log")
            require((0 if empty else 1) <= row.file_size <= limits[row.filename],
                    f"artifact member {row.filename} exceeds its size bound")
            require(not row.is_dir() and row.flag_bits & 1 == 0
                    and (row.external_attr >> 16) & 0o170000 in (0, 0o100000),
                    f"artifact member {row.filename} is not a regular unencrypted file")
            with zipped.open(row) as source:
                copy_bounded(cast(BinaryIO, source), destination / row.filename, row.file_size, allow_empty=empty)


def formatter_identity(directory: Path, source: Source, toolchain: str) -> Json:
    executable = directory / "blaze-fmt"
    require(executable.is_file() and not executable.is_symlink() and os.access(executable, os.X_OK),
            "source formatter must be a regular executable named blaze-fmt")
    with executable.open("rb") as stream:
        binary_target(stream.read(64), "blaze-fmt", FORMATTER_TARGET)
    require(re.fullmatch(r"nightly-\d{4}-\d{2}-\d{2}", toolchain) is not None,
            "formatter Rust toolchain must be the dated repository pin")
    return {"schema": 1, "kind": "formatter", "source": asdict(source), "toolchain": toolchain,
            "target": FORMATTER_TARGET, "binaries": {"blaze-fmt": file_sha(executable)}}


def verify_formatter_proof(raw: object, binary: str) -> None:
    proof = object_value(raw, "formatter smoke proof")
    require(set(proof) == {"schema", "kind", "complete", "binary_sha256", "after_sha256", "error",
                           "checks", "dirty_sha256", "formatted_sha256", "path", "shelf"}
            and type(proof["schema"]) is int and proof["schema"] == 1 and proof["kind"] == "formatter"
            and proof["complete"] is True and proof["error"] is None
            and proof["binary_sha256"] == proof["after_sha256"] == binary
            and proof["path"] == "" and proof["shelf"] is False,
            "formatter smoke proof is incomplete or names different bytes or prerequisites")
    dirty = hex_value(proof["dirty_sha256"], SHA256, "dirty formatter input SHA-256")
    formatted = hex_value(proof["formatted_sha256"], SHA256, "formatted input SHA-256")
    require(dirty != formatted, "formatter proof did not change its dirty input")
    require(isinstance(proof["checks"], list), "formatter checks must be a list")
    checks = cast(list[object], proof["checks"])
    require(len(checks) == len(FORMATTER_CHECKS), "formatter proof omitted or duplicated a check")
    for raw_check, (name, status) in zip(checks, FORMATTER_CHECKS, strict=True):
        check = object_value(raw_check, f"formatter {name} check")
        require(set(check) == {"name", "returncode", "source_sha256"} and check["name"] == name
                and type(check["returncode"]) is int and check["returncode"] == status,
                f"formatter proof did not execute {name} with status {status}")
        digest = hex_value(check["source_sha256"], SHA256, f"formatter {name} source SHA-256")
        require(digest == (dirty if name == "dirty" else formatted) if name != "parse" else digest != formatted,
                f"formatter {name} did not preserve its required input or fixed-point output")


def verify_formatter_payload(directory: Path, source: Source, toolchain: str) -> Json:
    require({path.name for path in directory.iterdir()} == {"blaze-fmt", FORMATTER_MANIFEST, FORMATTER_PROOF},
            "source formatter payload inventory differs")
    for name in (FORMATTER_MANIFEST, FORMATTER_PROOF):
        path = directory / name
        require(path.is_file() and not path.is_symlink() and 0 < path.stat().st_size <= MAX_JSON,
                f"formatter metadata {name} is not a bounded regular file")
    actual = formatter_identity(directory, source, toolchain)
    manifest = object_value(json.loads((directory / FORMATTER_MANIFEST).read_text()), "formatter build identity")
    require(type(manifest.get("schema")) is int and manifest == actual,
            "formatter build identity differs from its source, target, toolchain or bytes")
    verify_formatter_proof(json.loads((directory / FORMATTER_PROOF).read_text()), actual["binaries"]["blaze-fmt"])
    return actual


def extract_formatter(archive: Path, destination: Path, source: Source, toolchain: str) -> Json:
    destination.mkdir()
    names = {"blaze-fmt", FORMATTER_MANIFEST, FORMATTER_PROOF}
    seen: set[str] = set()
    total, roots = 0, 0
    with tarfile.open(archive, "r:gz") as tar:
        for member in tar:
            if member.isdir() and member.name in (".", "./"):
                roots += 1
                require(roots == 1, "source formatter archive repeats its root")
                continue
            name = member.name.removeprefix("./")
            require(name in names and name not in seen and PurePosixPath(name).name == name
                    and member.isfile(), f"unsafe or unexpected formatter member {member.name!r}")
            expected_mode = 0o755 if name == "blaze-fmt" else 0o644
            require(member.mode == expected_mode, f"source formatter {name}: unexpected mode")
            total += member.size
            require(total <= MAX_SOURCE_ARCHIVE, "source formatter exceeds its extracted size bound")
            require(name == "blaze-fmt" or member.size <= MAX_JSON, "formatter metadata exceeds its size bound")
            payload = tar.extractfile(member)
            if payload is None:
                raise Refused(f"source formatter {name}: missing payload")
            with payload:
                copy_bounded(payload, destination / name, member.size)
            (destination / name).chmod(expected_mode)
            seen.add(name)
    require(seen == names, "source formatter archive is incomplete")
    return verify_formatter_payload(destination, source, toolchain)


def git_bytes(checkout: Path, *args: str, timeout: int = 60) -> bytes:
    command = ["git", "-C", str(checkout), *args]
    try:
        return subprocess.run(command, check=True, capture_output=True, timeout=timeout).stdout
    except subprocess.CalledProcessError as error:
        raise Refused(f"git {' '.join(args[:2])}: {error.stderr.decode(errors='replace')[-2000:]}") from error


def verify_checkout(checkout: Path, source: Source) -> None:
    require(git_bytes(checkout, "rev-parse", "HEAD").decode().strip() == source.commit
            and git_bytes(checkout, "rev-parse", "HEAD^{tree}").decode().strip() == source.tree,
            "formatter checkout differs from its qualified source")
    require(not git_bytes(checkout, "status", "--porcelain", "--untracked-files=all"),
            "formatter identity checkout must remain clean")


def formatting_tree(checkout: Path) -> tuple[str, list[str]]:
    require(not git_bytes(checkout, "ls-files", "--others", "-z"), "formatter created untracked output")
    rows = git_bytes(checkout, "diff", "--raw", "-z", "--no-renames", "HEAD", "--").split(b"\0")
    require(rows[-1] == b"" and len(rows) <= 400_001, "formatter change inventory exceeds its bound")
    rows.pop()
    require(len(rows) % 2 == 0, "formatter change inventory is malformed")
    paths: list[str] = []
    for offset in range(0, len(rows), 2):
        header, path = rows[offset].split(), rows[offset + 1].decode("utf-8")
        require(len(header) == 5 and header[0] in (b":100644", b":100755") and header[1] == header[0][1:]
                and header[4] == b"M" and path.endswith(".rs") and not Path(path).is_absolute()
                and ".." not in PurePosixPath(path).parts and not (checkout / path).is_symlink(),
                f"formatter changed a non-Rust file, mode, link or inventory entry: {path!r}")
        paths.append(path)
    git_bytes(checkout, "add", "--update", "--")
    tree = hex_value(git_bytes(checkout, "write-tree").decode().strip(), SHA, "formatted tree")
    return tree, sorted(paths)


def format_pass(executable: Path, checkout: Path, home: Path, log: Path) -> int:
    # The formatter never receives either GitHub token. An empty PATH also makes the
    # in-process formatter's no-Cargo/no-rustfmt contract observable in production.
    environment = {"HOME": str(home), "CARGO_HOME": str(home / ".cargo"), "PATH": "",
                   "PWD": str(checkout), "LANG": "C.UTF-8", "BLAZE_CORES": "all", "RUST_BACKTRACE": "0"}
    with log.open("xb") as output:
        result = subprocess.run([str(executable), "--all"], check=False, cwd=checkout, env=environment,
                                stdin=subprocess.DEVNULL, stdout=output, stderr=subprocess.STDOUT, timeout=300)
    require(log.stat().st_size <= MAX_FMT_LOG, "formatter diagnostics exceed their retained size bound")
    return result.returncode


def fixed_format(first: int, second: int, first_tree: str, second_tree: str) -> bool:
    require(type(first) is int and type(second) is int and first in (0, 1) and second in (0, 1),
            f"formatter did not complete both passes: statuses {first}, {second}")
    require(first_tree == second_tree, "formatter is not idempotent; no patch may be applied")
    require(first == second, "formatter status changed between passes; no patch may be applied")
    return first == 0


def run_format(given: FormatInput, api: GitHub) -> Json:
    plan = format_plan(given.plan)
    validate_format_plan(plan, api)
    require(api.get("branches/main")["commit"]["sha"] == plan.source.commit,
            "formatter source has been superseded before execution")
    control = Path(__file__).resolve().parents[2]
    verify_checkout(control, plan.source)
    work, out = Path(given.work), Path(given.out)
    require(work.is_absolute() and out.is_absolute() and work != out, "formatter paths must be distinct absolute paths")
    work.mkdir()
    out.mkdir()
    artifact = work / "source-formatter.zip"
    api.artifact_archive(plan.artifact, artifact)
    artifact_members(artifact, {FORMATTER_ARCHIVE}, work)
    binaries = work / "binaries"
    toolchain = (control / "pins/toolchain").read_text().strip()
    identity = extract_formatter(work / FORMATTER_ARCHIVE, binaries, plan.source, toolchain)
    checkout = work / "checkout"
    git_bytes(control, "worktree", "add", "--detach", str(checkout), plan.source.commit)
    verify_checkout(checkout, plan.source)
    home = work / "home"
    home.mkdir()
    first = format_pass(binaries / "blaze-fmt", checkout, home, out / "first.log")
    first_tree, first_paths = formatting_tree(checkout)
    second = format_pass(binaries / "blaze-fmt", checkout, home, out / "second.log")
    second_tree, second_paths = formatting_tree(checkout)
    ok = fixed_format(first, second, first_tree, second_tree)
    require(first_paths == second_paths, "formatter changed its path inventory between passes")
    patch = git_bytes(checkout, "diff", "--cached", "--binary", "--no-ext-diff", "--no-textconv", "HEAD", "--")
    require(len(patch) <= MAX_FMT_PATCH, "formatter patch exceeds its retained size bound")
    (out / "format.patch").write_bytes(patch)
    verify_checkout(control, plan.source)
    require(verify_formatter_payload(binaries, plan.source, toolchain) == identity,
            "source formatter changed while formatting the workspace")
    result: Json = {"schema": 1, "complete": True, "plan": asdict(plan), "formatting_ok": ok,
                    "first_status": first, "second_status": second, "tree": first_tree,
                    "paths": first_paths, "binaries": identity["binaries"],
                    "patch_sha256": hashlib.sha256(patch).hexdigest(),
                    "logs": {name: file_sha(out / name) for name in ("first.log", "second.log")}}
    (out / "receipt.json").write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
    return result


def verify_format_result(plan: FormatPlan, directory: Path) -> Json:
    names = {"receipt.json", "format.patch", "first.log", "second.log"}
    require({path.name for path in directory.iterdir()} == names, "formatter evidence inventory differs")
    for name in names:
        path = directory / name
        require(path.is_file() and not path.is_symlink(), f"formatter evidence {name} must be a regular file")
        limit = MAX_FMT_PATCH if name == "format.patch" else MAX_FMT_LOG if name.endswith(".log") else MAX_JSON
        require(path.stat().st_size <= limit, f"formatter evidence {name} exceeds its bound")
    result = object_value(json.loads((directory / "receipt.json").read_text()), "formatter result")
    require(set(result) == {"schema", "complete", "plan", "formatting_ok", "first_status", "second_status",
                            "tree", "paths", "binaries", "patch_sha256", "logs"},
            "formatter result fields differ")
    require(type(result.get("schema")) is int and result["schema"] == 1 and result["complete"] is True
            and format_plan(result["plan"]) == plan, "formatter result is incomplete or names another plan")
    tree = hex_value(result["tree"], SHA, "formatted tree")
    ok = fixed_format(result["first_status"], result["second_status"], tree, tree)
    require(type(result["formatting_ok"]) is bool and result["formatting_ok"] == ok,
            "formatter success claim differs from the actual statuses")
    require(file_sha(directory / "format.patch") == hex_value(result["patch_sha256"], SHA256, "patch SHA-256"),
            "formatter patch bytes differ from their receipt")
    require(result["logs"] == {name: file_sha(directory / name) for name in ("first.log", "second.log")},
            "formatter diagnostics differ from their receipt")
    binaries = object_value(result["binaries"], "formatter binary hashes")
    require(set(binaries) == {"blaze-fmt"}, "formatter binary inventory differs")
    for name, digest in binaries.items():
        hex_value(digest, SHA256, f"formatter {name} SHA-256")
    require(isinstance(result["paths"], list), "formatter path inventory must be a list")
    paths = cast(list[object], result["paths"])
    require(len(paths) <= 200_000 and all(type(path) is str for path in paths),
            "formatter path inventory is invalid")
    return result


def commit_format(checkout: Path, source: Source, directory: Path, result: Json) -> str:
    verify_checkout(checkout, source)
    patch = directory / "format.patch"
    require(patch.stat().st_size > 0, "no formatter patch to commit")
    git_bytes(checkout, "apply", "--check", "--index", str(patch))
    git_bytes(checkout, "apply", "--index", str(patch))
    tree, paths = formatting_tree(checkout)
    require(tree == result["tree"] and paths == result["paths"], "applied formatter patch differs from its receipt")
    git_bytes(checkout, "-c", "user.name=github-actions[bot]", "-c",
              "user.email=41898282+github-actions[bot]@users.noreply.github.com", "commit", "-m", "fmt")
    parents = git_bytes(checkout, "rev-list", "--parents", "-n", "1", "HEAD").decode().split()
    require(len(parents) == 2 and parents[1] == source.commit, "formatter commit must have its qualified source as sole parent")
    return hex_value(parents[0], SHA, "formatter commit")


def push_format(checkout: Path, source: Source, commit: str) -> None:
    # The lease is checked atomically by receive-pack. The independently checked sole parent
    # makes this one fast-forward; a pre-push API comparison alone cannot close this race.
    git_bytes(checkout, "push", "--porcelain", f"--force-with-lease=refs/heads/main:{source.commit}",
              "origin", f"{commit}:refs/heads/main", timeout=120)


def write_format(given: FormatInput, api: GitHub) -> Json:
    plan = format_plan(given.plan)
    run = validate_format_plan(plan, api)
    jobs = api.pages(f"actions/runs/{plan.formatter_run}/jobs?filter=latest", "jobs")
    for name in ("qualify the main formatter", "format qualified main source"):
        matched = [job for job in jobs if job.get("name") == name]
        require(len(matched) == 1 and matched[0].get("conclusion") == "success",
                f"formatter job {name} did not succeed exactly once")
    require(api.get("branches/main")["commit"]["sha"] == plan.source.commit,
            "main moved before the formatter write; retained patch was not applied")
    work, out = Path(given.work), Path(given.out)
    work.mkdir()
    out.mkdir()
    archive = work / "evidence.zip"
    artifact = named_artifact(api, run, "fmt-evidence")
    api.artifact_archive(artifact, archive)
    evidence = work / "evidence"
    evidence.mkdir()
    artifact_members(archive, {"receipt.json", "format.patch", "first.log", "second.log"}, evidence)
    result = verify_format_result(plan, evidence)
    if not (evidence / "format.patch").stat().st_size:
        outcome: Json = {"mode": "unchanged", "source": asdict(plan.source), "artifact": asdict(artifact)}
    else:
        checkout = Path(__file__).resolve().parents[2]
        commit = commit_format(checkout, plan.source, evidence, result)
        # Read once more for a useful refusal, then let the atomic lease close the final race.
        require(api.get("branches/main")["commit"]["sha"] == plan.source.commit,
                "main moved while preparing the formatter commit; retained patch was not pushed")
        push_format(checkout, plan.source, commit)
        outcome = {"mode": "pushed", "source": asdict(plan.source), "commit": commit,
                   "artifact": asdict(artifact), "formatting_ok": result["formatting_ok"]}
    (out / "writer.json").write_text(json.dumps(outcome, indent=2, sort_keys=True) + "\n")
    return outcome


def plan_release(given: PlanInput, api: Api) -> ReleasePlan:
    require(given.kind == "plan", "expected plan request")
    positive(given.run_id, "release run")
    hex_value(given.workflow_sha, SHA, "workflow commit")
    event = object_value(json.loads(Path(given.event_file).read_text()), "event")
    require(event.get("repository", {}).get("full_name") == given.repository == api.repository,
            "event repository does not match selected repository")
    channel, publish = "stable", True
    run: Json | None = None
    run_head, head_repository, pr_base = given.workflow_sha, api.repository, ""
    if given.event_name == "pull_request":
        require(event["pull_request"]["base"]["repo"]["full_name"] == api.repository,
                "PR base repository differs")
        require(re.fullmatch(r"refs/pull/[1-9][0-9]*/merge", given.workflow_ref) is not None,
                "preview must use the exact synthetic PR merge ref")
        source, tag, channel, publish = given.workflow_sha, f"v0.0.{given.run_id}", "preview", False
        run_head = hex_value(event["pull_request"]["head"]["sha"], SHA, "event PR head")
        pr_base = hex_value(event["pull_request"]["base"]["sha"], SHA, "event PR base")
        head_repository = hex_value(event["pull_request"]["head"]["repo"]["full_name"],
                                    REPOSITORY, "event PR head repository")
        verify_pr_merge(api, source, pr_base, run_head)
    elif given.event_name == "workflow_dispatch":
        inputs = object_value(event.get("inputs", {}), "dispatch inputs")
        raw_publish = inputs.get("publish", False)
        require(type(raw_publish) is bool or type(raw_publish) is str and raw_publish in ("true", "false"),
                "dispatch publish must be boolean")
        publish = raw_publish is True or raw_publish == "true"
        tag = inputs.get("tag", "")
        require(isinstance(tag, str) and tag.startswith("v") and VERSION.fullmatch(tag[1:]) is not None,
                "dispatch tag must be v0.<number>.<number>")
        if publish:
            require(given.workflow_ref == "refs/heads/main", "publishing dispatch must execute control code on main")
            source = tag_commit(api, tag)
        else:
            source, channel = given.workflow_sha, "preview"
    elif given.event_name == "push":
        require(given.workflow_ref.startswith("refs/tags/v0."), "release push must be a v0 tag")
        tag = given.workflow_ref.removeprefix("refs/tags/")
        source = tag_commit(api, tag)
        ref = api.get(f"git/ref/tags/{tag}")["object"]
        require(source == given.workflow_sha and event.get("after") in (source, ref["sha"])
                and event.get("ref") == given.workflow_ref and not event.get("deleted"),
                "tag push SHA differs from the immutable source")
    elif given.event_name == "workflow_run":
        advertised = object_value(event.get("workflow_run"), "workflow_run")
        source = hex_value(advertised.get("head_sha"), SHA, "trigger source")
        run = full_main_run(api, positive(advertised.get("id"), "trigger run"), source)
        for key in ("id", "head_sha", "head_branch", "event", "workflow_id", "run_attempt", "conclusion"):
            require(advertised.get(key) == run.get(key), f"workflow_run event differs from API field {key}")
        day = datetime.fromisoformat(run["created_at"]).strftime("%Y%m%d")
        tag, channel = f"v0.{day}.{run['id']}", "canary"
    else:
        raise Refused(f"unsupported event {given.event_name!r}")
    source = hex_value(source, SHA, "selected source")
    if publish:
        main = api.get("branches/main")["commit"]["sha"]
        require(ancestor(api, source, main), "release source is not in main history")
        require(ancestor(api, given.workflow_sha, main), "publication control code is not in main history")
        run = run or find_main_run(api, source)
    plan = ReleasePlan(1, api.repository, source_at(api, source), tag, channel, publish,
                       run["id"] if run else 0, run["run_attempt"] if run else 0,
                       given.run_id, given.workflow_sha, given.event_name, run_head, head_repository, pr_base)
    validate_release_run(plan, api)
    return plan


def validate_release_run(plan: ReleasePlan, api: Api) -> None:
    run = api.get(f"actions/runs/{plan.release_run}")
    workflow = api.get("actions/workflows/release.yaml")
    require(run.get("id") == plan.release_run and run.get("workflow_id") == workflow.get("id")
            and workflow.get("path") == RELEASE_WORKFLOW
            and run.get("repository", {}).get("full_name") == plan.repository
            and run.get("head_repository", {}).get("full_name") == plan.head_repository
            and run.get("head_sha") == plan.run_head_commit and run.get("event") == plan.event_name
            and run.get("path") == RELEASE_WORKFLOW, "release run provenance differs from the prepared plan")


def validate_provenance(plan: ReleasePlan, api: Api, publishing: bool = False) -> None:
    require(api.repository == plan.repository, "plan repository differs from API")
    require(source_at(api, plan.source.commit) == plan.source, "plan source tree differs from GitHub")
    if plan.event_name == "pull_request":
        verify_pr_merge(api, plan.source.commit, plan.pr_base_commit, plan.run_head_commit)
    validate_release_run(plan, api)
    required = {"validate release source and main CI",
                *(f"{stage} {target}" for stage in ("build release", "install and smoke") for target in TARGETS)}
    if publishing:
        required.add("verify the complete native release")
    jobs = api.pages(f"actions/runs/{plan.release_run}/jobs?filter=latest", "jobs")
    for name in required:
        matched = [job for job in jobs if job.get("name") == name]
        require(len(matched) == 1 and matched[0].get("conclusion") == "success",
                f"release job {name} did not succeed exactly once")
    if plan.publish:
        main = api.get("branches/main")["commit"]["sha"]
        require(ancestor(api, plan.source.commit, main) and ancestor(api, plan.control_commit, main),
                "source or publication control code left main history")
        full_main_run(api, plan.source_run, plan.source.commit, plan.source_attempt)
        actual_tag = tag_commit(api, plan.tag, missing=True)
        require(actual_tag == plan.source.commit or actual_tag is None and plan.channel == "canary",
                "release tag moved or the stable tag is absent")
    artifacts = api.pages(f"actions/runs/{plan.release_run}/artifacts", "artifacts")
    for target in TARGETS:
        for prefix in ("native-build", "release"):
            name = f"{prefix}-{target}"
            matched = [artifact for artifact in artifacts if artifact["name"] == name]
            require(len(matched) == 1, f"{name}: expected exactly one artifact in this release run")
            artifact = matched[0]
            origin = artifact.get("workflow_run", {})
            require(artifact.get("expired") is False and origin.get("id") == plan.release_run
                    and origin.get("head_sha") == plan.run_head_commit, f"{name}: artifact source differs")
            digest = artifact.get("digest", "")
            require(isinstance(digest, str) and digest.startswith("sha256:"), f"{name}: artifact digest absent")
            hex_value(digest.removeprefix("sha256:"), SHA256, f"{name} artifact digest")


def file_sha(path: Path) -> str:
    require(path.is_file() and not path.is_symlink(), f"{path} is not a regular release file")
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def read_json(path: Path) -> Json:
    require(path.is_file() and not path.is_symlink() and path.stat().st_size <= MAX_JSON,
            f"{path} is not a bounded regular JSON file")
    return object_value(json.loads(path.read_text()), str(path))


def package_verifier() -> ArchiveVerifier:
    # This module is from the immutable control checkout, never from a downloaded artifact.
    path = Path(__file__).with_name("install_archive.py")
    spec = importlib.util.spec_from_file_location("blaze_release_package", path)
    if spec is None or spec.loader is None:
        raise Refused("package verifier cannot be loaded")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return cast(ArchiveVerifier, module.verify_archive)


def verify_files(plan: ReleasePlan, directory: Path, verify_archive: ArchiveVerifier | None = None) -> dict[str, str]:
    verify_archive = verify_archive or package_verifier()
    expected: set[str] = set()
    hashes: dict[str, str] = {}
    for target in TARGETS:
        build_name, smoke_name = f"build-{target}.json", f"smoke-{target}.json"
        expected.update((build_name, smoke_name))
        build, smoke = read_json(directory / build_name), read_json(directory / smoke_name)
        for kind, receipt in (("build", build), ("smoke", smoke)):
            require(receipt.get("schema") == 1 and receipt.get("kind") == kind and receipt.get("complete") is True,
                    f"{target}: {kind} receipt is incomplete")
            for key, value in (("repository", plan.repository), ("version", plan.version), ("target", target),
                               ("source", asdict(plan.source))):
                require(receipt.get(key) == value, f"{target}: {kind} receipt {key} differs")
            host = object_value(receipt.get("host"), f"{target}: {kind} host")
            require(set(host) == {"system", "release", "version", "machine"}
                    and all(isinstance(value, str) and bool(value.strip()) for value in host.values()),
                    f"{target}: {kind} host evidence is incomplete")
            require((host["system"], host["machine"]) == RECEIPT_HOSTS[target],
                    f"{target}: {kind} host OS or architecture differs")
        require(build.get("build", {}).get("profile") == "release"
                and build["build"].get("features") == ["blaze-cli/llvm"], f"{target}: LLVM release build absent")
        hex_value(build["build"].get("llvm_sha256"), SHA256, f"{target} LLVM input")
        if target == "aarch64-apple-darwin":
            image_tests = object_value(build["build"].get("image_path_tests"), "macOS executable identity tests")
            require(image_tests.get("tests") in (list(MAC_IMAGE_TESTS), list(reversed(MAC_IMAGE_TESTS))),
                    "macOS native executable identity tests did not both execute")
            require(type(image_tests.get("passed")) is int and image_tests["passed"] >= 2,
                    "macOS native executable identity test summary is absent")
            hex_value(image_tests.get("log_sha256"), SHA256, "macOS native executable identity log")
            libcall_tests = object_value(build["build"].get("llvm_libcall_tests"), "macOS LLVM libcall tests")
            require(set(libcall_tests) == {"tests", "passed", "ignored", "log_sha256"}
                    and libcall_tests["tests"] == list(LLVM_LIBCALL_TESTS),
                    "macOS LLVM libcall test did not execute by its exact name")
            require(type(libcall_tests["passed"]) is int and libcall_tests["passed"] == 1
                    and type(libcall_tests["ignored"]) is int and libcall_tests["ignored"] == 0,
                    "macOS LLVM libcall test summary must have exactly one pass and no ignored tests")
            hex_value(libcall_tests["log_sha256"], SHA256, "macOS LLVM libcall test log")
        require(build.get("binaries") == smoke.get("binaries")
                and build.get("toolchain_pin") == smoke.get("toolchain_pin"), f"{target}: installed bytes changed")
        quote = smoke.get("quote", "")
        lines = quote.splitlines() if isinstance(quote, str) else []
        require(len(lines) == 11
                and lines[:3] == ["blaze-smoke 2", f"tree {plan.source.tree}", f"binary {build['binaries']['blaze']}"]
                and lines[-1] == "verdict ok", f"{target}: canonical smoke identity/verdict absent")
        require(re.fullmatch(rf"host {SMOKE_HOSTS[target]} [1-9][0-9]*", lines[3]) is not None,
                f"{target}: canonical smoke host or core count differs")
        for line, phase in zip(lines[4:10], ("cold", "no-op", "body-edit", "comment", "check", "test"), strict=True):
            require(re.fullmatch(rf"hello\s+{phase}\s+ok\s+[0-9]+\.[0-9]s", line) is not None,
                    f"{target}: canonical smoke did not pass {phase} in order")
        hex_value(smoke.get("release_export", {}).get("sha256"), SHA256, f"{target} native release export")
        require(smoke["release_export"].get("stdout") == "hello from source: 1\n",
                f"{target}: native release export output differs")
        archives = {}
        for extension in ("gz", "xz"):
            name = f"blaze-{plan.tag}-{target}.tar.{extension}"
            expected.update((name, name + ".sha256"))
            manifest = verify_archive(directory / name, plan.repository, plan.version, target, asdict(plan.source))
            require(manifest.get("toolchain_pin") == build["toolchain_pin"],
                    f"{target}: archive shelf pin differs from smoke")
            require(build["binaries"] == {name: manifest["files"][name]["sha256"] for name in BINARIES},
                    f"{target}: archive executables differ from the installed smoke")
            archives[name] = file_sha(directory / name)
        require(build.get("archives") == archives, f"{target}: build archive hashes differ")
        gzip = f"blaze-{plan.tag}-{target}.tar.gz"
        require(smoke.get("archive") == {"name": gzip, "sha256": archives[gzip]},
                f"{target}: clean install did not execute this gzip archive")
    actual = {path.name for path in directory.iterdir()}
    require(actual - {"SHA256SUMS", "release.json"} == expected, "downloaded release asset inventory differs")
    for name in sorted(expected):
        hashes[name] = file_sha(directory / name)
    return hashes


def assemble(plan: ReleasePlan, directory: Path, hashes: dict[str, str]) -> dict[str, str]:
    sums = "".join(f"{digest}  {name}\n" for name, digest in sorted(hashes.items()) if ".tar." in name
                   and not name.endswith(".sha256"))
    (directory / "SHA256SUMS").write_text(sums)
    hashes = {**hashes, "SHA256SUMS": file_sha(directory / "SHA256SUMS")}
    provenance = {"schema": 1, "plan": asdict(plan), "targets": list(TARGETS), "assets": hashes}
    (directory / "release.json").write_text(json.dumps(provenance, indent=2, sort_keys=True) + "\n")
    return {**hashes, "release.json": file_sha(directory / "release.json")}


def asset_map(api: Api, release: Json) -> dict[str, Json]:
    assets = api.pages(f"releases/{positive(release['id'], 'release id')}/assets")
    require(len({asset["name"] for asset in assets}) == len(assets), "release contains duplicate asset names")
    return {asset["name"]: asset for asset in assets}


def ensure_assets(api: Api, release: Json, directory: Path, hashes: dict[str, str]) -> None:
    existing = asset_map(api, release)
    require(not set(existing) - set(hashes), "immutable release has unexpected assets; refusing overwrite")
    for name, digest in sorted(hashes.items()):
        file = directory / name
        if name in existing:
            require(existing[name].get("digest") == "sha256:" + digest
                    and existing[name].get("size") == file.stat().st_size,
                    f"immutable release asset {name} differs; no clobber is allowed")
        else:
            require(release.get("draft") is True, f"published release is missing immutable asset {name}")
            uploaded = api.upload(release["id"], file)
            require(uploaded.get("digest") == "sha256:" + digest
                    and uploaded.get("size") == file.stat().st_size, f"uploaded {name} identity differs")


@dataclass(frozen=True)
class Channel:
    version: str
    source: Source
    source_run: int

    def __post_init__(self) -> None:
        hex_value(self.version, VERSION, "channel version")
        require(type(self.source) is Source, "channel source must be validated")
        positive(self.source_run, "channel source run")


def channel_record(raw: object) -> Channel:
    raw = dict(object_value(raw, "channel"))
    raw["source"] = record(Source, raw.get("source"))
    return record(Channel, raw)


def channel_body(channels: dict[str, Channel]) -> str:
    return json.dumps({"schema": 1, "channels": {key: asdict(value) for key, value in sorted(channels.items())}},
                      indent=2, sort_keys=True) + "\n"


def read_channels(body: str) -> dict[str, Channel]:
    raw = object_value(json.loads(body), "channels release body")
    require(set(raw) == {"schema", "channels"} and raw["schema"] == 1, "unsupported channels state")
    channels = object_value(raw["channels"], "channels")
    require(not set(channels) - {"stable", "canary"}, "unknown channel in authoritative state")
    return {key: channel_record(value) for key, value in channels.items()}


def advances(api: Api, channel: str, old: Channel | None, new: Channel) -> bool:
    """The channel order is source ancestry, then the version's numeric triple at one source."""
    if old is None or old == new:
        return True
    if not ancestor(api, old.source.commit, new.source.commit):
        require(ancestor(api, new.source.commit, old.source.commit), "channel histories diverged")
        return False
    new_version = tuple(map(int, new.version.split(".")))
    old_version = tuple(map(int, old.version.split(".")))
    if channel == "stable" or old.source.commit == new.source.commit:
        return new_version > old_version
    return True


def verify_channel_release(api: Api, channel: str, value: Channel) -> None:
    tag = "v" + value.version
    require(tag_commit(api, tag) == value.source.commit, f"{channel}: immutable version tag changed")
    release = api.get(f"releases/tags/{tag}")
    require(release.get("draft") is False, f"{channel}: version release is still a draft")
    assets = asset_map(api, release)
    require("release.json" in assets, f"{channel}: version provenance is missing")
    provenance = json.loads(api.download(assets["release.json"]))
    plan = release_plan(provenance.get("plan"))
    require(plan.publish and plan.repository == api.repository and plan.channel == channel and plan.version == value.version
            and plan.source == value.source and plan.source_run == value.source_run,
            f"{channel}: version provenance differs from desired channel state")


def reconcile_channels(api: Api, release: Json, channels: dict[str, Channel], directory: Path) -> None:
    assets = asset_map(api, release)
    require(not set(assets) - {"stable", "canary"}, "channels release has unknown assets")
    for name, value in sorted(channels.items()):
        verify_channel_release(api, name, value)
        data = (value.version + "\n").encode()
        digest = "sha256:" + hashlib.sha256(data).hexdigest()
        current = assets.get(name)
        if current and current.get("digest") == digest and current.get("size") == len(data):
            continue
        file = directory / name
        file.write_bytes(data)
        if current:
            api.write("DELETE", f"releases/assets/{current['id']}")
        uploaded = api.upload(release["id"], file)
        require(uploaded.get("digest") == digest and uploaded.get("size") == len(data),
                f"{name}: uploaded channel pointer differs")


def promote(api: Api, plan: ReleasePlan, directory: Path) -> bool:
    release = api.get("releases/tags/channels", missing=True)
    if release is None:
        if tag_commit(api, "channels", missing=True) is None:
            api.write("POST", "git/refs", {"ref": "refs/tags/channels", "sha": plan.source.commit})
        release = api.write("POST", "releases", {"tag_name": "channels", "target_commitish": plan.source.commit,
            "name": "Install channels", "body": channel_body({}), "draft": False,
            "prerelease": True, "make_latest": "false"})
    require(release.get("draft") is False and release.get("prerelease") is True,
            "channels release must be a published non-latest prerelease")
    channels = read_channels(release.get("body", ""))
    value = Channel(plan.version, plan.source, plan.source_run)
    advance = advances(api, plan.channel, channels.get(plan.channel), value)
    if advance and channels.get(plan.channel) != value:
        channels[plan.channel] = value
        # This atomic desired-state write precedes any pointer replacement. A delayed older
        # invocation repairs this record's version after a crash; it cannot roll it back.
        api.write("PATCH", f"releases/{release['id']}", {"body": channel_body(channels)})
    reconcile_channels(api, release, channels, directory)
    if plan.channel == "stable" and advance:
        version_release = api.get(f"releases/tags/{plan.tag}")
        api.write("PATCH", f"releases/{version_release['id']}", {"make_latest": "true"})
    return advance


def release_including_draft(api: Api, tag: str) -> Json | None:
    # REST's tag endpoint returns published releases only. The authenticated list
    # includes drafts for a writer, allowing a later invocation to resume staging.
    release = api.get(f"releases/tags/{tag}", missing=True)
    if release is not None:
        return object_value(release, "published release")
    matches = [row for row in api.pages("releases") if row.get("tag_name") == tag]
    require(len(matches) <= 1, f"multiple releases use immutable tag {tag}")
    return matches[0] if matches else None


def publish(api: Api, plan: ReleasePlan, directory: Path, hashes: dict[str, str]) -> Json:
    require(plan.publish, "a preview cannot publish")
    actual = tag_commit(api, plan.tag, missing=True)
    if actual is None:
        require(plan.channel == "canary", "stable publication requires an existing exact tag")
        api.write("POST", "git/refs", {"ref": f"refs/tags/{plan.tag}", "sha": plan.source.commit})
    else:
        require(actual == plan.source.commit, "immutable release tag changed")
    release = release_including_draft(api, plan.tag)
    if release is None:
        notes = (f"Source: {plan.source.commit}\n\nTree: {plan.source.tree}\n\n"
                 f"Accepted main CI: https://github.com/{plan.repository}/actions/runs/{plan.source_run}\n\n"
                 f"Native package and installation evidence: "
                 f"https://github.com/{plan.repository}/actions/runs/{plan.release_run}\n\n"
                 "Each platform includes all five programs and its pinned toolchain shelf. "
                 "SHA256SUMS and release.json bind the source, packages and executed smoke receipts.")
        release = api.write("POST", "releases", {"tag_name": plan.tag, "target_commitish": plan.source.commit,
            "name": f"blaze {plan.tag}", "body": notes, "draft": True,
            "prerelease": plan.channel == "canary", "make_latest": "false"})
    require(release.get("tag_name") == plan.tag and release.get("prerelease") == (plan.channel == "canary"),
            "existing release tag or channel differs")
    ensure_assets(api, release, directory, hashes)
    require(tag_commit(api, plan.tag) == plan.source.commit, "release tag moved during upload")
    if release.get("draft"):
        api.write("PATCH", f"releases/{release['id']}", {"draft": False, "make_latest": "false"})
    channel_dir = directory.parent / "channel-pointers"
    channel_dir.mkdir(exist_ok=True)
    advanced = promote(api, plan, channel_dir)
    return {"schema": 1, "tag": plan.tag, "source": asdict(plan.source), "channel": plan.channel,
            "channel_advanced": advanced, "url": f"https://github.com/{plan.repository}/releases/tag/{plan.tag}"}


def selftest() -> None:
    """Bounded deterministic HTTP simulation: source trust and every publication crash edge."""
    import io
    import tempfile
    import unittest

    repository = "owner/blaze"
    commits = [f"{number:040x}" for number in range(1, 5)]
    tree = "e" * 40

    def candidate(number: int) -> ReleasePlan:
        return ReleasePlan(1, repository, Source(commits[number - 1], tree), f"v0.20261129.{number}",
                           "canary", True, number, 1, number + 100, commits[number - 1], "workflow_run",
                           commits[number - 1], repository, "")

    class Interrupted(Exception):
        pass

    class MemoryGitHub:
        """Every acknowledged mutation is atomic; crashes happen before or after each call."""
        def __init__(self) -> None:
            self.repository = repository
            self.refs: dict[str, str] = {}
            self.releases: dict[int, Json] = {}
            self.assets: dict[int, dict[str, Json]] = {}
            self.rows: dict[str, Any] = {}
            self.next_id = 100
            self.writes = 0
            self.crash_at = 0
            self.crash_phase = "after"
            self.visible: list[tuple[int, ...]] = []

        def edge(self, phase: str) -> None:
            if phase == "before":
                self.writes += 1
            if self.writes == self.crash_at and phase == self.crash_phase:
                self.crash_at = 0
                raise Interrupted((self.writes, phase))

        def get(self, path: str, missing: bool = False) -> Any:
            if path in self.rows:
                return copy.deepcopy(self.rows[path])
            if path.startswith("compare/"):
                older, newer = path.removeprefix("compare/").split("...")
                return {"status": "ahead" if int(older, 16) < int(newer, 16) else "behind"}
            if path.startswith("git/ref/tags/"):
                tag = path.removeprefix("git/ref/tags/")
                if tag in self.refs:
                    return {"object": {"type": "commit", "sha": self.refs[tag]}}
            elif path.startswith("releases/tags/"):
                tag = path.removeprefix("releases/tags/")
                for release in self.releases.values():
                    # GitHub's REST tag lookup exposes published releases only.
                    if release["tag_name"] == tag and release["draft"] is False:
                        return copy.deepcopy(release)
            if missing:
                return None
            raise Refused(f"simulation has no {path}")

        def pages(self, path: str, key: str | None = None) -> list[Json]:
            if path in self.rows:
                return copy.deepcopy(self.rows[path])
            if path == "releases":
                return copy.deepcopy(list(self.releases.values()))
            matched = re.fullmatch(r"releases/([0-9]+)/assets", path)
            if matched:
                return copy.deepcopy(list(self.assets.get(int(matched[1]), {}).values()))
            raise Refused(f"simulation has no page {path}")

        def write(self, method: str, path: str, payload: Json | None = None) -> Any:
            self.edge("before")
            payload = payload or {}
            result: Json | None = None
            if method == "POST" and path == "git/refs":
                tag = payload["ref"].removeprefix("refs/tags/")
                require(tag not in self.refs, "simulation refuses duplicate tag")
                self.refs[tag] = payload["sha"]
            elif method == "POST" and path == "releases":
                require(not any(release["tag_name"] == payload["tag_name"]
                                for release in self.releases.values()), "simulation refuses duplicate release")
                self.next_id += 1
                result = {"id": self.next_id, **copy.deepcopy(payload)}
                self.releases[self.next_id] = result
                self.assets[self.next_id] = {}
            elif method == "PATCH" and re.fullmatch(r"releases/[0-9]+", path):
                result = self.releases[int(path.split("/")[-1])]
                result.update(copy.deepcopy(payload))
            elif method == "DELETE" and path.startswith("releases/assets/"):
                wanted = int(path.split("/")[-1])
                for assets in self.assets.values():
                    for name, asset in list(assets.items()):
                        if asset["id"] == wanted:
                            del assets[name]
            else:
                raise Refused(f"simulation refused {method} {path}")
            self.edge("after")
            return copy.deepcopy(result)

        def upload(self, release_id: int, file: Path) -> Json:
            self.edge("before")
            data = file.read_bytes()
            require(file.name not in self.assets[release_id], "simulation refuses clobber")
            self.next_id += 1
            asset: Json = {"id": self.next_id, "name": file.name, "size": len(data), "_bytes": data,
                           "digest": "sha256:" + hashlib.sha256(data).hexdigest()}
            self.assets[release_id][file.name] = asset
            if self.releases[release_id]["tag_name"] == "channels":
                self.visible.append(tuple(map(int, data.decode().strip().split("."))))
            self.edge("after")
            return copy.deepcopy(asset)

        def download(self, asset: Json, limit: int = MAX_JSON) -> bytes:
            require(len(asset["_bytes"]) <= limit, "simulation download exceeds bound")
            return asset["_bytes"]

    def ci_fixture() -> MemoryGitHub:
        api = MemoryGitHub()
        run = {"id": 9, "workflow_id": 10, "path": CI_WORKFLOW, "repository": {"full_name": repository},
               "head_repository": {"full_name": repository}, "event": "push", "head_branch": "main",
               "head_sha": commits[0], "status": "completed", "conclusion": "success", "run_attempt": 1,
               "created_at": "2026-11-29T00:00:00Z"}
        api.rows["actions/runs/9"] = run
        api.rows["actions/workflows/blaze.yaml"] = {"id": 10, "path": CI_WORKFLOW}
        api.rows["actions/runs/9/jobs?filter=latest"] = [
            {"name": name, "conclusion": "success"} for name in sorted(REQUIRED_JOBS)]
        return api

    def formatter_fixture() -> tuple[MemoryGitHub, FormatPlan]:
        api = ci_fixture()
        run = api.rows["actions/runs/9"]
        run["repository"]["id"] = run["head_repository"]["id"] = 41
        artifact: Json = {"id": 71, "name": FORMATTER_ARTIFACT, "size_in_bytes": 123,
                          "digest": "sha256:" + "a" * 64, "expired": False,
                          "workflow_run": {"id": 9, "head_sha": commits[0], "head_branch": "main",
                                           "repository_id": 41, "head_repository_id": 41}}
        api.rows["actions/runs/9/artifacts"] = [artifact]
        api.rows["actions/runs/91"] = {**copy.deepcopy(run), "id": 91, "workflow_id": 19,
                                       "path": FMT_WORKFLOW, "event": "workflow_run", "status": "in_progress"}
        api.rows["actions/workflows/fmt.yaml"] = {"id": 19, "path": FMT_WORKFLOW}
        api.rows["branches/main"] = {"commit": {"sha": commits[0]}}
        api.rows[f"commits/{commits[0]}"] = {"sha": commits[0], "commit": {"tree": {"sha": tree}}}
        plan = FormatPlan(1, repository, Source(commits[0], tree), 9, 1, 91, "workflow_run",
                          SourceArtifact(71, 123, "a" * 64))
        return api, plan

    def format_receipt(directory: Path, plan: FormatPlan) -> Json:
        directory.mkdir()
        for name in ("format.patch", "first.log", "second.log"):
            (directory / name).write_bytes(b"")
        result: Json = {"schema": 1, "complete": True, "plan": asdict(plan), "formatting_ok": True,
                        "first_status": 0, "second_status": 0, "tree": plan.source.tree, "paths": [],
                        "binaries": {"blaze-fmt": "a" * 64},
                        "patch_sha256": file_sha(directory / "format.patch"),
                        "logs": {name: file_sha(directory / name) for name in ("first.log", "second.log")}}
        (directory / "receipt.json").write_text(json.dumps(result))
        return result

    def binary_tar(path: Path, source: Source, *, plant: str = "") -> None:
        header = bytearray(64)
        header[:6], header[16:18], header[18:20] = b"\x7fELF\x02\x01", b"\x02\0", b"\xb7\0"
        if plant == "machine":
            header[18:20] = b"\x3e\0"
        contents = {"blaze-fmt": bytes(header)}
        manifest: Json = {"schema": 1, "kind": "formatter", "source": asdict(source),
                    "target": FORMATTER_TARGET, "toolchain": "nightly-2026-10-27",
                    "binaries": {name: hashlib.sha256(data).hexdigest() for name, data in contents.items()}}
        binary = manifest["binaries"]["blaze-fmt"]
        proof: Json = {"schema": 1, "kind": "formatter", "complete": True, "binary_sha256": binary,
                 "after_sha256": binary, "error": None, "path": "", "shelf": False,
                 "dirty_sha256": "1" * 64, "formatted_sha256": "2" * 64,
                 "checks": [{"name": name, "returncode": status,
                             "source_sha256": ("1" if name == "dirty" else "3" if name == "parse" else "2") * 64}
                            for name, status in FORMATTER_CHECKS]}
        if plant == "proof":
            proof["checks"] = []
        contents[FORMATTER_MANIFEST] = json.dumps(manifest).encode()
        contents[FORMATTER_PROOF] = json.dumps(proof).encode()
        if plant == "bytes":
            contents["blaze-fmt"] += b"altered"
        with tarfile.open(path, "w:gz") as tar:
            for name, data in contents.items():
                entry = tarfile.TarInfo("./" + ("../escaped" if plant == "path" and name == "blaze-fmt" else name))
                entry.mode = 0o755 if name == "blaze-fmt" else 0o644
                entry.size = len(data)
                if plant == "link" and name == "blaze-fmt":
                    entry.type, entry.linkname, entry.size = tarfile.SYMTYPE, "outside", 0
                tar.addfile(entry, io.BytesIO(data))
                if plant == "duplicate" and name == "blaze-fmt":
                    tar.addfile(entry, io.BytesIO(data))

    def assets_for(path: Path, plan: ReleasePlan) -> dict[str, str]:
        path.mkdir()
        (path / "release.json").write_text(json.dumps({"schema": 1, "plan": asdict(plan)}))
        (path / "payload").write_text(plan.source.commit)
        return {file.name: file_sha(file) for file in path.iterdir()}

    def interrupted_publication(root: Path, crash_at: int, phase: str, *, existing_channel: bool = True) -> int:
        api = MemoryGitHub()
        plans = [candidate(number) for number in (1, 2, 3)]
        paths = [root / str(number) for number in (1, 2, 3)]
        hashes = [assets_for(path, plan) for path, plan in zip(paths, plans, strict=True)]
        if existing_channel:
            publish(api, plans[0], paths[0], hashes[0])
        api.writes, api.crash_at, api.crash_phase = 0, crash_at, phase
        interrupted = False
        try:
            publish(api, plans[2], paths[2], hashes[2])
        except Interrupted:
            interrupted = True
        writes = api.writes
        require(interrupted == (crash_at != 0),
                f"requested interruption was not reached: phase={phase}, write={crash_at}, actual writes={writes}")
        # A late older pipeline runs before recovery of the newest one.
        api.crash_at = 0
        publish(api, plans[1], paths[1], hashes[1])
        publish(api, plans[2], paths[2], hashes[2])
        # The invariant: every visible pointer is complete and versions never go backward.
        assert api.visible == sorted(api.visible), (crash_at, phase, api.visible)
        current = read_channels(api.get("releases/tags/channels")["body"])["canary"]
        assert current == Channel(plans[2].version, plans[2].source, plans[2].source_run)
        for plan in plans if existing_channel else plans[1:]:
            assert api.refs[plan.tag] == plan.source.commit
            release = api.get(f"releases/tags/{plan.tag}")
            assert release["draft"] is False
            assert set(api.assets[release["id"]]) == {"release.json", "payload"}
        return writes

    mutation_counts: dict[bool, int] = {}
    completed_schedules = 0

    class Checks(unittest.TestCase):
        def test_formatter_requires_exact_full_main_ci_and_artifact_provenance(self) -> None:
            api, plan = formatter_fixture()
            self.assertEqual(validate_format_plan(plan, api)["id"], 91)
            with tempfile.TemporaryDirectory() as temporary:
                event = Path(temporary) / "event.json"
                event.write_text(json.dumps({"repository": {"full_name": repository},
                                             "workflow_run": api.rows["actions/runs/9"]}))
                given = PlanInput("fmt-plan", repository, "workflow_run", str(event), commits[0],
                                  "refs/heads/main", 91, str(Path(temporary) / "outputs"), "GH_TOKEN")
                self.assertEqual(plan_format(given, api), plan)
                api.rows["branches/main"]["commit"]["sha"] = commits[1]
                with self.assertRaisesRegex(Refused, "superseded"):
                    plan_format(given, api)
            mutations: tuple[tuple[str, str, object], ...] = (
                ("actions/runs/9", "event", "workflow_dispatch"),
                ("actions/runs/9", "conclusion", "failure"),
                ("actions/runs/9", "head_sha", commits[1]),
                ("actions/runs/9", "run_attempt", 2),
                ("actions/runs/91", "path", RELEASE_WORKFLOW),
                ("actions/runs/91", "event", "pull_request"),
                ("artifact", "expired", True), ("artifact", "digest", ""),
                ("artifact", "size_in_bytes", 0), ("artifact", "id", 72),
                ("origin", "head_sha", commits[1]), ("origin", "repository_id", 42),
                ("origin", "head_repository_id", 42), ("origin", "head_branch", "feature"),
            )
            for where, key, value in mutations:
                with self.subTest(where=where, key=key):
                    api, plan = formatter_fixture()
                    row = (api.rows["actions/runs/9/artifacts"][0] if where in ("artifact", "origin")
                           else api.rows[where])
                    if where == "origin":
                        row = row["workflow_run"]
                    row[key] = value
                    with self.assertRaises(Refused):
                        validate_format_plan(plan, api)
            for duplicate in (False, True):
                api, plan = formatter_fixture()
                if duplicate:
                    api.rows["actions/runs/9/artifacts"] *= 2
                else:
                    api.rows["actions/runs/9/jobs?filter=latest"].pop()
                with self.assertRaises(Refused):
                    validate_format_plan(plan, api)

        def test_formatter_transport_and_binary_identity_refuse_altered_or_unsafe_bytes(self) -> None:
            _, plan = formatter_fixture()
            with tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                archive = root / "artifact.zip"
                archive.write_bytes(b"authenticated artifact bytes")
                identity = SourceArtifact(71, archive.stat().st_size, file_sha(archive))
                verify_archive_transport(archive, identity)
                archive.write_bytes(b"Authenticated artifact bytes")
                with self.assertRaisesRegex(Refused, "SHA-256"):
                    verify_archive_transport(archive, identity)
                for plant in ("", "bytes", "path", "link", "duplicate", "machine", "proof"):
                    tar = root / ("binary-" + plant + ".tar.gz")
                    binary_tar(tar, plan.source, plant=plant)
                    if plant:
                        with self.subTest(plant=plant), self.assertRaises(ValueError):
                            extract_formatter(tar, root / ("bin-" + plant), plan.source, "nightly-2026-10-27")
                    else:
                        actual = extract_formatter(tar, root / "bin-good", plan.source, "nightly-2026-10-27")
                        self.assertEqual(actual["source"], asdict(plan.source))
                        self.assertEqual(set(actual["binaries"]), {"blaze-fmt"})
                tar = root / "wrong-source.tar.gz"
                binary_tar(tar, Source(commits[1], tree))
                with self.assertRaisesRegex(ValueError, "source"):
                    extract_formatter(tar, root / "wrong-source", plan.source, "nightly-2026-10-27")

        def test_formatter_empty_evidence_is_valid_and_both_pass_statuses_remain_authoritative(self) -> None:
            _, plan = formatter_fixture()
            self.assertTrue(fixed_format(0, 0, tree, tree))
            self.assertFalse(fixed_format(1, 1, tree, tree))
            for first, second, after in ((0, 1, tree), (1, 0, tree), (2, 2, tree),
                                         (0, -9, tree), (False, 0, tree), (0, 0, commits[0])):
                with self.subTest(first=first, second=second, tree=after), self.assertRaises(Refused):
                    fixed_format(first, second, tree, after)
            with tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                original = root / "original"
                result = format_receipt(original, plan)
                archive = root / "evidence.zip"
                with zipfile.ZipFile(archive, "w") as zipped:
                    for file in original.iterdir():
                        zipped.write(file, file.name)
                restored = root / "restored"
                restored.mkdir()
                artifact_members(archive, {"receipt.json", "format.patch", "first.log", "second.log"}, restored)
                self.assertEqual(verify_format_result(plan, restored), result)
                self.assertEqual((restored / "format.patch").read_bytes(), b"")
                (restored / "format.patch").write_bytes(b"planted patch bytes")
                with self.assertRaisesRegex(Refused, "patch bytes"):
                    verify_format_result(plan, restored)
                (restored / "format.patch").write_bytes(b"")
                result.update(first_status=1, second_status=1, formatting_ok=False)
                (restored / "receipt.json").write_text(json.dumps(result))
                self.assertIs(verify_format_result(plan, restored)["formatting_ok"], False)
                result["formatting_ok"] = True
                (restored / "receipt.json").write_text(json.dumps(result))
                with self.assertRaisesRegex(Refused, "success claim"):
                    verify_format_result(plan, restored)

        def test_formatter_patch_keeps_its_parent_and_atomic_lease_refuses_a_racing_main(self) -> None:
            for racing in (False, True):
                with self.subTest(racing=racing), tempfile.TemporaryDirectory() as temporary:
                    root = Path(temporary)
                    checkout, remote, evidence = root / "checkout", root / "remote.git", root / "evidence"
                    checkout.mkdir()
                    evidence.mkdir()
                    git_bytes(checkout, "init", "--initial-branch=main")
                    git_bytes(checkout, "config", "user.name", "formatter control")
                    git_bytes(checkout, "config", "user.email", "formatter@example.invalid")
                    (checkout / "main.rs").write_text("fn main(){}\n")
                    (checkout / "README.md").write_text("unchanged\n")
                    git_bytes(checkout, "add", ".")
                    git_bytes(checkout, "commit", "-m", "source")
                    source = Source(git_bytes(checkout, "rev-parse", "HEAD").decode().strip(),
                                    git_bytes(checkout, "rev-parse", "HEAD^{tree}").decode().strip())
                    git_bytes(root, "init", "--bare", str(remote))
                    git_bytes(checkout, "remote", "add", "origin", str(remote))
                    git_bytes(checkout, "push", "origin", "HEAD:refs/heads/main")
                    (checkout / "README.md").write_text("planted non-Rust edit\n")
                    with self.assertRaisesRegex(Refused, "non-Rust"):
                        formatting_tree(checkout)
                    git_bytes(checkout, "restore", "README.md")
                    (checkout / "main.rs").write_text("fn main() {}\n")
                    formatted_tree, paths = formatting_tree(checkout)
                    patch = git_bytes(checkout, "diff", "--cached", "--binary", "HEAD", "--")
                    (evidence / "format.patch").write_bytes(patch)
                    git_bytes(checkout, "reset", "--hard", source.commit)
                    commit = commit_format(checkout, source, evidence, {"tree": formatted_tree, "paths": paths})
                    if racing:
                        other = git_bytes(checkout, "commit-tree", source.tree, "-p", source.commit,
                                          "-m", "independent main update").decode().strip()
                        git_bytes(checkout, "push", "origin", f"{other}:refs/heads/main")
                        with self.assertRaises(Refused):
                            push_format(checkout, source, commit)
                        self.assertEqual(git_bytes(remote, "rev-parse", "refs/heads/main").decode().strip(), other)
                        # The planted missing lease demonstrably overwrites the competing commit;
                        # the preceding oracle rejects that state, not merely the option spelling.
                        git_bytes(checkout, "push", "--force", "origin", f"{commit}:refs/heads/main")
                        self.assertNotEqual(git_bytes(remote, "rev-parse", "refs/heads/main").decode().strip(), other)
                    else:
                        push_format(checkout, source, commit)
                        self.assertEqual(git_bytes(remote, "rev-parse", "refs/heads/main").decode().strip(), commit)

        def test_draft_lookup_uses_paginated_writer_listing_and_keeps_the_bound(self) -> None:
            class LookupGitHub(GitHub):
                def __init__(self) -> None:
                    self.repository = repository
                    self.requests: list[str] = []
                    self.rows: dict[str, Any] = {}

                def request(self, method: str, path: str, payload: Json | None = None,
                            file: Path | None = None, missing: bool = False) -> Any:
                    require(method == "GET" and payload is None and file is None, "lookup must be read-only")
                    self.requests.append(path)
                    require(path in self.rows, f"unexpected lookup request {path}")
                    result = self.rows[path]
                    require(result is not None or missing, "missing result was not allowed")
                    return copy.deepcopy(result)

            api = LookupGitHub()
            tag = candidate(1).tag
            prefix = f"/repos/{repository}/"
            api.rows[prefix + f"releases/tags/{tag}"] = None
            unrelated = [{"id": number, "tag_name": f"unrelated-{number}", "draft": False}
                         for number in range(100)]
            draft = {"id": 500, "tag_name": tag, "draft": True}
            api.rows[prefix + "releases?per_page=100&page=1"] = unrelated
            api.rows[prefix + "releases?per_page=100&page=2"] = [draft]
            self.assertEqual(release_including_draft(api, tag), draft)
            self.assertEqual(len(api.requests), 3)
            api.requests.clear()
            api.rows[prefix + f"releases/tags/{tag}"] = {**draft, "draft": False}
            self.assertEqual(release_including_draft(api, tag), {**draft, "draft": False})
            self.assertEqual(len(api.requests), 1)
            api.rows[prefix + f"releases/tags/{tag}"] = None
            api.rows[prefix + "releases?per_page=100&page=2"] = [draft, draft]
            with self.assertRaisesRegex(Refused, "multiple releases"):
                release_including_draft(api, tag)
            for page in range(1, MAX_PAGES + 1):
                api.rows[prefix + f"releases?per_page=100&page={page}"] = unrelated
            api.requests.clear()
            with self.assertRaisesRegex(Refused, "exceeds .* pages"):
                release_including_draft(api, tag)
            self.assertEqual(len(api.requests), MAX_PAGES + 1)

        def test_full_main_ci_rejects_every_untrusted_origin_and_incomplete_gate(self) -> None:
            full_main_run(ci_fixture(), 9, commits[0], 1)
            changes = {
                "event": "pull_request", "head_branch": "other", "head_sha": commits[1],
                "status": "in_progress", "conclusion": "failure", "workflow_id": 99,
                "path": ".github/workflows/other.yaml", "repository": {"full_name": "attacker/blaze"},
                "head_repository": {"full_name": "attacker/blaze"}, "run_attempt": 2,
            }
            for key, value in changes.items():
                with self.subTest(field=key):
                    api = ci_fixture()
                    api.rows["actions/runs/9"][key] = value
                    with self.assertRaises(Refused):
                        full_main_run(api, 9, commits[0], 1)
            for conclusion in ("skipped", "failure", None):
                api = ci_fixture()
                api.rows["actions/runs/9/jobs?filter=latest"][0]["conclusion"] = conclusion
                with self.assertRaises(Refused):
                    full_main_run(api, 9, commits[0])

        def test_preview_roundtrip_cannot_become_publishing_or_use_unknown_fields(self) -> None:
            plan = ReleasePlan(1, repository, Source(commits[0], tree), "v0.0.123", "preview", False,
                               0, 0, 123, commits[0], "pull_request", commits[1], repository, commits[2])
            self.assertEqual(release_plan(asdict(plan)), plan)
            for change in ({"publish": True}, {"channel": "canary"}, {"source_run": 9}, {"extra": True}):
                with self.assertRaises(Refused):
                    release_plan({**asdict(plan), **change})

        def test_dispatch_tag_is_resolved_and_publish_ref_must_be_main(self) -> None:
            api = ci_fixture()
            api.refs["v0.20261129.1"] = commits[0]
            api.rows["branches/main"] = {"commit": {"sha": commits[2]}}
            api.rows[f"commits/{commits[0]}"] = {"sha": commits[0], "commit": {"tree": {"sha": tree}}}
            api.rows[f"actions/workflows/blaze.yaml/runs?event=push&status=success&head_sha={commits[0]}"] = [
                api.rows["actions/runs/9"]]
            api.rows["actions/workflows/release.yaml"] = {"id": 20, "path": RELEASE_WORKFLOW}
            api.rows["actions/runs/100"] = {"id": 100, "workflow_id": 20,
                "repository": {"full_name": repository}, "head_repository": {"full_name": repository},
                "head_sha": commits[2], "event": "workflow_dispatch", "path": RELEASE_WORKFLOW}
            with tempfile.TemporaryDirectory() as temporary:
                event = Path(temporary) / "event.json"
                event.write_text(json.dumps({"repository": {"full_name": repository},
                    "inputs": {"tag": "v0.20261129.1", "publish": "true"}}))
                given = PlanInput("plan", repository, "workflow_dispatch", str(event), commits[2],
                                  "refs/heads/main", 100, str(Path(temporary) / "output"), "GH_TOKEN")
                plan = plan_release(given, api)
                self.assertEqual(plan.source.commit, commits[0])
                self.assertEqual(plan.control_commit, commits[2])
                with self.assertRaisesRegex(Refused, "control code on main"):
                    plan_release(replace(given, workflow_ref="refs/heads/feature"), api)
                api.refs["v0.20261129.1"] = commits[3]
                with self.assertRaisesRegex(Refused, "main history"):
                    plan_release(given, api)

        def test_pr_artifacts_bind_api_head_and_the_exact_synthetic_merge_separately(self) -> None:
            api = MemoryGitHub()
            merge, base, head = commits[2], commits[0], commits[1]
            plan = ReleasePlan(1, repository, Source(merge, tree), "v0.0.123", "preview", False,
                               0, 0, 123, merge, "pull_request", head, "contributor/blaze", base)
            api.rows[f"commits/{merge}"] = {"sha": merge, "commit": {"tree": {"sha": tree}},
                                           "parents": [{"sha": base}, {"sha": head}]}
            api.rows["actions/workflows/release.yaml"] = {"id": 20, "path": RELEASE_WORKFLOW}
            api.rows["actions/runs/123"] = {"id": 123, "workflow_id": 20, "repository": {"full_name": repository},
                "head_repository": {"full_name": "contributor/blaze"}, "head_sha": head,
                "event": "pull_request", "path": RELEASE_WORKFLOW}
            api.rows["actions/runs/123/jobs?filter=latest"] = [
                {"name": name, "conclusion": "success"} for name in (
                    "validate release source and main CI",
                    *(f"build release {target}" for target in TARGETS),
                    *(f"install and smoke {target}" for target in TARGETS))]
            api.rows["actions/runs/123/artifacts"] = [
                {"name": f"{prefix}-{target}", "expired": False, "digest": "sha256:" + "a" * 64,
                 "workflow_run": {"id": 123, "head_sha": head}}
                for prefix in ("native-build", "release") for target in TARGETS]
            validate_provenance(plan, api)
            # Regression: GitHub runs/artifacts name the PR HEAD, while checkout names MERGE.
            api.rows["actions/runs/123"]["head_sha"] = merge
            with self.assertRaisesRegex(Refused, "run provenance"):
                validate_provenance(plan, api)
            api.rows["actions/runs/123"]["head_sha"] = head
            api.rows[f"commits/{merge}"]["parents"][0]["sha"] = commits[3]
            with self.assertRaisesRegex(Refused, "exact synthetic merge"):
                validate_provenance(plan, api)
            api.rows[f"commits/{merge}"]["parents"][0]["sha"] = base
            artifacts = api.rows["actions/runs/123/artifacts"]
            for artifact in artifacts:
                for field, wrong in (("expired", True), ("digest", "a" * 64),
                                     ("workflow_run", {"id": 999, "head_sha": head}),
                                     ("workflow_run", {"id": 123, "head_sha": merge})):
                    prior = artifact[field]
                    artifact[field] = wrong
                    with self.assertRaises(Refused):
                        validate_provenance(plan, api)
                    artifact[field] = prior
            artifacts.append(copy.deepcopy(artifacts[0]))
            with self.assertRaisesRegex(Refused, "exactly one"):
                validate_provenance(plan, api)
            artifacts.pop()
            jobs = api.rows["actions/runs/123/jobs?filter=latest"]
            for job in jobs:
                job["conclusion"] = "failure"
                with self.assertRaisesRegex(Refused, "release job"):
                    validate_provenance(plan, api)
                job["conclusion"] = "success"
            for index in range(len(jobs)):
                absent = jobs.pop(index)
                with self.assertRaisesRegex(Refused, "release job"):
                    validate_provenance(plan, api)
                jobs.insert(index, absent)
            with self.assertRaisesRegex(Refused, "verify the complete native release"):
                validate_provenance(plan, api, publishing=True)
            jobs.append({"name": "verify the complete native release", "conclusion": "success"})
            validate_provenance(plan, api, publishing=True)
            jobs[-1]["conclusion"] = "failure"
            with self.assertRaisesRegex(Refused, "verify the complete native release"):
                validate_provenance(plan, api, publishing=True)

        def test_receipts_require_all_platforms_exact_bytes_and_each_executed_smoke_phase(self) -> None:
            plan = candidate(1)
            pin = "b" * 64
            binaries = {name: hashlib.sha256(name.encode()).hexdigest() for name in BINARIES}
            manifest = {"toolchain_pin": pin, "files": {
                name: {"sha256": digest} for name, digest in binaries.items()}}

            def fixture(directory: Path) -> None:
                for target in TARGETS:
                    archives: dict[str, str] = {}
                    for extension in ("gz", "xz"):
                        name = f"blaze-{plan.tag}-{target}.tar.{extension}"
                        (directory / name).write_text(name)
                        archives[name] = file_sha(directory / name)
                        (directory / (name + ".sha256")).write_text(f"{archives[name]}  {name}\n")
                    common: Json = {"schema": 1, "complete": True, "repository": repository,
                              "version": plan.version, "target": target, "source": asdict(plan.source),
                              "toolchain_pin": pin, "binaries": binaries,
                              "host": {"system": RECEIPT_HOSTS[target][0], "machine": RECEIPT_HOSTS[target][1],
                                       "release": "fixture-build-kernel", "version": "fixture build version"}}
                    build: Json = {**common, "kind": "build", "archives": archives,
                                   "build": {"profile": "release", "features": ["blaze-cli/llvm"], "llvm_sha256": "f" * 64}}
                    if target == "aarch64-apple-darwin":
                        build["build"]["image_path_tests"] = {
                            "tests": list(MAC_IMAGE_TESTS), "passed": 2, "log_sha256": "d" * 64}
                        build["build"]["llvm_libcall_tests"] = {
                            "tests": list(LLVM_LIBCALL_TESTS), "passed": 1, "ignored": 0, "log_sha256": "e" * 64}
                    quote = (f"blaze-smoke 2\ntree {tree}\nbinary {binaries['blaze']}\nhost {SMOKE_HOSTS[target]} 2\n"
                             + "".join(f"hello {phase} ok 0.1s\n" for phase in (
                                 "cold", "no-op", "body-edit", "comment", "check", "test")) + "verdict ok\n")
                    gzip = f"blaze-{plan.tag}-{target}.tar.gz"
                    smoke = {**common, "kind": "smoke", "quote": quote,
                             "host": {**common["host"], "release": "fixture-smoke-kernel"},
                             "archive": {"name": gzip, "sha256": archives[gzip]},
                             "release_export": {"sha256": "c" * 64, "stdout": "hello from source: 1\n"}}
                    (directory / f"build-{target}.json").write_text(json.dumps(build))
                    (directory / f"smoke-{target}.json").write_text(json.dumps(smoke))

            def verified(path: Path, repo: str, version: str, target: str,
                         source: dict[str, str] | None) -> Json:
                self.assertEqual((repo, version, source), (repository, plan.version, asdict(plan.source)))
                self.assertIn(target, TARGETS)
                self.assertTrue(path.is_file())
                return manifest

            with tempfile.TemporaryDirectory() as temporary:
                directory = Path(temporary)
                fixture(directory)
                self.assertEqual(len(verify_files(plan, directory, verified)), 6 * len(TARGETS))
                mac_path = directory / f"build-{TARGETS[0]}.json"
                original_mac = json.loads(mac_path.read_text())
                missing_mac = copy.deepcopy(original_mac)
                del missing_mac["build"]["image_path_tests"]
                mac_path.write_text(json.dumps(missing_mac))
                with self.assertRaisesRegex(Refused, "macOS executable identity"):
                    verify_files(plan, directory, verified)
                mac_path.write_text(json.dumps(original_mac))
                missing_libcall = copy.deepcopy(original_mac)
                del missing_libcall["build"]["llvm_libcall_tests"]
                mac_path.write_text(json.dumps(missing_libcall))
                with self.assertRaisesRegex(Refused, "macOS LLVM libcall"):
                    verify_files(plan, directory, verified)
                for field, value in (("tests", []), ("tests", ["unrelated::passing_test"]),
                                     ("passed", 0), ("passed", 2), ("passed", True),
                                     ("ignored", 1), ("ignored", False), ("log_sha256", "not a digest")):
                    wrong_libcall = copy.deepcopy(original_mac)
                    wrong_libcall["build"]["llvm_libcall_tests"][field] = value
                    mac_path.write_text(json.dumps(wrong_libcall))
                    with self.assertRaisesRegex(Refused, "macOS LLVM libcall"):
                        verify_files(plan, directory, verified)
                mac_path.write_text(json.dumps(original_mac))
                smoke_path = directory / f"smoke-{TARGETS[0]}.json"
                original = json.loads(smoke_path.read_text())
                for path in (mac_path, smoke_path):
                    receipt = json.loads(path.read_text())
                    for host in (None, {}, {**receipt["host"], "system": "Linux"},
                                 {**receipt["host"], "machine": "x86_64"},
                                 {**receipt["host"], "release": ""},
                                 {**receipt["host"], "version": False}):
                        path.write_text(json.dumps({**receipt, "host": host}))
                        with self.assertRaisesRegex(Refused, "host"):
                            verify_files(plan, directory, verified)
                    path.write_text(json.dumps(receipt))
                for field, value in (("complete", False), ("source", asdict(candidate(2).source)),
                                     ("archive", {"name": "other", "sha256": "d" * 64}),
                                     ("quote", original["quote"].replace("hello test ok 0.1s\n", "")),
                                     ("quote", original["quote"].replace("host macos-aarch64 2", "host linux 2")),
                                     ("quote", original["quote"].replace("hello cold", "hello no-op", 1)),
                                     ("quote", original["quote"] + "hello check FAILED 0.1s\n"),
                                     ("release_export", {"sha256": "c" * 64, "stdout": "wrong\n"}),
                                     ("binaries", {**binaries, "blaze-serve": "0" * 64})):
                    smoke_path.write_text(json.dumps({**original, field: value}))
                    with self.assertRaises(Refused):
                        verify_files(plan, directory, verified)
                smoke_path.write_text(json.dumps(original))
                (directory / "unexpected.py").write_text("raise RuntimeError('must never execute')")
                with self.assertRaisesRegex(Refused, "inventory"):
                    verify_files(plan, directory, verified)
                (directory / "unexpected.py").unlink()
                smoke_path.unlink()
                with self.assertRaises(Refused):
                    verify_files(plan, directory, verified)

        def test_source_ancestry_and_stable_version_both_order_channels(self) -> None:
            api = MemoryGitHub()
            old = Channel("0.20261129.2", candidate(2).source, 2)
            self.assertFalse(advances(api, "canary", old, Channel("0.20261130.99", candidate(1).source, 99)))
            self.assertFalse(advances(api, "stable", old, Channel("0.20261129.1", candidate(3).source, 3)))
            self.assertTrue(advances(api, "stable", old, Channel("0.20261129.3", candidate(3).source, 3)))

        def test_every_publication_write_survives_interruption_and_late_older_run(self) -> None:
            nonlocal completed_schedules
            for existing_channel in (False, True):
                with tempfile.TemporaryDirectory() as temporary:
                    writes = interrupted_publication(Path(temporary), 0, "after", existing_channel=existing_channel)
                self.assertGreater(writes, 0)
                mutation_counts[existing_channel] = writes
                for phase in ("before", "after"):
                    for crash_at in range(1, writes + 1):
                        with (self.subTest(existing_channel=existing_channel, phase=phase, write=crash_at),
                              tempfile.TemporaryDirectory() as temporary):
                            interrupted_publication(Path(temporary), crash_at, phase, existing_channel=existing_channel)
                            completed_schedules += 1
                    # The old fixed range counted unreachable positions as coverage.
                    with (tempfile.TemporaryDirectory() as temporary,
                          self.assertRaisesRegex(Refused, "requested interruption was not reached")):
                        interrupted_publication(Path(temporary), writes + 1, phase, existing_channel=existing_channel)

        def test_oracle_catches_pointer_written_before_authoritative_state(self) -> None:
            original = globals()["promote"]
            with tempfile.TemporaryDirectory() as temporary:
                writes = interrupted_publication(Path(temporary), 0, "after")

            def planted(api: Api, plan: ReleasePlan, directory: Path) -> bool:
                release = api.get("releases/tags/channels", missing=True)
                if release is None:
                    return original(api, plan, directory)
                channels = read_channels(release["body"])
                value = Channel(plan.version, plan.source, plan.source_run)
                advance = advances(api, plan.channel, channels.get(plan.channel), value)
                if advance:
                    channels[plan.channel] = value
                # Planted bug: expose new bytes before recording their monotonic generation.
                reconcile_channels(api, release, channels, directory)
                api.write("PATCH", f"releases/{release['id']}", {"body": channel_body(channels)})
                return advance

            caught = False
            globals()["promote"] = planted
            try:
                for crash_at in range(1, writes + 1):
                    with tempfile.TemporaryDirectory() as temporary:
                        try:
                            interrupted_publication(Path(temporary), crash_at, "after")
                        except AssertionError:
                            caught = True
                            break
            finally:
                globals()["promote"] = original
            self.assertTrue(caught, "monotonicity oracle failed to catch the planted publication-order bug")

        def test_immutable_assets_never_clobber_and_preview_never_mutates(self) -> None:
            api = MemoryGitHub()
            plan = candidate(1)
            with tempfile.TemporaryDirectory() as temporary:
                directory = Path(temporary) / "assets"
                hashes = assets_for(directory, plan)
                publish(api, plan, directory, hashes)
                before = copy.deepcopy(api.releases), copy.deepcopy(api.assets), copy.deepcopy(api.refs)
                (directory / "payload").write_text("different bytes")
                with self.assertRaisesRegex(Refused, "no clobber"):
                    publish(api, plan, directory, {**hashes, "payload": file_sha(directory / "payload")})
                self.assertEqual((api.releases, api.assets, api.refs), before)
                preview = ReleasePlan(1, repository, plan.source, "v0.0.2", "preview", False, 0, 0, 2,
                                      plan.source.commit, "pull_request", commits[1], repository, commits[2])
                with self.assertRaisesRegex(Refused, "preview"):
                    publish(api, preview, directory, hashes)
                self.assertEqual((api.releases, api.assets, api.refs), before)

    result = unittest.TextTestRunner(verbosity=2).run(unittest.defaultTestLoader.loadTestsFromTestCase(Checks))
    require(result.wasSuccessful(), "publication selfcheck failed")
    print(f"release publication: {result.testsRun} controls passed; {completed_schedules} reached crash schedules "
          f"(initial publication: {mutation_counts[False]} writes; existing channel: {mutation_counts[True]} writes); "
          "unreachable schedules rejected and the planted-order control executed")


def compiler_main(raw: Json) -> None:
    kind = raw.get("kind")
    if kind == "selftest":
        require(set(raw) == {"kind"}, "selftest accepts no other fields")
        selftest()
        return
    if kind in ("fmt-seal", "fmt-verify"):
        tool = record(FormatToolInput, raw)
        directory = Path(tool.dir).resolve(strict=True)
        source = record(Source, dist_build_identity.source())
        toolchain = (Path(__file__).resolve().parents[2] / "pins/toolchain").read_text().strip()
        if kind == "fmt-seal":
            require({path.name for path in directory.iterdir()} == {"blaze-fmt"},
                    "formatter seal requires only the newly copied tool")
            identity = formatter_identity(directory, source, toolchain)
            manifest = directory / FORMATTER_MANIFEST
            with manifest.open("x") as output:
                output.write(json.dumps(identity, indent=2, sort_keys=True) + "\n")
            manifest.chmod(0o644)
        else:
            identity = verify_formatter_payload(directory, source, toolchain)
        print(json.dumps(identity, sort_keys=True))
        return
    if kind == "fmt-plan":
        given = record(PlanInput, raw)
        api = GitHub(given.repository, given.token_env)
        try:
            formatter = plan_format(given, api)
        except (NotFullCI, SupersededFormat) as error:
            require(given.event_name == "workflow_run", str(error))
            with Path(given.outputs).open("a") as output:
                output.write("eligible=false\n")
            print(f"fmt: ineligible main run: {error}")
            return
        encoded = json.dumps(asdict(formatter), separators=(",", ":"), sort_keys=True)
        with Path(given.outputs).open("a") as output:
            output.write(f"eligible=true\nsource={formatter.source.commit}\nplan={encoded}\n")
        print(encoded)
        return
    if kind in ("fmt-run", "fmt-write"):
        selected = record(FormatInput, raw)
        formatter = format_plan(selected.plan)
        api = GitHub(formatter.repository, selected.token_env)
        formatted = run_format(selected, api) if kind == "fmt-run" else write_format(selected, api)
        with Path(selected.outputs).open("a") as output:
            if kind == "fmt-run":
                output.write(f"formatting_ok={str(formatted['formatting_ok']).lower()}\n"
                             f"first_status={formatted['first_status']}\nsecond_status={formatted['second_status']}\n")
            else:
                output.write(f"mode={formatted['mode']}\n")
        print(json.dumps(formatted, sort_keys=True))
        return
    if kind == "plan":
        given = record(PlanInput, raw)
        api = GitHub(given.repository, given.token_env)
        try:
            plan = plan_release(given, api)
        except NotFullCI as error:
            require(given.event_name == "workflow_run", str(error))
            with Path(given.outputs).open("a") as output:
                output.write("eligible=false\npublish=false\n")
            print(f"release: ineligible main run: {error}")
            return
        encoded = json.dumps(asdict(plan), separators=(",", ":"), sort_keys=True)
        with Path(given.outputs).open("a") as output:
            output.write(f"eligible=true\npublish={str(plan.publish).lower()}\n"
                         f"source={plan.source.commit}\nversion={plan.version}\nplan={encoded}\n")
        print(encoded)
        return
    require(kind in ("verify", "publish"), f"unknown compiler publication command {kind!r}")
    given = record(AssetsInput, raw)
    plan = release_plan(given.plan)
    api = GitHub(plan.repository, given.token_env)
    validate_provenance(plan, api, kind == "publish")
    directory = Path(given.dir).resolve(strict=True)
    hashes = assemble(plan, directory, verify_files(plan, directory))
    result = (publish(api, plan, directory, hashes) if kind == "publish" else
              {"schema": 1, "verified": True, "plan": asdict(plan), "assets": hashes})
    Path(given.result).write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
    print(json.dumps(result, sort_keys=True))


def main() -> None:
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    text = sys.argv[1]
    text = sys.stdin.read() if text == "-" else (text if text.lstrip().startswith("{") else Path(text).read_text())
    raw = object_value(json.loads(text), "input")
    if raw.get("kind") not in ("native", "release", "channels"):
        compiler_main(raw)
        return
    it = typed(text)
    puts = planned(it)
    if it.run:
        try:
            asyncio.run(run(puts))
        except* Failed as failed:
            sys.exit("\n".join(str(e) for e in failed.exceptions))
        print(f"r2.py: put {len(puts)} objects into {BUCKET}")
    else:
        for one in puts:
            print(shlex.join(one.command()))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, TypeError, KeyError, subprocess.SubprocessError,
            tarfile.TarError, zipfile.BadZipFile) as error:
        sys.exit(f"release publication: {error}")
