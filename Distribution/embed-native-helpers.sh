#!/bin/bash
set -euo pipefail

helpers="${RUWAC_NATIVE_HELPERS_DIR:-}"
if [[ -z "$helpers" ]]; then
  if [[ "$CONFIGURATION" == Release ]]; then
    echo 'error: Build the native helpers and pass RUWAC_NATIVE_HELPERS_DIR to Xcode.' >&2
    exit 1
  fi
  exit 0
fi

cli_version="$("$helpers/ruwac" --port-version)" || {
  echo 'error: Build the terminal helper with the current macOS source.' >&2
  exit 1
}
if [[ "$cli_version" != "$RUWAC_PORT_VERSION" ]]; then
  echo "error: The terminal helper is $cli_version but this app requires $RUWAC_PORT_VERSION." >&2
  exit 1
fi

notices="$helpers/NativeHelperNotices.zip"
if [[ ! -s "$notices" ]]; then
  echo 'error: Rebuild the native helpers to generate their notice archive.' >&2
  exit 1
fi

python3 "$PROJECT_DIR/Distribution/native-helper-notices.py" verify-helpers "$helpers" "$notices"

destination="$TARGET_BUILD_DIR/$CONTENTS_FOLDER_PATH/Helpers"
read -r -a targets <<< "$ARCHS"
mkdir -p "$destination"
for binary in ruwac-macos-rdp ruwac-macos-files ruwac; do
  arches="$(/usr/bin/lipo -archs "$helpers/$binary")"
  for arch in "${targets[@]}"; do
    if [[ " $arches " != *" $arch "* ]]; then
      echo "error: $binary is missing its $arch slice." >&2
      exit 1
    fi
  done
  install -m 755 "$helpers/$binary" "$destination/$binary.tmp"
  /usr/bin/codesign --force --sign - --options runtime "$destination/$binary.tmp"
  mv -f "$destination/$binary.tmp" "$destination/$binary"
done

resources="$TARGET_BUILD_DIR/$UNLOCALIZED_RESOURCES_FOLDER_PATH"
mkdir -p "$resources"
install -m 644 "$notices" "$resources/NativeHelperNotices.zip.tmp"
mv -f "$resources/NativeHelperNotices.zip.tmp" "$resources/NativeHelperNotices.zip"
