# Contributing

The long version, with the rules for code and how to change the vendored rust-analyzer, is
[docs/contributing.md](../docs/contributing.md). The short version:

## Build

```
git clone https://github.com/indexable-inc/blaze
cd blaze
sh site/install.sh --version "$(cat .github/blaze-version)"   # stage 0: the pinned release of blaze, with its own Rust
export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
blaze build --release --locked -p blaze-engine               # blaze builds blaze; it fetches the pinned LLVM itself
```

blaze is never built with cargo or rustc (AGENTS.md, rule blaze-builds-blaze).

## Test

```
blaze test --release --locked -p blaze-engine -p hir-ty -p hir-def -p parser -p syntax
```

The current CLI has no `fmt` command. Formatting runs after successful full main CI through
the separately verified `source-formatter` artifact; [the formatting workflow](../docs/harness.md#ci)
retains the patch and both pass results without requiring a release or bot token.

`python3 harness/unittests.py` is what CI runs: `blaze test --workspace`, every test of every
crate, held to `harness/known-failures.toml`, the one list of tests that may fail.
The platform needs a Blaze bootstrap and its native C/C++ tools. A bootstrap failure is work
to fix; the unit-test helper has no Cargo mode.

The real gate is real crates' own test suites passing under blaze, and tests that state their
expected result: see [docs/harness.md](../docs/harness.md). Run what fits your change and say in the pull request
what you ran and on which platform.

## Changes

- Add a reduced case that fails before your change and passes after.
- Add a line under `## [Unreleased]` in [docs/CHANGELOG.md](../docs/CHANGELOG.md) for anything a user
  would notice.
- Credit anyone whose idea, diagnosis or patch the change carries with a `Co-authored-by:`
  trailer: [docs/contributing.md](../docs/contributing.md#credit).
- Contributions are accepted under MIT OR Apache-2.0, the project's licence.

Security problems go through [SECURITY.md](SECURITY.md), not public issues.
