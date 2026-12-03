#!/bin/bash
set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 || "$1" != /* || "${2:---universal}" != --universal && "${2:-}" != --native ]]; then
  echo 'Usage: build-native-helpers.sh /absolute/helper-output-directory [--native|--universal]' >&2
  exit 2
fi

root="$(cd "$(dirname "$0")/.." && pwd -P)"
cargo="$(command -v cargo)"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-"$root/.artifacts/native-helpers"}"
export MACOSX_DEPLOYMENT_TARGET=14.0

mode="${2:---universal}"
targets=(aarch64-apple-darwin x86_64-apple-darwin)
if [[ "$mode" == --native ]]; then
  target="$(rustc -vV | awk '/^host: / { print $2 }')"
  case "$target" in aarch64-apple-darwin|x86_64-apple-darwin) ;; *) exit 2 ;; esac
  targets=("$target")
fi
mkdir -p "$1"
work="$(mktemp -d "$1/.native-helpers.XXXXXXXX")"
trap 'rm -rf "$work"' EXIT
build_helper() {
  local project="$1" binary="$2" target
  shift 2
  local manifest="$root/$project/Cargo.toml"
  for target in "${targets[@]}"; do
    "$cargo" build --locked --release --manifest-path "$manifest" --target "$target" \
      --message-format=json-render-diagnostics "$@" > "$work/$binary.$target.jsonl"
  done
  "$cargo" metadata --locked --format-version 1 --manifest-path "$manifest" > "$work/$binary.metadata"
}
build_helper NativeRDP ruwac-macos-rdp
build_helper NativeFiles ruwac-macos-files
build_helper NativeEngine ruwac -p ruwac-cli

for binary in ruwac-macos-rdp ruwac-macos-files ruwac; do
  if [[ "$mode" == --native ]]; then
    cp "$CARGO_TARGET_DIR/${targets[0]}/release/$binary" "$work/$binary"
  else
    /usr/bin/lipo -create "$CARGO_TARGET_DIR/aarch64-apple-darwin/release/$binary" \
      "$CARGO_TARGET_DIR/x86_64-apple-darwin/release/$binary" -output "$work/$binary"
    arches="$(/usr/bin/lipo -archs "$work/$binary")"
    [[ " $arches " == *" arm64 "* && " $arches " == *" x86_64 "* ]]
  fi
  chmod 755 "$work/$binary"
done

python3 "$root/Distribution/native-helper-notices.py" collect "$root" "$work" "$work" "$work/NativeHelperNotices.zip"
for artifact in ruwac-macos-rdp ruwac-macos-files ruwac NativeHelperNotices.zip; do
  mv "$work/$artifact" "$1/$artifact"
done
