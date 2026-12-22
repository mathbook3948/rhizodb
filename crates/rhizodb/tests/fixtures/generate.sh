#!/usr/bin/env bash
set -euo pipefail

fixture="${1:?usage: generate.sh <fixture>}"
source="$fixture"
extension=db
case "$fixture" in
  engine-1-1) commit=84cfd09c2a05940b1efd7c1491b1db362946805b extension=rhizodb ;;
  engine-1-1-holes) commit=854bca892181a4ba60171d7b3dd6a4c2bba120b7 extension=rhizodb ;;
  format-11) commit=74d59b39e7baf686141c62a4d92253e10dec4e65 source=format-relationships ;;
  format-13) commit=84cfd09c2a05940b1efd7c1491b1db362946805b ;;
  format-14) commit=10a17f222dd037f531a796d17fdea784df5089ad source=format-relationships ;;
  format-15) commit=b95948b8661c23fa63f8201af4c3c2eb1d2b1450 source=format-relationships ;;
  *) echo "no fixture named $fixture" >&2; exit 1 ;;
esac
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(git -C "$here" rev-parse --show-toplevel)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

git -C "$root" archive "$commit" Cargo.toml Cargo.lock crates/rhizodb | tar -x -C "$work"
mkdir -p "$work/crates/$fixture/src"
cp "$here/$source.rs" "$work/crates/$fixture/src/main.rs"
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

out="$here/$fixture.$extension"
rm -f "$out"
cargo run --quiet --release --offline --manifest-path "$work/Cargo.toml" --package "$fixture" -- "$out" > "$here/$fixture.answers"
