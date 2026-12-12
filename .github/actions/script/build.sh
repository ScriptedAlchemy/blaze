#!/usr/bin/env bash
# build.sh DIR KEY JOB builds the selected package/bin rows with pins/toolchain.
# This is the fork's existing pinned-Cargo bootstrap, not a build by/for the candidate CLI.
# Cargo's compiler-artifact records name the executables copied to the cache directory.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd -P)
die() { echo "::error::$*" >&2; echo "build.sh: $*" >&2; exit 1; }
[ $# = 3 ] || die "takes DIR, KEY and JOB, not: $*"
dir=$1 key=$2 job=$3
deadline=timeout
if ! command -v "$deadline" >/dev/null; then deadline=gtimeout; fi
command -v "$deadline" >/dev/null || die "GNU timeout is required"
rows=$("$here/bins.sh" "$job")
packages=$(printf '%s\n' "$rows" | awk '{ print $1 }' | LC_ALL=C sort -u)
args=()
while read -r pkg; do args+=(-p "$pkg"); done <<< "$packages"
while read -r _ target _; do args+=(--bin "$target"); done <<< "$rows"

tc=$(cat pins/toolchain)
"$deadline" -k 5 30 cargo +"$tc" --version >/dev/null 2>&1 || die "no usable cargo +$tc on PATH (pins/toolchain names $tc)"

# The build is for the native runner image identified by key.sh, not caller flags or SDK overrides.
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS RUSTDOCFLAGS RUSTC RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER \
  RUSTC_BOOTSTRAP CARGO_BUILD_TARGET CARGO_BUILD_JOBS CARGO_INCREMENTAL BLAZE_BACKEND BLAZE_OPT BLAZE_EMIT \
  CC CXX AR LD CFLAGS CXXFLAGS CPPFLAGS LDFLAGS SDKROOT MACOSX_DEPLOYMENT_TARGET
for name in $(env | sed -nE 's/^((CARGO_BUILD|CARGO_PROFILE|CARGO_TARGET|CC|CXX|AR|CFLAGS|CXXFLAGS)_[A-Za-z0-9_]*)=.*/\1/p'); do unset "$name"; done

unset CARGO_TARGET_DIR
said="$dir.build.json"
mkdir -p "$(dirname "$dir")"
# Finish independent binaries so one failed run reports every reachable script error.
if ! "$deadline" -k 30 1200 cargo +"$tc" build --locked --keep-going "${args[@]}" --message-format=json > "$said"; then
  grep '"level":"error"' "$said" | sed -n 's/.*"rendered":"\([^"]*\)".*/\1/p' | sed 's/\\n/\n/g' >&2 || true
  die "cargo +$tc build for job '$job' failed (its JSON lines: $said)"
fi

fresh="$dir.new"
rm -rf "$fresh"
mkdir -p "$fresh"
while read -r pkg target name; do
  found=$(awk '/"reason":"compiler-artifact"/' "$said" | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | awk -v n="$target" -F/ '$NF == n' | sort -u)
  [ -n "$found" ] || die "cargo build named no executable for $pkg/$target in a compiler-artifact line ($said)"
  [[ "$found" != *$'\n'* ]] || die "cargo build named more than one executable for $pkg/$target: $found"
  [ -x "$found" ] || die "the build named $found for $pkg/$target, which is no executable file"
  cp "$found" "$fresh/$name"
done <<< "$rows"
echo "$key" > "$fresh/KEY"
rm -rf "$dir"
mv "$fresh" "$dir"
rm -f "$said"
echo "build.sh: $(ls "$dir" | grep -vx KEY | wc -l | tr -d ' ') scripts in $dir under $key"
