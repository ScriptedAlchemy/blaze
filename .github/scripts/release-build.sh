#!/usr/bin/env bash
# Build fork release programs with the pinned upstream bootstrap blaze and package
# them through the fork's existing manifest/verification contract.
set -euo pipefail
export LC_ALL=C

die() { echo "::error::$*" >&2; exit 1; }
bounded() {
  local seconds=$1 name=${2##*/} started=$SECONDS rc=0
  shift
  if [[ "$name" == blaze ]]; then name+=" $2"; fi
  echo "release: starting $name (limit ${seconds}s)" >&2
  timeout -k 30 "$seconds" "$@" || rc=$?
  echo "release: $name finished after $((SECONDS - started))s (exit $rc)" >&2
  return "$rc"
}

release=${BLAZE_RELEASE:-}
[[ "$release" =~ ^0\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]] || die "BLAZE_RELEASE must be canonical 0.<number>.<number>"
phase=${1:-all}
case "$phase" in check|package|assemble|all) ;; *) die "expected check, package, assemble or all" ;; esac
command -v timeout >/dev/null 2>&1 || die "timeout is required to bound release commands"
command -v blaze >/dev/null 2>&1 || die "blaze is not on PATH; run ./.github/actions/blaze-bootstrap"

targets=${RELEASE_TARGETS:-aarch64-unknown-linux-gnu aarch64-apple-darwin}
[[ "$targets" != *$'\n'* ]] || die "expected a single line of release targets"
read -r -a target_arr <<< "$targets"
[[ ${#target_arr[@]} -gt 0 ]] || die "no release targets selected"
selected=' '
for target in "${target_arr[@]}"; do
  case "$target" in
    aarch64-unknown-linux-gnu | aarch64-apple-darwin) ;;
    *) die "unsupported release target $target" ;;
  esac
  [[ "$selected" != *" $target "* ]] || die "duplicate release target $target"
  selected+="$target "
done

remote=(--remote-cache https://pkg.ix.dev --stats)
work=${RELEASE_WORK:-$RUNNER_TEMP/blaze-release}
mkdir -p "$work"
work=$(cd "$work" && pwd -P)
[[ "$work/" != "$(pwd -P)/"* ]] || die "release work must be outside the checkout"
if [ "$phase" = assemble ]; then
  [[ ${#target_arr[@]} = 1 ]] || die "a standalone CLI receipt covers one target"
  cli_dir="$work/binaries/${target_arr[0]}"
  mkdir -p "$cli_dir"
  bash "$(dirname "$0")/standalone-cli.sh" receive "${target_arr[0]}" "$cli_dir/blaze"
fi
marker=crates/blaze-cli/RELEASE
backup=$(mktemp "$work/RELEASE.XXXXXX")
cp "$marker" "$backup"
restore_release() { cp "$backup" "$marker"; }
trap restore_release EXIT
printf '%s\n' "$release" > "$marker"
# As in the source CLI job, let each check or build request the bootstrap inputs
# it uses. The release shelf itself is cut and checked against PINNED below.
# The same checks apply to both Linux-hosted builds. Run them once in an
# independent required job so they have their own deadline beside the cold AOT build.
if [ "$phase" = all ] || [ "$phase" = check ]; then
  bounded 1200 blaze check -p blaze-fact-shim "${remote[@]}" .
  bounded 1200 blaze check -p blaze-launcher "${remote[@]}" .
  bounded 3000 blaze check -p blaze-build -p blaze-emit "${remote[@]}" .
  # The standalone export alone spent 5045s checking target bodies, in
  # addition to 2924s of setup and dependency checks on the four-core host.
  bounded 12600 blaze check -p blaze-cli "${remote[@]}" --status-every 60 .
  if [ "$phase" = check ]; then exit 0; fi
fi

command -v xz >/dev/null 2>&1 || die "xz is required to archive releases"
pinned=$(tr -d '[:space:]' < crates/blaze-toolchain/PINNED)
[[ "$pinned" =~ ^[0-9a-f]{64}$ ]] || die "crates/blaze-toolchain/PINNED is not a 64-hex digest"
shelf=$work/source-home/.blaze/toolchain
library=$work/library
mkdir -p "$shelf" "$library" "$work/binaries" "$HOME/.blaze/sources"

scripts_dir=${BLAZE_SCRIPTS:-}
[ -n "$scripts_dir" ] && [ -x "$scripts_dir/toolchain_cut" ] || die "BLAZE_SCRIPTS/toolchain_cut is missing"
[ -x "$scripts_dir/library_archive" ] || die "BLAZE_SCRIPTS/library_archive is missing"

bounded 300 "$scripts_dir/library_archive" "{\"command\":\"archive\",\"out\":\"$library\"}" \
  >"$work/library_archive.log" 2>&1 || { cat "$work/library_archive.log" >&2; die "library_archive failed"; }
bounded 900 "$scripts_dir/toolchain_cut" \
  "{\"tree\":\".\",\"registry\":\"$RUNNER_TEMP/crate-cache\",\"sources\":\"$HOME/.blaze/sources\",\"shelf\":\"$shelf\",\"fetch\":true,\"macro_side\":true}" \
  >"$work/toolchain_cut.log" 2>&1 || { cat "$work/toolchain_cut.log" >&2; die "toolchain_cut failed"; }
[ -f "$shelf/$pinned" ] || die "toolchain_cut did not produce pinned shelf manifest $pinned"

verify_binary() {
  local target=$1 bin=$2 header
  case "$target" in
    aarch64-apple-darwin)
      header=$(od -An -tx1 -N8 "$bin" | tr -d ' \n')
      [[ "$header" == cffaedfe0c000001 ]] || die "$bin is not an arm64 Mach-O image for $target"
      grep -aFq /usr/lib/libSystem.B.dylib "$bin" || die "$bin is missing libSystem.B.dylib"
      ;;
    aarch64-unknown-linux-gnu)
      readelf -h "$bin" | grep -q 'ELF64' || die "$bin is not ELF64"
      readelf -h "$bin" | grep -q 'AArch64' || die "$bin is not AArch64"
      ;;
    *) die "unknown target $target" ;;
  esac
}

build_program() {
  local target=$1 package=$2 binary=$3 out=$4 seconds=3600
  local args=()
  # WORKAROUND for cross-program LTO reuse in bootstrap 0.20261208.0.
  # HOME continues to supply the verified compiler shelf and registry sources.
  local -x BLAZE_HOME BLAZE_CACHE
  BLAZE_HOME=$(mktemp -d "$work/$binary.XXXXXXXX")
  BLAZE_CACHE="$BLAZE_HOME/store"
  if [ "$target" != aarch64-unknown-linux-gnu ]; then args=(--target "$target"); fi
  if [ "$binary" = blaze ]; then seconds=16200; fi
  bounded "$seconds" blaze build --aot-experimental "${args[@]}" -p "$package" --bin "$binary" -o "$out" "${remote[@]}" \
    2>&1 | tee "$work/build-$target-$binary.log"
  [ -x "$out" ] || die "AOT build produced no executable: $out"
  verify_binary "$target" "$out"
}

for target in "${target_arr[@]}"; do
  target_bin="$work/binaries/$target"
  scripts="$work/handoff/$target/scripts"
  mkdir -p "$target_bin" "$scripts"
  if [ "$phase" = assemble ]; then
    verify_binary "$target" "$target_bin/blaze"
  else
    build_program "$target" blaze-cli blaze "$target_bin/blaze"
  fi
  build_program "$target" blaze-launcher blaze-launcher "$target_bin/blaze-launcher"
  build_program "$target" blaze-fact-shim blaze-fact-shim "$target_bin/blaze-fact-shim"
  build_program "$target" blaze-dist-local blaze-dist-local "$target_bin/blaze-dist-local"
  build_program "$target" blaze-serve blaze-serve "$target_bin/blaze-serve"
  build_program "$target" scripts smoke "$scripts/smoke"
  chmod 755 "$target_bin"/*
done

# The release version is baked into the binaries. Restore the tracked dev marker so source
# identity and the package verifier see the exact clean source tree.
restore_release
trap - EXIT

for target in "${target_arr[@]}"; do
  target_bin="$work/binaries/$target"
  if [ "$target" = aarch64-unknown-linux-gnu ]; then
    (
      export HOME="$work/source-home" BLAZE_HOME="$work/source-home/.blaze"
      bounded 30 "$target_bin/blaze" host-check
      smoke_dir=$work/hello-linux
      mkdir -p "$smoke_dir/src"
      cp harness/versus/hello/Cargo.toml harness/versus/hello/Cargo.lock "$smoke_dir/"
      printf 'fn main() { println!("blaze-release-smoke-ok"); }\n' > "$smoke_dir/src/main.rs"
      cd "$smoke_dir"
      smoke_output=$(bounded 180 "$target_bin/blaze" run -q --offline)
      [ "$smoke_output" = "blaze-release-smoke-ok" ] || die "Linux hello smoke output was $smoke_output"
    )
  fi
  dist="$work/handoff/$target/dist"
  bounded 120 python3 .github/scripts/dist_build_identity.py "{\"command\":\"seal\",\"binaries\":\"$target_bin\",\"services\":true}"
  package_input=$(jq -nc \
    --arg repository ScriptedAlchemy/blaze \
    --arg version "$release" --arg target "$target" \
    --arg binaries "$target_bin" --arg shelf "$shelf" --arg out "$dist" --arg scripts "$work/handoff/$target/scripts" \
    '{command:"package",repository:$repository,version:$version,target:$target,binaries:$binaries,shelf:$shelf,out:$out,scripts:$scripts}')
  bounded 1200 python3 .github/scripts/install_archive.py "$package_input" >"$work/package-$target.json"
  echo "Built, packaged and receipted $target"
done
