#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
APP_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
CONFIG="${QB_BUILD_CONFIG:-release}"
BUILD_DIR="$APP_DIR/.build/$CONFIG"
BUNDLE="$APP_DIR/.build/QuantBench.app"

swift build -c "$CONFIG" --package-path "$APP_DIR"

rm -rf "$BUNDLE"
mkdir -p "$BUNDLE/Contents/MacOS" "$BUNDLE/Contents/Resources"

cp "$BUILD_DIR/QuantBenchApp" "$BUNDLE/Contents/MacOS/QuantBenchApp"
if [ -d "$BUILD_DIR/QuantBenchApp_QuantBenchApp.bundle" ]; then
  cp -R "$BUILD_DIR/QuantBenchApp_QuantBenchApp.bundle" "$BUNDLE/Contents/Resources/"
fi

# App icon: Icon Composer document (layered SVG, Liquid Glass rendered by the system).
xcrun actool "$APP_DIR/Icon/AppIcon.icon" \
  --compile "$BUNDLE/Contents/Resources" \
  --platform macosx --minimum-deployment-target 26.0 \
  --app-icon AppIcon \
  --output-partial-info-plist "$APP_DIR/.build/AppIcon-partial.plist" > /dev/null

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

echo "Launching $BUNDLE ..."
open -n "$BUNDLE"
