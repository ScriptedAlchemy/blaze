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

The fork release path uses the shelf under `$HOME/.blaze/toolchain`. The manifest uses the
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

## Bootstrap and release compilers

`.github/blaze-bootstrap.json` pins the Linux ARM64 compiler archive and its SHA-256.
CI installs that compiler with its own shelf and builds the repository scripts using
`.github/actions/script/build.sh`. The scripts cut the new shelf from the source tree.
The build checks its manifest against `crates/blaze-toolchain/PINNED` before packaging it.

The Linux builder uses Blaze's AOT backend for all five executables. It builds Linux
executables for the host and cross-compiles the macOS executables for Apple Silicon.
Each archive is tested on its target platform. The installer leaves records from earlier
installations in place and checks existing records for matching bytes before activation.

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

The prebuilt installation path needs no Rust or rustup. The source workflow builds the CLI
and its services with the pinned Blaze compiler. See [no-rustc.md](no-rustc.md) for the project's compiler
boundary and [release.md](release.md) for the native build, installation and publication gates.
