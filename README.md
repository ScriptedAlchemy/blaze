<div align="center">

<p>
  <a href="https://ix.dev/blaze/">
    <img alt="blaze — The Rust compiler built for AI agents" src="docs/assets/blaze-og.webp" width="100%">
  </a>
</p>

<h3>The Rust compiler built for AI agents.</h3>

<p>
  <code>blaze</code> rebuilds your edits in milliseconds, so an agent can check every change it makes.<br>
  It is a drop-in: your existing Rust projects work unchanged.
</p>

<p>
  <a href="https://ix.dev/blaze/"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/btn-site-dark.svg"><img alt="ix.dev/blaze" src="docs/assets/btn-site-light.svg" height="40"></picture></a>&nbsp;&nbsp;<a href="https://discord.gg/KWnzdyJpZ3"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/btn-discord-dark.svg"><img alt="Join Discord" src="docs/assets/btn-discord-light.svg" height="40"></picture></a>
</p>

<p>
  <a href="docs/paper/blaze.pdf"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/btn-paper-dark.svg"><img alt="Paper (PDF)" src="docs/assets/btn-paper-light.svg" height="32"></picture></a>&nbsp;<a href="https://x.com/andrewgazelka"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/btn-x-dark.svg"><img alt="@andrewgazelka" src="docs/assets/btn-x-light.svg" height="32"></picture></a>
</p>

</div>

---

## Install

The merged fork distribution uses the fork's verified GitHub release installer:

```sh
curl -fsSL https://raw.githubusercontent.com/ScriptedAlchemy/blaze/main/site/install.sh | sh
```

The current fork release bundles support Apple silicon on macOS 15 and Linux ARM64 with
glibc 2.35 or newer and Linux 7.3 or a [qualified kernel backport](docs/install.md#what-you-need).
Python 3.9+ and curl are required; Rust and rustup are not. Each archive contains the five
shipped executables and their matching generated toolchain shelf, with archive, manifest,
payload and source-identity verification before activation. See [installation](docs/install.md).

The upstream project also documents an experimental Windows PowerShell route and an upstream
`ix.dev` installer; those routes target `indexable-inc/blaze` and the upstream release layout.
This fork's `site/install.sh` does not publish Windows or Linux x86-64 native bundles, and its
installer refuses those hosts by target.

The default **stable** channel is selected explicitly by the fork maintainer. **Canary**
follows successful main CI and native clean-install checks on macOS ARM64 and Linux ARM64.
An unavailable channel is reported until its first release is published
([releases](docs/release.md)):

```sh
curl -fsSL https://raw.githubusercontent.com/ScriptedAlchemy/blaze/main/site/install.sh \
  | sh -s -- --channel canary
```

The repository's pinned stage-0 compiler is `.github/blaze-cli-version` (`0.20261205.0` in
this merge). That upstream release has a Linux ARM64 asset and library inputs but no macOS
ARM64 archive; the newest checksum-verified macOS ARM64 bootstrap documented for the older
pair is upstream `v0.20261203.1`, which reports `nightly-2026-10-27`. Do not treat the `.0`
pin as proof of a macOS `.0` release artifact. The fork's own release workflow independently
builds and smoke-tests both macOS ARM64 and Linux ARM64 archives.

## Try it

In any Rust project:

```sh
blaze check   # typecheck & lint only edited items
blaze test    # rerun only tests affected by your edit
blaze run     # execute immediately with lazy JIT + PGO
blaze build   # build cached native code (--release to optimize)
```

`blaze run` loads the project and compiles the code the program reaches. After an edit, run it
again to use the changed code. `blaze check` checks the project, `blaze test` runs its tests,
and `blaze export -p YOUR_PACKAGE -o ./app` writes a standalone native executable.
`blaze build` provides the JIT-on-call build mode; `--release` selects its standalone build.
See [usage](docs/usage.md) for the command set and export behavior.

## How fast

Historical comparison rows are Blaze v1 measurements. Schema 2 reports Blaze's own time and
compares it with stored Blaze runs; every result names its compiler and date.

- <!-- benchheadline:start -->Historical Blaze v1 edits rebuilt **10× faster** on macOS arm64, **24× faster** on Linux aarch64 and **11× faster** on Linux x86-64 than with `cargo build`, on average over real projects.<!-- benchheadline:end -->
- Historical v1 live-edit measurements reached **about 20 ms** from saving a file to a running
  program using the new code. They do not qualify the current source CLI.

<!-- benchpick:start -->
| Edit one function, then build (Linux x86-64) | `cargo build` | `blaze build` |
|---|---:|---:|
| ripgrep | 508 ms | **56 ms** (9.1× faster) |
| nushell | 1.25 s | **236 ms** (5.3× faster) |
| helix | 2.15 s | **116 ms** (19× faster) |
| bun (1.25M lines of Rust) | 9.11 s | **451 ms** (20× faster) |
<!-- benchpick:end -->

Every project, platform, chart, and the memory and disk it takes: [benchmarks](docs/benchmarks.md).

### Over time

<!-- benchtrend:start -->
How blaze's own numbers move from run to run, each platform on its own benchmark machine: the
instructions each merge to main retires, how long an edit takes and how soon a live edit runs,
from [the history](docs/benchmarks/history) ([how it is kept](docs/benchmarks.md#history-and-regressions)).
Every workflow that adds to the history draws these again and commits them with it.

<picture><source media="(prefers-color-scheme: dark)" srcset="docs/benchmarks/charts/trend-macos-arm64-live-dark.svg"><img alt="From saving an edit to the program running it, macOS arm64: 11 runs from Oct 21 to Oct 30, the first to the latest: bevy 83 ms to 3.79 s; egui 15 ms to 219 ms; life 22 ms to 34 ms (Oct 26); probe 7.7 ms to 14 ms" src="docs/benchmarks/charts/trend-macos-arm64-live-light.svg" width="760"></picture>

Not drawn until there are two runs on one machine: macOS arm64 instructions per merge (none yet),
macOS arm64 edit times (one run), Linux aarch64 instructions per merge (none yet), Linux aarch64
edit times (one run), Linux x86-64 instructions per merge (none yet), Linux x86-64 edit times
(one run), Windows x86-64 live-edit latency (one run).
<!-- benchtrend:end -->

## How it works

Blaze keeps what it compiled as records written once and read in place, with no cargo or rustc
under the current compiler path and no long-lived build daemon. After an edit it compiles only
the functions you changed and links the program again with its own linker. The merged tree also
retains the fork's distributed execution, protocol and cache design for multi-daemon builds and
release export integration.

[Read the plan](docs/plan.md) for the current architecture and crate map, and
[distributed compilation](docs/distributed.md) for the retained distributed controls.

<p>
  <a href="https://ix.dev/blaze/#instant">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="docs/assets/blaze-scoreboard-dark.svg">
      <img alt="19x to 83x faster rebuilds than cargo" src="docs/assets/blaze-scoreboard-light.svg" width="100%">
    </picture>
  </a>
</p>

---

## Platform Support

The fork's current verified native release matrix is narrower than the upstream project's
experimental platform matrix:

| Platform | Target | Fork release status |
| :--- | :--- | :--- |
| **macOS (Apple Silicon)** | `aarch64-apple-darwin` | Supported by fork release CI and clean-install smoke on macOS 15 |
| **Linux ARM64** | `aarch64-unknown-linux-gnu` | Supported with glibc 2.35 and the qualified Linux kernel |
| **Linux x86-64** | `x86_64-unknown-linux-gnu` | Upstream/historical work exists; this fork's current native image and export paths have no release bundle |
| **Windows x86-64** | `x86_64-pc-windows-msvc` | Upstream experimental installer/work exists; this fork's `site/install.sh` has no Windows bundle |

Intel Macs and Alpine/musl Linux are outside the fork release targets. Keep the platform's normal
C development tools available when a project needs native libraries or SDK components.

---

## Learn more

- [Install](docs/install.md): requirements, fork GitHub releases, channels, provenance and offline installation
- [Using blaze](docs/usage.md): checking, running, testing, building and exporting a project
- [Benchmarks](docs/benchmarks.md): every number, how it is measured, and on what machines
- [The plan](docs/plan.md): the current Blaze plan and map of its crates
- [Distributed compile and cache](docs/distributed.md): one build across several daemons, protocol controls and shared state
- [Contributing](docs/contributing.md): source workflow, gates, Mac smoke and landing rules

## Updates

[What's new](https://ix.dev/blaze/updates) has every change worth knowing, each as a short lesson
on the course, with the ones new since your last visit marked. For fork release news: Watch →
Custom → Releases on [ScriptedAlchemy/blaze](https://github.com/ScriptedAlchemy/blaze/releases).

## Using blaze at work?

We're working with a few teams on fast Rust CI, built on blaze. If your team waits on Rust
builds, tell us what slows you down: [andrew@ix.dev](mailto:andrew@ix.dev). Teams we work with
get early access and a direct say in what we build next.

## Contributing

How to build blaze from a checkout, run its tests and send a change:
[docs/contributing.md](docs/contributing.md). To report a security problem:
[.github/SECURITY.md](.github/SECURITY.md).

## Credits

blaze stands on the shoulders of giants. Thank you to the people who built:

- [rust-analyzer](https://github.com/rust-lang/rust-analyzer), whose parser and syntax tree blaze reads Rust with
- [Wasmtime](https://wasmtime.dev) and [Cranelift](https://cranelift.dev) (Bytecode Alliance), which run proc macros and build scripts
- [object](https://github.com/gimli-rs/object), for reading and writing executables
- [Rust](https://github.com/rust-lang/rust) and its compiler crates
- [rustd](https://github.com/DioxusLabs/rustd) (DioxusLabs), whose code blaze includes
- [Makepad](https://github.com/makepad/makepad), whose live-coding work inspired much of blaze, and its JIT [relax](https://github.com/makepad/makepad/tree/work/libs/relax), behind `makepad run`

None of these projects endorses blaze.

blaze was called ra-jit until 2026-10-24; Made at [ix](https://ix.dev) for den's native app.
MIT or Apache-2.0.

<div align="center">
  <a href="https://ix.dev"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/btn-indexable-dark.svg"><img alt="By Indexable" src="docs/assets/btn-indexable-light.svg" height="32"></picture></a>&nbsp;<a href="https://www.ycombinator.com"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/btn-yc-dark.svg"><img alt="Backed by Y Combinator" src="docs/assets/btn-yc-light.svg" height="32"></picture></a>
</div>
