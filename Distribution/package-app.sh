#!/bin/bash
set -euo pipefail

if [[ $# -lt 2 || $# -gt 3 ]]; then
  echo 'Usage: package-app.sh /path/to/RUWAC.app /path/to/output [--distribution]' >&2
  exit 2
fi

app="$1"
output="$2"
mode="${3:---development}"
case "$mode" in --development|--distribution) ;; *) exit 2 ;; esac

[[ -d "$app" && "$(basename "$app")" == RUWAC.app ]]
version="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$app/Contents/Info.plist")"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
helpers=(ruwac ruwac-macos-files ruwac-macos-rdp)
verify_universal_binary() {
  local binary="$1" slices
  [[ -f "$binary" && -x "$binary" && ! -L "$binary" ]] || return 1
  slices="$(/usr/bin/lipo -archs "$binary")"
  case "$slices" in
    "arm64 x86_64"|"x86_64 arm64") ;;
    *) echo "Expected Intel and Apple silicon slices in $(basename "$binary")." >&2; return 1 ;;
  esac
}

check_macos_deployment() {
  local file="$1" arch="$2" supported="$3" commands
  commands="$(/usr/bin/xcrun vtool -arch "$arch" -show-build "$file")" || return 1
  if ! /usr/bin/awk -v supported="$supported" '
    $1 == "cmd" {
      current = $2
      commands++
    }
    current == "LC_BUILD_VERSION" && $1 == "platform" { platform = $2 }
    current == "LC_BUILD_VERSION" && $1 == "minos" { minimum = $2 }
    current == "LC_VERSION_MIN_MACOSX" && $1 == "version" { minimum = $2 }
    END {
      if (commands != 1 || (current != "LC_VERSION_MIN_MACOSX" &&
          (current != "LC_BUILD_VERSION" || platform != "MACOS"))) exit 1
      version = "^[0-9]+[.][0-9]+([.][0-9]+)?$"
      if (minimum !~ version || supported !~ version) exit 1
      split(minimum, observed, "[.]")
      split(supported, declared, "[.]")
      for (i = 1; i <= 3; i++) {
        if (observed[i] + 0 > declared[i] + 0) exit 1
        if (observed[i] + 0 < declared[i] + 0) exit 0
      }
    }
  ' <<< "$commands"; then
    echo "$(basename "$file") ($arch) has no macOS deployment target compatible with the bundle minimum $supported." >&2
    return 1
  fi
}

check_distribution() {
  local bundle="$1" identity minimum detail team helper
  /usr/bin/codesign --verify --deep --strict "$bundle"
  identity="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$bundle/Contents/Info.plist")"
  [[ "$identity" == com.pzb.ruwac.mac ]] || { echo 'Expected the production RUWAC bundle.' >&2; return 1; }
  minimum="$(/usr/libexec/PlistBuddy -c 'Print :LSMinimumSystemVersion' "$bundle/Contents/Info.plist")" || return 1
  verify_universal_binary "$bundle/Contents/MacOS/RUWAC"
  # codesign display selects a single architecture. Inspect the identity and runtime
  # flags independently for each signed slice of the app and its native helpers.
  local arch signed target binary
  local -a targets=("$bundle")
  for helper in "${helpers[@]}"; do targets+=("$bundle/Contents/Helpers/$helper"); done
  team=""
  for target in "${targets[@]}"; do
    binary="$target"
    if [[ "$target" == "$bundle" ]]; then
      binary="$bundle/Contents/MacOS/RUWAC"
    else
      verify_universal_binary "$target"
      /usr/bin/codesign --verify --strict --all-architectures "$target"
    fi
    for arch in arm64 x86_64; do
      check_macos_deployment "$binary" "$arch" "$minimum" || return 1
      detail="$(/usr/bin/codesign -dv --verbose=4 --arch "$arch" "$target" 2>&1)"
      /usr/bin/grep -q '^Authority=Developer ID Application:' <<< "$detail"
      /usr/bin/grep -Eq '^CodeDirectory .*flags=0x[[:xdigit:]]+\(([^,()]*,)*runtime(,[^,()]*)*\)' <<< "$detail"
      signed="$(/usr/bin/sed -n 's/^TeamIdentifier=//p' <<< "$detail")"
      [[ "$signed" =~ ^[A-Z0-9]{10}$ ]]
      if [[ -z "$team" ]]; then team="$signed"; fi
      [[ "$signed" == "$team" ]] || { echo "Signing team mismatch in $target ($arch)." >&2; return 1; }
    done
  done
  /usr/bin/xcrun stapler validate "$bundle"
  /usr/sbin/spctl --assess --type execute "$bundle"
}

suffix="-development"
if [[ "$mode" == --distribution ]]; then
  check_distribution "$app"
  suffix=""
else
  /usr/bin/codesign --verify --deep --strict "$app"
fi

mkdir -p "$output"
output="$(cd "$output" && pwd -P)"
archive="RUWAC-macOS-$version$suffix.zip"
tmp="$(mktemp -d "$output/.package.XXXXXXXX")"
trap 'rm -rf "$tmp"' EXIT
/usr/bin/ditto -c -k --keepParent --sequesterRsrc "$app" "$tmp/$archive"
if [[ "$mode" == --distribution ]]; then
  /usr/bin/ditto -x -k "$tmp/$archive" "$tmp/extracted"
  extracted="$tmp/extracted/RUWAC.app"
  check_distribution "$extracted"
  if ! /usr/bin/diff -r "$app" "$extracted" >/dev/null; then
    echo 'The extracted application differs from the verified bundle.' >&2
    exit 1
  fi
fi
(cd "$tmp" && /usr/bin/shasum -a 256 "$archive" > "$archive.sha256")
mv "$tmp/$archive" "$tmp/$archive.sha256" "$output/"
printf '%s\n' "$output/$archive" "$output/$archive.sha256"
