---
status: current
summary: Complete fork releases on GitHub, with exact-source qualification, macOS/Linux native install checks, provenance receipts and monotonic channels.
---
# Releases

`.github/workflows/release.yaml` builds and publishes the fork's complete native release set.
On a `v0.*` tag or a manual dispatch it resolves the tag to an exact commit; on a completed
successful `blaze` workflow for a push to `main`, it qualifies that main commit for an automatic
canary. The current bootstrap release path builds `aarch64-unknown-linux-gnu` natively on
`ubuntu-24.04-arm` and cross-builds `aarch64-apple-darwin` from the same Linux ARM64 bootstrap.
Each archive is then installed and smoked on its target host: Linux ARM64 on GitHub-hosted ARM64
and macOS ARM64 on `macos-15`.

The workflow and `.github/scripts/r2.py` in this merged fork use GitHub Releases as the compiler
distribution endpoint. The historical R2 planner and `scripts-release/src/bin/r2_put.rs` remain in
the tree for legacy layout/backfill controls, but the active release publish job uploads immutable
assets to the repository's GitHub release and updates the special `channels` release. There is no
yanking and no promotion apart from a release/channel transition.

The upstream `indexable-inc/blaze` project has different versioning and distribution wording,
including milestone `MAJOR.MINOR` releases and an R2-backed `ix.dev` installer. Those facts are
not substituted for the `ScriptedAlchemy/blaze` fork contract described here.

## Version pins and the December bootstrap distinction

`.github/blaze-cli-version` is the stage-0 compiler pin used by repository script controls. The
merged value is `0.20261205.0`, taken from upstream `MERGE_HEAD`. Verified upstream release
metadata for `indexable-inc/blaze` `v0.20261205.0` lists:

- `blaze-v0.20261205.0-aarch64-unknown-linux-gnu.tar.xz` and its `.sha256`;
- `library-59d4e9446c0e5fb43253eff68796abc0bba03d680ac43138d8187e622f025935.tar.xz`;
- `SHA256SUMS` and `B3SUMS`.

It has no `aarch64-apple-darwin` asset. The newest checksum-verified upstream macOS ARM64
bootstrap recorded for this lane is `v0.20261203.1`, which includes macOS `.tar.gz` and `.tar.xz`
archives plus sidecars and reports `nightly-2026-10-27`. This is a bootstrap compatibility fact,
not a claim that the fork has published either upstream tag under `ScriptedAlchemy/blaze` (the
fork's GitHub API currently returns 404 for those upstream-style tags in this lane).

The fork release workflow does not use the older `v0.20261203.1` macOS binary as a bootstrap. It
uses the verified Linux `0.20261208.0` bootstrap to cross-build a fork macOS Mach-O archive and
requires a real `macos-15` install and hello-world smoke. The committed bootstrap JSON is the only
version/digest input.

## Where the bytes are

Versioned archives and their checksums are assets of this fork's GitHub Releases. The `channels`
release contains the mutable `stable` and `canary` pointer assets and a JSON channel body. The
installer uses `https://github.com/ScriptedAlchemy/blaze/releases/download` as its default base.

The release publisher stages the complete asset set in a draft, verifies uploaded digest and size,
publishes the immutable versioned release, then serializes channel reconciliation. The channel body
records the desired generation before pointer assets change; interrupted publication is recovered
by the plan/verify/publish controls and the installer's exact inventory checks.

## After a merge

The `release` workflow listens for a completed successful `blaze` workflow on a push to `main`. It
verifies that the full source compiler, workspace, protocol and acceptance jobs actually ran
successfully. A reduced CI run that skipped required jobs is ineligible.

An eligible main commit receives a canary version `0.YYYYMMDD.RUN_ID`, using its CI run's UTC
date and immutable run ID. The workflow builds and installs native archives on macOS ARM64 and
Linux ARM64. Only after both builds and both installation checks pass does it create the
versioned GitHub prerelease and advance the canary pointer. The default stable pointer moves
only after an explicit stable release.

Pull requests that change the release workflow, installer or packaging inputs automatically run
the native build and installation path as rehearsals. Their version is `0.0.RUN_ID`; their
packages remain workflow artifacts and cannot publish or move a channel.

## Publishing stable

Choose the exact main commit whose complete CI run passed, then create a new version tag. In a
checkout whose `origin` is this fork, replace the example version with a fresh one:

```sh
git fetch origin main
git tag v0.20261129.1 origin/main
git push origin v0.20261129.1
```

The tag push starts `.github/workflows/release.yaml`. It resolves the tag to its exact commit,
verifies successful full main CI for that commit and runs two native build jobs and two
installation jobs. The publish job stages the complete asset set, publishes the release, advances
stable and marks it as GitHub's latest release when appropriate. The stable version must increase
and its source must descend from the previous stable source.

For an existing stable tag, the workflow can also be started on `main`:

```sh
gh workflow run release.yaml --repo ScriptedAlchemy/blaze --ref main \
  -f tag=v0.20261129.1 -F publish=true
```

Version tags and uploaded asset bytes are immutable. Repeating an interrupted publication can
retain identical already uploaded assets; different bytes under the same version are refused. Use a
fresh stable tag to select a canary's source commit for stable publication. Only the repository's
normal `GITHUB_TOKEN` permissions are needed for GitHub publishing.

A manual rehearsal can target a branch:

```sh
gh workflow run release.yaml --repo ScriptedAlchemy/blaze --ref YOUR_BRANCH \
  -f tag=v0.20261129.1 -F publish=false
```

`publish` defaults to false for manual runs. A rehearsal builds the selected branch commit; the tag
input is only its preview version label. Publishing an existing tag requires `publish=true` and
the control workflow on `main`. Review the build, installation and verification artifacts in the
Actions run when a phase fails.

## Contract

A release names one source commit and tree that passed the complete main CI workflow. The bundle
for each of its two native targets contains the five executables and the exact generated toolchain
shelf the compiler pins. GitHub Releases is the distribution endpoint, with no R2 credentials or
publishing dependency required by the active workflow. A pull request can rehearse every build and
install check with read-only credentials, but cannot publish or move a channel.

The supported native release targets are Apple silicon macOS and Linux ARM64. The canonical native
release list remains `TARGETS` in `.github/scripts/install_archive.py`, shared with the publisher.
The macOS artifact is cross-built on Linux and executed on macOS; Linux x86-64 is unsupported by the
current fork native image and export paths because ARM64-only image/export support is the present
contract.

The shelf's target graphs are a separate input. `pins/toolchain-targets.json` retains macOS ARM64,
Linux ARM64, Linux x86-64 and `wasm64-blaze-wasip1`; the producer also includes the
`wasm32-wasip1` bootstrap macro side. Every release build must reproduce the same
`crates/blaze-toolchain/PINNED` manifest from that complete shelf target list before building the
executables.

The bootstrap build uses Blaze's AOT backend and all five CLI/service executables. The legacy
LLVM Cargo feature is not part of the `blaze-bootstrap-aot-v1` receipt because its native C++
build-script closure is not yet runnable by the pinned bootstrap. A release archive is sufficient
for installation without Rust or rustup.

Linux binaries are built on GitHub-hosted `ubuntu-24.04-arm` and smoked there. macOS binaries are
cross-built on Linux ARM64 and transferred as immutable workflow artifacts to `macos-15` for
installation and runtime checks. Both stages record operating system, kernel release, kernel build
and architecture. The installation job verifies the archive manifest and digest and executes its
binaries without rebuilding them. Successful cross-builds alone cannot authorize publication.

## Source and publication

The release workflow resolves a tag or a completed main push to an immutable commit before
building. The publishing job independently checks the source, repository, workflow, main ancestry
and required successful jobs. It executes trusted workflow code with a write token in a fresh job;
downloaded release artifacts are data, never code executed by that job.

Both the intermediate build artifacts and final installation artifacts must belong to the same
workflow run and source identity, with matching digests. Only final artifacts enter the publication
asset set.

Versioned release assets are immutable. A complete set is staged before the release becomes visible
and before any channel moves. A serialized publisher creates the channel release when needed,
preserves the other channel, and refuses rollback to older or unrelated source. Automatic canaries
require the full successful main run. Stable releases require an explicit version tag or manual
publishing request. Failed or skipped required acceptance cannot publish.

## Bundle and installation

Each archive has one directory named for its version and target. It contains `blaze`,
`blaze-launcher`, `blaze-fact-shim`, `blaze-dist-local`, `blaze-serve`, the generated shelf,
licenses, a version file, source identity and a manifest of every payload file's size, mode and
SHA-256. External checksums bind the downloaded archive. Path traversal, links, duplicate members,
special files, unexpected payloads and identity disagreements are refused before installation.

The installer defaults to this fork's GitHub release endpoint. Explicit versions and the
stable/canary channels use the same bundle validation. A version is staged under the user's Cargo
directory and activated through one current-version symlink; the five command links resolve
through it. Shelf records are added by content digest under the user's Blaze toolchain directory
without deleting records another installed version may need. Ordinary activation errors and
signals restore the previous active installation.

The installer qualifies the host before downloading and runs the candidate's bounded `blaze
host-check` before switching the active version. That command exercises the native wait driver
without compiling or starting background helpers. A restricted or unsupported host therefore
fails before replacing working commands, even when version printing succeeds.

The cost budget is one archive download, linear hashing and extraction in payload bytes, one
native host check with a ten-second limit, and constant-size activation. Existing verified shelf
records need no rewrite. Python 3 is an explicit installer prerequisite.

## Proof and migration

Every native archive is installed into an empty home and checked with the unchanged canonical
run/edit/comment/check/test smoke, using the installed executables and bundled shelf. A native
LLVM export must also run and produce its expected output. Receipts bind the tested bytes and
build/runtime hosts to the source tree. Deterministic controls exercise corrupt manifests, unsafe
archives, checksum mismatch, partial activation, stale channel writers, release collisions and
interrupted publication. The same controls join the normal scripts gate through
`.github/scripts/test_install_archive.py`, `test_install_channels.py`, `test_blaze_cli.py` and
`harness/test_real_smoke.py`.

The macOS build also runs native executable-identity tests: an already running compiler must keep
selecting its own release's helpers when the installer switches the current release. Its pinned
LLVM libcall test must recognize synthesized zero fills while continuing to refuse unrecorded input
externs and opaque assembly. Missing tests, an empty test selection or a failed native result
prevents publication.

The initial migration regenerates the canonical shelf pin for the runtime changes and all four
shelf targets and the bootstrap macro side, then checks the pin without modifying source in every
build. Existing fork installations upgrade by rerunning `site/install.sh`; an unavailable channel
fails clearly until its first release is published. No upstream channel value is substituted.

## Merge and landing smoke

Release publication gates are separate from the per-PR landing proof. Rule 68 and
`.github/scripts/land.py` require a smoke quote from a release Blaze built from the exact merge
commit on the Mac: a cold hello run, a no-op, a body edit and a comment edit, each bounded and
counted only with exit 0 and the program's own line, followed by `blaze check` and `blaze test`
with one executed passing assertion. The quote's first line is `blaze-smoke 2` and it must name the
clean exact tree with `verdict ok`; an admin merge needs the same quote. The integrator must run
the docs check, rules check and invariant generator after the code conflicts are resolved; this
documentation lane does not run generators or builds.
