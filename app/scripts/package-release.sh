#!/usr/bin/env bash
set -euo pipefail
umask 022

usage() {
  printf '%s\n' 'Usage: app/scripts/package-release.sh --tag v<version> [--out <new-directory>]'
}

fail() {
  printf 'Release packaging failed: %s\n' "$*" >&2
  exit 1
}

TAG=
OUT=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --tag) [ "$#" -ge 2 ] || fail '--tag requires a value'; TAG="$2"; shift 2 ;;
    --out) [ "$#" -ge 2 ] && [ -n "$2" ] || fail '--out requires a directory'; OUT="$2"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; fail "unexpected argument $1" ;;
  esac
done
[[ "$TAG" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail 'expected --tag v<major>.<minor>.<patch>'
VERSION="${TAG#v}"

# Inspect names only, including aliases used by common Apple signing tools.
reject_password_env() (
  shopt -s nocasematch
  while IFS= read -r name; do
    case "$name" in
      *password*|*passwd*|*passphrase*|*appleidpass*|*notary*_pass|*apple*_pass)
        fail 'password environment variables are unsupported. Use a notary keychain profile.'
        ;;
    esac
  done < <(compgen -e)
)
reject_password_env

SIGN_IDENTITY="${QB_SIGN_IDENTITY:--}"
NOTARY_PROFILE="${QB_NOTARY_KEYCHAIN_PROFILE:-}"
SIGN_ARGS=(--force --sign "$SIGN_IDENTITY")
SIGN_MODE=ad-hoc
NOTARY_MODE=none
if [ "$SIGN_IDENTITY" != - ]; then
  SIGN_ARGS=(--force --options runtime --timestamp --sign "$SIGN_IDENTITY")
  SIGN_MODE=Developer-ID
fi
if [ -n "$NOTARY_PROFILE" ]; then
  [ "$SIGN_IDENTITY" != - ] || fail 'QB_NOTARY_KEYCHAIN_PROFILE requires a Developer ID in QB_SIGN_IDENTITY'
  NOTARY_MODE=notarized
fi

REPO_DIR="$(cd "$(dirname "$0")/../.." && pwd -P)"
GIT=(git -C "$REPO_DIR")
STATUS="$("${GIT[@]}" status --porcelain --untracked-files=all)"
[ -z "$STATUS" ] || fail 'working tree must be clean'
TAG_REF="refs/tags/$TAG"
FULL_SHA="$("${GIT[@]}" rev-parse --verify "$TAG_REF^{commit}")" || fail "local tag $TAG must point to a commit"
SHORT_SHA="$("${GIT[@]}" rev-parse --short=8 "$FULL_SHA")"
BUILD_NUMBER="$("${GIT[@]}" rev-list --count "$FULL_SHA")"
[ "$(uname -s)" = Darwin ] && [ "$(uname -m)" = arm64 ] || fail 'packaging requires an Apple Silicon Mac'
[[ "$(sw_vers -productVersion | cut -d. -f1)" -ge 26 ]] || fail 'packaging requires macOS 26 or newer'

PYTHON="${QB_PYTHON:-}"
if [ -z "$PYTHON" ] && [ -x "$HOME/miniconda3/envs/stock/bin/python" ]; then
  PYTHON="$HOME/miniconda3/envs/stock/bin/python"
fi
PYTHON="$(command -v "${PYTHON:-python3}")" || fail 'Python 3.11+ is required; set QB_PYTHON if needed'
case "$PYTHON" in /*) ;; *) PYTHON="$PWD/$PYTHON" ;; esac
unset QB_BIN PYTHONPATH
export PYTHONDONTWRITEBYTECODE=1

WORK="$(mktemp -d "$(getconf DARWIN_USER_TEMP_DIR)quantbench-package.XXXXXX")"
PUBLISH_DIR=
MOUNT="$WORK/dmg-mount"
detach_image() {
  # An interrupted attach can leave a volume mounted before the command returns.
  # Only detach the private mount point if it is on a different device from WORK.
  [ -d "$MOUNT" ] || return 0
  local mounted parent
  mounted="$(stat -f %d "$MOUNT")" || return 1
  parent="$(stat -f %d "$WORK")" || return 1
  [ "$mounted" != "$parent" ] || return 0
  hdiutil detach "$MOUNT" || hdiutil detach -force "$MOUNT"
}
cleanup() {
  trap '' HUP INT TERM
  detach_image || fail "could not detach $MOUNT. Keeping the staging directory for inspection."
  if [ -n "$PUBLISH_DIR" ]; then
    rm -rf -- "$PUBLISH_DIR"
  fi
  rm -rf -- "$WORK"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

OUT="${OUT:-$WORK-release-$TAG}"
OUT="$("$PYTHON" -c '
import pathlib, sys
target = pathlib.Path(sys.argv[1])
if target.exists() or target.is_symlink():
    sys.exit(f"Output already exists: {target}")
if not target.parent.is_dir():
    sys.exit(f"Output parent is not a directory: {target.parent}")
print(target.parent.resolve() / target.name)
' "$OUT")"
OUT_PARENT="$(dirname "$OUT")"

export TMPDIR="$WORK/tmp/"
export CFFIXED_USER_HOME="$WORK/preferences-home"
export QB_REGISTRY="$WORK/registry.toml"
export QB_READ_CACHE_DIR="$WORK/read-cache"
export QB_TRUSTED_WORKSPACES="$WORK/trusted-workspaces.json"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$WORK/cargo-target}"
export QB_SWIFT_SCRATCH_PATH="${QB_SWIFT_SCRATCH_PATH:-$WORK/swift-scratch}"
# Resolve overrides before changing directory and keep builds outside the checkout.
"$PYTHON" -c '
import pathlib, sys
root = pathlib.Path(sys.argv[1])
for setting in sys.argv[2:]:
    path = pathlib.Path(setting).resolve()
    if path.is_relative_to(root):
        sys.exit(f"Build scratch paths must be outside the checkout: {path}")
' "$REPO_DIR" "$CARGO_TARGET_DIR" "$QB_SWIFT_SCRATCH_PATH"
case "$CARGO_TARGET_DIR" in /*) ;; *) CARGO_TARGET_DIR="$PWD/$CARGO_TARGET_DIR" ;; esac
case "$QB_SWIFT_SCRATCH_PATH" in /*) ;; *) QB_SWIFT_SCRATCH_PATH="$PWD/$QB_SWIFT_SCRATCH_PATH" ;; esac

STAGE_SRC="$WORK/source"
PRODUCTS_DIR="$WORK/products"
EXTRACT_DIR="$WORK/extracted"
mkdir -p "$STAGE_SRC" "$PRODUCTS_DIR" "$EXTRACT_DIR" "$TMPDIR" "$CFFIXED_USER_HOME/Library/Preferences"
"${GIT[@]}" archive "$TAG_REF" | tar -x -C "$STAGE_SRC"
cd "$STAGE_SRC"

"$PYTHON" - "$VERSION" <<'PY'
from pathlib import Path
import sys
import tomllib

expected = sys.argv[1]
for manifest, table in (("engine/Cargo.toml", ("workspace", "package")),
                        ("sdk/python/pyproject.toml", ("project",))):
    with Path(manifest).open("rb") as stream:
        config = tomllib.load(stream)
    for key in table:
        config = config[key]
    if config["version"] != expected:
        sys.exit(f"{manifest} version {config['version']} does not match tag version {expected}")
    print(f"{manifest} version: {expected}")
PY
"$PYTHON" scripts/generate-third-party-licenses.py --check

APP_NAME="Orrery-$VERSION-macos-arm64"
CLI_NAME="qb-$VERSION-macos-arm64"
WHEEL="quant_bench-$VERSION-py3-none-any.whl"
APP_DIR="$WORK/$APP_NAME"
CLI_DIR="$WORK/$CLI_NAME"
BUNDLE="$APP_DIR/Orrery.app"
APP_EXECUTABLE="$BUNDLE/Contents/MacOS/QuantBenchApp"
APP_QB="$BUNDLE/Contents/MacOS/qb"
CLI_QB="$CLI_DIR/qb"
EXPECTED_QB_VERSION="qb $VERSION ($SHORT_SHA)"
mkdir "$APP_DIR" "$CLI_DIR"

QB_BUILD_CONFIG=release QB_NO_LAUNCH=1 QB_CARGO_OFFLINE=1 QB_GIT_SHA="$SHORT_SHA" \
  QB_SIGN_IDENTITY="$SIGN_IDENTITY" QB_BUILD_NUMBER="$BUILD_NUMBER" QB_BUNDLE_OUT="$BUNDLE" bash app/scripts/run-app.sh
cp "$CARGO_TARGET_DIR/aarch64-apple-darwin/release/qb" "$CLI_QB"
codesign "${SIGN_ARGS[@]}" "$CLI_QB"

check_arch() {
  local archs
  archs="$(lipo -archs "$1")"
  [ "$archs" = arm64 ] || fail "expected arm64 at $1, found $archs"
  printf 'arm64: %s\n' "$1"
}

check_plist() {
  local plist="$1/Contents/Info.plist" bundle_version build_number minimum key
  for key in CFBundleName CFBundleDisplayName; do
    [ "$(/usr/libexec/PlistBuddy -c "Print :$key" "$plist")" = Orrery ] || fail "expected $key to be Orrery"
  done
  bundle_version="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$plist")"
  build_number="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$plist")"
  [ "$build_number" = "$BUILD_NUMBER" ] || fail "bundle build number $build_number does not match $BUILD_NUMBER"
  minimum="$(/usr/libexec/PlistBuddy -c 'Print :LSMinimumSystemVersion' "$plist")"
  [ "$bundle_version" = "$VERSION" ] || fail "bundle version $bundle_version does not match tag version $VERSION"
  [ "$minimum" = 26.0 ] || fail "expected LSMinimumSystemVersion 26.0, found $minimum"
  printf 'App version: %s, build: %s, minimum macOS: %s\n' "$bundle_version" "$build_number" "$minimum"
}

check_qb_version() {
  local actual
  actual="$("$1" --version)"
  [ "$actual" = "$EXPECTED_QB_VERSION" ] || fail "expected $EXPECTED_QB_VERSION at $1, got $actual"
  printf '%s: %s\n' "$1" "$actual"
}

check_arch "$APP_EXECUTABLE"
check_arch "$APP_QB"
check_arch "$CLI_QB"
check_plist "$BUNDLE"
check_qb_version "$APP_QB"
check_qb_version "$CLI_QB"

submit_for_notarization() {
  local archive="$1" result="$WORK/notary-result.json"
  xcrun notarytool submit "$archive" --keychain-profile "$NOTARY_PROFILE" --wait --output-format json > "$result"
  "$PYTHON" -c '
import json, sys
with open(sys.argv[1]) as result:
    response = json.load(result)
status = response.get("status")
print(f"Notarization status: {status}")
if status != "Accepted":
    sys.exit("Apple did not accept the notarization submission.")
' "$result"
}

if [ -n "$NOTARY_PROFILE" ]; then
  ditto -c -k --keepParent "$BUNDLE" "$WORK/notary-app.zip"
  submit_for_notarization "$WORK/notary-app.zip"
  xcrun stapler staple "$BUNDLE"
  ditto -c -k --keepParent "$CLI_QB" "$WORK/notary-qb.zip"
  submit_for_notarization "$WORK/notary-qb.zip"
fi

COPYFILE_DISABLE=1 cp -R examples/demo-workspace "$CLI_DIR/"
for license in LICENSE NOTICE THIRD_PARTY_LICENSES; do
  cp "$license" "$CLI_DIR/"
done

cat > "$CLI_DIR/INSTALL.txt" <<EOF
qb $VERSION for Apple Silicon (arm64), macOS 26.0 or newer

1. Verify the download against SHA256SUMS.txt. Unpack the archive into a
   writable folder and put qb on your PATH.
2. This build uses $SIGN_MODE signing and $NOTARY_MODE notarization. If
   Gatekeeper blocks a verified ad-hoc build, remove quarantine from qb alone:
     xattr -d com.apple.quarantine /path/to/qb
3. From the unpacked folder, run the bundled example:
     qb backtest --workspace demo-workspace --spec demo-workspace/specs/02_rule_turtle_4h.json
4. For Python strategies or adapters, install the SDK wheel from
   this release in the Python 3.11+ environment you will use:
     pip install $WHEEL

qb $VERSION 需要 Apple 芯片（arm64）以及 macOS 26.0 或更高版本

1. 用 SHA256SUMS.txt 校验下载文件。将压缩包解压到可写目录，把 qb 加入 PATH。
2. 此版本签名模式为 ${SIGN_MODE}，公证模式为 ${NOTARY_MODE}。
   如果 Gatekeeper 拦截已核实来源并校验过的 ad-hoc 版，仅移除 qb 的隔离标记：
     xattr -d com.apple.quarantine /path/to/qb
3. 在解压目录中运行随包附带的示例：
     qb backtest --workspace demo-workspace --spec demo-workspace/specs/02_rule_turtle_4h.json
4. 运行 Python 策略或适配器前，在将要使用的 Python 3.11+ 环境安装同次发布的 SDK wheel：
     pip install $WHEEL
EOF

ditto -c -k --keepParent --norsrc --noextattr --noqtn "$BUNDLE" "$PRODUCTS_DIR/$APP_NAME.zip"
# Add the drag target only after archiving the standalone ZIP.
ln -s /Applications "$APP_DIR/Applications"
DMG="$PRODUCTS_DIR/$APP_NAME.dmg"
hdiutil create -volname Orrery -srcfolder "$APP_DIR" -fs APFS -format ULFO -ov "$DMG"
if [ "$SIGN_IDENTITY" != - ]; then
  codesign --force --timestamp --sign "$SIGN_IDENTITY" "$DMG"
fi
if [ -n "$NOTARY_PROFILE" ]; then
  submit_for_notarization "$DMG"
  xcrun stapler staple "$DMG"
  xcrun stapler validate "$DMG"
fi
if [ "$SIGN_IDENTITY" != - ]; then
  codesign --verify --strict --verbose=2 "$DMG"
fi
COPYFILE_DISABLE=1 tar -czf "$PRODUCTS_DIR/$CLI_NAME.tar.gz" -C "$WORK" "$CLI_NAME"
PIP_CONFIG_FILE=/dev/null "$PYTHON" -m pip --disable-pip-version-check wheel \
  --no-index --no-cache-dir --no-build-isolation --no-deps --wheel-dir "$PRODUCTS_DIR" ./sdk/python

{
  rustc -V
  swift --version 2>&1
  printf 'Git tag: %s\nGit SHA: %s\nGit short SHA: %s\nVersion: %s\n' "$TAG" "$FULL_SHA" "$SHORT_SHA" "$VERSION"
  printf 'Architecture: arm64\nSigning: %s\nNotarization: %s\n' "$SIGN_MODE" "$NOTARY_MODE"
  printf 'Build time (UTC): %s\n' "$(date -u '+%Y-%m-%dT%H:%M:%SZ')"
} > "$PRODUCTS_DIR/BUILDINFO.txt"
(
  cd "$PRODUCTS_DIR"
  shasum -a 256 "$APP_NAME.dmg" "$APP_NAME.zip" "$CLI_NAME.tar.gz" "$WHEEL" BUILDINFO.txt > SHA256SUMS.txt
)

ZIP_ROOT="$EXTRACT_DIR/zip"
mkdir "$ZIP_ROOT"
"$PYTHON" - "$PRODUCTS_DIR/$APP_NAME.zip" <<'PY'
import sys
from zipfile import ZipFile

with ZipFile(sys.argv[1]) as archive:
    roots = {name.split("/", 1)[0] for name in archive.namelist()}
if roots != {"Orrery.app"}:
    sys.exit(f"Unexpected ZIP top-level entries: {sorted(roots)}")
PY
ditto -x -k "$PRODUCTS_DIR/$APP_NAME.zip" "$ZIP_ROOT"
tar -xzf "$PRODUCTS_DIR/$CLI_NAME.tar.gz" -C "$EXTRACT_DIR"
EXTRACT_CLI="$EXTRACT_DIR/$CLI_NAME"
EXTRACT_QB="$EXTRACT_CLI/qb"
for file in LICENSE NOTICE THIRD_PARTY_LICENSES INSTALL.txt; do
  cmp "$CLI_DIR/$file" "$EXTRACT_CLI/$file"
done
diff -qr examples/demo-workspace "$EXTRACT_CLI/demo-workspace"
codesign --verify --strict --verbose=2 "$EXTRACT_QB"
check_qb_version "$EXTRACT_QB"

check_distribution() {
  local root="$1" format="$2" bundle="$1/Orrery.app" license
  "$PYTHON" - "$root" "$format" app/Localization/Localizable.xcstrings <<'PY'
import json
from pathlib import Path
import plistlib
import subprocess
import sys

root, kind = Path(sys.argv[1]), sys.argv[2]
expected = {"Orrery.app"}
if kind == "DMG":
    applications = root / "Applications"
    if not applications.is_symlink() or applications.readlink() != Path("/Applications"):
        sys.exit("Invalid Applications link on disk image")
    expected.add("Applications")
actual = {entry.name for entry in root.iterdir() if kind != "DMG" or not entry.name.startswith(".")}
bundle = root / "Orrery.app"
if actual != expected or not bundle.is_dir() or bundle.is_symlink():
    sys.exit(f"Unexpected {kind} top-level entries: {sorted(actual)}")
print(f"{kind} top level: {', '.join(sorted(actual))}")

languages = ["zh-Hans", "zh-Hant", "en"]
with (bundle / "Contents/Info.plist").open("rb") as file:
    info = plistlib.load(file)
if info.get("CFBundleLocalizations") != languages or info.get("CFBundleDevelopmentRegion") != "en":
    sys.exit(f"{kind}: invalid bundle localization metadata")

catalog_keys = set(json.loads(Path(sys.argv[3]).read_text(encoding="utf-8"))["strings"])
if not catalog_keys:
    sys.exit("Empty source localization catalog")

def read_table(path):
    if not path.is_file() or path.is_symlink():
        sys.exit(f"{kind}: missing regular localization file {path}")
    data = subprocess.check_output(["/usr/bin/plutil", "-convert", "json", "-o", "-", "--", str(path)])
    entries = json.loads(data)
    if not isinstance(entries, dict) or not entries:
        sys.exit(f"{kind}: invalid or empty localization table {path}")
    return entries

for language in languages:
    directory = bundle / "Contents/Resources" / f"{language}.lproj"
    if not directory.is_dir() or directory.is_symlink():
        sys.exit(f"{kind}: missing localization directory {directory}")
    strings = read_table(directory / "Localizable.strings")
    if any(not isinstance(value, str) or not value.strip() for value in strings.values()):
        sys.exit(f"{kind}: invalid or empty translation in {language}")
    keys = set(strings)
    stringsdict = directory / "Localizable.stringsdict"
    if stringsdict.exists() or stringsdict.is_symlink():
        keys.update(read_table(stringsdict))
    if keys != catalog_keys:
        missing = sorted(catalog_keys - keys)
        extra = sorted(keys - catalog_keys)
        sys.exit(f"{kind}: {language} localization keys differ, missing {missing}, extra {extra}")
    print(f"{kind}: {language} Localizable has {len(keys)} keys, matching the archived catalog")
PY
  for license in LICENSE NOTICE THIRD_PARTY_LICENSES; do
    diff -q "$license" "$bundle/Contents/Resources/$license"
  done
  diff -qr examples/demo-workspace "$bundle/Contents/Resources/demo-workspace"
  printf "%s: licenses and bundled demo match the source\n" "$format"
  check_plist "$bundle"
  codesign --verify --strict --verbose=2 "$bundle"
  codesign --verify --strict --verbose=2 "$bundle/Contents/MacOS/qb"
  check_qb_version "$bundle/Contents/MacOS/qb"
  if [ -n "$NOTARY_PROFILE" ]; then
    xcrun stapler validate "$bundle"
  fi
  if spctl -a -vv "$bundle" > "$WORK/spctl.log" 2>&1; then
    cat "$WORK/spctl.log"
  else
    cat "$WORK/spctl.log"
    [ -z "$NOTARY_PROFILE" ] && grep -q ': rejected' "$WORK/spctl.log" || fail 'Gatekeeper assessment failed'
    printf 'Gatekeeper rejection expected for this unnotarized build.\n'
  fi
}

check_demo() {
  local qb="$1" source="$2" demo="$WORK/$3-demo"
  COPYFILE_DISABLE=1 cp -R "$source" "$demo"
  chmod -R u+w "$demo"
  if ! "$qb" backtest --workspace "$demo" --spec "$demo/specs/02_rule_turtle_4h.json" \
      > "$WORK/backtest.log" 2>&1; then
    cat "$WORK/backtest.log"
    fail '02_rule_turtle_4h.json demo backtest failed'
  fi
  cat "$WORK/backtest.log"
  grep -q '^Run .* completed in ' "$WORK/backtest.log" || fail 'missing demo backtest summary'
  if grep -Eq '(^Error:|(^|[[:space:]])ERROR([[:space:]]|:))' "$WORK/backtest.log"; then
    fail 'demo backtest logged an error'
  fi
  printf 'Backtest passed: 02_rule_turtle_4h.json (%s)\n' "$qb"
}

check_demo "$EXTRACT_QB" "$EXTRACT_CLI/demo-workspace" CLI
check_distribution "$ZIP_ROOT" ZIP
check_demo "$ZIP_ROOT/Orrery.app/Contents/MacOS/qb" "$ZIP_ROOT/Orrery.app/Contents/Resources/demo-workspace" ZIP

mkdir "$MOUNT"
hdiutil attach -nobrowse -readonly -noautoopen -mountpoint "$MOUNT" "$DMG"
check_distribution "$MOUNT" DMG
check_demo "$MOUNT/Orrery.app/Contents/MacOS/qb" "$MOUNT/Orrery.app/Contents/Resources/demo-workspace" DMG
detach_image

(
  cd "$PRODUCTS_DIR"
  cat BUILDINFO.txt SHA256SUMS.txt
  shasum -a 256 -c SHA256SUMS.txt
)
"$PYTHON" - "$PRODUCTS_DIR/$WHEEL" "$VERSION" <<'PY'
from email import policy
from email.parser import BytesParser
from hashlib import sha256
from pathlib import Path
import sys
from zipfile import ZipFile

wheel, version = sys.argv[1:]
info = f"quant_bench-{version}.dist-info"
with ZipFile(wheel) as archive:
    metadata = BytesParser(policy=policy.default).parsebytes(archive.read(f"{info}/METADATA"))
    for field, expected in (("Version", version), ("License-Expression", "Apache-2.0"), ("License-File", "LICENSE")):
        if metadata.get_all(field) != [expected]:
            sys.exit(f"Unexpected wheel {field}: {metadata.get_all(field)!r}")
        print(f"Wheel {field}: {expected}")
    license_text = archive.read(f"{info}/licenses/LICENSE")
    if license_text != Path("LICENSE").read_bytes():
        sys.exit("Wheel LICENSE differs from root LICENSE")
    print(f"Wheel LICENSE matches root LICENSE, SHA-256: {sha256(license_text).hexdigest()}")
PY

# Stage on the destination volume, then atomically rename the six verified
# files into place as one directory. RENAME_EXCL preserves existing destinations.
PUBLISH_DIR="$(mktemp -d "$OUT_PARENT/.quantbench-release.XXXXXX")"
for product in "$APP_NAME.dmg" "$APP_NAME.zip" "$CLI_NAME.tar.gz" "$WHEEL" BUILDINFO.txt SHA256SUMS.txt; do
  cp "$PRODUCTS_DIR/$product" "$PUBLISH_DIR/"
done
(
  cd "$PUBLISH_DIR"
  shasum -a 256 -c SHA256SUMS.txt
)
"$PYTHON" - "$PUBLISH_DIR" "$OUT" <<'PY'
import ctypes
import os
import sys

rename = ctypes.CDLL(None, use_errno=True).renamex_np
rename.argtypes = (ctypes.c_char_p, ctypes.c_char_p, ctypes.c_uint)
rename.restype = ctypes.c_int
RENAME_EXCL = 0x4  # Darwin <sys/stdio.h>
source, destination = sys.argv[1:]
if rename(os.fsencode(source), os.fsencode(destination), RENAME_EXCL) != 0:
    sys.exit(f"Could not publish {destination}: {os.strerror(ctypes.get_errno())}")
PY
PUBLISH_DIR=
printf 'Release self-checks passed. Six files written to %s\n' "$OUT"
