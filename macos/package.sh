#!/usr/bin/env zsh
# Build, sign, verify, and optionally install/notarize Nadir.app on macOS.
#
# Never commit Apple Developer Team IDs, signing identities, or notarization credentials
# into this repository. Pass them via flags, environment variables, or gitignored
# `macos/Config/Local.xcconfig`.

set -euo pipefail

SCRIPT_DIR="${0:A:h}"
REPO_ROOT="${SCRIPT_DIR:h}"
MACOS_DIR="${REPO_ROOT}/macos"
BUILD_DIR="${MACOS_DIR}/build"
EXT_BUILD_FILE="${MACOS_DIR}/.extension_build_number"
LOCAL_XCCONFIG="${MACOS_DIR}/Config/Local.xcconfig"

MODE="dev"
TEAM_ID="${NADIR_DEVELOPMENT_TEAM:-}"
BUNDLE_ID="${NADIR_APP_BUNDLE_ID:-}"
SIGN_IDENTITY="${NADIR_SIGN_IDENTITY:-}"
APP_PROFILE="${NADIR_APP_PROFILE:-}"
EXT_PROFILE="${NADIR_EXT_PROFILE:-}"
NOTARY_PROFILE="${NADIR_NOTARY_PROFILE:-}"
ARCH="${NADIR_ARCH:-$(uname -m)}"
CARGO_PROFILE="release"
DO_INSTALL=0
DO_NOTARIZE=0
BUMP_EXT=0
HELPER_ONLY=0
SKIP_RUST=0

usage() {
  cat <<'EOF'
Usage: ./macos/package.sh [options]

Modes:
  --mode dev|release          Signing mode (default: dev = Apple Development + automatic provisioning)
  --helper-only               Build only target/macos/nadir-mac-capture for fast cargo-run testing

Signing / identity options:
  --team <TEAM_ID>            Apple Developer Team ID (or set NADIR_DEVELOPMENT_TEAM / Local.xcconfig)
  --bundle-id <BUNDLE_ID>     App bundle ID (default: com.ninbura.nadir)
  --sign-identity <IDENTITY>  Manual signing identity (for --mode release, e.g. "Developer ID Application: ...")
  --app-profile <SPEC>        Provisioning profile name/UUID for Nadir.app (required in release mode)
  --ext-profile <SPEC>        Provisioning profile name/UUID for NadirCameraExtension (optional in release mode)

Build / install options:
  --debug                     Use cargo debug build instead of release
  --skip-rust                 Reuse existing compiled Rust binary
  --bump-extension-version    Increment extension CFBundleVersion (only needed when extension code changed)
  --install                   Copy verified Nadir.app to /Applications/Nadir.app
  --notarize                  Submit Nadir.app to Apple notarytool and staple (requires --notary-profile)
  --notary-profile <PROFILE>  Keychain profile name stored via `xcrun notarytool store-credentials`
  -h, --help                  Show this help message
EOF
}

require_value() {
  if [[ "$2" -lt 2 ]]; then
    echo "error: option $1 requires a value" >&2
    exit 2
  fi
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --mode) require_value "$1" $#; MODE="$2"; shift 2 ;;
    --team) require_value "$1" $#; TEAM_ID="$2"; shift 2 ;;
    --bundle-id) require_value "$1" $#; BUNDLE_ID="$2"; shift 2 ;;
    --sign-identity) require_value "$1" $#; SIGN_IDENTITY="$2"; shift 2 ;;
    --app-profile) require_value "$1" $#; APP_PROFILE="$2"; shift 2 ;;
    --ext-profile) require_value "$1" $#; EXT_PROFILE="$2"; shift 2 ;;
    --notary-profile) require_value "$1" $#; NOTARY_PROFILE="$2"; shift 2 ;;
    --debug) CARGO_PROFILE="debug"; shift ;;
    --skip-rust) SKIP_RUST=1; shift ;;
    --bump-extension-version) BUMP_EXT=1; shift ;;
    --install) DO_INSTALL=1; shift ;;
    --notarize) DO_NOTARIZE=1; shift ;;
    --helper-only) HELPER_ONLY=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage; exit 2 ;;
  esac
done

if [[ "$HELPER_ONLY" -eq 1 ]]; then
  OUT_DIR="${REPO_ROOT}/target/macos"
  mkdir -p "$OUT_DIR"
  echo "==> Building standalone Swift helper: ${OUT_DIR}/nadir-mac-capture"
  swiftc -O \
    -target "${ARCH}-apple-macosx14.0" \
    -framework AVFoundation \
    -framework CoreMedia \
    -framework CoreMediaIO \
    -framework CoreVideo \
    -framework VideoToolbox \
    -framework Foundation \
    "${MACOS_DIR}"/NadirMacCapture/*.swift \
    -o "${OUT_DIR}/nadir-mac-capture"
  echo "==> Built ${OUT_DIR}/nadir-mac-capture"
  exit 0
fi

# Clean up any leftover .cstemp files from interrupted previous codesign runs.
if [[ -d "$BUILD_DIR" ]]; then
  find "$BUILD_DIR" -name "*.cstemp" -print -delete || true
fi

# Compute extension CFBundleVersion without mutating .extension_build_number until xcodebuild succeeds.
if [[ -f "$EXT_BUILD_FILE" ]]; then
  EXT_BUILD_NUM="$(cat "$EXT_BUILD_FILE" | tr -d '[:space:]')"
else
  EXT_BUILD_NUM="1"
fi
if [[ "$BUMP_EXT" -eq 1 ]]; then
  EXT_BUILD_NUM="$((EXT_BUILD_NUM + 1))"
fi

# Check whether DEVELOPMENT_TEAM is already set in gitignored Local.xcconfig when --team is omitted.
HAS_LOCAL_TEAM=0
if [[ -f "$LOCAL_XCCONFIG" ]] && grep -qE '^[[:space:]]*DEVELOPMENT_TEAM[[:space:]]*=' "$LOCAL_XCCONFIG"; then
  HAS_LOCAL_TEAM=1
fi

if [[ "$MODE" == "release" ]]; then
  if [[ -z "$TEAM_ID" && "$HAS_LOCAL_TEAM" -eq 0 ]]; then
    echo "error: --mode release requires --team <TEAM_ID> (or DEVELOPMENT_TEAM in Local.xcconfig)" >&2
    exit 2
  fi
  if [[ -z "$SIGN_IDENTITY" ]]; then
    echo "error: --mode release requires --sign-identity \"Developer ID Application: ...\"" >&2
    exit 2
  fi
  if [[ -z "$APP_PROFILE" ]]; then
    echo "error: --mode release requires --app-profile <SPEC> for com.apple.developer.system-extension.install" >&2
    exit 2
  fi
elif [[ "$MODE" != "dev" ]]; then
  echo "error: unsupported --mode ${MODE} (expected dev or release)" >&2
  exit 2
fi

if [[ "$SKIP_RUST" -eq 0 ]]; then
  echo "==> Building Rust nadir-app (${CARGO_PROFILE})"
  if [[ "$CARGO_PROFILE" == "release" ]]; then
    cargo build --manifest-path "${REPO_ROOT}/Cargo.toml" --release -p nadir-app
  else
    cargo build --manifest-path "${REPO_ROOT}/Cargo.toml" -p nadir-app
  fi
fi

RUST_BIN="${REPO_ROOT}/target/${CARGO_PROFILE}/nadir"
if [[ ! -x "$RUST_BIN" ]]; then
  echo "error: expected Rust binary at ${RUST_BIN}" >&2
  exit 1
fi

XCODE_CONFIG="Release"
if [[ "$CARGO_PROFILE" == "debug" ]]; then
  XCODE_CONFIG="Debug"
fi

# Remove stale assembled bundle before rebuilding so refreshed provisioning profiles always re-sign cleanly.
rm -rf "${BUILD_DIR}/Build/Products/${XCODE_CONFIG}/Nadir.app"

XCODE_ARGS=(
  -project "${MACOS_DIR}/Nadir.xcodeproj"
  -scheme Nadir
  -configuration "$XCODE_CONFIG"
  -derivedDataPath "$BUILD_DIR"
  -arch "$ARCH"
  "NADIR_RUST_BIN=${RUST_BIN}"
  "NADIR_EXTENSION_BUILD_NUMBER=${EXT_BUILD_NUM}"
)

if [[ -n "$TEAM_ID" ]]; then
  XCODE_ARGS+=("DEVELOPMENT_TEAM=${TEAM_ID}")
fi
if [[ -n "$BUNDLE_ID" ]]; then
  XCODE_ARGS+=("NADIR_APP_BUNDLE_ID=${BUNDLE_ID}")
fi

if [[ "$MODE" == "dev" ]]; then
  echo "==> Building Nadir.app (mode=dev, automatic Apple Development signing, ext build ${EXT_BUILD_NUM})"
  XCODE_ARGS+=(-allowProvisioningUpdates "CODE_SIGN_STYLE=Automatic" "NADIR_RELEASE_SIGN=0")
else
  echo "==> Building Nadir.app (mode=release, Developer ID signing, ext build ${EXT_BUILD_NUM})"
  XCODE_ARGS+=(
    "CODE_SIGN_STYLE=Manual"
    "CODE_SIGN_IDENTITY=${SIGN_IDENTITY}"
    "NADIR_APP_PROFILE=${APP_PROFILE}"
    "NADIR_EXT_PROFILE=${EXT_PROFILE}"
    "NADIR_RELEASE_SIGN=1"
    "OTHER_CODE_SIGN_FLAGS=--timestamp"
  )
fi

xcodebuild "${XCODE_ARGS[@]}" build

echo "$EXT_BUILD_NUM" > "$EXT_BUILD_FILE"

APP_PATH="${BUILD_DIR}/Build/Products/${XCODE_CONFIG}/Nadir.app"
if [[ ! -d "$APP_PATH" ]]; then
  echo "error: Nadir.app was not produced at ${APP_PATH}" >&2
  exit 1
fi

echo "==> Verifying code signature (deep + strict)"
codesign --verify --deep --strict --verbose=2 "$APP_PATH"

echo "==> Checking bundled system extension and entitlements"
ls -la "${APP_PATH}/Contents/Library/SystemExtensions/"
codesign -d --entitlements :- "$APP_PATH" 2>/dev/null | grep -E "system-extension|device.camera" || true
codesign -d --entitlements :- "${APP_PATH}/Contents/Library/SystemExtensions/"*.systemextension 2>/dev/null | grep -E "app-sandbox|application-groups" || true

if [[ "$DO_NOTARIZE" -eq 1 ]]; then
  if [[ -z "$NOTARY_PROFILE" ]]; then
    echo "error: --notarize requires --notary-profile <keychain-profile>" >&2
    exit 2
  fi
  ZIP_PATH="${BUILD_DIR}/Nadir-notarize.zip"
  rm -f "$ZIP_PATH"
  echo "==> Archiving Nadir.app for notarization"
  ditto -c -k --keepParent "$APP_PATH" "$ZIP_PATH"
  echo "==> Submitting to Apple notarytool (profile=${NOTARY_PROFILE})"
  xcrun notarytool submit "$ZIP_PATH" --keychain-profile "$NOTARY_PROFILE" --wait
  echo "==> Stapling notarization ticket to Nadir.app"
  xcrun stapler staple "$APP_PATH"
  xcrun stapler validate "$APP_PATH"
  rm -f "$ZIP_PATH"
fi

if [[ "$DO_INSTALL" -eq 1 ]]; then
  echo "==> Installing verified Nadir.app to /Applications/Nadir.app"
  rm -rf "/Applications/Nadir.app"
  ditto "$APP_PATH" "/Applications/Nadir.app"
  codesign --verify --deep --strict "/Applications/Nadir.app"
  echo "==> Installed /Applications/Nadir.app"
else
  echo "==> Built verified bundle at: ${APP_PATH}"
fi
