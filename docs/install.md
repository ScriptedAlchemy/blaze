---
status: current
summary: Install the merged fork's verified GitHub release, including every executable and its matching toolchain shelf, without Rust.
---
# Installing blaze

Install the stable release of [ScriptedAlchemy/blaze](https://github.com/ScriptedAlchemy/blaze/releases):

```sh
curl -fsSL https://raw.githubusercontent.com/ScriptedAlchemy/blaze/main/site/install.sh | sh
```

Make sure `$HOME/.cargo/bin` is on your `PATH`, then run `blaze --version` and, inside a Rust
project, `blaze run`. The archive contains Blaze's compiler, four companion executables and the
matching generated toolchain shelf. Rust, Cargo and rustup are not installer dependencies.

The upstream `indexable-inc/blaze` project has a broader experimental installer and Windows
PowerShell path. That is a different distribution endpoint and release matrix; the instructions
below describe the fork installer and the controls present in this checkout.

## What you need

| Platform | Fork release target | Minimum supported system |
| --- | --- | --- |
| Apple silicon | `aarch64-apple-darwin` | macOS 15 |
| Linux ARM64 | `aarch64-unknown-linux-gnu` | glibc 2.35 and Linux 7.3, or the verified kernel below |

The current fork native image and export paths support ARM64 only. Linux x86-64 has no fork
release bundle, regardless of its kernel version. The matching toolchain shelf still includes
x86-64 target records; those records do not provide native compiler support for that host.

Python 3.9 or newer is required for archive and manifest verification. Downloads use `curl` over
HTTPS. Linux needs glibc; Alpine/musl, Windows and Intel Macs do not have fork release bundles.
Keep the platform's normal C development tools available when a project needs native libraries or
SDK components. Project dependencies may still require network access or additional native
packages; the bundled shelf covers Blaze's own pinned standard library and runtime inputs.

Linux needs the io_uring interfaces and futex lifetime fixes included in stable Linux 7.3 and
newer. Release-candidate kernels are not qualified. The installer also accepts the source-verified
Ubuntu Azure kernel `7.0.0-1020-azure` when its build version starts with
`#21~24.04.2-Ubuntu `; that exact package backports the required fixes. Other older kernels are
refused even if they provide some of the interfaces. The upstream
[7.3 merge](https://kernel.googlesource.com/pub/scm/linux/kernel/git/torvalds/linux.git/+/f5437ff7299e47e76e52d37a2937a4b0f04e399f)
and Ubuntu's
[source package](https://security.ubuntu.com/ubuntu/pool/main/l/linux-azure-7.0/linux-azure-7.0_7.0.0-1020.21~24.04.2.dsc)
identify the fixes and the qualified backport. The running kernel must also permit Blaze's
io_uring operations; a container's userspace version alone does not establish compatibility.

For sandboxing, the merged tree retains the upstream direction toward instrumented in-process
proc-macro/build-script execution plus explicit confinement for native tools. The fork release
also keeps its archive, host-check and fresh-home smoke controls. In a container whose seccomp
profile refuses the required wait, Landlock or namespace syscalls, use the minimal profile in
[`examples/docker/seccomp-blaze.json`](../examples/docker/seccomp-blaze.json) and see
[docker.md](docker.md); where a managed runner forbids custom profiles, the release workflow uses
the documented runner configuration rather than weakening the installer's host checks.

## Toolchain pin and bootstrap compatibility

Blaze is its own Rust toolchain. The source pin in `pins/toolchain` is
`nightly-2026-10-27` (`rustc 1.101.0-nightly (16d1ffac1 2026-10-26)`). A release archive ships
the generated records under `$HOME/.blaze/v2/toolchain`; `blaze toolchain` reports the compiled-in
pin and does not download or provision a missing shelf.

The merged `.github/blaze-cli-version` is `0.20261205.0`. Verified upstream release metadata for
that tag contains only the Linux ARM64 archive, Linux library archive and checksum assets; it has
no `aarch64-apple-darwin` asset. Therefore this document does not claim that `v0.20261205.0` is a
macOS bootstrap. The newest checksum-verified upstream macOS ARM64 bootstrap in the recorded
compatibility set is `v0.20261203.1`; its archive reports the same `nightly-2026-10-27` pin line.
That older pair still requires the packaged executable and shelf identity to be checked together;
the fork's current release gate does not substitute it for a fork macOS archive.

The fork's own release workflow builds `aarch64-apple-darwin` on macOS 15 and
`aarch64-unknown-linux-gnu` on Ubuntu 22.04 ARM, then installs each artifact in a fresh home and
runs the canonical smoke and export checks. This is the supported macOS route for the fork.

## Versions and channels

```sh
# A canary from a fully successful main CI run.
curl -fsSL https://raw.githubusercontent.com/ScriptedAlchemy/blaze/main/site/install.sh \
  | sh -s -- --channel canary

# A specific immutable release; replace the example with a published fork version.
curl -fsSL https://raw.githubusercontent.com/ScriptedAlchemy/blaze/main/site/install.sh \
  | sh -s -- --version 0.20261129.1
```

An explicit version wins over the selected channel. `BLAZE_VERSION` and `BLAZE_CHANNEL` provide
the same choices through the environment. Stable is selected explicitly by the maintainer; canary
follows qualified main commits. Both require complete native build and installation checks on
macOS ARM64 and Linux ARM64. An unpublished channel fails with its URL; the installer does not
substitute an upstream release. [Releases](release.md) explains how fork publication works.

## The installer

The installer verifies the archive's published SHA-256 before opening it, then validates its
repository, version, target, source identity, payload inventory, file hashes and permissions. It
refuses unsafe paths, links, special files, duplicate names and missing components before
activation. The bundle installs these commands together:

- `blaze`
- `blaze-launcher`
- `blaze-fact-shim`
- `blaze-dist-local`
- `blaze-serve`

Before switching the active version, the installer runs `blaze host-check` from the verified
candidate. This exercises the native wait driver, including Linux's registered io_uring wait
region and the platform's address wait. It needs no Rust, Cargo, C compiler or toolchain
downloads, and starts no background compiler helpers. The installer allows ten seconds for the
check. A failure reports its diagnostics and leaves the previous commands and active version in
place. Full compilation and export checks run in release CI before publication.

Versions live under `${CARGO_HOME:-$HOME/.cargo}/lib/blaze/releases`; the five commands in
`${CARGO_HOME:-$HOME/.cargo}/bin` resolve through one current-version selector. The generated
toolchain records are installed under `$HOME/.blaze/v2/toolchain`, which is the runtime's actual
shelf location in this fork path. Existing matching records are reused, and records needed by
previous versions are retained. Concurrent installers are serialized. An ordinary activation
failure restores the previous selector and command entries.

The installer does not change shell startup files. Add the selected Cargo bin directory to
`PATH` yourself if necessary. `blaze toolchain` reports the compiled-in Rust pin; it is not the
operation that provisions the shelf. `--no-toolchain` is refused because it would leave the current
compiler without its required records.

The historical rename from ra-jit/cargo-blaze is recorded in git history and the repository's
release notes; the current installer replaces older command entries it recognizes rather than
keeping a second active command set.

## Updates

Run the installer again with the desired channel or version. Installation does not depend on the
historical `blaze update` or an upstream update service. To return to a previous version, rerun
the installer with that release's explicit version. Previously installed version directories and
content-addressed shelf records are retained.

## Offline installation and another fork

Download the native archive and its matching `.sha256` asset from the same GitHub Release, then
use the checked local archive:

```sh
BLAZE_ARCHIVE=/absolute/path/blaze-v0.20261129.1-aarch64-apple-darwin.tar.gz \
  sh install.sh --version 0.20261129.1
```

The checksum sidecar must be beside the archive. `BLAZE_ARCHIVE_SHA256` can instead supply a
separately verified SHA-256. Local installs perform the same manifest and payload checks.

`BLAZE_REPO=owner/repository` selects another fork's GitHub Releases and requires its bundles to
identify that repository. `BLAZE_RELEASES` can override the HTTPS download base while preserving
the same paths: `/vVERSION/ASSET` and `/channels/stable` or `/channels/canary`. `CARGO_HOME`
changes the command installation directory; `HOME` controls the toolchain shelf.

## Building from source

See [contributing](contributing.md) for the pinned build inputs, the retained Cargo bootstrap for
repository scripts and the Mac exact-tree smoke requirement. The prebuilt release route is
independent of a source checkout or Cargo build directory.
