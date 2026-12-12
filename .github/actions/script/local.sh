#!/usr/bin/env bash
# `local.sh CACHE JOB`: the script action's steps (action.yml) outside Actions, with the directory
# CACHE standing in for the Actions cache (CACHE/<key>), to exercise its hit and miss paths on a
# machine with the complete checkout and Bun 1.4.5 on PATH: run from the checkout's top.
# A miss needs Cargo with pins/toolchain available and builds the scripts; a hit
# runs no compiler. Prints the key, `hit` or `miss`, and the BLAZE_SCRIPTS line
# the action exports and the cache directory's total size.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd -P)
[ $# = 2 ] || { echo "local.sh: takes CACHE and JOB, not: $*" >&2; exit 1; }
cache=$1 job=$2
deadline=timeout
if ! command -v timeout >/dev/null; then deadline=gtimeout; fi
command -v "$deadline" >/dev/null || { echo "local.sh: GNU timeout is required" >&2; exit 1; }
key=$("$deadline" -k 10 120 "$here/key.sh" "$job")
dir="$cache/$key"
echo "key $key"
if [ -f "$dir/KEY" ]; then
  echo hit
else
  echo miss
  "$here/build.sh" "$dir" "$key" "$job" || { echo "local.sh: the build failed" >&2; exit 1; }
fi
"$deadline" -k 10 60 "$here/check.sh" "$dir" "$key" "$job"
echo "BLAZE_SCRIPTS=$dir"
echo "size $(du -sh "$dir" | cut -f1) in $dir"
