#!/bin/sh
set -eu
cd "$(dirname "$0")/../.."
latest="${1#v}"

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
if [ "$(printf '%s\n' "$version" "$latest" | sort -V | tail -n 1)" = "$latest" ]; then
  version="${latest%.*}.$((${latest##*.} + 1))"
  awk -v version="$version" '!done && /^version = / { $0 = "version = \"" version "\""; done = 1 } { print }' \
    Cargo.toml > Cargo.toml.new
  mv Cargo.toml.new Cargo.toml
  cargo update --quiet --workspace
fi
echo "$version"
