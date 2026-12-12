---
status: current
summary: Using the current source CLI to check, run, test, build and export a Rust project.
---
# Using blaze

Not installed yet: [install.md](install.md).

## Use it on your project

```sh
cd my-project
blaze check
```

There is no daemon: each command is a process that answers and exits, from records kept under
blaze's home ([plan/design/bottom.md](plan/design/bottom.md), "The commands"). No `cargo build`
and no rustc run on the current compiler path.

- `blaze run` and `blaze test` take `-p` and `--bin` as cargo does: `run` passes what follows
  `--` to your program, and `test` runs and reports the tests. Neither writes an executable.
- `blaze check` reports the errors and makes no code.
- `blaze build` writes a JIT-on-call executable; `--release` a standalone PGO-optimized one.
- `blaze export -p YOUR_PACKAGE -o ./app` writes a standalone native executable in dev mode.
  `--lib` selects a native shared library; `--release` uses the LLVM whole-unit export path when
  the fork's LLVM feature is built. Distributed export retains its explicit placement and receipt
  checks ([distributed.md](distributed.md)).

The others: `ci` (the checks with structured reporting), `inspect` (a file, lines or an item
with inline types and docs), `why` (why a file or item was rechecked), `explain` (a diagnostic,
lint or exit code), `clean`, `gc`, `peer`, `toolchain`, `warm-toolchain`, `store publish`
(built, off unless chosen: [remote-cache.md](remote-cache.md)) and `version`. Their source is
`crates/blaze-cli-spec/src/blaze_app.rs`.

`blaze help <command>` lists the flags each command takes. A build blaze can't do fails with the
reason and is not handed to cargo. Each is a bug
([#84](https://github.com/indexable-inc/blaze/issues/84), [the plan](no-rustc.md)).

## Plain `cargo build`

Plain cargo does not build through blaze: `blaze` is the only way in.

## What works and what doesn't yet

- **Platforms.** The fork publishes macOS ARM64 and Linux ARM64 archives after their native build
  and installation checks pass. Linux x86-64 toolchain records do not provide a native release for
  that host. Intel Macs and Windows have no supported fork release bundle; upstream's experimental
  Windows installer is a separate distribution path.
- **One Rust version, the pinned nightly.** blaze builds with the dated nightly it pins
  (`pins/toolchain`, `nightly-2026-10-27`, bumped by hand) whatever toolchain the project pins.
  Stable code and `#![feature(...)]` code both build; code that needs what that nightly lacks,
  such as a feature it removed, fails with blaze's error (see
  [install.md](install.md#toolchain-pin-and-bootstrap-compatibility) and
  [toolchain.md](toolchain.md)).
- **Bootstrap pin versus release artifacts.** `.github/blaze-cli-version` is the stage-0 pin
  used by repository script controls. The merged pin `0.20261205.0` has a verified upstream Linux
  ARM64 asset but no macOS ARM64 asset; macOS bootstrap compatibility is documented separately at
  `v0.20261203.1`. The fork's own macOS ARM64 release and smoke job remains the supported Mac
  distribution path.
- **Correctness.** If a program behaves differently under blaze, that's a bug, and an
  [issue](https://github.com/ScriptedAlchemy/blaze/issues) is welcome.
