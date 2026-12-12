#!/usr/bin/env bash
# HomeShelf opens the records in HOME even when the store uses BLAZE_HOME.
# Publish a complete record without replacing one from a concurrent launch.
set -euo pipefail
umask 077
shelf=${HOME:?}/.blaze/toolchain
[[ ! -L "$shelf" ]] || { echo "blaze: refusing symlinked shelf $shelf" >&2; exit 1; }
mkdir -p "$shelf"
pending=
trap 'if [[ -n "$pending" ]]; then rm -f "$pending"; fi' EXIT
for record in "$1"/*; do
  name=${record##*/}
  [[ "$name" =~ ^[0-9a-f]{64}$ && -f "$record" ]] || { echo "blaze: invalid shelf record $record" >&2; exit 1; }
  path=$shelf/$name
  # The compiler checks the digest when it first reads each record.
  if [[ -f "$path" && ! -L "$path" ]]; then continue; fi
  pending=$(mktemp "$shelf/.$name.XXXXXXXX")
  cp "$record" "$pending"
  chmod 644 "$pending"
  if ! ln -T "$pending" "$path" 2>/dev/null; then
    if [[ ! -f "$path" || -L "$path" ]] || ! cmp -s "$record" "$path"; then
      echo "blaze: could not publish shelf record $path" >&2
      exit 1
    fi
  fi
  rm "$pending"
  pending=
done
