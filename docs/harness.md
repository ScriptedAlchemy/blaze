---
status: current
summary: The harnesses that test blaze (real crates' own tests, and blaze held to itself), what each checks, and how CI runs them.
---
# The harnesses

blaze is held to real crates' own test suites and to itself, not to rustc. No harness compares
blaze's output with rustc's or cargo's: that was dropped on 2026-10-30 ("we use other ppl['s]
test[s] [of] the other crates ... it over-constrains us", Andrew), so how a rule of rustc's is
proven ported is a crate whose own tests exercise it, or a unit test
([AGENTS.md](../AGENTS.md), best-long-term-design).

The workspace's unit tests and the fork's source-compiler acceptance checks give different
evidence. Workspace CI now uses the digest-pinned Blaze bootstrap; passing it does not prove that the resulting
Blaze can check or run a project ([CI](#ci)).

## Running them

The scripts run from the repository's root in its Python workspace (`pyproject.toml`,
`uv.lock`): `uv run --frozen python harness/<script>.py '<json>'`. A script moved to one typed
input (AGENTS.md, scripts-take-typed-input) reads it with the workspace's `typed_input`
(`tools/typed-input`); the fields are in each script's docstring. Those that ask rustc for the
host need the pinned nightly (`pins/toolchain`).

## What each one checks

### Source compiler and distributed execution

| Harness | What it checks |
|---|---|
| `harness/blaze_cli.py` | Cold, warm, edited, and exported hello against the source-built CLI; a refused source must not produce an executable. |
| `harness/distv2.py` | The source-built compiler, two workers, fault runs, and complete receipts for native dev and release export. |
| `harness/exec_observer.py` | The Linux protocol run's executable identities and execution counts, using a traced process tree. |
| `harness/forkfixes.py` | Compiler migration regressions against the same source-built binaries used by production acceptance. |
| `harness/real_smoke.py` | Cold, no-op, body-edit, and edition runs in fresh homes with pinned inputs. Its unit controls do not run the real projects. |

### Reading the workspace as cargo does

The workspaces of `crates/blaze-manifest/tests/fixtures` (inheritance, members and targets
discovered, a package outside its workspace's members, config and manifest errors) have their
expected output committed next to them, so the crate's unit tests check them without the
network. The files were first written from what cargo printed; they are not written from cargo
again, and a change to one is a change to what blaze expects.

### Timing

Nothing here gates; a build's profile answers why a build was slow (`.blaze/profile.txt`,
`--stats`). `counters.py` is how every harness counts instructions and cycles
(Linux's `perf_event_open`, macOS's `proc_pid_rusage`), null with the reason where it cannot.
`memory.py` is how every harness measures memory: `memory.run` runs a command and returns its
time with the exact peak of its largest process (`wait4`) and the peak of its whole tree
(sampled), `memory.Sampler` follows a long-lived process with its children,
and `memory.in_child` measures a function that runs commands itself; a harness that reports
memory uses it rather than a way of its own.

### Which packages a change touches

`scripts/src/bin/changed.rs` checks nothing itself: it prints the workspace packages a change
touches and the packages that depend on them, each after what it needs, as `-p` arguments
(`"print": "args"`), for a check of a change in minutes
([contributing.md](contributing.md#checking-a-change-fast)).

## Adding a test

A bug found in a real crate is proven fixed by that crate's own tests passing under blaze
(`blaze test` in the crate), or, where it
is small enough to state, by a unit test beside the
code that was wrong. A test states its expected result itself; none is "what rustc does".

## Reproducing a failure

Start from the script's last lines; the stepwise ones take `--only TEXT`, `--from N` and
`--keep` (see each docstring).

For wrong generated code:

1. Reproduce against a unit test in `crates/blaze-body`, `crates/blaze-build`, or `crates/blaze-emit` to inspect the lowered body or LIR.
2. Reduce it to a test ([Adding a test](#adding-a-test)), and fix it there.

For a CI failure, the last line of the harness step lists which scripts failed.

## CI

CI has one required aggregate, `ci`, in `blaze.yaml`. This fork uses GitHub-hosted runners
([runners](#runners)); it does not depend on access to indexable's ix machines. The current
workflow separates native library checks, source-compiler checks and production distributed
acceptance so their results cannot be confused.

| Workflow | Event | What runs |
|---|---|---|
| `blaze.yaml` (`changes`) | pull request, merge-queue entry, push to main | Classifies the changed paths and selects the required jobs. |
| `blaze.yaml` (`scripts`) | every change | The complete `tools/gate.txt` list: Python and Bun controls, multicall checks, the fork's objective ledger, and the workspace ratchets. |
| `blaze.yaml` (`lean`) | every change | the Lean proofs (`scripts/src/bin/lean_gate.rs`, [v2/plan/proofs.md](plan/proofs.md)): `lake build` of `lean/` and `lean/analysis` with the pinned Lean, no `sorry`, and each theorem of `lean/theorems.json` held to Lean's three axioms by `#print axioms` |
| `blaze.yaml` (`workflows`) | every change | actionlint over `.github/workflows` (below) |
| `blaze.yaml` (`blaze-tests`) | a change of code | Four package-scoped `blaze test` partitions cover distributed, launcher, type/build and emit packages with `--run-all`. |
| `blaze.yaml` (`distributed-core`) | every change | All targets and the tests of `blaze-wire`, `blaze-dist`, `blaze-dist-local` and `blaze-serve`, including named causal controls. This is native library evidence. |
| `blaze.yaml` (`source-compiler`) | a change of code | Builds the CLI, launcher, fact shim, and retained services, verifies source and binary identity, and runs cold, warm, body-edit and invalid-source controls. |
| `blaze.yaml` (`production-acceptance`) | a change of code | Runs the retained two-worker and fault acceptance against those sealed binaries and requires complete dev/release receipts. A missing compiler bridge is a failure. |
| `blaze.yaml` (`ci`) | always | whether every job the tier expected ran and succeeded: the one check the branch rules require |
| `fmt.yaml` | successful full main-push `blaze` CI, or manual main run | verified CI-only formatter artifact, two real formatting passes, and a retained candidate patch for normal PR admission |
| `llvm.yaml` | a change of its recipe, by hand | the pinned LLVM (`pins/llvm.json`) built for each target by `.github/scripts/llvm.py` on hosted runners, and put into R2 (`.github/scripts/r2.py`) |
| `release.yaml` | Release previews and publication | Builds and checks the five binaries and pinned shelf on macOS ARM64 and Linux ARM64; publishes qualified bundles to the fork's GitHub Releases. |
| `site.yaml` | a change of the site, by hand | builds and checks `site/`; a push to main deploys it |

The compiler jobs run for changes that touch an input listed by the `changes` job's
classifier (`scripts/src/bin/gate_changes.rs`). That list covers the compiler and its tests,
workspace manifests and lock, compiler and release scripts (`scripts/` and `scripts-release/`),
toolchain pins, and the fork's acceptance helpers and fixtures. An unavailable or truncated
comparison counts as code. Add inputs here when a required job starts reading them.

Jobs that run repository binaries get them from `.github/actions/script`. Its key binds the
job's selected targets, local dependency sources, manifests and reachable lockfile entries,
bootstrap digest, toolchain inputs, and runner image. A miss builds those targets from `scripts`
or `scripts-release` with the digest-pinned bootstrap blaze (`blaze build --compile-all`). That
cache does not qualify the source compiler. For a local gate, use the same runner and the same list with an explicit
binaries directory: `blaze run -q -p scripts --bin gate -- '{"command":"run","scripts":"target/debug"}'`.

A change reaches main through a **pull request** alone
([contributing.md](contributing.md#landing-a-change)), merged once `ci` passes on it: a change
that does not type-check, breaks a unit test or fails a script's check does not merge.

No check refuses a pull request for its formatting. After full main-push CI succeeds,
`fmt.yaml` verifies that run's `source-formatter` artifact and formats a separate checkout of
the exact main commit. It retains the patch, both formatter statuses and logs in
`fmt-evidence`; no published release or installed toolchain is needed. The existing formatter
example is built in the source-compiler job and checked on dirty, formatted, invalid and
unsupported-option inputs with an empty PATH. It is separate from the shipped compiler and
is invoked directly as `blaze-fmt --all`, without a `fmt` subcommand. A second pass must
leave the first pass's bytes unchanged. Formatting errors fail the workflow even when a
stable partial patch is retained.

The result is a candidate patch for a pull request, with read-only permissions throughout.
Formatting can change inputs to the formatter's `lowered.txt`, the toolchain's `PINNED`
identity and `library/DIGEST`. Their canonical writers, normal CI and exact-tree smoke must
admit the complete changeset before it merges. A formatting fixed point proves only the
formatter's output. This replaces the older direct-main formatting commit, which could leave
those generated records stale. The current shipped CLI does not expose `fmt`; the CI artifact
supplies the standalone tool without adding its dependencies to the compiler's runtime graph.

`scripts/src/bin/lint_ratchet.rs` (`suite: "rustcsites"`) fails when blaze's code gains a place that
starts rustc, rustdoc or cargo ([no-rustc.md](no-rustc.md)).

The gate still requires the fork's Python and Bun controls. A harness selftest checks its
oracle, not the native execution or publication that the oracle is meant to qualify.

### Runners

The fork's workflows select GitHub-hosted ARM64 Linux and macOS images. Native compilation and
execution stay on the workflow's stated architecture; local source review or Python checks
are not substitutes for those results. The pinned nightly metadata remains in `pins/toolchain`,
while CI's executable bootstrap and digest live in `.github/blaze-bootstrap.json`; the
toolchain shelf is generated and verified by the canonical `toolchain_cut` script.

The workflow does not select ix runner labels or depend on upstream-owned runner snapshots.
Jobs with publication credentials retain their repository and event restrictions. Pull-request
validation does not publish releases or write the shared cache.

### Concurrency, the check and the ruleset

On a pull request a newer push cancels the gate's run before it. Pushes to main share one
concurrency group (`blaze-refs/heads/main`) that never cancels the run in progress.

`ci` is the gate's job that says whether everything that ran passed, and it is the one check
the branch rules require. A job that is renamed or split does not change it. It is red when a
job failed or was cancelled, and when a job its tier expected did not run and succeed.

The live branch rules of ScriptedAlchemy/blaze are repository settings, not an assertion
made by this document. The upstream repository's ruleset does not establish this fork's
rules. Integration stays in its draft pull request until the required checks and production
acceptance are complete; an absent receipt or skipped required job is not a pass.

What is known to be wrong is written down, says why, and does not fail the run. Once it comes
out right, it fails the run until it is taken off the list:

- `harness/known-failures.toml`: Rust unit tests that are known to fail, by crate and full name,
  each with a one-line cause. This file is retained for historical reference; the acceptance harnesses
  (`test_distributed.py`, `test_real_smoke.py`, `test_exec_observer.py`) cover active checks.

A failure joins the list only with an owner and a cause, in the change that explains it.

## Release verification

Before landing, use a release Blaze built from the candidate's exact tree to check, run, and
test the hello project in `harness/versus/hello`. Give the smoke a fresh home and the matching,
verified shelf. Record the tree, target and observed outcomes in the pull request. The native
release jobs also check archive provenance and the installed binaries in a fresh home on each
target. A pass from an older bootstrap or a harness selftest is not a candidate pass.
