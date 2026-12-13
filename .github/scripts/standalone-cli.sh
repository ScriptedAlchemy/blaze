#!/usr/bin/env bash
# The walk and final build run on separate hosted runners. Verify each transfer
# against the producing job's output before unpacking the store or installing code.
set -euo pipefail
export LC_ALL=C
die() { echo "::error::$*" >&2; exit 1; }
[[ $# = 3 ]] || die "expected walk|build|receive, target and output"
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
  local payload=$1 kind=${2:-blaze-standalone-cli-v1} digest
  [[ -f "$payload" && ! -L "$payload" && -s "$payload" ]] || die "missing regular file at $payload"
  digest=$(sha256sum < "$payload") || die "could not hash $payload"
  [[ "${digest%% *}" =~ ^[0-9a-f]{64}$ ]] || die "invalid CLI checksum"
  printf '%s\n' "$kind" "$source_id" "$target" "$release" "${digest%% *}" | sha256sum | cut -d' ' -f1
}

# WORKAROUND for 0.20261208.0, which has no stop-after-walk flag. In this
# bootstrap run_export_walk_phase commits the roots and the completeness
# check joins before run_export_lto_phase emits its first progress count.
# Require an acknowledged, requested cancellation there. An exit on its
# own, including a deadline, is never evidence of a checkpoint.
walk() {
  timeout -k 30 19500 python3 -u - "$@" <<'PY'
import re
import subprocess
import sys

with subprocess.Popen(sys.argv[1:], stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as child:
    compiled = False
    stopped = False
    for line in child.stdout:
        sys.stdout.buffer.write(line)
        if re.fullmatch(rb"blaze build: finished compiling in [0-9]+\.[0-9]s\n", line):
            compiled = True
        if compiled and not stopped and re.fullmatch(
            rb"blaze build: lto [0-9]+/[1-9][0-9]* \([0-9]+s, [0-9]+ workers\)\n", line
        ):
            print("Stopping at the committed pre-LTO checkpoint")
            child.terminate()
            stopped = True
    status = child.wait(timeout=60)
    if not stopped or status != 143:
        sys.exit(f"expected the requested pre-LTO stop, got stopped={stopped}, exit={status}")
PY
}

pack_store() {
  # A warm unit graph still opens registry bodies by source key (body_types.rs).
  # The compiler keeps those packs under HOME and the CAS under BLAZE_HOME.
  # Never transfer the install's env-secret, tools, credentials or checkout.
  local leaf
  [[ -d "$store" && ! -L "$store" && -s "$store/head" ]] || die "missing committed bootstrap store"
  [[ -d "$sources" && ! -L "$sources" ]] || die "missing registry source packs"
  (
    cd "$store"
    files=()
    for leaf in head manifests-* seg-*; do
      [[ "$leaf" = head || "$leaf" =~ ^(manifests|seg)-[a-f0-9]{16}$ ]] &&
        [[ -f "$leaf" && ! -L "$leaf" ]] || die "invalid store member: $leaf"
      files+=("store/f7s4/$leaf")
    done
    cd "$sources"
    packs=()
    for leaf in *; do
      [[ "$leaf" =~ ^[a-f0-9]{64}$ && -f "$leaf" && ! -L "$leaf" ]] &&
        [[ "$(head -c 8 "$leaf")" = BLZFPK05 ]] || die "invalid registry source pack: $leaf"
      packs+=("sources/$leaf")
    done
    echo "Transferring ${#files[@]} store files and ${#packs[@]} registry source packs"
    timeout -k 30 900 tar -cf - -C "$BLAZE_HOME" "${files[@]}" -C "$HOME/.blaze" "${packs[@]}" |
      zstd -T2 -1 -o "$archive"
  )
}

case "$mode" in
  walk|build)
    [[ "${BLAZE_BOOTSTRAP_VERSION:-}" = 0.20261208.0 && "${BLAZE_BOOTSTRAP_SHA256:-}" =~ ^[a-f0-9]{64}$ ]] ||
      die "check the pinned compiler's checkpoint protocol before changing bootstrap"
    archive="$RUNNER_TEMP/blaze-fs/walk.tar.zst"
    domain="blaze-cli-walk-v2-$BLAZE_BOOTSTRAP_SHA256"
    log="$RUNNER_TEMP/build-blaze.log"
    store="${BLAZE_HOME:?}/store/f7s4"
    sources="${HOME:?}/.blaze/sources"
    [[ ! -e "$store" && ! -L "$store" ]] || die "bootstrap store already exists"
    if [[ "$mode" = build ]]; then
      key=$(receipt "$archive" "$domain")
      [[ "${CLI_CHECKPOINT:-}" =~ ^[0-9a-f]{64}$ && "$key" = "$CLI_CHECKPOINT" ]] ||
        die "wrong CLI walk for this source, bootstrap, target or release"
      unpack=$(mktemp -d "$RUNNER_TEMP/blaze-fs/inputs.XXXXXXXX")
      timeout -k 30 900 zstd -dc "$archive" | tar -xf - -C "$unpack"
      mkdir -p "$BLAZE_HOME/store" "$HOME/.blaze"
      [[ ! -e "$sources" && ! -L "$sources" ]] || die "registry source directory already exists"
      mv "$unpack/sources" "$sources"
      mv "$unpack/store/f7s4" "$store"
    fi
    if [[ -n "$release" ]]; then
      marker=crates/blaze-cli/RELEASE
      backup=$(mktemp "$RUNNER_TEMP/RELEASE.XXXXXX")
      cp "$marker" "$backup"
      trap 'cp "$backup" "$marker"' EXIT
      printf '%s\n' "$release" > "$marker"
    fi
    command=(blaze build --aot-experimental "${args[@]}" -p blaze-cli --bin blaze
             -o "$out" --remote-cache https://pkg.ix.dev --stats)
    if [[ "$mode" = walk ]]; then
      walk "${command[@]}" 2>&1 | tee "$log"
      [[ ! -e "$out" && ! -L "$out" ]] || die "walk produced unexpected executable"
      pack_store
    else
      timeout -k 30 20400 "${command[@]}" 2>&1 | tee "$log"
      [[ -x "$out" ]] || die "bootstrap did not produce an executable CLI"
      grep -Eq '^build stats: .* stubs=0 .* cached=[1-9][0-9]* ' "$log" ||
        die "expected a zero-stub build with reuse from the committed walk"
    fi
    if [[ -n "$release" ]]; then
      cp "$backup" "$marker"
      trap - EXIT
    fi
    git diff --quiet HEAD -- || die "CLI build changed the source"
    if [[ "$mode" = walk ]]; then
      key=$(receipt "$archive" "$domain")
      echo "checkpoint=$key" >> "$GITHUB_OUTPUT"
    else
      key=$(receipt "$out")
      echo "receipt=$key" >> "$GITHUB_OUTPUT"
    fi
    ;;
  receive)
    file="$RUNNER_TEMP/standalone-cli/blaze"
    key=$(receipt "$file")
    [[ "${CLI_RECEIPT:-}" =~ ^[0-9a-f]{64}$ && "$key" = "$CLI_RECEIPT" ]] ||
      die "standalone CLI does not match this source, target, release and binary digest"
    install -m 755 "$file" "$out"
    ;;
  *) die "expected walk, build or receive" ;;
esac
