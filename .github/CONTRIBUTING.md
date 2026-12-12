# Contributing

The repository rules and change guidance are in
[docs/contributing.md](../docs/contributing.md).

## Build

```sh
git clone https://github.com/ScriptedAlchemy/blaze
cd blaze
sh site/install.sh --channel canary
export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
blaze build --release -p blaze-cli --bin blaze -o target/release/blaze
```

The installer selects a qualified GitHub release for this fork and installs its complete,
matching toolchain shelf. The developer build uses that installed compiler. CI independently
builds the submitted source with the pinned bootstrap toolchain before issuing acceptance.

## Test

```sh
blaze test -p blaze-build -p blaze-body-lower -p blaze-manifest
```

CI (`.github/workflows/blaze.yaml`) runs the canonical gate (`tools/gate.txt`), Lean proofs,
workflow validation, partitioned workspace checks and tests, and the source compiler's CLI,
distributed, protocol and migration acceptance. A successful preinstalled compiler does not
qualify a changed source tree. Preserve the exact source identity and executed-test evidence.

Formatting runs after successful full main CI through the separately verified
`source-formatter` artifact. [The formatting workflow](../docs/harness.md#ci) retains the
candidate patch and both pass results; a patch follows the same pull request and exact-tree
qualification path as every source change.

Native release previews must pass the complete archive verifier and fresh-home installation
smokes on Linux ARM64 and macOS ARM64 before publication. See
[docs/harness.md](../docs/harness.md#release-verification) for the exact-tree smoke and
real-project checks.
Record the commands and platforms used in the pull request.

## Changes

- Add a reduced case or existing real-project check that exercises the changed behavior.
- Credit anyone whose idea, diagnosis or patch the change carries with a `Co-authored-by:`
  trailer: [docs/contributing.md#credit](../docs/contributing.md#credit).
- Contributions are accepted under MIT OR Apache-2.0, the project's licence.

Security problems go through [SECURITY.md](SECURITY.md).
