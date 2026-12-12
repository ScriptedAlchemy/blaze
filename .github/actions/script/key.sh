#!/usr/bin/env bash
# The built scripts' source key, from a complete checkout, with no compiler invocation.
# lock.awk validates Cargo's generated lockfile subset and the complete scripts closure;
# packages.mjs uses Bun's TOML parser to resolve local identities through their declared
# paths. Unsupported or missing inputs are errors, never successful partial keys.
#
# Hash the job and exact package/bin selection, every selected local dependency's files,
# the relevant lock blocks, all workspace manifests, compiler/toolchain pins and setup,
# .cargo/config.toml, the runner image and ABI, and the absolute checkout path (baked-in
# CARGO_MANIFEST_DIR). The whole root manifest includes transitive workspace and patch settings.
# Only .git and target directories are excluded from source trees. Symlinks and special
# files are refused. This is a hosted-runner cache key; local.sh needs a stable native toolchain.
set -euo pipefail
export LC_ALL=C

sha() { if command -v sha256sum >/dev/null; then sha256sum; else shasum -a 256; fi; }
die() { echo "::error::$*" >&2; echo "key.sh: $*" >&2; exit 1; }
[ "$#" = 1 ] || die "takes one caller job, not: $*"
job=$1
root=$(pwd -P)
here=$(cd "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
top=$(git rev-parse --show-toplevel) || die "no checkout at $root"
[ "$top" = "$root" ] || die "run from the checkout's top, not $root"
if sparse=$(git config --bool core.sparseCheckout); then
  [ "$sparse" = false ] || die "sparse checkout: materialize the whole checkout before computing the key"
else
  status=$?
  [ "$status" = 1 ] || die "cannot read sparse checkout configuration"
fi
for need in .github/blaze-bootstrap.json .github/blaze-version .github/blaze-cli-version pins/toolchain Cargo.toml Cargo.lock blaze.lock .cargo/config.toml; do
  [ -f "$need" ] && [ ! -L "$need" ] || die "missing or symlinked input $need"
done
rows=$("$here/bins.sh" "$job")
packages=$(printf '%s\n' "$rows" | awk '{ print $1 }' | sort -u)
roots=()
while IFS= read -r pkg; do roots+=("$pkg"); done <<< "$packages"
command -v bun >/dev/null || die "Bun 1.4.5 is required to parse Cargo manifests"
bun_version=$(bun --version) || die "cannot read Bun version"
[ "$bun_version" = 1.4.5 ] || die "Bun 1.4.5 is required, found $bun_version"

work=$(mktemp -d "${TMPDIR:-/tmp}/blaze-script-key.XXXXXX")
trap 'rm -rf "$work"' EXIT
: > "$work/locals"
awk -v locals="$work/locals" -v root_pkgs="${roots[*]}" -f "$here/lock.awk" Cargo.lock > "$work/closure"

# Actual dependency paths bind identities to sources; a same-name directory elsewhere
# cannot substitute for a missing declared package. The helper also records ancestors
# that supply workspace inputs, whether tracked by git or ignored.
bun "$here/packages.mjs" "$work/locals" "$work/used-manifests" "${roots[@]}" > "$work/directories"
printf '%s\n' .github/actions/script .github/actions/blaze-bootstrap .github/actions/toolchain .github/actions/rustup pins >> "$work/directories"
sort -u "$work/directories" > "$work/sorted-directories"
: > "$work/files"
cat "$work/used-manifests" >> "$work/files"
while IFS= read -r dir; do
  physical=$(cd "$dir" && pwd -P) || die "missing local source directory $dir"
  expected=$root
  [ "$dir" = . ] || expected="$root/$dir"
  [ "$physical" = "$expected" ] || die "symlinked or unsupported local source directory $dir"
  find "$dir" \( -type d \( -name .git -o -name target \) -prune \) -o -print0 > "$work/tree"
  while IFS= read -r -d '' file; do
    case "$file" in *$'\n'*|*$'\t'*) die "unsupported source path: $file" ;; esac
    [ ! -L "$file" ] || die "symlinked source input $file"
    [ -f "$file" ] || [ -d "$file" ] || die "unsupported source input $file"
    printf '%s\n' "$file" >> "$work/files"
  done < "$work/tree"
done < "$work/sorted-directories"
printf '%s\n' .github/blaze-bootstrap.json .github/blaze-version .github/blaze-cli-version pins/toolchain Cargo.toml blaze.lock .cargo/config.toml >> "$work/files"
if [ "$job" = scripts ]; then printf '%s\n' tools/gate.txt >> "$work/files"; fi
sort -u "$work/files" > "$work/sorted-files"
# The C library the scripts link against: a cache saved on a newer runner image (glibc 2.39)
# and restored on an older one (2.35) gave a toolchain_cut that could not start.
case "$(uname -s)" in
  Linux) libc=$(getconf GNU_LIBC_VERSION) || die "cannot read the C library version" ;;
  Darwin) libc="macos $(sw_vers -productVersion)" || die "cannot read the macOS version" ;;
  *) die "unsupported host $(uname -s)" ;;
esac
{
  printf 'job %s\n' "$job"
  printf 'package and bin selection\n%s\n' "$rows"
  printf 'host %s %s\n' "$(uname -s)" "$(uname -m)"
  printf 'runner image %s %s\n' "${ImageOS:-local}" "${ImageVersion:-local}"
  printf 'libc %s\n' "$libc"
  printf 'checkout %s\n' "$root"
  cat "$work/closure"
} > "$work/inputs"
while IFS= read -r file; do
  if [ -d "$file" ]; then
    printf 'directory %s\n' "$file" >> "$work/inputs"
  else
    sum=$(sha < "$file") || die "cannot hash source input $file"
    sum=${sum%% *}
    [ "${#sum}" = 64 ] || die "invalid SHA-256 for $file"
    case "$sum" in *[!0-9a-f]*) die "invalid SHA-256 for $file" ;; esac
    printf 'file %s %s\n' "$file" "$sum" >> "$work/inputs"
  fi
done < "$work/sorted-files"
digest=$(sha < "$work/inputs") || die "cannot hash the complete inputs"
echo "scripts-$job-$(uname -s)-$(uname -m)-${digest%% *}"
