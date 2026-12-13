#!/usr/bin/env bash
# A clean runner builds one compiler. Its caller checks the digest from the producing
# job's output before installing any bytes downloaded from the artifact service.
set -euo pipefail
export LC_ALL=C
die() { echo "::error::$*" >&2; exit 1; }
[[ $# = 3 ]] || die "expected build|receive, target and output"
mode=$1 target=$2 out=$3
case "$target" in
  aarch64-unknown-linux-gnu) args=() ;;
  aarch64-apple-darwin) args=(--target "$target") ;;
  *) die "unsupported CLI target $target" ;;
esac
release=${BLAZE_RELEASE:-}
[[ -z "$release" || "$release" =~ ^0\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]] || die "invalid release marker"
[[ ! -e "$out" && ! -L "$out" ]] || die "CLI destination exists: $out"
source_id=$(git rev-parse HEAD 'HEAD^{tree}')
git diff --quiet HEAD -- || die "tracked files differ from the checked-out source"

receipt() {
  local binary=$1 digest
  [[ -f "$binary" && ! -L "$binary" && -s "$binary" ]] || die "missing regular CLI executable at $binary"
  digest=$(sha256sum < "$binary") || die "could not hash $binary"
  [[ "${digest%% *}" =~ ^[0-9a-f]{64}$ ]] || die "invalid CLI checksum"
  printf '%s\n' 'blaze-standalone-cli-v1' "$source_id" "$target" "$release" "${digest%% *}" | sha256sum | cut -d' ' -f1
}

case "$mode" in
  build)
    if [[ -n "$release" ]]; then
      marker=crates/blaze-cli/RELEASE
      backup=$(mktemp "$RUNNER_TEMP/RELEASE.XXXXXX")
      cp "$marker" "$backup"
      trap 'cp "$backup" "$marker"' EXIT
      printf '%s\n' "$release" > "$marker"
    fi
    # The pinned bootstrap refuses native libraries in JIT bundles. Build a
    # standalone executable and reserve the remainder of the job for transfer.
    timeout -k 30 20700 blaze build --aot-experimental "${args[@]}" -p blaze-cli --bin blaze \
      -o "$out" --remote-cache https://pkg.ix.dev --stats 2>&1 | tee "$RUNNER_TEMP/build-blaze.log"
    [[ -x "$out" ]] || die "bootstrap did not produce an executable CLI"
    if [[ -n "$release" ]]; then
      cp "$backup" "$marker"
      trap - EXIT
    fi
    git diff --quiet HEAD -- || die "CLI build changed the source"
    key=$(receipt "$out")
    echo "receipt=$key" >> "$GITHUB_OUTPUT"
    ;;
  receive)
    file="$RUNNER_TEMP/standalone-cli/blaze"
    key=$(receipt "$file")
    [[ "${CLI_RECEIPT:-}" =~ ^[0-9a-f]{64}$ && "$key" = "$CLI_RECEIPT" ]] ||
      die "standalone CLI does not match this source, target, release and binary digest"
    install -m 755 "$file" "$out"
    ;;
  *) die "expected build or receive" ;;
esac
