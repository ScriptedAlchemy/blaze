#!/usr/bin/env bash
# Build fork release programs with the pinned upstream bootstrap blaze and package
# them through the fork's existing manifest/verification contract.
set -euo pipefail
export LC_ALL=C

die() { echo "::error::$*" >&2; exit 1; }
bounded() { local seconds=$1; shift; timeout -k 30 "$seconds" "$@"; }

release=${BLAZE_RELEASE:-}
[[ "$release" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "BLAZE_RELEASE must be canonical 0.YYYYMMDD.N"
command -v blaze >/dev/null 2>&1 || die "blaze is not on PATH; run ./.github/actions/blaze-bootstrap"
command -v xz >/dev/null 2>&1 || die "xz is required to archive releases"

targets=${RELEASE_TARGETS:-aarch64-unknown-linux-gnu aarch64-apple-darwin}
# shellcheck disable=SC2206
target_arr=($targets)
[[ ${#target_arr[@]} -gt 0 ]] || die "no release targets selected"
for target in "${target_arr[@]}"; do
  case "$target" in
    aarch64-unknown-linux-gnu | aarch64-apple-darwin) ;;
    *) die "unsupported release target $target" ;;
  esac
done

original_release=$(cat crates/blaze-cli/RELEASE)
pinned=$(tr -d '[:space:]' < crates/blaze-toolchain/PINNED)
[[ "$pinned" =~ ^[0-9a-f]{64}$ ]] || die "crates/blaze-toolchain/PINNED is not a 64-hex digest"
remote=(--remote-cache https://pkg.ix.dev --stats)
work=${RELEASE_WORK:-$RUNNER_TEMP/blaze-release}
shelf=$work/toolchain-shelf
library=$work/library
dist=$work/dist
mkdir -p "$shelf" "$library" "$work/binaries" "$dist"

scripts_dir=${BLAZE_SCRIPTS:-}
[ -n "$scripts_dir" ] && [ -x "$scripts_dir/toolchain_cut" ] || die "BLAZE_SCRIPTS/toolchain_cut is missing"
[ -x "$scripts_dir/library_archive" ] || die "BLAZE_SCRIPTS/library_archive is missing"

bounded 300 "$scripts_dir/library_archive" "{\"command\":\"archive\",\"out\":\"$library\"}" \
  >"$work/library_archive.log" 2>&1 || { cat "$work/library_archive.log" >&2; die "library_archive failed"; }
bounded 300 "$scripts_dir/toolchain_cut" \
  "{\"tree\":\".\",\"registry\":\"$RUNNER_TEMP/crate-cache\",\"sources\":\"$HOME/.blaze/sources\",\"shelf\":\"$shelf\",\"fetch\":true,\"macro_side\":true}" \
  >"$work/toolchain_cut.log" 2>&1 || { cat "$work/toolchain_cut.log" >&2; die "toolchain_cut failed"; }
[ -f "$shelf/$pinned" ] || die "toolchain_cut did not produce pinned shelf manifest $pinned"
mkdir -p "$HOME/.blaze/toolchain" "$HOME/.blaze/v2"
cp -R "$shelf/." "$HOME/.blaze/toolchain/"
if [ ! -e "$HOME/.blaze/v2/toolchain" ]; then ln -s "$HOME/.blaze/toolchain" "$HOME/.blaze/v2/toolchain"; fi

printf '%s\n' "$release" > crates/blaze-cli/RELEASE
bounded 600 blaze warm-toolchain --target aarch64-unknown-linux-gnu --stats "${remote[@]}"
bounded 1200 blaze check -p blaze-fact-shim "${remote[@]}"
bounded 1200 blaze check -p blaze-launcher "${remote[@]}"
bounded 1800 blaze check -p blaze-build -p blaze-emit "${remote[@]}"
bounded 1800 blaze check -p blaze-cli "${remote[@]}"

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
  local target=$1 package=$2 binary=$3 out=$4
  local args=()
  if [ "$target" != aarch64-unknown-linux-gnu ]; then args=(--target "$target"); fi
  bounded 7200 blaze build --aot-experimental "${args[@]}" -p "$package" --bin "$binary" -o "$out" "${remote[@]}"
  [ -x "$out" ] || die "AOT build produced no executable: $out"
  verify_binary "$target" "$out"
}

for target in "${target_arr[@]}"; do
  if [ "$target" != aarch64-unknown-linux-gnu ]; then
    bounded 600 blaze warm-toolchain --target "$target" --stats "${remote[@]}"
  fi
  target_bin="$work/binaries/$target"
  mkdir -p "$target_bin"
  build_program "$target" blaze-cli blaze "$target_bin/blaze"
  build_program "$target" blaze-launcher blaze-launcher "$target_bin/blaze-launcher"
  build_program "$target" blaze-fact-shim blaze-fact-shim "$target_bin/blaze-fact-shim"
  build_program "$target" blaze-dist-local blaze-dist-local "$target_bin/blaze-dist-local"
  build_program "$target" blaze-serve blaze-serve "$target_bin/blaze-serve"
  chmod 755 "$target_bin"/*
done

# The release version is baked into the binaries. Restore the tracked dev marker so source
# identity and the package verifier see the exact clean source tree.
printf '%s\n' "$original_release" > crates/blaze-cli/RELEASE

linux_bin="$work/binaries/aarch64-unknown-linux-gnu"
"$linux_bin/blaze" host-check
smoke_dir=$work/hello-linux
mkdir -p "$smoke_dir/src"
cp harness/versus/hello/Cargo.toml harness/versus/hello/Cargo.lock "$smoke_dir/"
printf 'fn main() { println!("blaze-release-smoke-ok"); }\n' > "$smoke_dir/src/main.rs"
smoke_output=$(cd "$smoke_dir" && timeout -k 10 180 "$linux_bin/blaze" run -q --offline)
[ "$smoke_output" = "blaze-release-smoke-ok" ] || die "Linux hello smoke output was $smoke_output"

for target in "${target_arr[@]}"; do
  target_bin="$work/binaries/$target"
  python3 .github/scripts/dist_build_identity.py "{\"command\":\"seal\",\"binaries\":\"$target_bin\",\"services\":true}"
  package_input=$(jq -nc \
    --arg repository ScriptedAlchemy/blaze \
    --arg version "$release" --arg target "$target" \
    --arg binaries "$target_bin" --arg shelf "$shelf" --arg out "$dist" \
    '{command:"package",repository:$repository,version:$version,target:$target,binaries:$binaries,shelf:$shelf,out:$out}')
  python3 .github/scripts/install_archive.py "$package_input" >"$work/package-$target.json"
  python3 .github/scripts/release_receipt.py "$release" "$target" "$target_bin" "$dist"
  echo "Built, packaged and receipted $target"
done
