#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
APP_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
REPO_DIR="$(cd "$APP_DIR/.." && pwd)"
CONFIG="${QB_BUILD_CONFIG:-release}"
BUNDLE="${QB_BUNDLE_OUT:-$APP_DIR/.build/Orrery.app}"
SIGN_IDENTITY="${QB_SIGN_IDENTITY:--}"
BUILD_NUMBER="${QB_BUILD_NUMBER:-1}"
if ! [[ "$BUILD_NUMBER" =~ ^[1-9][0-9]*$ ]]; then
  echo "Expected a positive integer QB_BUILD_NUMBER" >&2
  exit 1
fi
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_DIR/engine/target}"

CARGO_MANIFEST="$REPO_DIR/engine/Cargo.toml"
VERSION="$(awk '
  /^[[:space:]]*\[/ { workspace_package = ($0 ~ /^[[:space:]]*\[workspace\.package\][[:space:]]*(#.*)?$/) }
  workspace_package && /^[[:space:]]*version[[:space:]]*=/ {
    if ($0 ~ /^[[:space:]]*version[[:space:]]*=[[:space:]]*"[0-9]+\.[0-9]+\.[0-9]+"[[:space:]]*(#.*)?$/) {
      split($0, fields, "\""); print fields[2]
    }
    exit
  }
' "$CARGO_MANIFEST")"
if [ -z "$VERSION" ]; then
  echo "Expected a numeric [workspace.package].version in $CARGO_MANIFEST" >&2
  exit 1
fi

LICENSE_FILES=(LICENSE NOTICE THIRD_PARTY_LICENSES)
for license in "${LICENSE_FILES[@]}"; do
  if [ ! -f "$REPO_DIR/$license" ]; then
    echo "Missing bundle license file $license" >&2
    exit 1
  fi
done

CARGO_ARGS=(--locked --target aarch64-apple-darwin --manifest-path "$CARGO_MANIFEST" --bin qb)
if [ "$CONFIG" = release ]; then
  CARGO_ARGS+=(--release)
fi
if [ "${QB_CARGO_OFFLINE:-0}" = 1 ]; then
  CARGO_ARGS+=(--offline)
fi
# Cargo inherits QB_GIT_SHA when the caller builds from a Git archive.
cargo build "${CARGO_ARGS[@]}"

SWIFT_ARGS=(-c "$CONFIG" --arch arm64 --package-path "$APP_DIR")
if [ -n "${QB_SWIFT_SCRATCH_PATH:-}" ]; then
  SWIFT_ARGS+=(--scratch-path "$QB_SWIFT_SCRATCH_PATH")
fi
swift build "${SWIFT_ARGS[@]}"
BUILD_DIR="$(swift build "${SWIFT_ARGS[@]}" --show-bin-path)"

rm -rf "$BUNDLE"
mkdir -p "$BUNDLE/Contents/MacOS" "$BUNDLE/Contents/Resources"

cp "$BUILD_DIR/QuantBenchApp" "$BUNDLE/Contents/MacOS/QuantBenchApp"
cp "$CARGO_TARGET_DIR/aarch64-apple-darwin/$CONFIG/qb" "$BUNDLE/Contents/MacOS/qb"
cp -R "$BUILD_DIR/QuantBenchApp_QuantBenchApp.bundle" "$BUNDLE/Contents/Resources/"
for license in "${LICENSE_FILES[@]}"; do
  cp "$REPO_DIR/$license" "$BUNDLE/Contents/Resources/"
done
COPYFILE_DISABLE=1 cp -R "$REPO_DIR/examples/demo-workspace" "$BUNDLE/Contents/Resources/"

xcrun xcstringstool compile "$APP_DIR/Localization/Localizable.xcstrings" \
  --output-directory "$BUNDLE/Contents/Resources" --serialization-format binary

# App icon: Icon Composer document (layered SVG, Liquid Glass rendered by the system).
ICON_TEMP="$(mktemp -d "${TMPDIR:-/tmp}/quantbench-icon.XXXXXX")"
trap 'rm -rf "$ICON_TEMP"' EXIT
xcrun actool "$APP_DIR/Icon/AppIcon.icon" \
  --compile "$BUNDLE/Contents/Resources" \
  --platform macosx --minimum-deployment-target 26.0 \
  --app-icon AppIcon \
  --output-partial-info-plist "$ICON_TEMP/AppIcon-partial.plist" > /dev/null

cat > "$BUNDLE/Contents/Info.plist" << EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleLocalizations</key>
  <array>
    <string>zh-Hans</string>
    <string>zh-Hant</string>
    <string>en</string>
  </array>
  <key>CFBundleExecutable</key>
  <string>QuantBenchApp</string>
  <key>CFBundleIdentifier</key>
  <string>dev.quantbench.app</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>Orrery</string>
  <key>CFBundleDisplayName</key>
  <string>Orrery</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>$VERSION</string>
  <key>CFBundleVersion</key>
  <string>$BUILD_NUMBER</string>
  <key>LSMinimumSystemVersion</key>
  <string>26.0</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>CFBundleIconName</key>
  <string>AppIcon</string>
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>
EOF

for executable in QuantBenchApp qb; do
  archs="$(lipo -archs "$BUNDLE/Contents/MacOS/$executable")"
  if [ "$archs" != arm64 ]; then
    echo "Expected arm64 for $executable, found $archs" >&2
    exit 1
  fi
done

SIGN_ARGS=(--force --sign "$SIGN_IDENTITY")
if [ "$SIGN_IDENTITY" != - ]; then
  SIGN_ARGS=(--force --options runtime --timestamp --sign "$SIGN_IDENTITY")
fi
find "$BUNDLE" -name '._*' -type f -delete
xattr -cr "$BUNDLE"
find "$BUNDLE/Contents" -type f -print0 > "$ICON_TEMP/bundle-files"
while IFS= read -r -d '' item; do
  if [[ "$(file -b "$item")" == Mach-O* ]]; then
    codesign "${SIGN_ARGS[@]}" "$item"
  fi
done < "$ICON_TEMP/bundle-files"
codesign "${SIGN_ARGS[@]}" "$BUNDLE"
codesign --verify --strict "$BUNDLE"

if [ "${QB_NO_LAUNCH:-0}" = 1 ]; then
  echo "Built $BUNDLE"
else
  echo "Launching $BUNDLE ..."
  open -n "$BUNDLE"
fi
