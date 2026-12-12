---
status: current
summary: The generated, content-addressed toolchain shelf shipped with each Blaze release, its source pins, producer split and fork release controls.
---
# blaze's own toolchain

Blaze compiles against the standard library and toolchain records selected by its own build.
The Rust nightly used to build Blaze is recorded in `pins/toolchain` (`nightly-2026-10-27`).
The generated toolchain manifest is independently identified by `crates/blaze-toolchain/PINNED`,
compiled into every Blaze executable that opens the shelf.

## Why one toolchain, and why blaze's

The compiler, standard library source, target descriptions and generated records must agree.
Shipping their exact identities together makes a fresh installation reproducible without
consulting a user's rustup installation. A project's Cargo-based CI remains useful as an
independent check of that project's own supported Rust toolchains.

## What it is today

The fork release path uses the shelf under `$HOME/.blaze/v2/toolchain`. The manifest uses the
`BLZTCH03` layout and names the source packs and target unit graphs. Its BLAKE3 identity is the
compiled-in pin. The runtime checks record lengths and digests and reports a missing or invalid
record with the shelf and identity it tried to open.

`blaze toolchain` prints the Rust pin. `blaze toolchain --json` reports the host and toolchain.
These commands describe the executable; they do not install a missing shelf. The fork release
installer provisions the shelf from the same archive as the five executables, as described in
[install.md](install.md). It does not install or invoke an upstream rustc or Cargo for the
installed compiler.

`pins/toolchain-targets.json` is the canonical list of shelf target graphs: macOS ARM64,
Linux ARM64, Linux x86-64 and `wasm64-blaze-wasip1`. The producer ships wasm64 Wasm modules (blaze
compiles proc macros and build scripts natively from upstream's move away from the D52 bootstrap builder).
Self-compiled Wasm64 modules have their own validation path and execute through the matching runtime ABI.
Every release build cuts the same manifest and checks the committed pin.

Native compiler releases support macOS ARM64 and Linux ARM64. Their separate target list is
`TARGETS` in `.github/scripts/install_archive.py`. The shelf's x86-64 records do not implement
the native image and export paths needed to support that host. See [installation](install.md)
for supported systems and [releases](release.md) for the build gates.

The upstream flattened docs sometimes describe the newer unified `~/.blaze/toolchain` home and
the non-LLVM backend. This merged fork still has the active `~/.blaze/v2/toolchain` installer and
harness paths and the fork's LLVM export feature, so those path/backend statements are not the
operating contract for the fork release until the corresponding code and controls are ported.

## Bootstrap pin and the December releases

`.github/blaze-cli-version` is the repository's stage-0 compiler pin. The merged value is
`0.20261205.0`. Upstream release metadata verifies that `v0.20261205.0` has a Linux ARM64
archive and library assets but no macOS ARM64 archive. The checksum-verified upstream macOS ARM64
bootstrap `v0.20261203.1` has both `.tar.gz` and `.tar.xz` assets and reports the
`nightly-2026-10-27` line.

A bootstrap binary and its shelf are a pair: `--version` alone does not prove that the packaged
manifest matches the requested shelf. The fork's release and real-smoke controls require a fresh
home, the matching shelf, an offline hello check and the canonical run/edit/comment/check/test
smoke before a fork archive is published. The feature-request record for the `0.20261203.1`
shelf mismatch is retained in `agents/feature-requests.md`; it is evidence for the pair check,
not permission to claim a working macOS `.0` artifact.

Repository script builds currently use the pinned Cargo bootstrap through
`.github/actions/script/build.sh`; that is a source-tree script build control, not the installed
user compiler path. Any unavoidable version-specific stopgap must remain mechanically tied to the
exact broken pin or condition by the rules and workflow controls.

## The C toolchain and pinned LLVM metadata

The fork's `blaze-cli` release export path uses LLVM 23.1.4 through its `llvm` feature.
`pins/llvm.json` identifies the LLVM archives and their SHA-256 checksums. The release builder
fetches the matching host archive with `.github/scripts/llvm.py` and builds `blaze-cli` with its
`llvm` feature. The other four shipped executables are built in the same pinned Cargo invocation.
Each installed archive must perform a release export and execute its output, as well as pass the
canonical run/check/test smoke.

LLVM's build inputs are separate from the generated Rust toolchain shelf. Users install the
complete release archive, not the release builder's LLVM prefix or Cargo target directory.

The merged upstream tree also contains `pins/clang.json` and newer C-import/native-linking tooling
references. Those inputs are used by the current source and harness controls; they do not replace
the fork release archive's bundled shelf and LLVM identity.

## Moving the pin

A source or target change that affects the toolchain runs the canonical producer,
`scripts-release/src/bin/toolchain_cut.rs`, with the complete shelf target list and its macro
side. The producer needs the locked registry crate archives. In CI, `.github/actions/script`
builds the source-keyed producer and `.github/actions/toolchain-shelf` prepares and verifies the
shelf.

For an intentional pin change, run the producer with `write_pin: true`, inspect the new manifest
identity and commit `crates/blaze-toolchain/PINNED` with the input changes. Then run the producer
with `check: true`. Ordinary CI and release jobs use `write_pin: false`; a stale pin fails instead
of silently modifying the compiler's source during the build.

The nightly pin, recorded compiler answers and vendored library sources are separate inputs.
Changing `pins/toolchain` alone is not a complete toolchain update. The retained
`harness/toolchain_bump.py` and `harness/toolchain_pins.py` describe the nightly update steps;
`harness/library.py` maintains `library/DIGEST` and the library snapshot workflow. The newer
`scripts-release/src/bin/library_archive.rs` is also present for archive/digest operations. The
generated shelf and source acceptance must then be checked for that result.

## The standard library: library/

`library/` contains the standard library source owned by this tree. The shelf producer packs the
relevant source and resolved dependencies into content-addressed records and records the
per-target unit graph. Release archives ship that generated shelf. A fresh installation does not
need the builder's checkout, its Cargo registry, or a separately downloaded library archive.

`harness/library.py` maintains the source library's digest. The generated manifest has its own
identity because its inputs also include target graphs and resolved toolchain dependencies. The
record layout and runtime validation live in `crates/blaze-toolchain`.

`library/UPSTREAM` says which upstream commit, nightly and `rust-src` digest the snapshot came
from. It is not a member of Blaze's Cargo workspace: formatting, clippy and tests of Blaze do not
build it as a workspace crate, and `.gitattributes` keeps upstream bytes stable. The
`upstream/library` branch and `harness/library.py merge` workflow preserve Blaze's changes while
applying a new nightly snapshot three-way.

To change the standard library, edit it under `library/`, update the digest with
`python3 harness/library.py digest '{}'` (or the matching `library_archive` operation where the
current script interface requires it), cut the shelf again with `toolchain_cut`, and commit the
pin and digest changes. Nothing checks it against upstream file by file: the smoke corpus and real
crates' own tests are what hold Blaze's behaviour to the nightly's.

## What it means for a project

The installed compiler uses its matching shelf. A different Rust toolchain selected by a project
does not replace that shelf. Upgrading Blaze installs the matching new records while retaining
records another installed version may still need. Project crates and native build dependencies
remain separate inputs and can require their own network access or system SDKs.

## Where it goes: no rustc

The prebuilt installation path needs no Rust or rustup. Building Blaze itself in this merge still
uses the pinned Rust/Cargo bootstrap for repository scripts and the documented source workflow;
the lane's end state remains a Blaze-built Blaze with the Cargo bootstrap removed only after the
merged code and generators are green. See [no-rustc.md](no-rustc.md) for the project's compiler
boundary and [release.md](release.md) for the native build, installation and publication gates.
