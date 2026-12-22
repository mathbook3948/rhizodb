#!/usr/bin/env bash
set -euo pipefail

release="${1:?usage: generate-release.sh <release>}"
case "$release" in
  0-1-0) commit=v0.1.0 ;;
  0-2-1) commit=ba9d7728b3f6a618c578d4e8dacbbf68fd8c49e5 ;;
  *) echo "no fixture of release $release" >&2; exit 1 ;;
esac
fixture="release-$release"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(git -C "$here" rev-parse --show-toplevel)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

git -C "$root" archive "$commit" Cargo.toml Cargo.lock crates/rhizodb | tar -x -C "$work"
mkdir -p "$work/crates/$fixture/src"
cp "$here/release.rs" "$work/crates/$fixture/src/main.rs"
cat > "$work/crates/$fixture/Cargo.toml" <<TOML
[package]
name = "$fixture"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
rhizodb = { path = "../rhizodb" }

[lints]
workspace = true
TOML

cargo build --quiet --release --offline --manifest-path "$work/Cargo.toml" --package "$fixture"
binary="$(cargo metadata --format-version 1 --no-deps --manifest-path "$work/Cargo.toml" | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')/release/$fixture"

for mode in clean crashed; do
  base="$here/$fixture-$mode"
  rm -f "$base".rhizodb "$base".rhizodb-wal-* "$base".dump "$base".answers
  status=0
  "$binary" "$mode" "$base.rhizodb" "$base.dump" > "$base.answers" || status=$?
  case "$mode:$status" in
    clean:0 | crashed:134) ;;
    *) echo "$fixture $mode exited with $status" >&2; exit 1 ;;
  esac
done
