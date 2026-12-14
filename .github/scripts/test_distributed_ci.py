#!/usr/bin/env python3
"""Hold the real CI shell to exact source identities and complete acceptance receipts.

Executable fixtures only test the harness and refusal paths; real compiler acceptance is
owned by the required hosted source and production jobs.
"""
import contextlib
import copy
import dataclasses
import importlib.util
import io
import json
import os
import shlex
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import dist_build_identity as identity
import land

ROOT = Path(__file__).resolve().parents[2]
MAIN = ROOT / ".github/workflows/blaze.yaml"
STANDALONE = ROOT / ".github/workflows/standalone-cli.yaml"
STAGE_CLI = ROOT / ".github/scripts/standalone-cli.sh"
CONTROLS = (ROOT / ".github/distributed-controls.txt").read_text().splitlines()
NATIVE_ONLY_CONTROLS = (ROOT / ".github/distributed-native-controls.txt").read_text().splitlines()
NATIVE_CONTROLS = CONTROLS + NATIVE_ONLY_CONTROLS
PASSED = "distv2: every check passed\n"

def step_fields(workflow: Path, name: str) -> list[str]:
    """Read one explicit workflow or composite-action step, preserving body indentation."""
    lines = workflow.read_text().splitlines()
    matches = [i for i, line in enumerate(lines) if line.strip() == f"- name: {name}"]
    if len(matches) != 1:
        raise AssertionError(f"{workflow.name} must have exactly one {name} step")
    at = matches[0]
    indent = len(lines[at]) - len(lines[at].lstrip()) + 2
    fields = []
    for line in lines[at + 1:]:
        if line and not line.startswith(" " * indent):
            break
        fields.append(line[indent:] if line else "")
    return fields


def shell_step(workflow: Path, name: str) -> str:
    """Exercise the shell CI runs, so removing a safeguard changes the test's result."""
    fields = step_fields(workflow, name)
    runs = [(i, line.removeprefix("run:").strip()) for i, line in enumerate(fields)
            if line.startswith("run:")]
    if len(runs) != 1:
        raise AssertionError(f"{name} has no shell body")
    at, value = runs[0]
    if value.startswith("'") and value.endswith("'"):
        return value[1:-1].replace("''", "'") + "\n"
    if value != "|":
        if not value or value[0] in "'\"|>!&*{[#" or ": " in value or " #" in value:
            raise AssertionError(f"{name}: unsupported shell body scalar {value!r}")
        return value + "\n"
    body = []
    for line in fields[at + 1:]:
        if line and not line.startswith("  "):
            break
        body.append(line[2:] if line else "")
    return "\n".join(body) + "\n"


def shell_command(workflow: Path, name: str) -> list[str]:
    """Match these workflows' declared Bash policy; unspecified Bash has no pipefail.

    An explicit step setting wins over the workflow default. The fixtures must not add
    pipefail when CI omitted it, or a failing compiler followed by a successful tee can pass.
    """
    source = workflow.read_text()
    declared = [line.split(":", 1)[1].strip() for line in step_fields(workflow, name)
                if line.startswith("shell:")]
    if not declared and "\ndefaults:\n  run:\n    shell: bash\n" in source.split("\njobs:\n", 1)[0]:
        declared = ["bash"]
    if not declared:
        return ["bash", "-e"]
    if declared != ["bash"]:
        raise AssertionError(f"{name}: unsupported shell policy {declared}")
    return ["bash", "--noprofile", "--norc", "-e", "-o", "pipefail"]


def compile_walk(root, tree, env, target, plant=""):
    """Run the real checkpoint protocol on a different compiler home from the link."""
    producer = root / "walk"
    producer.mkdir()
    (root / "blaze-fs").mkdir(exist_ok=True)
    (producer / "python3").symlink_to(sys.executable)
    compiler = producer / "blaze"
    compiler.write_text("""#!/usr/bin/env python3
import os, signal, sys
from pathlib import Path

signal.alarm(6)
plant = os.environ["WALK_PLANT"]
if os.environ["BLAZE_RELEASE"]:
    assert Path("crates/blaze-cli/RELEASE").read_text().strip() == os.environ["BLAZE_RELEASE"]
home = Path(os.environ["BLAZE_HOME"])
store = home / "store/f7s4"
store.mkdir(parents=True)
(home / "env-secret").write_bytes(b"private")
sources = Path.home() / ".blaze/sources"
sources.mkdir(parents=True)
pack = sources / ("d" * 64)
if plant == "source-link":
    pack.symlink_to(home / "env-secret")
elif plant != "no-source":
    pack.write_bytes(b"corrupt" if plant == "bad-source" else b"BLZFPK05registry")
(store / "head").write_bytes(b"head")
(store / "manifests-0000000000000001").write_bytes(b"manifest")
segment = store / "seg-0000000000000001"
if plant == "link":
    segment.symlink_to(home / "env-secret")
elif plant != "absent":
    segment.write_bytes(b"stub")
if plant == "early":
    sys.exit(143)
print("blaze build: finished compiling in 14790.9s", flush=True)
if plant == "deadline":
    sys.exit(124)
signal.signal(signal.SIGTERM, lambda *_: sys.exit(73 if plant == "error" else 143))
print("blaze build: lto 0/1031733 (17758s, 1 workers)", flush=True)
signal.pause()
""")
    compiler.chmod(0o700)
    env.update(HOME=str(root / "home"), BLAZE_BOOTSTRAP_VERSION="0.20261208.0", BLAZE_BOOTSTRAP_SHA256="a" * 64,
               BLAZE_HOME=str(root / "link"))
    done = subprocess.run(["bash", str(STAGE_CLI), "walk", target, str(root / "blaze-fs/blaze")],
                          cwd=tree, text=True, capture_output=True, timeout=15,
                          env={**os.environ, **env, "PATH": f"{producer}:{env['PATH']}",
                               "BLAZE_HOME": str(producer), "HOME": str(producer / "home"), "WALK_PLANT": plant,
                               "GITHUB_OUTPUT": str(producer / "output")})
    if not plant:
        if done.returncode:
            raise AssertionError(done.stdout + done.stderr)
        env["CLI_CHECKPOINT"] = (producer / "output").read_text().strip().removeprefix("checkpoint=")
    return done


class ReleaseBuildTests(unittest.TestCase):
    """Execute the real shell in a private fixture with a recording bootstrap."""

    def build(self, root, targets, phase, fail="", plant=""):
        tree = root / "tree"
        cli = tree / "crates/blaze-cli"
        cli.mkdir(parents=True)
        marker = cli / "RELEASE"
        marker.write_bytes(b"dev-marker-with-no-newline")
        (tree / "crates/blaze-toolchain").mkdir()
        (tree / "crates/blaze-toolchain/PINNED").write_text("a" * 64)
        hello = tree / "harness/versus/hello"
        hello.mkdir(parents=True)
        for name in ("Cargo.toml", "Cargo.lock"):
            (hello / name).write_text(name)
        commands = root / "commands"
        commands.mkdir()

        def program(name, body):
            command = commands / name
            command.write_text("#!/bin/bash\nset -eu\n" + body + "\n")
            command.chmod(0o755)

        program("timeout", 'test "$1" = -k; shift 3; exec "$@"')
        program("git", """
case "$1" in
  rev-parse) echo "${FIXTURE_COMMIT:-first}"; echo "${FIXTURE_TREE:-tree}" ;;
  diff) test "${DIRTY:-no}" = no ;;
  *) exit 95 ;;
esac""")
        program("library_archive", 'test "$#" = 1')
        program("toolchain_cut", 'touch "$(jq -r .shelf <<< "$1")/$(cat crates/blaze-toolchain/PINNED)"')
        program("readelf", 'echo "ELF64 AArch64"')
        program("python3", """
test "$(cat crates/blaze-cli/RELEASE)" = dev-marker-with-no-newline
if [[ $1 == *install_archive.py ]]; then
  dest=$(jq -r .out <<< "$2")
  test ! -e "$dest"
  mkdir "$dest"
  test -x "$(jq -r .scripts <<< "$2")/smoke"
  echo "$2" >> "$RUNNER_TEMP/packaged"
fi""")
        program("linux", """
test -f "$HOME/.blaze/toolchain/$PIN"
echo "$*" >> "$RUNNER_TEMP/native"
case "$1" in
  host-check) echo "blaze host-check ok" ;;
  run) test "$*" = "run -q --offline"; echo "blaze-release-smoke-ok" ;;
  *) exit 81 ;;
esac""")
        program("blaze", r"""
test "$(cat crates/blaze-cli/RELEASE)" = "$BLAZE_RELEASE"
echo "$*" >> "$RUNNER_TEMP/builds"
if [ "$1" = check ]; then
  test "${!#}" = .
  if [ "$FAIL" = check ]; then exit 73; fi
fi
if [ "$1" != build ]; then exit 0; fi
test "$2" = --aot-experimental
target=linux
while [ "$#" -gt 0 ]; do
  case "$1" in
    --target) target=$2; shift 2 ;;
    --bin) name=$2; shift 2 ;;
    -o) out=$2; shift 2 ;;
    *) shift ;;
  esac
done
if [ "$name" = "$FAIL" ]; then exit 73; fi
if [ "$name" != blaze ]; then
  mkdir "$BLAZE_HOME/only-one-link"
  test "$BLAZE_CACHE" = "$BLAZE_HOME/store"
fi
if [ "$name" = blaze ]; then
  echo "build stats: functions=8 folded=0 stubs=0 data=0 tls=0 compiled=1 cached=7 edge_hits=6 unkeyed=0"
fi
if [ "$target" = linux ]; then
  cp "$RUNNER_TEMP/commands/linux" "$out"
else
  test "$target" = aarch64-apple-darwin
  printf '\317\372\355\376\014\000\000\001/usr/lib/libSystem.B.dylib' > "$out"
fi
chmod 755 "$out" """)
        env = {**os.environ, "BLAZE_RELEASE": "0.0.123", "BLAZE_SCRIPTS": str(commands), "FAIL": fail,
               "HOME": str(root / "home"), "PATH": f"{commands}:{os.environ['PATH']}",
               "RELEASE_WORK": str(root / "work"), "RUNNER_TEMP": str(root), "PIN": "a" * 64,
               "RELEASE_TARGETS": targets}
        if phase == "assemble":
            env["GITHUB_OUTPUT"] = str(root / "output")
            compile_walk(root, tree, env, targets)
            incoming = root / "standalone-cli/blaze"
            incoming.parent.mkdir()
            produced = subprocess.run(["bash", str(STAGE_CLI), "build", targets, str(incoming)],
                                      cwd=tree, env=env, text=True, capture_output=True, check=False, timeout=15)
            self.assertEqual(marker.read_bytes(), b"dev-marker-with-no-newline")
            if fail == "blaze":
                self.assertEqual(produced.returncode, 73, produced.stderr)
                self.assertFalse((root / "output").exists())
                return produced
            self.assertEqual(produced.returncode, 0, produced.stderr)
            incoming.chmod(0o644)
            env["CLI_RECEIPT"] = (root / "output").read_text().strip().removeprefix("receipt=")
            if plant == "commit":
                env["FIXTURE_COMMIT"] = "second"
            elif plant == "tree":
                env["FIXTURE_TREE"] = "other"
            elif plant == "dirty":
                env["DIRTY"] = "yes"
            elif plant == "version":
                env["BLAZE_RELEASE"] = "0.0.124"
            elif plant == "target":
                env["RELEASE_TARGETS"] = "aarch64-apple-darwin"
            elif plant == "missing":
                del env["CLI_RECEIPT"]
            elif plant == "bytes":
                incoming.write_bytes(incoming.read_bytes() + b"changed")
            elif plant == "symlink":
                incoming.rename(root / "other")
                incoming.symlink_to(root / "other")
        result = subprocess.run(["bash", str(ROOT / ".github/scripts/release-build.sh"), phase],
                                cwd=tree, env=env, text=True, capture_output=True, check=False, timeout=15)
        self.assertEqual(marker.read_bytes(), b"dev-marker-with-no-newline")
        self.assertFalse((root / "home/.blaze/toolchain").exists())
        if (root / "builds").exists():
            commands_run = (root / "builds").read_text().splitlines()
            self.assertTrue(commands_run)
            self.assertTrue(all(command.startswith(("check ", "build ")) for command in commands_run), commands_run)
        return result

    def test_standalone_handoff_binds_checkout_target_version_and_binary_before_packaging(self):
        linux = "aarch64-unknown-linux-gnu"
        for target in (linux, "aarch64-apple-darwin"):
            with self.subTest(target=target), tempfile.TemporaryDirectory() as directory:
                root = Path(directory).resolve()
                result = self.build(root, target, "assemble")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual((root / "builds").read_text().count("--bin blaze "), 1)
                self.assertEqual(json.loads((root / "packaged").read_text())["target"], target)
        for plant in ("commit", "tree", "dirty", "version", "target", "missing", "bytes", "symlink", "compiler"):
            with self.subTest(plant=plant), tempfile.TemporaryDirectory() as directory:
                root = Path(directory).resolve()
                result = self.build(root, linux, "assemble", "blaze" if plant == "compiler" else "", plant)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(len((root / "builds").read_text().splitlines()), 1)
                self.assertFalse((root / "native").exists())
                self.assertFalse((root / "packaged").exists())

    def test_only_selected_targets_execute_on_the_build_host(self):
        linux, mac = "aarch64-unknown-linux-gnu", "aarch64-apple-darwin"
        for targets, expected in ((mac, [mac]), (linux, [linux]), ("", [linux, mac])):
            with self.subTest(targets=targets), tempfile.TemporaryDirectory() as directory:
                root = Path(directory).resolve()
                result = self.build(root, targets, "package")
                self.assertEqual(result.returncode, 0, result.stderr)
                packages = [json.loads(line) for line in (root / "packaged").read_text().splitlines()]
                self.assertEqual([p["target"] for p in packages], expected)
                for package in packages:
                    base = root / "work/handoff" / package["target"]
                    self.assertEqual(package["out"], str(base / "dist"))
                    self.assertEqual(package["scripts"], str(base / "scripts"))
                    self.assertEqual(len(list(Path(package["binaries"]).iterdir())), 5)
                if linux in expected:
                    self.assertEqual((root / "native").read_text().splitlines(), ["host-check", "run -q --offline"])
                else:
                    self.assertFalse((root / "native").exists())

    def test_stamping_is_reversible_even_when_the_compile_pipeline_fails(self):
        for phase, fault in (("check", ""), ("check", "check"), ("package", "blaze"), ("package", "smoke")):
            with self.subTest(phase=phase, fault=fault), tempfile.TemporaryDirectory() as directory:
                root = Path(directory).resolve()
                result = self.build(root, "aarch64-apple-darwin", phase, fault)
                self.assertEqual(result.returncode, 73 if fault else 0, result.stderr)
                self.assertFalse((root / "packaged").exists())
                if fault:
                    operation = "check" if phase == "check" else "build"
                    log = result.stderr if phase == "check" else result.stdout
                    self.assertRegex(log, rf"release: blaze {operation} finished after [0-9]+s \(exit 73\)")
                if not fault:
                    self.assertEqual((root / "builds").read_text().count("check -p "), 4)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            result = self.build(root, "aarch64-apple-darwin aarch64-apple-darwin", "package")
            self.assertIn("duplicate release target", result.stderr)
            self.assertFalse((root / "builds").exists())


class ForkLandingTests(unittest.TestCase):
    def test_fetch_and_all_push_destinations_belong_to_the_fork(self):
        fork = "https://github.com/ScriptedAlchemy/blaze"
        ssh = "git@github.com:ScriptedAlchemy/blaze.git"
        other = "https://github.com/indexable-inc/blaze"
        with patch.object(land, "run", side_effect=[fork, ssh]) as run:
            land.require_fork_origin()
            self.assertEqual([call.args for call in run.call_args_list], [
                ("git", "remote", "get-url", "--all", "origin"),
                ("git", "remote", "get-url", "--push", "--all", "origin"),
            ])
        for urls in ([other], [fork, other], [fork, ssh + "\n" + other], [fork, ""], [fork + "-other"]):
            with self.subTest(urls=urls), patch.object(land, "run", side_effect=urls), self.assertRaises(SystemExit):
                land.require_fork_origin()

    def test_fork_state_and_blaze_verifier(self):
        pr = {"baseRefName": "main", "commits": {"nodes": [{"commit": {"oid": "head", "tree": {"oid": "tree"}}}]}}
        repo = {"pullRequest": pr, "main": {"target": {"oid": "main"}}}
        with patch.object(land, "gh", side_effect=lambda *_: json.dumps({"data": {"repository": repo}})) as gh:
            self.assertEqual(land.state(7)["head_tree"], "tree")
            self.assertIn("owner=ScriptedAlchemy", gh.call_args.args)
            self.assertIn("name=blaze", gh.call_args.args)
            pr["baseRefName"] = "elsewhere"
            with self.assertRaises(SystemExit):
                land.state(7)
        for code, output in ((0, "ok"), (1, "ok"), (0, "failed")):
            with patch.object(land.subprocess, "run", return_value=subprocess.CompletedProcess([], code, output, "")) as run:
                self.assertEqual(land.quote_refusal("quote", "tree") is None, code == 0 and output == "ok")
                argv = run.call_args.args[0]
                self.assertEqual(argv[:-1], ["blaze", "run", "-q", "-p", "scripts", "--bin", "smoke", "--"])
                self.assertEqual(json.loads(argv[-1]), {"verify": {"quote": "quote", "tree": "tree"}})

    def test_fork_requires_one_passing_aggregate_even_without_branch_protection(self):
        gate = {"name": "ci", "workflow": "blaze", "bucket": "pass"}
        self.assertTrue(land.gate_passed([gate]))
        for checks in ([], [gate, gate], [{**gate, "workflow": "other"}], [{**gate, "bucket": "skipping"}],
                       [gate, {**gate, "name": "proof", "bucket": "pending"}],
                       [gate, {**gate, "name": "proof", "bucket": "fail"}]):
            self.assertFalse(land.gate_passed(checks))


class BuildIdentityTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.git("init", "-q")
        (self.repo / "source.rs").write_text("source used to build the binaries\n")
        (self.repo / ".gitignore").write_text((ROOT / ".gitignore").read_text())
        self.git("add", ".")
        self.git("commit", "-qm", "source fixture")
        suffix = ".exe" if sys.platform == "win32" else ""
        self.programs = {}
        for stem in ("blaze", "blaze-launcher", "blaze-fact-shim", "blaze-dist-local", "blaze-serve"):
            program = self.bin / (stem + suffix)
            raw = f"executable identity fixture for {stem}\n".encode()
            program.write_bytes(raw)
            program.chmod(0o700)
            self.programs[program] = raw
        changed_root = patch.object(identity, "ROOT", self.repo)
        changed_root.start()
        self.addCleanup(changed_root.stop)

    def git(self, *args):
        return subprocess.check_output(
            ["git", "-C", str(self.repo), "-c", "user.name=fixture",
             "-c", "user.email=fixture@example.invalid", *args], stderr=subprocess.PIPE, timeout=10)

    def command(self, command="verify", *, services=False):
        with contextlib.redirect_stdout(io.StringIO()):
            identity.main(identity.Input(command, str(self.bin), services))

    def test_inventory_preserves_the_gate_source_and_records_each_failure(self):
        name = "export canonical gate inventories for review"
        for step in (name, "keep canonical gate inventories"):
            condition, = [field for field in step_fields(MAIN, step) if field.startswith("if:")]
            self.assertIn("always() && github.event_name == 'workflow_dispatch'", condition)
            self.assertIn("github.repository == 'ScriptedAlchemy/blaze'", condition)
        script = self.repo / ".github/scripts/gate-inventory.sh"
        script.parent.mkdir(parents=True)
        script.write_bytes((ROOT / ".github/scripts/gate-inventory.sh").read_bytes())
        (self.repo / "AGENTS.md").write_text("original\n")
        (self.repo / "tools/ratchets").mkdir(parents=True)
        (self.repo / "tools/ratchets/known.txt").write_text("previous\n")
        (self.repo / "tools/ratchets/std-alloc-tests.txt").write_text("protected\n")
        self.git("add", ".")
        self.git("commit", "-qm", "inventory fixture")
        source = self.git("rev-parse", "HEAD", "HEAD^{tree}")
        tool = self.bin / "blaze-scripts"
        tool.write_text("""#!/bin/sh
set -eu
case "$1 $2" in
  'rules {"command":"write"}') echo suggested > AGENTS.md ;;
  'ambient {"command":"check-all"}') grep -qx protected tools/ratchets/std-alloc-tests.txt ;;
  'ambient {"command":"tests-write"}')
    test ! -e tools/ratchets/std-alloc-tests.txt
    echo candidate > tools/ratchets/std-alloc-tests.txt ;;
  'ledger {"command":"write"}') echo 'invalid objective' >&2; exit 17 ;;
  'lint_ratchet {"command":"write","suite":"all"}') echo counts > tools/ratchets/new.txt ;;
esac
""")
        tool.chmod(0o700)
        original = self.git("status", "--porcelain")
        for match in (False, True):
            work = self.root / str(match)
            work.mkdir()
            sha = source.decode().splitlines()[0] if match else "0" * 40
            result = subprocess.run(
                [*shell_command(MAIN, name), "-c", shell_step(MAIN, name)], cwd=self.repo,
                env={"PATH": os.environ["PATH"], "GITHUB_SHA": sha, "BLAZE_SCRIPTS": str(self.bin),
                     "RUNNER_TEMP": str(work)}, capture_output=True, text=True, timeout=20, check=False)
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(original, self.git("status", "--porcelain"))
            out = work / "gate-inventory"
            if not match:
                self.assertFalse((out / "outcomes.tsv").exists())
                continue
            self.assertEqual((out / "source.txt").read_bytes(), source)
            self.assertIn("ledger-write\t17\n", (out / "outcomes.tsv").read_text())
            self.assertEqual((out / "ledger-write.log").read_text(), "invalid objective\n")
            outcomes = (out / "outcomes.tsv").read_text().splitlines()
            for row in ("ambient-check", "ambient-tests-report", "ambient-reach-report", "ambient-tests-write"):
                self.assertIn(f"{row}\t0", outcomes)
            self.assertFalse(any(row.startswith("reach-write\t") for row in outcomes))
            diff = (out / "generated.patch").read_text()
            self.assertIn("-protected\n+candidate\n", diff)
            self.assertIn("+suggested", diff)
            self.assertIn("+counts", diff)
            subprocess.run(["sha256sum", "-c", "SHA256SUMS"], cwd=out, timeout=10,
                           check=True, capture_output=True)

    def test_handoff_rejects_changed_or_missing_members_of_each_stage(self):
        for services in (False, True):
            with self.subTest(services=services):
                self.command("seal", services=services)
                self.command(services=services)
                record = json.loads((self.bin / identity.MANIFEST).read_text())
                self.assertEqual(record["source"]["tree"], self.git("rev-parse", "HEAD^{tree}").decode().strip())
                for name in record["binaries"]:
                    program = self.bin / name
                    program.write_bytes(b"a different executable")
                    with self.assertRaises(identity.Refused):
                        self.command(services=services)
                    program.unlink()
                    with self.assertRaises(identity.Refused):
                        self.command(services=services)
                    program.write_bytes(self.programs[program])
                    program.chmod(0o700)
                self.command(services=services)

    def test_same_tree_at_another_commit_is_not_the_builds_source(self):
        self.command("seal")
        self.git("commit", "--allow-empty", "-qm", "another named commit")
        with self.assertRaisesRegex(identity.Refused, "build source"):
            self.command()

    def test_source_patch_or_untracked_source_cannot_be_omitted_from_identity(self):
        self.command("seal")
        tracked = self.repo / "source.rs"
        original = tracked.read_text()
        tracked.write_text("changed compilation input\n")
        with self.assertRaisesRegex(identity.Refused, "checkout has changes"):
            self.command()
        tracked.write_text(original)
        (self.repo / "injected.rs").write_text("untracked compilation input\n")
        with self.assertRaisesRegex(identity.Refused, "checkout has changes"):
            self.command()

    def test_verified_reflink_target_symlink_is_build_output(self):
        (self.repo / "target").symlink_to(self.bin, target_is_directory=True)
        self.command("seal")
        self.command()
        # Another untracked symlink is still refused; the rule is the exact CI output name.
        (self.repo / "not-target").symlink_to(self.bin, target_is_directory=True)
        with self.assertRaises(identity.Refused):
            self.command()

    def test_schema_and_executable_set_are_exact(self):
        actual = identity.identity(self.bin, False)
        for change in (lambda value: value.update(schema=True),
                       lambda value: value.update(unknown="not in schema"),
                       lambda value: value["binaries"].pop(next(iter(value["binaries"]))),
                       lambda value: value["binaries"].update(other="not the built programs")):
            altered = copy.deepcopy(actual)
            change(altered)
            with self.assertRaises(identity.Refused):
                identity.verify(altered, actual)


class AcceptanceGateTests(unittest.TestCase):
    def run_shell(self, name, env):
        return subprocess.run([*shell_command(MAIN, name), "-c", shell_step(MAIN, name)],
                              cwd=ROOT, env={**os.environ, **env}, text=True,
                              capture_output=True, timeout=30, check=False)

    def needs(self, tier="gate"):
        jobs = {name: {"result":"success", "outputs":{}} for name in
                ("changes","scripts","workflows","lean","blaze-tests","cli-tests","distributed-core",
                 "source-cli","source-compiler","source-formatter","landing-smoke","production-acceptance")}
        jobs["changes"]["outputs"]["tier"] = tier
        jobs["source-compiler"]["outputs"]["source_smoke"] = "true"
        jobs["source-formatter"]["outputs"]["verified"] = "true"
        jobs["landing-smoke"]["outputs"]["verified"] = "true"
        jobs["production-acceptance"]["outputs"] = {
            name:"true" for name in ("distributed_acceptance","forkfixes_acceptance","protocol_tests")}
        if tier == "none":
            for name in ("blaze-tests","cli-tests","source-cli","source-compiler","source-formatter",
                         "landing-smoke","production-acceptance"):
                jobs[name] = {"result":"skipped", "outputs":{}}
        return jobs

    def test_aggregate_requires_actual_jobs_and_each_real_receipt(self):
        for tier in ("none","gate","warm"):
            base = self.needs(tier)
            self.assertEqual(self.run_shell("every required check passed", {"NEEDS":json.dumps(base)}).returncode, 0)
            for job, value in base.items():
                if value["result"] != "success":
                    continue
                for outcome in (None, "", "skipped", "failure", "cancelled"):
                    with self.subTest(tier=tier, job=job, outcome=outcome):
                        changed = copy.deepcopy(base)
                        if outcome is None:
                            del changed[job]
                        else:
                            changed[job]["result"] = outcome
                        done = self.run_shell("every required check passed", {"NEEDS":json.dumps(changed)})
                        self.assertNotEqual(done.returncode, 0, done.stdout + done.stderr)
        for job in ("source-compiler", "source-formatter", "landing-smoke", "production-acceptance"):
            for name in self.needs()[job]["outputs"]:
                for value in (None, "", "false", True):
                    changed = self.needs()
                    changed[job]["outputs"][name] = value
                    self.assertNotEqual(self.run_shell("every required check passed", {"NEEDS":json.dumps(changed)}).returncode, 0)

    def fixture(self, root):
        commands = root / "commands"
        commands.mkdir()
        python = commands / "python3"
        python.write_text(
            "#!/bin/sh\ncase \"$1\" in\n"
            " .github/scripts/dist_build_identity.py)\n"
            '   if [ "${FAIL_SECOND_IDENTITY:-}" = yes ] && [ -s "$RUNNER_TEMP/identities" ]; then exit 26; fi\n'
            "   printf '%s\\n' \"$2\" >> \"$RUNNER_TEMP/identities\"; exit \"${IDENTITY_EXIT:-0}\" ;;\n"
            " harness/distv2.py) case \"$2\" in */dev-input.json) exit \"$DEV_EXIT\" ;;"
            " */release-input.json) exit \"$RELEASE_EXIT\" ;; *) exit 98 ;; esac ;;\n"
            " harness/blaze_cli.py) printf '%s\\n' \"${SMOKE_SAYS:-source CLI: every check passed}\"; exit \"${SMOKE_EXIT:-0}\" ;;\n"
            f" *) exec {shlex.quote(sys.executable)} \"$@\" ;;\nesac\n")
        python.chmod(0o700)
        uv = commands / "uv"
        uv.write_text(
            '#!/bin/sh\n'
            '[ "$1" = run ] && [ "$2" = --frozen ] && [ "$3" = --no-dev ] && [ "$4" = python ] || exit 97\n'
            'shift 4\n'
            'exec python3 "$@"\n')
        uv.chmod(0o700)
        (root / "dist-evidence").mkdir()
        (root / "source-evidence").mkdir()
        return {"RUNNER_TEMP":str(root), "GITHUB_OUTPUT":str(root / "output"),
                "GITHUB_WORKSPACE":str(ROOT), "PATH":str(commands) + os.pathsep + os.environ["PATH"]}

    def test_partial_library_checks_are_independent_and_cover_every_active_target(self):
        text = MAIN.read_text()
        header = text.split("  distributed-core:\n",1)[1].split("    steps:\n",1)[0]
        self.assertIn("    needs: [workflows]\n", header)
        self.assertNotIn("    if:", header)
        body = shell_step(MAIN,"distributed library models and planted controls")
        self.assertIn("--deadline 300s --run-all --format json", body)
        for name in ("blaze-dist","blaze-dist-local","blaze-wire","blaze-serve"):
            self.assertIn("-p " + name, body)
        for step in (body, shell_step(MAIN, "package-scoped blaze tests")):
            self.assertIn("--rawfile required .github/distributed-controls.txt", step)
            self.assertIn("--rawfile extra .github/distributed-native-controls.txt", step)
            self.assertIn("-f .github/scripts/blaze-controls.jq", step)
        self.assertGreater(len(CONTROLS), 70)
        self.assertEqual(len(CONTROLS),len(set(CONTROLS)))
        self.assertEqual(len(NATIVE_CONTROLS),len(set(NATIVE_CONTROLS)))
        self.assertEqual(NATIVE_ONLY_CONTROLS, [
            "scope_releases_registration_when_spawn_setup_unwinds",
            "scope_waits_for_forgotten_callbacks_when_parent_unwinds",
        ])
        self.assertIn("blaze test -p blaze-dist -p blaze-dist-local -p blaze-wire -p blaze-serve", text)
        self.assertIn("--run-all", text)

    def test_every_distributed_invocation_gives_cold_jit_a_300_second_deadline(self):
        expected_args = [
            "blaze", "test", "-p", "blaze-dist", "-p", "blaze-dist-local",
            "-p", "blaze-wire", "-p", "blaze-serve", "--remote-cache",
            "https://pkg.ix.dev", "--stats", "--view", "json", "--",
            "--deadline", "300s", "--run-all", "--format", "json",
        ]
        for name, command in (
            ("package-scoped blaze tests", shell_step(MAIN, "package-scoped blaze tests")),
            ("distributed library models and planted controls",
             shell_step(MAIN, "distributed library models and planted controls")),
        ):
            with self.subTest(step=name):
                # The remaining partitions include shell comments with apostrophes.
                # Only executable commands can satisfy the deadline check.
                words = shlex.split(command.replace("\\\n", " "), comments=True)
                invocations = [
                    words[i:words.index("|", i)]
                    for i in range(len(words))
                    if words[i:i + 4] == ["blaze", "test", "-p", "blaze-dist"]
                ]
                self.assertEqual(invocations, [expected_args])
        observed = shell_step(MAIN, "source protocol tests and complete execution observation")
        self.assertIn(
            '["test","-p",.,"--view","json","--","--deadline","300s","--run-all","--format","json"]',
            observed,
        )

    @staticmethod
    def control_rows(names, package):
        tests = [{"event":"test", "test":f"{index:064x}", "path":f"{package}/lib:model/tests::{name}",
                  "outcome":"passed", "ran_because":"run_all", "basis":None, "failure":None}
                 for index, name in enumerate(names)]
        summary = {"event":"summary", "result":"ok", "ran":len(tests), "passed":len(tests),
                   "failed":0, "reused":0, "filtered_out":0, "flaky":0, "ignored":0, "benches":0}
        return tests, summary

    def test_native_controls_must_execute_and_pipeline_failure_is_not_hidden_by_tee(self):
        cases = [(None, 0), (None, 23), ("all", 0), (CONTROLS[0], 0), (CONTROLS[-1], 0)]
        cases.extend((name, 0) for name in NATIVE_ONLY_CONTROLS)
        cases.extend((plant, 0) for plant in (
            "failed", "ignored", "kept", "wrong-reason", "suffix", "unqualified", "truncated",
            "second-summary", "no-summary", "filtered", "bad-count", "old-output",
            "duplicate-id", "missing-id", "negative", "incomplete", "extra-failure", "extra-banner",
            "bootstrap", "ignored-sibling",
        ))
        for plant, code in cases:
            with self.subTest(plant=plant, code=code), tempfile.TemporaryDirectory() as directory:
                root=Path(directory);env=self.fixture(root)
                reported=[] if plant == "all" else [name for name in NATIVE_CONTROLS if name != plant]
                log=root/"tests.txt"
                tests, summary = self.control_rows(reported, "blaze-dist-local")
                if plant in ("failed","ignored","kept"): tests[0]["outcome"] = plant
                if plant == "wrong-reason": tests[0]["ran_because"] = "no_record"
                if plant == "suffix": tests[0]["path"] += "_unrelated"
                if plant == "unqualified": tests[0]["path"] = CONTROLS[0]
                if plant == "filtered": summary["filtered_out"] = 1
                if plant == "bad-count": summary["ran"] += 1
                if plant == "duplicate-id": tests[0]["test"] = tests[1]["test"]
                if plant == "missing-id": del tests[0]["test"]
                if plant == "negative": summary["ignored"] = -1
                if plant == "incomplete": tests.insert(0, {"errors":0,"not_checked":["borrows"]})
                if plant in ("ignored-sibling", "extra-failure"):
                    outcome = "ignored" if plant == "ignored-sibling" else "failed"
                    tests.append(dict(tests[0], test="e"*64, path="blaze-wire/lib:wire/other",
                                      outcome=outcome, ran_because=None))
                    summary["ignored"] = int(outcome == "ignored")
                rows = tests + [summary] * (0 if plant == "no-summary" else 2 if plant == "second-summary" else 1)
                text = "".join(json.dumps(row) + "\n" for row in rows)
                if plant == "truncated": text = text[:-2]
                banner = "blaze 0.20261208.0 (src-538ecae4, nightly-2026-10-27)\n"
                if plant == "bootstrap": text = banner + text
                if plant == "extra-banner": text = banner + banner + text
                if plant == "old-output": text = "".join(f"test tests::{name} ... ok\n" for name in reported)
                log.write_text(text)
                program=root/"commands/blaze"
                program.write_text('#!/bin/sh\n[ "$1" = test ] || exit 97\ncat "$NATIVE_LOG"\nexit "$NATIVE_EXIT"\n')
                program.chmod(0o700)
                done=self.run_shell("distributed library models and planted controls",
                                    {**env,"NATIVE_LOG":str(log),"NATIVE_EXIT":str(code)})
                self.assertEqual(done.returncode == 0, plant in (None,"bootstrap","ignored-sibling") and code == 0,
                                 done.stderr)

    def test_source_suites_require_fresh_controls_and_the_sealed_source_cli(self):
        cases = [
            ("cli", None, ["blaze-cli"], "signed_scope_directory_excludes_a_scope_missing_a_d189_child"),
            ("launch", "1", ["blaze-launch-rt", "blaze-launcher", "blaze-launch"],
             "linux_aarch64_hosted_thread_local_runs_across_threads_without_exit_125"),
            ("store", "4", ["blaze-cas", "blaze-build-script", "blaze-proc-macro", "blaze-world", "blaze-sim"],
             "the_oracle_catches_a_sweep_rebased_on_the_peer_manifest"),
            ("ladder", "6", ["blaze-ladder"], "site_file_tests::calls_definitions_and_traps_use_the_invocation_crates_file_name"),
            ("core", "7", ["blaze-sys", "blaze-core", "blaze-std"], "temp::tests::the_complete_socket_address_selects_the_temporary_root"),
        ]
        for suite, partition, packages, control in cases:
            cli = suite == "cli"
            step = ("test CLI publication and native inputs with the source compiler" if cli
                    else "package-scoped blaze tests")
            names = (ROOT / f".github/{suite}-controls.txt").read_text().splitlines()
            self.assertIn(control, names)
            for plant in ["pass","missing","nonzero"] + (["stale"] if cli else []):
                with self.subTest(suite=suite, plant=plant), tempfile.TemporaryDirectory() as directory:
                    root = Path(directory)
                    env = self.fixture(root)
                    program = root / ("source-binaries" if cli else "commands") / "blaze"
                    program.parent.mkdir(exist_ok=True)
                    program.write_text('#!/bin/sh\nprintf "%s\\n" "$@" > "$RUNNER_TEMP/args"\n'
                                       'cat "$RUNNER_TEMP/tests"\nexit "$TEST_EXIT"\n')
                    program.chmod(0o700)
                    tests, summary = self.control_rows(names[1:] if plant == "missing" else names, packages[0])
                    (root/"tests").write_text("".join(json.dumps(row)+"\n" for row in tests + [summary]))
                    env.update(TEST_EXIT="23" if plant == "nonzero" else "0",
                               IDENTITY_EXIT="15" if plant == "stale" else "0")
                    if cli:
                        done = self.run_shell(step, env)
                        checks = [json.loads(row) for row in (root/"identities").read_text().splitlines()]
                        self.assertEqual(checks, [{"command":"verify", "binaries":str(program.parent),
                                                   "services":True}] * (2 if plant == "pass" else 1))
                    else:
                        assert partition is not None
                        body = shell_step(MAIN, step).replace("${{ matrix.partition }}", partition)
                        done = subprocess.run([*shell_command(MAIN, step), "-c", body], cwd=ROOT, check=False,
                                              env={**os.environ, **env}, text=True, capture_output=True, timeout=30)
                    self.assertEqual(done.returncode == 0, plant == "pass", done.stderr)
                    if plant == "stale":
                        self.assertFalse((root/"args").exists())
                        continue
                    argv = (root/"args").read_text().splitlines()
                    if cli:
                        self.assertEqual(argv[:5], ["test","-p","blaze-cli","--features","publish"])
                    else:
                        self.assertEqual(argv[1:argv.index("--remote-cache")], [arg for pkg in packages for arg in ("-p", pkg)])
                    deadline = ["--deadline", "300s"] if suite == "launch" else []
                    self.assertEqual(argv[argv.index("--view"):], ["--view","json","--",*deadline,"--run-all","--format","json"])

    def test_owner_field_bound_regression_runs_under_blaze_test(self):
        case = "suite::instance_holes::owner_field_bounds_select_only_the_matching_impl"
        names = (ROOT / ".github/lowering-controls.txt").read_text().splitlines()
        self.assertIn(case, names)
        for plant, code in (("pass", 0), ("empty", 0), ("unrelated", 0), ("pass", 23),
                            ("failed", 0), ("old-output", 0), ("absent", 0)):
            with self.subTest(plant=plant, code=code), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                env = self.fixture(root)
                saved = root / "tests.txt"
                reported = [] if plant == "empty" else names
                tests, summary = self.control_rows(reported, "blaze-typeck")
                if plant == "unrelated":
                    tests[names.index(case)]["path"] = "blaze-typeck/lib:model/unrelated"
                if plant == "failed":
                    tests[names.index(case)]["outcome"] = "failed"
                log = "".join(json.dumps(row) + "\n" for row in tests + [summary])
                if plant == "old-output":
                    log = f"test {case} ... ok\n"
                if plant == "absent":
                    log = ""
                saved.write_text(log)
                blaze = root / "commands/blaze"
                blaze.write_text(
                    '#!/bin/sh\nprintf "%s\\n" "$@" > "$CASE_ARGV"\n'
                    'cat "$CASE_LOG"\nexit "$CASE_EXIT"\n')
                blaze.chmod(0o700)
                body = shell_step(MAIN, "package-scoped blaze tests").replace("${{ matrix.partition }}", "2")
                done = subprocess.run([*shell_command(MAIN, "package-scoped blaze tests"), "-c", body],
                                      cwd=ROOT, env={**os.environ, **env, "CASE_ARGV": str(root / "argv.txt"),
                                                     "CASE_LOG": str(saved), "CASE_EXIT": str(code)},
                                      text=True, capture_output=True, timeout=30, check=False)
                self.assertEqual(done.returncode == 0, plant == "pass" and code == 0, done.stdout + done.stderr)
                if code:
                    self.assertEqual(done.returncode, code)
                argv = (root / "argv.txt").read_text().splitlines()
                self.assertEqual(argv[:7], ["test", "-p", "blaze-typeck", "-p", "blaze-build", "-p", "blaze-body-build"])
                self.assertEqual(argv[-6:], ["--view", "json", "--", "--run-all", "--format", "json"])

    def test_abi_cases_are_included_in_blaze_scoped_test_partitions(self):
        cases = (
            "cabi::tests::classes_follow_the_fundamental_types_and_homogeneous_aggregates",
            "cabi::tests::sixteen_byte_alignment_rounds_to_an_even_register",
            "cabi::tests::i128_pairs_fit_or_spill_whole_and_return_in_x0_x1",
            "tests::cabi_i128::c_i128_signatures_keep_wide_scalars",
            "tests::cabi_i128::native::c_i128_register_pairs_match_host_abi",
            "tests::cabi_i128::native::c_i128_last_register_pair_matches_host_abi",
            "tests::cabi_i128::native::c_i128_spilled_pair_matches_host_abi",
            "tests::cabi_i128::native::c_i128_aligned_stack_pair_matches_host_abi",
            "tests::c_abi_wide_integers_stay_one_scalar_in_bodies_calls_and_shims",
        )
        body = shell_step(MAIN, "package-scoped blaze tests")
        lowering = (ROOT / ".github/lowering-controls.txt").read_text().splitlines()
        emission = (ROOT / ".github/emission-controls.txt").read_text().splitlines()
        for case in cases:
            self.assertIn(case, lowering)
        for case in (
            "variadic_tests::i128_placement_uses_the_target_pair_rule_and_spills_whole",
            "opt::misel::tests::i128_in_place_add_and_scalar_return_use_both_halves",
            "opt::misel::tests::i128_in_a_multi_value_return_is_refused_at_the_signature",
            "opt::misel::tests::i128_counts_accept_zero_in_either_half_in_both_modes",
            "opt::misel::tests::every_function_misel_accepts_is_made_in_both_modes",
        ):
            self.assertIn(case, emission)
        for suite in ("lowering", "emission"):
            self.assertIn(f"--rawfile required .github/{suite}-controls.txt", body)

    def test_checkpoint_requires_acknowledged_stop_and_complete_regular_store_files(self):
        for plant in ("early", "deadline", "error", "link", "absent", "no-source", "bad-source", "source-link"):
            with self.subTest(plant=plant), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                env = self.fixture(root)
                env["BLAZE_RELEASE"] = ""
                done = compile_walk(root, ROOT, env, "aarch64-unknown-linux-gnu", plant)
                self.assertNotEqual(done.returncode, 0, done.stdout)
                self.assertFalse((root / "walk/output").exists())
                self.assertFalse((root / "blaze-fs/walk.tar.zst").exists())

    def test_source_build_keeps_progress_and_seals_only_after_all_programs_succeed(self):
        programs = ["blaze", "blaze-launcher", "blaze-fact-shim", "blaze-dist-local", "blaze-serve"]
        build = "build the standalone CLI"
        for fail in ["", *programs, "receipt", "wrong-bootstrap", "changed-store", "no-reuse", "stub", "reclaim"]:
            with self.subTest(fail=fail), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                env = self.fixture(root)
                (root / "blaze-fs").mkdir()
                git = root / "commands/git"
                git.write_text('#!/bin/sh\ncase "$1" in rev-parse) echo current ;; diff) exit 0 ;; *) exit 92 ;; esac\n')
                git.chmod(0o700)
                sudo = root / "commands/sudo"
                sudo.write_text(
                    '#!/bin/sh\n'
                    '[ "$*" = "-n sysctl -w vm.swappiness=60 vm.watermark_scale_factor=250" ] || exit 87\n'
                    '[ "$FAIL" != reclaim ] || exit 58\n'
                    'touch "$RUNNER_TEMP/reclaim"\n')
                sudo.chmod(0o700)
                memory = root / "commands/awk"
                memory.write_text(
                    '#!/bin/sh\n'
                    '[ "$2 $3 $4" = "/proc/meminfo /proc/vmstat /proc/buddyinfo" ] || exit 88\n'
                    'printf "%s\\n" "MemAvailable: 20 kB" "SwapFree: 30 kB" "compact_fail 2" "Node 0, zone Normal 4" | '
                    'command -p awk "$1"\n')
                memory.chmod(0o700)
                compiler = root / "commands/blaze"
                compiler.write_text(
                    '#!/bin/sh\n'
                    '[ "$1" = build ] && [ "$2" = --aot-experimental ] && [ "$5" = --bin ] || exit 93\n'
                    'case "$6" in\n'
                    '  blaze) [ "$4" = blaze-cli ] || exit 94 ;;\n'
                    '  *) [ "$4" = "$6" ] || exit 95 ;;\n'
                    'esac\n'
                    'echo "compiling $6" >&2\n'
                    'echo "$6" >> "$RUNNER_TEMP/built"\n'
                    'if [ "$6" = blaze ]; then\n'
                    '  test -f "$RUNNER_TEMP/reclaim" || exit 89\n'
                    '  echo "blaze build: finished checking in 182.9s" >&2\n'
                    'fi\n'
                    '[ "$6" != "$FAIL" ] || exit 124\n'
                    'if [ "$6" = blaze ]; then\n'
                    '  test "$(cat "$BLAZE_HOME/store/f7s4/seg-0000000000000001")" = stub || exit 96\n'
                    '  test "$(cat "$HOME"/.blaze/sources/*)" = BLZFPK05registry || exit 98\n'
                    '  test ! -e "$BLAZE_HOME/env-secret" || exit 97\n'
                    '  hits=8; stubs=0\n'
                    '  [ "$FAIL" != no-reuse ] || hits=0\n'
                    '  [ "$FAIL" != stub ] || stubs=1\n'
                    '  echo "build stats: functions=9 folded=0 stubs=$stubs data=1 tls=0 compiled=1 cached=$hits edge_hits=0"\n'
                    'else\n'
                    '  mkdir "$BLAZE_HOME/only-one-link" || exit 99\n'
                    '  test "$BLAZE_CACHE" = "$BLAZE_HOME/store" || exit 100\n'
                    'fi\n'
                    'printf fixture > "$8" && chmod +x "$8"\n')
                compiler.chmod(0o700)
                env.update(FAIL=fail, SOURCE="current", TARGET="aarch64-unknown-linux-gnu", BLAZE_RELEASE="")
                compile_walk(root, ROOT, env, env["TARGET"])
                if fail == "wrong-bootstrap":
                    env["BLAZE_BOOTSTRAP_SHA256"] = "b" * 64
                elif fail == "changed-store":
                    (root / "blaze-fs/walk.tar.zst").write_bytes(b"changed")
                done = subprocess.run([*shell_command(STANDALONE, build), "-c", shell_step(STANDALONE, build)],
                                      cwd=ROOT, env={**os.environ, **env}, text=True, capture_output=True,
                                      timeout=30, check=False)
                if fail == "reclaim":
                    self.assertEqual(done.returncode, 58, done.stderr)
                    self.assertFalse((root / "built").exists())
                    self.assertFalse((root / "output").exists())
                    continue
                if fail not in ("wrong-bootstrap", "changed-store"):
                    for phase in ("start", "checked", "exit"):
                        self.assertIn(f"Compiler memory ({phase})\nMemAvailable: 20 kB\nSwapFree: 30 kB\n"
                                      "compact_fail 2\nNode 0, zone Normal 4\n", done.stdout)
                if fail in ("wrong-bootstrap", "changed-store", "no-reuse", "stub"):
                    self.assertNotEqual(done.returncode, 0)
                    self.assertFalse((root / "output").exists())
                    self.assertEqual((root / "built").exists(), fail in ("no-reuse", "stub"))
                    continue
                self.assertTrue((root / "build-blaze.log").read_text().startswith("compiling blaze\n"))
                if fail == "blaze":
                    self.assertFalse((root / "output").exists())
                else:
                    self.assertEqual(done.returncode, 0, done.stderr)
                    env["CLI_RECEIPT"] = (root / "output").read_text().strip().removeprefix("receipt=")
                    if fail == "receipt":
                        env["CLI_RECEIPT"] = "a" * 64
                    (root / "blaze-fs").rename(root / "standalone-cli")
                    (root / "blaze-fs").mkdir()
                    done = self.run_shell("verify the source CLI and build its retained services", env)
                self.assertEqual(done.returncode, 1 if fail == "receipt" else 124 if fail else 0, done.stderr)
                expected = ["blaze"] if fail == "receipt" else programs[:programs.index(fail) + 1] if fail else programs
                self.assertEqual((root / "built").read_text().splitlines(), expected)
                self.assertEqual((root / "identities").exists(), not fail)

    def test_landing_requires_the_source_compilers_native_shim_refusal(self):
        for plant in ("pass", "failed-build", "missing", "success", "unrelated-127", "wrong-status"):
            with self.subTest(plant=plant), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                env = self.fixture(root)
                (root / "blaze-fs").mkdir()
                binaries = root / "source-binaries"
                binaries.mkdir()
                compiler = binaries / "blaze"
                compiler.write_text(
                    '#!/bin/sh\n'
                    '[ "$1 $2 $3 $4 $5 $6 $7" = "build --aot-experimental -p blaze-fact-shim --bin blaze-fact-shim -o" ] || exit 98\n'
                    '[ "$PLANT" != failed-build ] || exit 22\n'
                    '[ "$PLANT" != missing ] || exit 0\n'
                    'cp "$RUNNER_TEMP/commands/shim" "$8"\n')
                compiler.chmod(0o700)
                shim = root / "commands/shim"
                shim.write_text(
                    '#!/bin/sh\n'
                    '[ -z "${BLAZE_FACT_SHIM_RUN+x}" ] || exit 99\n'
                    '[ "$PLANT" != success ] || exit 0\n'
                    '[ "$PLANT" != unrelated-127 ] || exit 127\n'
                    'echo "blaze-fact-shim: refused: $0: no BLAZE_FACT_SHIM_RUN: started outside blaze\'s native runner" >&2\n'
                    '[ "$PLANT" != wrong-status ] || exit 1\n'
                    'exit 127\n')
                shim.chmod(0o700)
                done = self.run_shell("run the source compiler's native fact shim",
                                      {**env, "PLANT": plant, "BLAZE_FACT_SHIM_RUN": "must be unset"})
                self.assertEqual(done.returncode == 0, plant == "pass", done.stdout + done.stderr)

    def test_landing_quote_needs_the_exact_tree_binary_and_successful_verifier(self):
        step = "produce and verify the landing quote"
        for plant in ("pass", "compile", "run", "wrong-tree", "wrong-binary", "failed", "silent", "changed"):
            with self.subTest(plant=plant), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                env = self.fixture(root)
                binaries = root / "source-binaries"
                binaries.mkdir()
                (root / "blaze-fs").mkdir()
                digest = "b" * 64 if plant == "wrong-binary" else "a" * 64
                (binaries / "blaze-build.json").write_text(json.dumps({"binaries": {"blaze": digest}}))
                compiler = binaries / "blaze"
                compiler.write_text(
                    '#!/bin/sh\n'
                    '[ "$PLANT" != compile ] || exit 22\n'
                    '[ "$1 $2 $3 $4 $5 $6 $7" = "build --aot-experimental -p scripts --bin smoke -o" ] || exit 98\n'
                    'cp "$RUNNER_TEMP/commands/smoke" "$8"\n')
                compiler.chmod(0o700)
                smoke = root / "commands/smoke"
                smoke.write_text("""#!/bin/sh
set -eu
request=$1
field() { printf '%s' "$request" | jq -er "$1"; }
if ! field 'has("verify")' >/dev/null; then
    test "$PLANT" != run || exit 23
    test "$(field .blaze)" = "$RUNNER_TEMP/source-binaries/blaze"
    work=$(field .work)
    mkdir "$work"
    tree=$(git rev-parse 'HEAD^{tree}')
    if [ "$PLANT" = wrong-tree ]; then tree=other; fi
    echo "$tree" > "$work/quote.txt"
    exit 0
fi
test "$(field .verify.quote)" = "$(field .verify.tree)"
test "$(field .verify.binary)" = "$(printf '%064d' 0 | tr 0 a)"
case "$PLANT" in
    failed) echo ok; exit 24 ;;
    silent) exit 0 ;;
esac
echo ok
""")
                smoke.chmod(0o700)
                done = self.run_shell(step, {**env, "PLANT": plant,
                                            "FAIL_SECOND_IDENTITY": "yes" if plant == "changed" else "no"})
                self.assertEqual(done.returncode == 0, plant == "pass", done.stdout + done.stderr)
                output = root / "output"
                self.assertEqual(output.read_text() if output.exists() else "",
                                 "verified=true\n" if plant == "pass" else "")

    def test_source_smoke_failure_or_absent_completion_cannot_issue_receipt(self):
        for code, said, identity_code in ((0,"source CLI: every check passed",0),
                                          (23,"source CLI: every check passed",0),
                                          (0,"cold only passed",0),
                                          (0,"source CLI: every check passed",7)):
            with self.subTest(code=code,said=said,identity=identity_code), tempfile.TemporaryDirectory() as directory:
                root=Path(directory);env=self.fixture(root)
                done=self.run_shell("cold warm edited and exported hello with the source CLI",
                                    {**env,"SMOKE_EXIT":str(code),"SMOKE_SAYS":said,"IDENTITY_EXIT":str(identity_code)})
                wanted=code == 0 and identity_code == 0 and said == "source CLI: every check passed"
                self.assertEqual(done.returncode == 0,wanted,done.stdout+done.stderr)
                output=root/"output"
                self.assertEqual(output.read_text() if output.exists() else "", "accepted=true\n" if wanted else "")

    def test_formatter_uses_the_verified_source_compiler_and_is_required_for_ci(self):
        workflow = MAIN.read_text()
        job = workflow.split("\n  source-formatter:\n", 1)[1].split("\n\n  ", 1)[0]
        self.assertIn("needs: [changes, source-compiler]", job)
        self.assertIn("uses: ./.github/actions/source-tests", job)
        self.assertNotIn("uses: ./.github/actions/blaze-bootstrap", job)
        self.assertIn("verified: ${{ steps.smoke.outputs.verified }}", job)
        self.assertLess(job.index("fmt-seal"), job.index("harness/blaze_cli.py"))
        self.assertLess(job.index("fmt-verify"), job.index("verified=true"))
        self.assertLess(job.index("verified=true"), job.index("actions/upload-artifact"))
        aggregate = workflow.split("\n  ci:\n", 1)[1]
        needs = next(line for line in aggregate.splitlines() if line.strip().startswith("needs:"))
        self.assertIn("source-formatter", needs)

    def test_formatter_refuses_a_changed_compiler_before_and_after_building(self):
        for failure, status in (("before", 25), ("build", 37), ("after", 26), ("", 0)):
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                env = self.fixture(root)
                (root / "blaze-fs").mkdir()
                binaries = root / "source-binaries"
                binaries.mkdir()
                compiler = binaries / "blaze"
                compiler.write_text(
                    '#!/bin/sh\n'
                    'test -s "$RUNNER_TEMP/identities" || exit 90\n'
                    'test "$*" = "build --manifest-path apps/Cargo.toml --aot-experimental -p blaze-fmt '
                    '--bin blaze-fmt -o $RUNNER_TEMP/source-formatter/blaze-fmt --remote-cache https://pkg.ix.dev --stats" || exit 91\n'
                    'test "$BLAZE_CACHE" = "$BLAZE_HOME/store" || exit 92\n'
                    'touch "$RUNNER_TEMP/built"\n'
                    'exit "$BUILD_EXIT"\n')
                compiler.chmod(0o700)
                env.update(IDENTITY_EXIT="25" if failure == "before" else "0",
                           FAIL_SECOND_IDENTITY="yes" if failure == "after" else "no",
                           BUILD_EXIT="37" if failure == "build" else "0")
                done = self.run_shell("build the separate CI formatter with blaze", env)
                self.assertEqual(done.returncode, status, done.stdout + done.stderr)
                self.assertEqual((root / "built").exists(), failure != "before")
                calls = (root / "identities").read_text().splitlines()
                self.assertEqual([json.loads(line) for line in calls],
                                 [{"command": "verify", "services": True, "binaries": str(binaries)}]
                                 * (1 if failure else 2))

    def test_source_shelf_is_portable_between_runners(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            producer = root / "producer"
            consumer = root / "consumer"
            producer.mkdir()
            consumer.mkdir()
            bootstrap = producer / ".blaze/toolchain"
            bootstrap.mkdir(parents=True)
            (bootstrap / "pin").write_bytes(b"bootstrap bytes")
            (producer / ".blaze/v2").mkdir()
            (producer / ".blaze/v2/toolchain").symlink_to(bootstrap, target_is_directory=True)
            package = consumer / "source-package"
            shelf = package / "toolchain-cut/toolchain"
            shelf.mkdir(parents=True)
            (shelf / "pin").write_bytes(b"source bytes")
            (package / "source-binaries").mkdir(parents=True)
            (package / "source-binaries/blaze").write_bytes(b"CLI")
            done = self.run_shell("package the exact source binaries and toolchain",
                                  {"HOME": str(producer), "RUNNER_TEMP": str(package)})
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
            self.assertEqual((bootstrap / "pin").read_bytes(), b"bootstrap bytes")
            self.assertFalse(bootstrap.is_symlink())
            shelf.rename(root / "offline-cut")
            producer.rename(root / "offline")
            done = self.run_shell("verify the source compiler handoff",
                                  {**self.fixture(consumer), "HOME": str(consumer)})
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
            for path in (consumer / ".blaze/toolchain", consumer / "source-shelf/toolchain"):
                self.assertFalse(path.is_symlink(), path)
                self.assertEqual((path / "pin").read_bytes(), b"source bytes")

    def test_workspace_tests_use_one_matching_pair_and_the_committed_shelf(self):
        action = ROOT / ".github/actions/source-tests/action.yml"
        step = "install the source compiler and test shelf"
        workflow = MAIN.read_text()
        for name in ("cli-tests", "blaze-tests", "landing-smoke"):
            job = workflow.split(f"  {name}:\n", 1)[1].split("\n\n  ", 1)[0]
            self.assertIn("needs: [changes, source-compiler]", job)
            self.assertIn("uses: ./.github/actions/source-tests", job)
            self.assertNotIn("uses: ./.github/actions/blaze-bootstrap", job)
            if name != "landing-smoke":
                native = job.index("uses: ./.github/actions/linux-c-shelf")
                self.assertLess(job.index("uses: ./.github/actions/source-tests"), native)
                self.assertLess(native, job.index(" test -p "))
                if name == "blaze-tests":
                    self.assertIn("if: matrix.partition == 4 || matrix.partition == 7", job[native:])
        pin = (ROOT / "crates/blaze-toolchain/PINNED").read_text().strip()
        for plant in ("clean", "missing pin", "wrong launcher", "stale"):
            with self.subTest(plant=plant), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                producer = root / "source-package"
                binaries = producer / "source-binaries"
                binaries.mkdir(parents=True)
                for name in ("blaze", "blaze-launcher"):
                    program = binaries / name
                    program.write_text("#!/bin/sh\nexit 90\n")
                    program.chmod(0o700)
                cut = producer / "toolchain-cut/toolchain"
                cut.mkdir(parents=True)
                (cut / ("other" if plant == "missing pin" else pin)).write_bytes(b"cut")
                packed = self.run_shell("package the exact source binaries and toolchain", {"RUNNER_TEMP": str(producer)})
                self.assertEqual(packed.returncode, 0, packed.stderr)
                github_path = root / "path"
                env = {**self.fixture(root), "HOME": str(root), "GITHUB_PATH": str(github_path)}
                installed = subprocess.run([*shell_command(action, step), "-c", shell_step(action, step)], check=False,
                                           cwd=ROOT, env={**os.environ, **env}, text=True, capture_output=True, timeout=15)
                self.assertEqual(installed.returncode == 0, plant != "missing pin", installed.stderr)
                if plant == "missing pin":
                    self.assertFalse(github_path.exists())
                    continue
                self.assertEqual((root / ".blaze/v2/toolchain" / pin).read_bytes(), b"cut")
                env["PATH"] = github_path.read_text().strip() + os.pathsep + env["PATH"]
                if plant == "wrong launcher":
                    (root / "source-binaries/blaze-launcher").rename(root / "commands/blaze-launcher")
                if plant == "stale":
                    env["IDENTITY_EXIT"] = "23"
                before = self.run_shell("verify the workspace test compiler", env)
                self.assertEqual(before.returncode == 0, plant == "clean", before.stderr)
                if plant == "clean":
                    env["IDENTITY_EXIT"] = "23"
                    after = self.run_shell("confirm workspace tests kept the same binaries and source", env)
                    self.assertEqual(after.returncode, 23, after.stderr)

    def test_cut_checks_the_source_pin_without_replacing_the_bootstrap_shelf(self):
        cut = shell_step(MAIN, "cut canonical shelf and library inputs with blaze-built scripts")
        self.assertIn('shelf: ($runner_temp + "/toolchain-cut/toolchain")', cut)
        self.assertIn('$RUNNER_TEMP/toolchain-cut/toolchain/$pinned', cut)
        self.assertNotIn('$HOME/.blaze/toolchain', cut)
        self.assertNotIn('$HOME/.blaze/v2/toolchain', cut)
        smoke = shell_step(MAIN, "cold warm edited and exported hello with the source CLI")
        self.assertIn('$RUNNER_TEMP/toolchain-cut/toolchain', smoke)

    def test_fault_profiles_both_run_and_preserve_the_first_failure(self):
        for dev, release in ((0, 0), (19, 0), (0, 23), (19, 23)):
            with self.subTest(dev=dev, release=release), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                env = {**self.fixture(root), "DEV_EXIT": str(dev), "RELEASE_EXIT": str(release),
                       "BLAZE_SCRIPTS": str(root / "commands")}
                done = self.run_shell("full distributed worker and fault acceptance", env)
                self.assertEqual(done.returncode, dev or release, done.stdout + done.stderr)
                for profile in ("dev", "release"):
                    self.assertTrue((root / "dist-evidence" / f"{profile}.log").is_file())

    def test_every_full_fault_profile_and_unchanged_source_is_required(self):
        for dev,release,identity_code in ((PASSED,PASSED,0),(None,PASSED,0),
                                          (PASSED,"distv2: non-fault checks passed\n",0),
                                          (PASSED,PASSED,9)):
            with self.subTest(dev=dev,release=release,identity=identity_code), tempfile.TemporaryDirectory() as directory:
                root=Path(directory);env=self.fixture(root)
                for name,value in (("dev",dev),("release",release)):
                    if value is not None:
                        (root/f"dist-evidence/{name}.log").write_text(value)
                done=self.run_shell("both complete fault runs used unchanged binaries and source",{**env,"IDENTITY_EXIT":str(identity_code)})
                wanted=dev == release == PASSED and identity_code == 0
                self.assertEqual(done.returncode == 0,wanted,done.stdout+done.stderr)
                output=root/"output"
                self.assertEqual(output.read_text() if output.exists() else "", "accepted=true\n" if wanted else "")

    def test_source_protocol_needs_all_causal_cases_actual_launches_and_termination(self):
        packages=["blaze-dist","blaze-dist-local","blaze-wire","blaze-serve"]
        for plant in (None,"missing-control","reused","filtered","not-built","empty-package",
                      "failed-test","wrong-package","bad-test-path","old-schema","old-scope","missing-command-pid","timed-out",
                      "bad-command","mismatched-command","missing-mode","lost-trace","changed-binary"):
            with self.subTest(plant=plant), tempfile.TemporaryDirectory() as directory:
                root=Path(directory);env=self.fixture(root)
                out=root/"dist-evidence/exec";out.mkdir()
                commands=[{"name":name,"pid":100+at,"returncode":0,"timed_out":False} for at,name in enumerate(packages)]
                if plant == "missing-command-pid": commands[0].pop("pid")
                elif plant == "timed-out": commands[0]["timed_out"]=True
                elif plant == "bad-command": commands[0]["returncode"]=23
                scope="linux-launched-descendants-through-blaze-stop" if plant == "old-scope" else "linux-command-descendants-through-exit"
                (out/"result.json").write_text(json.dumps({"schema":1 if plant == "old-schema" else 2,
                    "passed":plant != "lost-trace","returncode":0,"command_status":0,"scope":scope,
                    "environment":{} if plant == "missing-mode" else {"BLAZE_NO_DAEMON":"1"},
                    "commands":[] if plant == "mismatched-command" else commands}))
                (out/"supervisor.json").write_text(json.dumps({"schema":2,"scope":scope,"complete":True,
                    "commands":commands}))
                for at,package in enumerate(packages):
                    names=CONTROLS[at::len(packages)]
                    if at == 0 and plant == "missing-control": names=names[1:]
                    if at == 0 and plant == "empty-package": names=[]
                    tests=[{"event":"test",
                            "path":f"{package}/lib:model/tests::{name}" if index % 2 == 0 else f"{package}/test:protocol/{name}",
                            "outcome":"passed","ran_because":"run_all","failure":None,"basis":None}
                           for index,name in enumerate(names)]
                    summary={"event":"summary","result":"ok","ran":len(names),"passed":len(names),"failed":0,
                             "reused":0,"filtered_out":0,"flaky":0}
                    if at == 0:
                        if plant == "reused": tests[0]["ran_because"]="reused"
                        elif plant == "filtered": summary["filtered_out"]=1
                        elif plant == "not-built": summary["not_built"]=1
                        elif plant == "failed-test": tests[0]["outcome"]="failed"
                        elif plant == "wrong-package": tests[0]["path"]=tests[0]["path"].replace(package,"blaze-wire",1)
                        elif plant == "bad-test-path": tests[0]["path"]=names[0]
                    (out/(package+".log")).write_text("\n".join(json.dumps(row) for row in [*tests,summary])+"\n")
                done=self.run_shell("complete source protocol receipt with unchanged executables",
                                    {**env,"IDENTITY_EXIT":"9" if plant == "changed-binary" else "0"})
                self.assertEqual(done.returncode == 0,plant is None,done.stdout+done.stderr)
                output=root/"output"
                self.assertEqual(output.read_text() if output.exists() else "", "accepted=true\n" if plant is None else "")


class WorkerBridgeTests(unittest.TestCase):
    def load_harness(self):
        sys.path.insert(0,str(ROOT/"harness"))
        spec=importlib.util.spec_from_file_location("worker_acceptance",ROOT/"harness/distv2.py")
        worker=importlib.util.module_from_spec(spec);sys.modules[spec.name]=worker;spec.loader.exec_module(worker)
        return worker

    def test_native_macros_need_no_bootstrap_module_builder(self):
        # Upstream's native MacroModule compiles proc-macro and build-script crates inside blaze,
        # so the D52 wasm32 bootstrap builder (scripts/src/bin/proc_macro_modules.rs) is gone:
        # the harness takes no builder and provisions nothing before blaze sees a fixture.
        worker = self.load_harness()
        fields = {field.name for field in dataclasses.fields(worker.Input)}
        self.assertNotIn("module_builder", fields)
        self.assertFalse(hasattr(worker.Run, "prepare_modules"),
                         "a distributed build must not provision modules outside blaze")
        with self.assertRaises(TypeError):
            worker.Input(blaze="unused", dist_local="unused", serve="unused",
                         scratch="unused", module_builder="unused")

    def test_build_failure_includes_root_cause_and_final_diagnostic(self):
        worker = self.load_harness()
        root = "MacroModule: no build-script module of shapes"
        final = "the answer holds no CrateScope row for shapes"
        with self.assertRaises(worker.Failed) as failure:
            worker.require_build(1, f"{root}\n" + "x" * 10000 + f"\n{final}",
                                 "solo builds", Path("logs/solo.1.log"))
        message = str(failure.exception)
        for text in (root, final, "exit 1", "logs/solo.1.log", "see full build log"):
            self.assertIn(text, message)
        self.assertLess(len(message), 8500)

    def test_real_capability_reply_decides_whether_worker_acceptance_can_start(self):
        worker = self.load_harness()
        for code,stdout,works in ((0,'{"host":"aarch64-unknown-linux-gnu"}',True),
                                  (0,"Rust nightly-2026-11-11\n",False),
                                  (1,"unknown command",False),(0,'{"host":null}',False),
                                  (0,'{"host":"bad host"}',False)):
            with self.subTest(stdout=stdout),tempfile.TemporaryDirectory() as directory:
                out=Path(directory)
                with patch.object(worker.subprocess,"run",return_value=subprocess.CompletedProcess([],code,stdout,"")) as invoke:
                    if works:
                        self.assertEqual(worker.host_triple("/source/blaze",{},5,out),"aarch64-unknown-linux-gnu")
                    else:
                        with self.assertRaisesRegex(worker.Failed, "must return a host before distributed exports"):
                            worker.host_triple("/source/blaze",{},5,out)
                self.assertEqual(invoke.call_args.args[0],["/source/blaze","toolchain","--json"])
                self.assertEqual(json.loads((out/"worker-protocol-probe.json").read_text())["stdout"],stdout)


class CompilerWorkflowWiringTests(unittest.TestCase):
    def test_bootstrap_installs_user_shelf_with_relocated_store(self):
        # Exercise the real installation after archive verification. The reflink
        # action moves the store, but the compiler opens its shelf through HOME.
        installer = (ROOT / ".github/actions/blaze-bootstrap/install.sh").read_text()
        install = installer[installer.index("blaze_home="):]
        pin = (ROOT / "crates/blaze-toolchain/PINNED").read_text().strip()
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory)
            home, store, payload = base / "user", base / "reflink", base / "archive"
            (payload / "toolchain").mkdir(parents=True)
            (payload / "toolchain" / pin).write_bytes(b"verified manifest")
            for exe in ("blaze", "blaze-launcher"):
                (payload / exe).write_text("#!/bin/sh\nexit 0\n")
                (payload / exe).chmod(0o755)
            env = {"PATH": os.environ["PATH"], "HOME": str(home), "BLAZE_HOME": str(store),
                   "GITHUB_ENV": str(base / "env"), "GITHUB_PATH": str(base / "path"),
                   "root": str(payload), "version": "0.1.2", "expected_digest": "verified"}
            shell = 'set -euo pipefail\ndie() { echo "$*" >&2; exit 1; }\n' + install
            def run():
                return subprocess.run(["bash", "-c", shell], cwd=base, env=env, check=False,
                                      text=True, capture_output=True, timeout=15)
            done = run()
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
            self.assertEqual((base / "path").read_text().strip(), str(store / "bin"))
            manifest = home / ".blaze/toolchain" / pin
            self.assertTrue(manifest.is_file(), manifest)
            self.assertEqual(manifest.read_bytes(), b"verified manifest")
            self.assertTrue(manifest.samefile(home / ".blaze/v2/toolchain" / pin))
            self.assertFalse((store / "toolchain").exists())
            manifest.write_bytes(b"unrelated bytes")
            refused = run()
            self.assertNotEqual(refused.returncode, 0)
            self.assertIn(pin, refused.stderr)

    def test_every_selected_script_job_has_a_complete_binary_list(self):
        source = (ROOT / "scripts/src/bin/blaze_scripts.rs").read_text()
        entries = source.split("const SCRIPTS:", 1)[1].split("\n];", 1)[0]
        for workflow in (MAIN, MAIN.with_name("release.yaml")):
            jobs = [line.strip().split()[1] for line in workflow.read_text().splitlines()
                    if line.strip().startswith("job: ")]
            self.assertTrue(jobs)
            for job in set(jobs):
                with self.subTest(workflow=workflow.name, job=job):
                    done = subprocess.run([".github/actions/script/bins.sh", job], cwd=ROOT, check=False,
                                          text=True, capture_output=True, timeout=15)
                    self.assertEqual(done.returncode, 0, done.stderr)
                    self.assertTrue(done.stdout.strip())
                    for line in done.stdout.splitlines():
                        self.assertEqual(len(line.split()), 3, line)
                        package, target, name = line.split()
                        if target == "blaze-scripts":
                            self.assertEqual(package, "scripts")
                            if name != "blaze_scripts":
                                self.assertIn(f'("{name}", {name}::run_cli)', entries)
                        else:
                            self.assertEqual(target, name)

    def test_bootstrap_publishes_only_the_installed_identity(self):
        action = ROOT / ".github/actions/blaze-bootstrap/action.yml"
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            installer = root / "install.sh"
            installer.write_text(
                '#!/bin/sh\n'
                'printf "BLAZE_BOOTSTRAP_VERSION=0.1.2\\nBLAZE_BOOTSTRAP_SHA256=verified\\n" >> "$GITHUB_ENV"\n')
            installer.chmod(0o700)
            env = {"PATH": os.environ["PATH"], "GITHUB_ACTION_PATH": directory,
                   "MANIFEST_PATH": "fixture", "GITHUB_ENV": str(root / "env"),
                   "GITHUB_OUTPUT": str(root / "output")}
            # GitHub applies GITHUB_ENV only between steps, in fresh shells.
            for name in ("install pinned blaze", "publish bootstrap identity"):
                done = subprocess.run([*shell_command(action, name), "-c", shell_step(action, name)],
                                      cwd=root, env=env, text=True, capture_output=True, timeout=15, check=False)
                self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
                env.update(line.split("=", 1) for line in (root / "env").read_text().splitlines())
            self.assertEqual((root / "output").read_text().splitlines(), ["version=0.1.2", "sha256=verified"])

    def test_native_codegen_partition_runs_all_three_packages_and_propagates_failure(self):
        name = "package-scoped blaze tests"
        body = shell_step(MAIN, name).replace("${{ matrix.partition }}", "3")
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            blaze = root / "blaze"
            blaze.write_text('#!/bin/sh\nprintf "%s\\n" "$@" > "$RUNNER_TEMP/argv"\n'
                             'cat "$RUNNER_TEMP/report"\nexit "$TEST_EXIT"\n')
            blaze.chmod(0o700)
            names = (ROOT / ".github/emission-controls.txt").read_text().splitlines()
            for code, missing in ((0, False), (23, False), (0, True)):
                with self.subTest(code=code, missing=missing):
                    tests, summary = AcceptanceGateTests.control_rows(names[1:] if missing else names, "blaze-emit")
                    (root / "report").write_text("".join(json.dumps(row) + "\n" for row in tests + [summary]))
                    env = {"PATH": directory + os.pathsep + os.environ["PATH"], "TEST_EXIT": str(code),
                           "RUNNER_TEMP": directory}
                    done = subprocess.run([*shell_command(MAIN, name), "-c", body], cwd=ROOT, env=env, check=False,
                                          text=True, capture_output=True, timeout=15)
                    if missing:
                        self.assertNotEqual(done.returncode, 0)
                    else:
                        self.assertEqual(done.returncode, code, done.stdout + done.stderr)
                    self.assertEqual((root / "argv").read_text().splitlines(), [
                        "test", "-p", "blaze-emit", "-p", "blaze-tier", "-p", "blaze-export",
                        "--remote-cache", "https://pkg.ix.dev", "--stats", "--view", "json",
                        "--", "--run-all", "--format", "json",
                    ])

    def fixture(self, root, *, fail="", code=0):
        (root / "bin").mkdir()
        (root / "pins").mkdir()
        (root / "pins/toolchain").write_text("nightly-fixture\n")
        program = root / "command.py"
        program.write_text('''
import json, os, pathlib, sys
name, *args = sys.argv[1:]
with pathlib.Path(os.environ["TRACE"]).open("a") as out:
    out.write(json.dumps([name, *args]) + "\\n")
sys.exit(int(os.environ["FAIL_CODE"]) if name == os.environ["FAIL_STAGE"] else 0)
''')
        for name in ("cargo", "blaze", "ci_test", "ci_storage", "git", "build.sh"):
            exe = root / "bin" / name
            exe.write_text("#!/bin/sh\nexec " + shlex.quote(sys.executable) + " -I "
                           + shlex.quote(str(program)) + " " + shlex.quote(name) + ' "$@"\n')
            exe.chmod(0o700)
        env = dict(os.environ, PATH=str(root / "bin") + os.pathsep + os.environ.get("PATH", ""),
                   BLAZE_SCRIPTS=str(root / "bin"), TRACE=str(root / "trace.jsonl"),
                   FAIL_STAGE=fail, FAIL_CODE=str(code), GITHUB_ACTION_PATH=str(root / "bin"),
                   SCRIPT_DIR=str(root / "scripts with spaces"), SCRIPT_KEY="literal-$key", SCRIPT_JOB="scripts",
                   RUNNER_TEMP=str(root / 'runner temp-$literal"'),
                   CARGO_TARGET_DIR=str(root / 'runner temp-$literal"/blaze-fs/target'),
                   HOME=str(root / "workspace home"), CARGO_HOME=str(root / "cargo cache"),
                   GITHUB_ENV=str(root / "github-env"))
        return env

    def trace(self, root):
        return [json.loads(line) for line in (root / "trace.jsonl").read_text().splitlines()]

    def test_source_blaze_scoped_tests_cover_active_targets(self):
        body = shell_step(MAIN, "package-scoped blaze tests")
        self.assertIn("blaze test -p blaze-dist -p blaze-dist-local -p blaze-wire -p blaze-serve", body)
        self.assertIn("blaze test -p blaze-launch-rt", body)
        self.assertIn("blaze test -p blaze-typeck -p blaze-build", body)
        self.assertIn("blaze test -p blaze-emit", body)
        self.assertIn("--remote-cache https://pkg.ix.dev", body)
        self.assertIn("timeout -k 30 3000", body)

    def test_script_cache_miss_preserves_build_argv_and_failure(self):
        action = ROOT / ".github/actions/script/action.yml"
        name = "build missing scripts"
        body = shell_step(action, name)
        body = body.replace("${{ steps.key.outputs.dir }}", "$SCRIPT_DIR")
        body = body.replace("${{ steps.key.outputs.key }}", "$SCRIPT_KEY")
        for code in (0, 37):
            with self.subTest(code=code), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                env = self.fixture(root, fail="build.sh", code=code)
                done = subprocess.run([*shell_command(action, name), "-c", body], check=False, cwd=root,
                                      env=env, text=True, capture_output=True, timeout=15)
                self.assertEqual(done.returncode, code, done.stdout + done.stderr)
                self.assertEqual(self.trace(root), [["build.sh", env["SCRIPT_DIR"], env["SCRIPT_KEY"], "scripts"]])

    def test_script_cache_accepts_produced_multicall_names_and_rejects_symlinks(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            output = root / "scripts"
            blaze = root / "blaze"
            blaze.write_text(
                '#!/bin/sh\n'
                '[ "$1" = build ] && [ "$2" = --aot-experimental ] || exit 38\n'
                '[ "$3" = -p ] && [ "$5" = --bin ] || exit 39\n'
                'printf "%s/%s\\n" "$4" "$6" >> "$BUILDS"\n'
                'while [ "$#" -gt 1 ] && [ "$1" != -o ]; do shift; done\n'
                '[ "$1" = -o ] || exit 1\n'
                'printf "fixture" > "$2" && chmod 755 "$2"\n')
            blaze.chmod(0o700)
            builds = root / "builds"
            env = {"PATH": directory + os.pathsep + os.environ["PATH"], "BUILDS": str(builds)}
            def run(script, job="scripts"):
                return subprocess.run([".github/actions/script/" + script, str(output), "key", job],
                                      env=env, cwd=ROOT, capture_output=True, text=True, timeout=15, check=False)
            for job in ("lean", "release", "changes"):
                with self.subTest(job=job):
                    builds.write_text("")
                    built = run("build.sh", job)
                    self.assertEqual(built.returncode, 0, built.stderr)
                    hit = run("check.sh", job)
                    self.assertEqual(hit.returncode, 0, hit.stderr)
                    if job == "changes":
                        self.assertEqual(builds.read_text().splitlines(), ["scripts/blaze-scripts"])
                        self.assertTrue((output / "changed").samefile(output / "blaze-scripts"))
                    if job == "lean":
                        self.assertEqual(builds.read_text().splitlines(), ["scripts/lean_gate"])
            builds.write_text("")
            built = run("build.sh")
            self.assertEqual(built.returncode, 0, built.stderr)
            hit = run("check.sh")
            self.assertEqual(hit.returncode, 0, hit.stderr)
            self.assertCountEqual(builds.read_text().splitlines(),
                                  ["scripts/blaze-scripts", "scripts/ci_storage", "scripts/ci_test"])
            for name in ("changed", "ledger", "sys_imports", "gate", "blaze_scripts"):
                with self.subTest(entry=name):
                    self.assertTrue((output / name).samefile(output / "blaze-scripts"))
            gate = output / "gate"
            gate.unlink()
            gate.symlink_to("blaze-scripts")
            self.assertNotEqual(run("check.sh").returncode, 0)


if __name__ == "__main__":
    unittest.main()
