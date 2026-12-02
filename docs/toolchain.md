---
status: current
summary: The generated, content-addressed toolchain shelf shipped with each Blaze release, its source pins and its producer.
---
# blaze's own toolchain

Blaze compiles against the standard library and toolchain records selected by its own build.
The Rust nightly used to build Blaze is recorded in `pins/toolchain`. The generated toolchain
manifest is independently identified by `crates/blaze-toolchain/PINNED`, compiled into every
Blaze executable that opens the shelf.

## Why one toolchain, and why blaze's

The compiler, standard library source, target descriptions and generated records must agree.
Shipping their exact identities together makes a fresh installation reproducible without
consulting a user's rustup installation. A project's Cargo-based CI remains useful as an
independent check of that project's own supported Rust toolchains.

## What it is today

The toolchain is a set of records under `$HOME/.blaze/v2/toolchain`. The manifest uses the
`BLZTCH03` layout and names the source packs and target unit graphs. Its BLAKE3 identity is
the compiled-in pin. The runtime checks record lengths and digests and reports a missing or
invalid record with the shelf and identity it tried to open.

`blaze toolchain` prints the Rust pin. `blaze toolchain --json` reports the host and toolchain.
These commands describe the executable; they do not install a missing shelf. The release
installer provisions the shelf from the same archive as the five executables, as described
in [install.md](install.md). It does not install or invoke an upstream rustc or Cargo.

`pins/toolchain-targets.json` is the canonical list of shelf target graphs: macOS ARM64,
Linux ARM64, Linux x86-64 and `wasm64-blaze-wasip1`. The producer also includes the
`wasm32-wasip1` bootstrap macro side. Bootstrap WASI32 receipts and self-compiled Wasm64
modules have separate validation paths; both execute through the matching runtime ABI.
Every release build cuts the same manifest and checks the committed pin.

Native compiler releases support macOS ARM64 and Linux ARM64. Their separate target list
is `TARGETS` in `.github/scripts/install_archive.py`. The shelf's x86-64 records do not
implement the native image and export paths needed to support that host. See
[installation](install.md) for supported systems and [releases](release.md) for the build gates.

## The LLVM blaze is built with

`pins/llvm.json` identifies the LLVM archives and their SHA-256 checksums. The release builder
fetches the matching host archive with `.github/scripts/llvm.py` and builds `blaze-cli` with
its `llvm` feature. The other four shipped executables are built in the same pinned Cargo
invocation. Each installed archive must perform a release export and execute its output,
as well as pass the canonical run/check/test smoke.

LLVM's build inputs are separate from the generated Rust toolchain shelf. Users install the
complete release archive, not the release builder's LLVM prefix or Cargo target directory.

## Moving the pin

A source or target change that affects the toolchain runs the canonical producer,
`scripts/src/bin/toolchain_cut.rs`, with the complete shelf target list and its macro side.
The producer needs the locked registry crate archives. In CI, `.github/actions/script` builds
the source-keyed producer and `.github/actions/toolchain-shelf` prepares and verifies the shelf.

For an intentional pin change, run the producer once with `write_pin: true`, inspect the new
manifest identity and commit `crates/blaze-toolchain/PINNED` with the input changes. Then run
the producer with `check: true`. Ordinary CI and release jobs use `write_pin: false`; a stale
pin fails instead of silently modifying the compiler's source during the build.

The nightly pin, recorded compiler answers and vendored library sources are separate inputs.
Changing `pins/toolchain` alone is not a complete toolchain update. The existing
`harness/toolchain_bump.py` and `harness/toolchain_pins.py` describe the nightly update steps;
the generated shelf and source acceptance must then be checked for that result.

## The standard library: library/

`library/` contains the standard library source owned by this tree. The shelf producer packs
the relevant source and resolved dependencies into content-addressed records and records the
per-target unit graph. Release archives ship that generated shelf. A fresh installation does
not need the builder's checkout, its Cargo registry, or a separately downloaded library archive.

`harness/library.py` maintains the source library's digest. The generated manifest has its own
identity because its inputs also include target graphs and resolved toolchain dependencies.
The record layout and runtime validation live in `crates/blaze-toolchain`.

## What it means for a project

The installed compiler uses its matching shelf. A different Rust toolchain selected by a
project does not replace that shelf. Upgrading Blaze installs the matching new records while
retaining records another installed version may still need. Project crates and native build
dependencies remain separate inputs and can require their own network access or system SDKs.

## Where it goes: no rustc

The prebuilt installation path needs no Rust or rustup. Building Blaze itself still uses the
pinned Rust toolchain in CI. See [no-rustc.md](no-rustc.md) for the project's compiler boundary
and [release.md](release.md) for the native build, installation and publication gates.
