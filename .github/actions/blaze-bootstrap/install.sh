#!/usr/bin/env bash
# Install the one committed upstream Blaze bootstrap archive. The digest in
# .github/blaze-bootstrap.json is the only trusted version/asset identity: there
# is no channel resolution, fallback version, or second archive route.
set -euo pipefail
export LC_ALL=C

die() {
  echo "::error::blaze-bootstrap/install.sh: $*" >&2
  exit 1
}

[ "$#" -eq 1 ] || die "takes the bootstrap manifest path, not: $*"
manifest_path=$1
[ -f "$manifest_path" ] && [ ! -L "$manifest_path" ] || die "missing or symlinked manifest $manifest_path"

for command_name in curl tar python3 sha256sum; do
  command -v "$command_name" >/dev/null 2>&1 || die "required command $command_name is unavailable"
done

python3 - "$manifest_path" <<'PY' > "$RUNNER_TEMP/blaze-bootstrap-inputs"
import json
import re
import sys
from pathlib import Path

path = Path(sys.argv[1])
try:
    pin = json.loads(path.read_text())
except (OSError, json.JSONDecodeError) as error:
    raise SystemExit(f"cannot read bootstrap manifest {path}: {error}") from error

if not isinstance(pin, dict) or set(pin) != {"schema", "release_base", "version", "targets"}:
    raise SystemExit("bootstrap manifest must contain exactly schema, release_base, version and targets")
if pin["schema"] != 1:
    raise SystemExit("unsupported bootstrap manifest schema")
base = pin["release_base"]
if not isinstance(base, str) or not re.fullmatch(r"https://[A-Za-z0-9.-]+(?:/[A-Za-z0-9._~/-]*)?", base):
    raise SystemExit("release_base must be an immutable HTTPS release base")
version = pin["version"]
if not isinstance(version, str) or not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
    raise SystemExit("bootstrap version must be canonical YYYYMMDD.N")
targets = pin["targets"]
if not isinstance(targets, dict) or set(targets) != {"aarch64-unknown-linux-gnu"}:
    raise SystemExit("this fork bootstrap supports exactly aarch64-unknown-linux-gnu")
row = targets["aarch64-unknown-linux-gnu"]
asset = f"blaze-v{version}-aarch64-unknown-linux-gnu.tar.xz"
if not isinstance(row, dict) or set(row) != {"asset", "sha256"}:
    raise SystemExit("target row must contain exactly asset and sha256")
if row["asset"] != asset:
    raise SystemExit(f"manifest asset {row['asset']!r} does not match version {version}")
digest = row["sha256"]
if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
    raise SystemExit("bootstrap sha256 must be 64 lowercase hexadecimal digits")
print(base.rstrip("/"))
print(version)
print(asset)
print(digest)
PY

mapfile -t inputs < "$RUNNER_TEMP/blaze-bootstrap-inputs"
[ "${#inputs[@]}" -eq 4 ] || die "manifest parser produced ${#inputs[@]} fields, expected 4"
release_base=${inputs[0]}
version=${inputs[1]}
asset=${inputs[2]}
expected_digest=${inputs[3]}

case "$RUNNER_OS" in
  Linux) ;;
  *) die "bootstrap action runs on Linux only; RUNNER_OS=$RUNNER_OS" ;;
esac
case "$RUNNER_ARCH" in
  ARM64) target=aarch64-unknown-linux-gnu ;;
  *) die "bootstrap action runs on ARM64 only; RUNNER_ARCH=$RUNNER_ARCH" ;;
esac

if [ "$(ulimit -l)" != "unlimited" ]; then
  worker=$(pgrep -o -f Runner.Worker || true)
  if [ -n "$worker" ]; then
    sudo prlimit --pid "$worker" --memlock=unlimited:unlimited
    prlimit --pid "$worker" --memlock
  elif command -v sudo >/dev/null 2>&1; then
    sudo prlimit --pid "$$" --memlock=unlimited:unlimited || true
    ulimit -l unlimited 2>/dev/null || true
  fi
fi
if [ "$(ulimit -l)" != "unlimited" ]; then
  die "RLIMIT_MEMLOCK is $(ulimit -l) KiB after prlimit; blaze requires unlimited"
fi
if [ -r /proc/sys/kernel/apparmor_restrict_unprivileged_userns ] &&
   [ "$(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns)" != 0 ]; then
  sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0
fi

work=$(mktemp -d "$RUNNER_TEMP/blaze-bootstrap.XXXXXX")
trap 'rm -rf "$work"' EXIT
archive="$work/$asset"
url="$release_base/v$version/$asset"
echo "Downloading pinned blaze $version for $target from $url"
curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL \
  --connect-timeout 15 --max-time 600 --retry 2 --retry-all-errors \
  -o "$archive" "$url" || die "download failed for $url"

actual_digest=$(sha256sum "$archive" | awk '{print $1}')
if [ "$actual_digest" != "$expected_digest" ]; then
  die "sha256 mismatch for $asset: expected $expected_digest, got $actual_digest"
fi
echo "Verified $asset sha256=$actual_digest"

mkdir "$work/unpacked"
tar -xJf "$archive" -C "$work/unpacked" || die "could not extract verified archive $asset"
set -- "$work/unpacked"/*/
[ "$#" -eq 1 ] && [ -d "$1" ] || die "$asset does not contain exactly one release root directory"
root=$1
[ -x "$root/blaze" ] || die "$asset has no executable blaze at $root/blaze"
[ -x "$root/blaze-launcher" ] || die "$asset has no executable blaze-launcher"
[ -d "$root/toolchain" ] || die "$asset has no toolchain shelf"

blaze_home=${BLAZE_HOME:-$HOME/.blaze}
bin_dir="$blaze_home/bin"
# HomeShelf opens the user's shelf even when the reflink action relocates
# the writable store and executables. The source cut has its own staging directory.
shelf_dir="$HOME/.blaze/toolchain"
v2_dir="$HOME/.blaze/v2"
[ ! -L "$shelf_dir" ] || die "refusing symlinked shelf $shelf_dir"
mkdir -p "$bin_dir" "$shelf_dir" "$v2_dir"

install_one() {
  local source=$1 destination=$2
  [ -f "$source" ] && [ -x "$source" ] || die "bootstrap payload missing or not executable: $source"
  local pending="$bin_dir/.$destination.install-$$"
  cp "$source" "$pending"
  chmod 755 "$pending"
  mv -f "$pending" "$bin_dir/$destination"
}

install_one "$root/blaze" "blaze-$version"
ln -sfn "blaze-$version" "$bin_dir/blaze"
install_one "$root/blaze-launcher" "blaze-launcher"
if [ -x "$root/blaze-fact-shim" ]; then
  install_one "$root/blaze-fact-shim" "blaze-fact-shim"
fi

for entry in "$root/toolchain"/*; do
  [ -f "$entry" ] || continue
  name=$(basename "$entry")
  if [ -e "$shelf_dir/$name" ] || [ -L "$shelf_dir/$name" ]; then
    if [ ! -f "$shelf_dir/$name" ] || [ -L "$shelf_dir/$name" ] || ! cmp -s "$entry" "$shelf_dir/$name"; then
      die "existing shelf record differs from verified archive: $shelf_dir/$name"
    fi
    continue
  fi
  pending="$shelf_dir/.$name.install-$$"
  cp "$entry" "$pending"
  chmod 644 "$pending"
  mv -f "$pending" "$shelf_dir/$name"
done

# Some blaze reads use $HOME/.blaze/toolchain while older V2 harness paths use
# $HOME/.blaze/v2/toolchain. Bind the two spellings to the same shelf without copying it.
if [ ! -e "$v2_dir/toolchain" ]; then
  ln -s "$shelf_dir" "$v2_dir/toolchain"
elif [ "$(readlink "$v2_dir/toolchain" || true)" != "$shelf_dir" ]; then
  die "$v2_dir/toolchain exists and is not a symlink to $shelf_dir; refusing to mix shelves"
fi

echo "$bin_dir" >> "$GITHUB_PATH"
{
  echo "BLAZE_HOME=$blaze_home"
  echo "BLAZE_BOOTSTRAP_VERSION=$version"
  echo "BLAZE_BOOTSTRAP_SHA256=$expected_digest"
} >> "$GITHUB_ENV"

"$bin_dir/blaze" --version
if [ -x "$bin_dir/blaze-launcher" ]; then
  "$bin_dir/blaze-launcher" --version 2>/dev/null || true
fi
