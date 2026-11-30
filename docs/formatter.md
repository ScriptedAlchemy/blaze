---
status: current
date: 2026-11-29
summary: The standalone formatter preserves Blaze predicates and inline loops, isolates each file's parser verdict, and evaluates pair layouts only when needed. Workspace formatting produces a candidate patch for normal PR admission.
---
# Formatter source boundaries

The standalone formatter must preserve the language it reads. The full workspace trial on
2026-11-29 reached `where const` in the reflection library, which the syntax parser accepts but
the formatter's AST lowering refused. The same file contains `inline for`; lowering that loop
as an ordinary `for` would remove its compile-time meaning. One rejected module also made later
valid modules fail because their verdict read the parse session's accumulated error state.

## Representation and ownership

A const predicate has an explicit formatter AST variant using the existing anonymous-constant
owner for the complete const-block expression. Its expression formatter preserves its block,
inner attributes, comments and spans. There is no raw-source escape or unsupported-syntax
success path. Inline loops have their own
loop-kind variant and retain the actual CST keyword, including comments between the two loop
tokens. Other unsupported extensions keep their named refusals.

Each file captures a typed diagnostic checkpoint before parsing. Its verdict inspects only
diagnostics after that checkpoint; earlier diagnostics remain recorded. A later malformed file
still fails. A nonempty ignore list remains explicitly unsupported, as before this change.

Module discovery retains the verdict of every existing conditional path it attempts. The
inherited resolver (`src/tools/rustfmt/src/modules.rs` at `12433c307`) probes nested `path`
attributes without evaluating their cfg condition; only absent alternatives and explicit skips
are omitted. A failed parse now enters the resolver's existing typed error collection with the
module declaration and failed path. Valid alternatives, the default module and later siblings
continue formatting. Direct and default paths use the same error constructor. A loaded file that
failed parsing cannot reenter the successful file map through another alternative or the default
path, and its original error remains recorded once. Already-loaded paths never synthesize a
module from the declaration's AST: successful parses are already retained in the current candidate
list or file map, while failures and file-level skips have no output module. A skipped default
also leaves valid alternatives in the candidate list.

The resolver owns this obligation; a global parser-error check would again let one file's
diagnostics decide another file's result. No additional failure cache or lookup is needed; the
existing loaded-file check prevents repeated parsing, and only actual accepted ASTs enter the
output map. Repeated paths allocate no synthetic module or duplicate output candidate.

The work is linear in the current predicate or loop's syntax and in the current file's new
diagnostics. The checkpoint adds one collection-length read, with no copy or scan of prior errors.
The existing AST expression and loop formatter do the rewrite once.

## Pair layout work

The complete workspace trial also exposed a separate nesting-dependent cost in the inherited
pair formatter (upstream Rust's pairs.rs at revision `12433c307`). It eagerly rendered
every operand at its multiline shape before trying the preferred inline layout. The last operand
was then rendered again at its inline shape, even when that answer succeeded and its multiline
answer was discarded. Nested alternating operators and parentheses multiplied this unused work;
orphan fitting could repeat an identical inline request too.

The unchanged formatter's [bounded native diagnostic](https://github.com/ScriptedAlchemy/blaze/actions/runs/46286804098)
used source `6ca13cb7362950631e7541a3175b7cd7512c1ece`, tree
`0560bfb42f8596387356f03da4587a4f89516dfb` and formatter SHA256
`fed8a1b3fc34b393f81670598d439211468fc986af81c285da8dd17728929b25`.
It measured depth 6 at 0.022 seconds and depth 10 at 4.843 seconds.
Depth 14 and the original GPU math file each reached the 15-second diagnostic
bound; an equal-token flat control took 0.006 seconds. These are pre-repair measurements, not a
claimed speedup or a completed duration for the timed-out inputs.

Each pair now owns its immutable rewrite context, operands and candidate results for one layout
decision. Default operand results are computed only when a candidate needs them. The final inline
attempt can be borrowed by a later request only when all shape dimensions and mutable layout flags
match, including persistent macro-failure state. Its already-emitted diagnostics and skipped ranges
remain recorded once. No global AST identity or cross-file cache is introduced.

For N flattened operands and S requested operand/shape evaluations, list work remains O(N) and
only demanded evaluations run. Each operand retains its default shape and at most one default
answer; the pair retains one final-inline answer. This increases descriptor storage by a shape
and lazy-result state per operand while eliminating unused default output allocations. Output
strings are borrowed for reuse, not cloned. Distinct nested shapes can still require distinct
work; no linear global bound or unmeasured speedup is claimed.

## Evidence

The existing formatter test targets cover a reflection-style const predicate and inline
loop, normalized expressions, preserved comments and attributes, and a stable second pass.
Malformed predicates and unsupported extensions must remain errors. Parsing failed, valid,
failed and valid files in one session must keep the two failures local without erasing them.

The conditional-module integration cases exercise actual filesystem discovery through the public
session API, collecting stdout without changing their immutable source fixtures. They require a
typed error naming the failed file and its declaration while valid alternatives and siblings still
produce formatted output. The controls cover a failed path encountered again as an alternate,
default and explicit path; an invalid default after a valid alternate; unsupported syntax; valid
alternatives; absent alternatives; repeated file-level skips; and a skipped default after a valid
alternate. The fixtures live under `crates/blaze-fmt/test_data/conditional_modules`, the existing
repository convention for source corpora, without a `main.rs` or Rust module declaration from a
target. Workspace target discovery therefore does not format them, and the self-hosting parser's
existing `test_data` boundary keeps deliberately malformed inputs out of its code census.

The initial formatter qualification checked target discovery but missed that broader syntax
self-hosting census, which found the malformed fixture during full CI. Fixture admission must
check both collectors: the unchanged self-hosting parser test and all formatter integration
assertions run against the same relocated corpus bytes.

Counted pair controls require each needed shape exactly once, including failed attempts and
retained diagnostics. Changed shapes and context inputs must produce fresh work; planted duplicate,
missing and falsely reused work must fail the oracle. Real polynomial cases preserve the exact
measured pre-repair layout, operator grouping, comments and a fixed point across indentation,
separator and width choices.

The [native all-targets run](https://github.com/ScriptedAlchemy/blaze/actions/runs/46289943946)
on source `569307238e14dc185ac739c510525b9ed92d97d4`, tree
`cb3102f6637e3299dc46f30fb6e57df2f9dde1e9`, executed all 37 tests: 19 library and 18 integration
tests, with no failures, ignored tests or filtered tests. This includes all ten new boundary and
work-count controls. The native lowering checksum writer ran separately; the full suite then
checked its generated record without the update setting.

The [production formatter trial](https://github.com/ScriptedAlchemy/blaze/actions/runs/46289293576)
used source `09dbc11f3f1a00a6c1c3ba10449f8ddd5b512910`, tree
`f1644f2b024b428187e2d9eaf75ca69158a39669` and formatter SHA256
`f6649f802402342fa83afdf70ad20a51ef86b36a8bb314fb03a34952629ba311`.
The later native fixture correction changes no production formatter code. All six standalone
checks and all five diagnostic cases passed under their original bounds:

| Single-process input | Before repair | After repair |
| --- | ---: | ---: |
| Nested depth 6 | 0.0221 s | 0.0356 s |
| Nested depth 10 | 4.8426 s | 0.0116 s |
| Nested depth 14 | Timed out at 15 s | 1.3624 s |
| Flat 85-token control | 0.00626 s | 0.00691 s |
| Unchanged GPU math file | Timed out at 15 s | 1.9181 s |

These are single recorded wall-time observations, not a statistical benchmark or a claim about
the hardware floor. All three completed baseline outputs remained byte-identical. The two
complete workspace passes returned zero within their unchanged 300-second limits and reached
the same formatted tree, `e44259adee8ff6b4dfa0b5c19b1ca2f8929e8746`, covering 4,073 changed Rust
files. The whole two-pass step took 79 seconds; individual pass times were not recorded.

## Candidate admission

The formatter workflow has read-only authority and produces a source-bound candidate patch.
Formatting can change the lowering record's AST spans, the packed toolchain source identity and
the library source digest. A fixed point therefore does not establish that all dependent records
are current. Applying a candidate requires the affected canonical record writers, full CI and
the exact-tree release smoke through the normal pull-request path. A partial-error result remains
diagnostic evidence and fails qualification; no formatter command writes directly to main.
