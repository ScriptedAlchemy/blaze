#!/usr/bin/env bash
# bins.sh JOB prints PACKAGE TARGET EXPOSED_NAME rows. The build, key and cache check
# consume this selection; release helpers do not come from scripts/.
set -euo pipefail
export LC_ALL=C
die() { echo "bins.sh: $*" >&2; exit 1; }
[ "$#" = 1 ] || die "takes one caller job, not: $*"
job=$1

case "$job" in
  changes) rows='scripts gate_changes' ;;
  lean) rows='scripts lean_gate' ;;
  cargo) rows=$(printf 'scripts %s\n' ci_storage ci_test sys_imports; echo 'scripts-release toolchain_cut') ;;
  source-compiler|native-release-build) rows='scripts-release toolchain_cut' ;;
  production-acceptance) rows='scripts proc_macro_modules' ;;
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

selected=()
while read -r pkg bin; do
  [ -f "$pkg/src/bin/$bin.rs" ] || die "$job requires $pkg/src/bin/$bin.rs"
  case "$pkg/$bin" in
    scripts/blaze_scripts) selected+=("$pkg blaze-scripts $bin") ;;
    *) selected+=("$pkg $bin $bin") ;;
  esac
done <<< "$rows"
printf '%s\n' "${selected[@]}"
