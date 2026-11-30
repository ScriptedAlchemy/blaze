---
status: plan
summary: Integrate upstream main into the fork while preserving distributed execution, source identity and verified native releases; admission is pending.
date: 2026-11-30
---

# Synchronize the fork with upstream main

Integrate upstream `6ccd12aa99b0c70890c699aa4feb8dc712295ff3` into
the fork's `0037b20f3d2e80c1a252190f3a51c90eb9bddc8b`. Their common
ancestor is `f91c2d2f92a132e3ea916fdf3f2af95b01c7acab`. A merge preserves
both published histories and gives later synchronizations an explicit common
base. The initial merge reports 295 conflicted paths; clearing conflict markers
alone does not establish compatibility.

## Integration boundaries

- Preserve upstream compiler, allocator, parallel export, persistent PGO,
  ThinLTO, Wasm64, language, and workspace changes.
- Port the fork's distributed source preparation, semantic witnesses, immutable
  publication, accepted-result ownership, and called-head observations onto the
  new compiler interfaces. Both local and distributed compilation use the same
  checked source and record identities.
- Name the export invocation explicitly. `build` retains upstream's JIT and
  standalone/release behavior; `export` retains the fork's native dev, CDylib,
  and LLVM release behavior. Share materialization and publication primitives.
- Preserve the fork's GitHub release channel, verified five-binary installation,
  source-bound receipts, explicit pinned native inputs, and fresh-home smoke.
  Adapt the existing source gates to upstream interfaces and add applicable
  upstream controls. Existing required controls remain required.
- Keep build-script and proc-macro provenance, read limits, path anchoring,
  sandbox isolation, and canonical shelf verification through their API ports.

No performance improvement is claimed by this synchronization. Measurements
from the pre-integration tree do not qualify the new compiler.

## Admission

Check the merged manifest graph and script APIs first. Then run workflow and
oracle checks, source compilation and tests, actual distributed acceptance in
both native modes, and protocol tests with execution counts. Preserve the
late-subscriber regression separately from the named required-control set.

Build native Linux ARM64 and macOS ARM64 release previews from the candidate
tree. Verify installed binary hashes, all six fresh-home smoke phases, standalone
export, and complete archive provenance. Attach the exact-tree smoke evidence
before merging. A failed or unexecuted required job leaves the integration
unqualified; existing published releases remain the available installation.

## State

The initial conflict markers are resolved. The combined tree still needs compilation,
tests, generated metadata checks and native preview qualification. No passing result from
either parent qualifies this integration.

The local standard-library producer wrote and checked `library/DIGEST` as
`63d59752edf5aff620442f4e9d5d14cce0381f24818f82bab74bd6efd796ef01`.
Preparation run `46487642493`, at source
`c2b14d49e615fe72917765f70305ebecdc3534bd`, compiled the canonical toolchain
producer and wrote and checked the combined shelf for the four configured targets and
the wasm32 macro side (89 crates, 88 packs). Its adopted `crates/blaze-toolchain/PINNED`
is `f27724f0d2d74c290f7953f7f5bee5a570602d0770685976991fe1613e44e8c8`.
Artifact `15410748526` has SHA-256
`58b2037f8fc67f5f36977fc6d3ae0103be14d48bb0a34d43c9fa97f297c168a4`.
This replaces the upstream pin used only to bootstrap that producer. Preparation is not
source-compiler or native-release qualification; the new pin still needs those gates.
Preparation run `46483461219`, at source
`40ef2f73e2acc358aa87a5f70bd76cdc99ae813e`, reconciled the lockfile with Cargo and
verified it with locked fetch and metadata. The adopted patch adds the scripts crate's
existing `serde_json` edge and records three unused patches; it changes no registry
package version. The later successful preparation rechecked the lock and library and
generated the invariant inventory. Site and distributed library checks pass, but the full
source and native preview gates remain pending. Documentation inventories and ratchets
still report failures; their limits have not been increased.

Record versions advance where the two parents used the same version for different
layouts: answer pointers use `BE10`, native code uses plain/CFI versions 11/12,
optimized code uses 13/14, frozen heads use 50, and crate lists use 11. Old records
are refused instead of being interpreted with the combined layout. The nine-section
names record retains the fork's semantic context witness.

Bootstrap WASI32 modules retain checkout and producer receipts. Self-compiled Wasm64
modules use their current headers, source/dependency digests and selected-byte proof.
A bootstrap cache miss may choose the self-compilation route; a failed receipt check
does not. Native deferred C tasks retain bounded immutable source capture and pinned
inputs, and a failed C task fails the command.
