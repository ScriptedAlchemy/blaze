#!/usr/bin/env bash
# Manual sync evidence only. Run after the required gate, which owns the verdict.
# Give the generators a private tree and index so even a failed writer leaves
# the checked sources intact. Git readers still see the same tracked files and HEAD.
set -euo pipefail
out="$RUNNER_TEMP/gate-inventory"
mkdir "$out"
git rev-parse HEAD 'HEAD^{tree}' > "$out/source.txt"
test "$(head -n 1 "$out/source.txt")" = "$GITHUB_SHA"
tool="$BLAZE_SCRIPTS/blaze-scripts"
test -x "$tool"
work=$(mktemp -d "$RUNNER_TEMP/gate-source.XXXXXXXX")
mkdir "$work/tree"
git archive --format=tar "$GITHUB_SHA" | tar -xf - -C "$work/tree"
cp "$(git rev-parse --git-path index)" "$work/index"
GIT_DIR=$(git rev-parse --absolute-git-dir)
export GIT_DIR GIT_WORK_TREE="$work/tree" GIT_INDEX_FILE="$work/index"
cd "$work/tree"
git diff --quiet "$GITHUB_SHA"

# A batch may exit at its first error. Record each check separately before
# generating anything, including its full output and termination status.
failed=0
record() {
  local name=$1 rc=0
  shift
  timeout -k 10 300 "$tool" "$@" > "$out/$name.log" 2>&1 || rc=$?
  printf '%s\t%s\n' "$name" "$rc" | tee -a "$out/outcomes.tsv"
  if [ "$rc" -ne 0 ]; then failed=1; fi
}
for name in rules reality invariants lint_table layouts allocs untyped ledger; do
  record "$name-check" "$name" '{"command":"check"}'
done
record docs-check docs check
record kb-check kb '{"command":"check","max_stale":0,"max_facts_bytes":65536,"strict_crates":true}'
record lean-sources lean_gate '{"command":"sources"}'
record domains domains '{"root":"."}'
record shaders shaders '{"command":"stale"}'
for name in homes thirdparty; do
  record "$name-check" "$name" '{"command":"all"}'
done
record vocab-check dups '{"command":"vocab-check"}'
record ambient-check ambient '{"command":"check-all"}'
record ambient-tests-report ambient '{"command":"tests-report"}'
record ambient-reach-report ambient '{"command":"reach-report"}'
record lint-check lint_ratchet '{"command":"check","suite":"all"}'

record claims invariants '{"command":"claims"}'
for name in allocs untyped; do
  record "$name-findings" "$name" '{"command":"findings"}'
done
for name in rules invariants ledger thirdparty allocs untyped; do
  record "$name-write" "$name" '{"command":"write"}'
done
record orphans-write homes '{"command":"orphans-write"}'
record vocab-write dups '{"command":"vocab-write"}'
# Only the private archive gets a first-snapshot candidate. Keep the previous
# table outside the tree, and preserve the original check result above.
test "$PWD" = "$work/tree"
mv tools/ratchets/std-alloc-tests.txt "$work/previous-tests.txt"
record ambient-tests-write ambient '{"command":"tests-write"}'
if [ ! -f tools/ratchets/std-alloc-tests.txt ]; then
  mv "$work/previous-tests.txt" tools/ratchets/std-alloc-tests.txt
fi
for command in write heap-write reach-write sansio-write; do
  record "ambient-$command" ambient "{\"command\":\"$command\"}"
done
record lint-write lint_ratchet '{"command":"write","suite":"all"}'
record docs-write docs write
record reality-write reality '{"command":"write"}'

# Include a newly introduced list even when the old baseline lacked the file.
git add --intent-to-add -- tools/ratchets
git diff --no-ext-diff --binary --full-index "$GITHUB_SHA" -- \
  AGENTS.md .agents/skills agents/LIVE_REALITY.md docs/README.md docs/plan/invariants.md \
  docs/v2/plan/objectives.json docs/v2/plan/objectives.md tools/python-allowed.txt tools/ratchets > "$out/generated.patch"
cd "$out"
sha256sum source.txt outcomes.tsv generated.patch ./*.log > SHA256SUMS
exit "$failed"
