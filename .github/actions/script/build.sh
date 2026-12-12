#!/usr/bin/env bash
# build.sh DIR KEY JOB builds selected repository scripts with the pinned bootstrap blaze.
# A cache hit restores only DIR. Link standalone executables so the next
# runner never has to request a slot from the original compiler's store.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd -P)
die() { echo "::error::$*" >&2; echo "build.sh: $*" >&2; exit 1; }
[ "$#" -eq 3 ] || die "takes DIR, KEY and JOB, not: $*"
dir=$1 key=$2 job=$3

command -v blaze >/dev/null 2>&1 || die "no blaze on PATH; run ./.github/actions/blaze-bootstrap first"
selection=$("$here/bins.sh" "$job")
[ -n "$selection" ] || die "bins.sh $job returned no binaries"
mapfile -t rows <<< "$selection"
packages=$(printf '%s\n' "${rows[@]}" | awk '{print $1}' | sort -u)
pkg=$(printf '%s\n' "$packages" | head -n 1)
mapfile -t bins < <(printf '%s\n' "${rows[@]}" | awk '{print $3}')

unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS RUSTDOCFLAGS RUSTC RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER \
  CARGO_BUILD_TARGET CARGO_BUILD_JOBS CARGO_INCREMENTAL BLAZE_BACKEND BLAZE_OPT BLAZE_EMIT
for name in $(env | sed -nE 's/^(CARGO_PROFILE_[A-Z0-9_]*|CARGO_TARGET_[A-Z0-9_]*)=.*/\1/p'); do unset "$name"; done

fresh="$dir.new"
rm -rf "$fresh"
mkdir -p "$fresh"

run_bounded() {
  local seconds=$1
  shift
  if command -v timeout >/dev/null 2>&1; then
    timeout -k 30 "$seconds" "$@"
  else
    "$@"
  fi
}

build_one() {
  local pkg_name=$1 bin_name=$2 out=$3
  run_bounded 1800 blaze build --aot-experimental -p "$pkg_name" --bin "$bin_name" -o "$out" \
    --remote-cache https://pkg.ix.dev --stats \
    || die "blaze build --aot-experimental -p $pkg_name --bin $bin_name failed"
  [ -x "$out" ] || die "blaze build produced no executable at $out"
}

if [ "$pkg" = scripts ] && [ "${#bins[@]}" -gt 1 ]; then
  build_one scripts blaze-scripts "$fresh/blaze-scripts"
  multicall=$(
    printf '%s\n' blaze_scripts
    sed -nE 's/^[[:space:]]*\("([a-z0-9_]+)",[[:space:]]+[a-z0-9_]+::run_cli\),$/\1/p' scripts/src/bin/blaze_scripts.rs
  )
  newline=$'\n'
  for name in "${bins[@]}"; do
    if [[ "$newline$multicall$newline" == *"$newline$name$newline"* ]]; then
      # The cache verifier requires a regular executable for every invocation name.
      ln "$fresh/blaze-scripts" "$fresh/$name"
    else
      row=$(printf '%s\n' "${rows[@]}" | awk -v n="$name" '$3 == n {print; exit}')
      pkg_name=${row%% *}
      build_one "$pkg_name" "$name" "$fresh/$name"
    fi
  done
else
  for row in "${rows[@]}"; do
    pkg_name=${row%% *}
    name=$(printf '%s\n' "$row" | awk '{print $3}')
    build_one "$pkg_name" "$name" "$fresh/$name"
  done
fi

echo "$key" > "$fresh/KEY"
rm -rf "$dir"
mv "$fresh" "$dir"
echo "build.sh: ${#bins[@]} script(s) for job '$job' in $dir under $key"
