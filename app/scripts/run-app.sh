#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
APP_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
REPO_DIR="$(cd "$APP_DIR/.." && pwd)"
CONFIG="${QB_BUILD_CONFIG:-release}"
BUNDLE="${QB_BUNDLE_OUT:-$APP_DIR/.build/QuantBench.app}"
SIGN_IDENTITY="${QB_SIGN_IDENTITY:--}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_DIR/engine/target}"

CARGO_ARGS=(--locked --target aarch64-apple-darwin --manifest-path "$REPO_DIR/engine/Cargo.toml" --bin qb)
if [ "$CONFIG" = release ]; then
  CARGO_ARGS+=(--release)
fi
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

# App icon: Icon Composer document (layered SVG, Liquid Glass rendered by the system).
ICON_TEMP="$(mktemp -d "${TMPDIR:-/tmp}/quantbench-icon.XXXXXX")"
trap 'rm -rf "$ICON_TEMP"' EXIT
xcrun actool "$APP_DIR/Icon/AppIcon.icon" \
  --compile "$BUNDLE/Contents/Resources" \
  --platform macosx --minimum-deployment-target 26.0 \
  --app-icon AppIcon \
  --output-partial-info-plist "$ICON_TEMP/AppIcon-partial.plist" > /dev/null

cat > "$BUNDLE/Contents/Info.plist" << 'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleExecutable</key>
  <string>QuantBenchApp</string>
  <key>CFBundleIdentifier</key>
  <string>dev.quantbench.app</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>quant-bench</string>
  <key>CFBundleDisplayName</key>
  <string>quant-bench</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>0.1.0</string>
  <key>CFBundleVersion</key>
  <string>1</string>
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

codesign --force --options runtime --sign "$SIGN_IDENTITY" "$BUNDLE/Contents/MacOS/qb"
codesign --force --options runtime --sign "$SIGN_IDENTITY" "$BUNDLE"
codesign --verify --strict "$BUNDLE"

if [ "${QB_NO_LAUNCH:-0}" = 1 ]; then
  echo "Built $BUNDLE"
else
  echo "Launching $BUNDLE ..."
  open -n "$BUNDLE"
fi
