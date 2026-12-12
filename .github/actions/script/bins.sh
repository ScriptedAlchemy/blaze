#!/usr/bin/env bash
# bins.sh [--package JOB|JOB] prints PACKAGE TARGET EXPOSED_NAME rows, or the package
# name for a job. The build, key and cache check consume this selection.
set -euo pipefail
export LC_ALL=C
die() { echo "bins.sh: $*" >&2; exit 1; }

mode=rows
if [ "$#" = 2 ] && [ "$1" = "--package" ]; then
  mode=package
  job=$2
elif [ "$#" = 1 ]; then
  job=$1
else
  die "takes [--package] JOB, not: $*"
fi

case "$job" in
  changes) rows='scripts changed' ;;
  lean) rows='scripts lean_gate' ;;
  cargo) rows=$(printf 'scripts %s\n' ci_storage ci_test sys_imports; echo 'scripts-release toolchain_cut') ;;
  source-compiler|native-release-build) rows='scripts-release toolchain_cut' ;;
  native-release-smoke) rows='scripts smoke' ;;
  release) rows=$(printf 'scripts-release %s\n' library_archive r2_put toolchain_cut) ;;
  scripts)
    [ -f tools/gate.txt ] && [ ! -L tools/gate.txt ] || die "missing or symlinked input tools/gate.txt"
    rows=$(
      {
        # Workflow inventory generators are inputs even when not named by a gate row.
        printf 'scripts %s\n' gate allocs docs invariants ledger untyped
        awk '!/^[[:space:]]*#/ {
          row = $0
          while (match(row, /\$BLAZE_SCRIPTS\/[A-Za-z0-9_-]+/)) {
            print "scripts " substr(row, RSTART + length("$BLAZE_SCRIPTS/"), RLENGTH - length("$BLAZE_SCRIPTS/"))
            row = substr(row, RSTART + RLENGTH)
          }
        }' tools/gate.txt
      } | sort -u
    )
    ;;
  *) die "unknown caller job '$job'" ;;
esac

if [ "$mode" = package ]; then
  printf '%s\n' "$rows" | awk '{print $1}' | sort -u
  exit 0
fi

selected=()
while read -r pkg bin; do
  [ -f "$pkg/src/bin/$bin.rs" ] || die "$job requires $pkg/src/bin/$bin.rs"
  # The key and the build must agree on the link target even for a single
  # invocation name. The ledger and the workspace runner have their own mains.
  case "$job/$bin" in
    scripts/ledger|scripts/ci_storage|scripts/ci_test) target=$bin ;;
    scripts/*|changes/changed)
      target=blaze-scripts
      [ -f scripts/src/bin/blaze_scripts.rs ] || die "missing multicall target $target"
      ;;
    *) target=$bin ;;
  esac
  selected+=("$pkg $target $bin")
done <<< "$rows"
printf '%s\n' "${selected[@]}"
