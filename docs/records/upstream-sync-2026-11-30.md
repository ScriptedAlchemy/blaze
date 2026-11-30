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
For the first compilation of the metadata producer, `crates/blaze-toolchain/PINNED`
temporarily carries upstream's existing
`1b3b4286dcbe7f036eed47ff89c47cefbe84946c57f45668120d63967009d788`.
That value is a bootstrap input, not the pin of the combined source. The producer must
write the actual combined shelf pin and independently check it before admission.
Preparation run `46483461219`, at source
`40ef2f73e2acc358aa87a5f70bd76cdc99ae813e`, reconciled the lockfile with Cargo and
verified it with locked fetch and metadata. The adopted patch adds the scripts crate's
existing `serde_json` edge and records three unused patches; it changes no registry
package version. The producer then exposed stale core APIs during compilation, so that
run produced no replacement toolchain pin. Generated documentation also remains pending.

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
