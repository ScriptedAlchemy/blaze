---
status: current
summary: Complete fork releases on GitHub, with exact-source qualification, native install checks and monotonic channels.
---
# Releases

## Where the bytes are

Versioned archives and their checksums are assets of this fork's GitHub Releases. The
`channels` release contains the mutable `stable` and `canary` pointer assets. The installer
uses `https://github.com/ScriptedAlchemy/blaze/releases/download` as its default base.

## After a merge

The `release` workflow listens for a completed successful `blaze` workflow on a push to
`main`. It verifies that the full source compiler, workspace, protocol and acceptance jobs
actually ran successfully. A reduced CI run that skipped required jobs is ineligible.

An eligible main commit receives a canary version `0.YYYYMMDD.RUN_ID`, using its CI run's
UTC date and immutable run ID. The workflow builds and installs native archives on macOS
ARM64 and Linux ARM64. Only after both builds and both installation checks pass does it
create the versioned GitHub prerelease and advance the canary pointer. The default stable
pointer moves only after an explicit stable release.

## Publishing stable

Choose the exact main commit whose complete CI run passed, then create a new version tag.
In a checkout whose `origin` is this fork, replace the example version with a fresh one:

```sh
git fetch origin main
git tag v0.20261129.1 origin/main
git push origin v0.20261129.1
```

The tag push starts `.github/workflows/release.yaml`. It resolves the tag to its exact
commit, verifies successful full main CI for that commit and runs two native build jobs
and two installation jobs. The publish job stages the complete asset set in a draft, publishes
the release, advances stable, and marks it as GitHub's latest release. The stable version
must increase and its source must descend from the previous stable source.

For an existing stable tag, the workflow can also be started on `main`:

```sh
gh workflow run release.yaml --repo ScriptedAlchemy/blaze --ref main \
  -f tag=v0.20261129.1 -F publish=true
```

Version tags and uploaded asset bytes are immutable. Repeating an interrupted publication
can retain identical already uploaded assets; different bytes under the same version are
refused. Use a fresh stable tag to select a canary's source commit for stable publication.
Only the repository's normal `GITHUB_TOKEN` permissions are needed for GitHub publishing.

## Rehearsing a release

Pull requests that change the release workflow, installer or packaging inputs automatically
run both native build jobs and both installation jobs. Their version is `0.0.RUN_ID`, and
their packages remain workflow artifacts. A manual rehearsal can target a branch too:

```sh
gh workflow run release.yaml --repo ScriptedAlchemy/blaze --ref YOUR_BRANCH \
  -f tag=v0.20261129.1 -F publish=false
```

`publish` defaults to false for manual runs. A rehearsal builds the selected branch commit;
the tag input is only its preview version label. Publishing an existing tag requires
`publish=true` and the control workflow on `main`. Review the build, installation and
verification artifacts in the Actions run when a phase fails.

## Contract

A release names one source commit and tree that passed the complete main CI workflow. The
bundle for each of its two native targets contains the five executables and the exact
generated toolchain shelf the compiler pins. GitHub Releases is the distribution endpoint,
with no R2 credentials or publishing dependency. A pull request can rehearse every build
and install check with read-only credentials, but cannot publish or move a channel.

The supported native release targets are Apple silicon macOS and Linux ARM64. The canonical
native release list is `TARGETS` in `.github/scripts/install_archive.py`, shared with the
publisher. Linux x86-64 is unsupported because the current native image and export paths
support ARM64 only; changing its kernel does not remove that architecture limitation.

The shelf's target graphs are a separate input. `pins/toolchain-targets.json` retains macOS
ARM64, Linux ARM64, Linux x86-64 and `wasm64-blaze-wasip1`; the producer also includes the
`wasm32-wasip1` bootstrap macro side.
Every release build must reproduce the same `crates/blaze-toolchain/PINNED` manifest from
that complete shelf target list before building the executables.
The build uses the pinned Rust and LLVM inputs, all five CLI/service executables, and the
LLVM export feature. A release archive is sufficient for installation without Rust or rustup.

Linux binaries are built on Ubuntu 22.04 for the glibc 2.35 baseline, then transferred as
immutable workflow artifacts to Ubuntu 24.04 for installation and runtime checks. The
runtime host needs the [qualified kernel](install.md#what-you-need); the older build host's
kernel cannot run Blaze's wait driver. macOS build and installation jobs use macOS 15.
Both stages record their operating system, kernel release, kernel build and architecture.
The installation job checks the downloaded artifact's digest and executes its binaries
without rebuilding them. Successful builds alone cannot authorize publication.

## Source and publication

The release workflow resolves a tag or a completed main push to an immutable commit before
building. The publishing job independently checks the source, repository, workflow, main
ancestry and required successful jobs. It executes trusted workflow code with a write token
in a fresh job; downloaded release artifacts are data, never code executed by that job.
Both the intermediate build artifacts and final installation artifacts must belong to the
same workflow run and source identity, with matching digests. Only final artifacts enter
the publication asset set.

Versioned release assets are immutable. A complete set is staged before the release becomes
visible and before any channel moves. A serialized publisher creates the channel release
when needed, preserves the other channel, and refuses rollback to older or unrelated source.
Automatic canaries require the full successful main run. Stable releases require an explicit
version tag or manual publishing request. Failed or skipped required acceptance cannot publish.

## Bundle and installation

Each archive has one directory named for its version and target. It contains `blaze`,
`blaze-launcher`, `blaze-fact-shim`, `blaze-dist-local`, `blaze-serve`, the generated shelf,
licenses, a version file, source identity and a manifest of every payload file's size, mode
and SHA-256. External checksums bind the downloaded archive. Path traversal, links, duplicate
members, special files, unexpected payloads and identity disagreements are refused before
installation.

The installer defaults to this fork's GitHub release endpoint. Explicit versions and the
stable/canary channels use the same bundle validation. A version is staged under the user's
Cargo directory and activated through one current-version symlink; the five command links
resolve through it. Shelf records are added by content digest under the user's Blaze
toolchain directory without deleting records another installed version may need. Ordinary
activation errors and signals restore the previous active installation.

The installer qualifies the host before downloading and runs the candidate's bounded
`blaze host-check` before switching the active version. That command exercises the native
wait driver without compiling or starting background helpers. A restricted or unsupported
host therefore fails before replacing working commands, even when version printing succeeds.

The cost budget is one archive download, linear hashing and extraction in payload bytes,
one native host check with a ten-second limit, and constant-size activation. Existing verified
shelf records need no rewrite. The previous
installer's upstream download and print-only toolchain setup are replaced. Python 3 is an
explicit installer prerequisite.

## Proof and migration

Every native archive is installed into an empty home and checked with the unchanged canonical
run/edit/comment/check/test smoke, using the installed executables and bundled shelf. A native
LLVM export must also run and produce its expected output. Receipts bind the tested bytes
and build and runtime hosts to the source tree. Deterministic controls exercise corrupt manifests,
unsafe archives, checksum mismatch, partial activation, stale channel writers, release
collisions and interrupted publication. The same controls join the normal scripts gate.
The macOS build also runs native executable-identity tests: an already running compiler must
keep selecting its own release's helpers when the installer switches the current release.
Its pinned LLVM libcall test must recognize synthesized zero fills while continuing to
refuse unrecorded input externs and opaque assembly.
Missing tests, an empty test selection or a failed native result prevents publication.

The initial migration regenerates the canonical shelf pin for the runtime changes and all
four shelf targets and the bootstrap macro side, then checks the pin without modifying
source in every build. Existing
fork installations upgrade by rerunning `site/install.sh`; an unavailable channel fails
clearly until its first release is published. No upstream channel value is substituted.
