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
  elif command -v gtimeout >/dev/null 2>&1; then
    gtimeout -k 30 "$seconds" "$@"
  else
    die "building scripts requires timeout or gtimeout"
  fi
}

build_one() {
  local pkg_name=$1 bin_name=$2 out=$3
  run_bounded 1800 blaze build --aot-experimental -p "$pkg_name" --bin "$bin_name" -o "$out" \
    --remote-cache https://pkg.ix.dev --stats \
    || die "blaze build --aot-experimental -p $pkg_name --bin $bin_name failed"
  [ -x "$out" ] || die "blaze build produced no executable at $out"
}

for row in "${rows[@]}"; do
  read -r pkg target name <<< "$row"
  if [ "$target" = blaze-scripts ]; then
    if [ ! -f "$fresh/$target" ]; then
      build_one "$pkg" "$target" "$fresh/$target"
    fi
    # Dispatch uses argv[0]. Cache entries must be regular executable files.
    ln "$fresh/$target" "$fresh/$name"
  else
    build_one "$pkg" "$target" "$fresh/$name"
  fi
done

echo "$key" > "$fresh/KEY"
rm -rf "$dir"
mv "$fresh" "$dir"
echo "build.sh: ${#rows[@]} script(s) for job '$job' in $dir under $key"
