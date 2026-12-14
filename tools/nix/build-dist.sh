#!/usr/bin/env bash
# From the checkout, with the Linux ARM64 bootstrap and the pinned archives.
set -euo pipefail
target=$1 registry=$2 dest=$3
case "$target" in
  aarch64-unknown-linux-gnu) args=() ;;
  aarch64-apple-darwin | x86_64-unknown-linux-gnu) args=(--target "$target") ;;
  *) echo "blaze-dist: unsupported target $target" >&2; exit 1 ;;
esac
shelf=$dest/share/blaze/toolchain
mkdir -p "$dest/bin" "$shelf"
timeout -k 30 1800 blaze build --offline --aot-experimental -p scripts-release --bin toolchain_cut -o "$dest/toolchain_cut"
input=$(jq -nc --arg registry "$registry" --arg shelf "$shelf" \
  '{tree:".",registry:$registry,shelf:$shelf,fetch:false,macro_side:true}')
timeout -k 30 900 "$dest/toolchain_cut" "$input"
rm "$dest/toolchain_cut"
pinned=$(cat crates/blaze-toolchain/PINNED)
if [[ ! "$pinned" =~ ^[0-9a-f]{64}$ || ! -f "$shelf/$pinned" ]]; then
  echo "blaze-dist: source shelf lacks the pinned manifest $pinned" >&2
  exit 1
fi
for program in blaze blaze-launcher blaze-fact-shim blaze-dist-local blaze-serve; do
  package=$program seconds=3600
  if [[ "$program" == blaze ]]; then package=blaze-cli seconds=16200; fi
  # WORKAROUND for bootstrap 0.20261208.0. As in release-build.sh, never
  # feed one program's LTO records into the next standalone link.
  store=$(mktemp -d "$HOME/$program.XXXXXXXX")
  BLAZE_HOME="$store" BLAZE_CACHE="$store/store" timeout -k 30 "$seconds" blaze build --offline --aot-experimental "${args[@]}" \
    -p "$package" --bin "$program" -o "$dest/bin/$program"
  test -x "$dest/bin/$program"
done
