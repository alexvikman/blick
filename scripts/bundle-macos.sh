#!/usr/bin/env bash
set -euo pipefail

# Build a native macOS Blick.app bundle with icon, Info.plist, and blick:// URL scheme.
#
# Usage:
#   ./scripts/bundle-macos.sh                            # Release build -> dist/Blick.app
#   ./scripts/bundle-macos.sh --debug                    # Debug build   -> dist/Blick.app
#   ./scripts/bundle-macos.sh --dmg dist/Blick.dmg       # Also create drag-to-Applications DMG
#   ./scripts/bundle-macos.sh --install                  # Release build + install to /Applications/Blick.app

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PROFILE="release"
INSTALL=0
DMG_OUT=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --debug) PROFILE="debug"; shift ;;
        --release) PROFILE="release"; shift ;;
        --install) INSTALL=1; shift ;;
        --dmg)
            DMG_OUT="${2:-}"
            if [[ -z "$DMG_OUT" ]]; then
                echo "Missing output path after --dmg" >&2
                exit 2
            fi
            shift 2 ;;
        -h|--help)
            sed -n '3,10p' "$0"
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 2
            ;;
    esac
done

VERSION="$(awk -F'"' '/^version *= *"/ { print $2; exit }' "$ROOT_DIR/Cargo.toml")"
VERSION="${VERSION:-0.1.0}"

CARGO_FEATURES=()
if ! xcrun -sdk macosx metal -v >/dev/null 2>&1; then
    echo "==> Metal Toolchain CLI not available; enabling blick-app/runtime-shaders"
    CARGO_FEATURES=(--features "blick-app/runtime-shaders")
fi

echo "==> Building blick-app ($PROFILE, v$VERSION)..."
if [[ "$PROFILE" == "release" ]]; then
    cargo build --locked --release -p blick-app ${CARGO_FEATURES[@]+"${CARGO_FEATURES[@]}"} --manifest-path "$ROOT_DIR/Cargo.toml"
    BIN_PATH="$ROOT_DIR/target/release/blick-app"
else
    cargo build --locked -p blick-app ${CARGO_FEATURES[@]+"${CARGO_FEATURES[@]}"} --manifest-path "$ROOT_DIR/Cargo.toml"
    BIN_PATH="$ROOT_DIR/target/debug/blick-app"
fi

DIST_DIR="$ROOT_DIR/dist"
APP_DIR="$DIST_DIR/Blick.app"
CONTENTS_DIR="$APP_DIR/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
RESOURCES_DIR="$CONTENTS_DIR/Resources"

rm -rf "$APP_DIR"
mkdir -p "$MACOS_DIR" "$RESOURCES_DIR"
cp "$BIN_PATH" "$MACOS_DIR/blick-app"
chmod +x "$MACOS_DIR/blick-app"

# Build Blick.icns from the master 1024x1024 transparent PNG in assets/icon.png
TMP_ICON_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_ICON_DIR"' EXIT

BASE_PNG="$ROOT_DIR/assets/icon.png"
if [[ ! -f "$BASE_PNG" ]]; then
    echo "Missing master app icon: $BASE_PNG" >&2
    exit 1
fi

ICONSET="$TMP_ICON_DIR/Blick.iconset"
mkdir -p "$ICONSET"
for sz in 16 32 128 256 512; do
    sips -z "$sz" "$sz" "$BASE_PNG" --out "$ICONSET/icon_${sz}x${sz}.png" >/dev/null
    sz2=$((sz * 2))
    sips -z "$sz2" "$sz2" "$BASE_PNG" --out "$ICONSET/icon_${sz}x${sz}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$RESOURCES_DIR/Blick.icns"

NIGHTLY_PLIST_BLOCK=""
if [[ -n "${BLICK_NIGHTLY_COMMIT:-}" ]]; then
    NIGHTLY_PLIST_BLOCK="    <key>BlickNightlyCommit</key>
    <string>${BLICK_NIGHTLY_COMMIT}</string>"
fi

cat > "$CONTENTS_DIR/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>Blick</string>
    <key>CFBundleExecutable</key>
    <string>blick-app</string>
    <key>CFBundleIconFile</key>
    <string>Blick</string>
    <key>CFBundleIdentifier</key>
    <string>io.github.alexvikman.blick</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Blick</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
${NIGHTLY_PLIST_BLOCK}
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.utilities</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
    <key>NSLocalNetworkUsageDescription</key>
    <string>Blick discovers nearby Macs advertising Apple Remote Desktop and Screen Sharing on your local network.</string>
    <key>NSBonjourServices</key>
    <array>
        <string>_rfb._tcp</string>
        <string>_device-info._tcp</string>
    </array>
    <key>CFBundleURLTypes</key>
    <array>
        <dict>
            <key>CFBundleURLName</key>
            <string>Blick Remote Desktop URL</string>
            <key>CFBundleURLSchemes</key>
            <array>
                <string>blick</string>
            </array>
        </dict>
    </array>
</dict>
</plist>
PLIST

plutil -lint "$CONTENTS_DIR/Info.plist"

ENTITLEMENTS="$ROOT_DIR/assets/entitlements.plist"
plutil -lint "$ENTITLEMENTS"
xattr -cr "$APP_DIR"

echo "==> Ad-hoc code-signing Blick.app with Hardened Runtime..."
codesign --force --deep --options runtime \
    --entitlements "$ENTITLEMENTS" \
    --sign - \
    "$APP_DIR"
codesign --verify --deep --strict --verbose=2 "$APP_DIR"

echo "==> Built macOS bundle: $APP_DIR"

if [[ -n "$DMG_OUT" ]]; then
    echo "==> Creating macOS installer DMG: $DMG_OUT..."
    mkdir -p "$(dirname "$DMG_OUT")"
    DMG_STAGE="$TMP_ICON_DIR/dmg-stage"
    rm -rf "$DMG_STAGE"
    mkdir -p "$DMG_STAGE"
    ditto "$APP_DIR" "$DMG_STAGE/Blick.app"
    ln -s /Applications "$DMG_STAGE/Applications"

    attempt=1
    while true; do
        if hdiutil create -volname "Blick" -srcfolder "$DMG_STAGE" -fs HFS+ -format UDZO -ov "$DMG_OUT"; then
            break
        fi
        if [[ "$attempt" -ge 5 ]]; then
            echo "bundle-macos: hdiutil create failed after $attempt attempts" >&2
            exit 1
        fi
        echo "bundle-macos: hdiutil create failed (attempt $attempt), retrying..." >&2
        rm -f "$DMG_OUT"
        attempt=$((attempt + 1))
        sleep 5
    done
    echo "==> Built macOS installer DMG: $DMG_OUT"
fi

if [[ "$INSTALL" -eq 1 ]]; then
    echo "==> Installing to /Applications/Blick.app..."
    rm -rf /Applications/Blick.app
    cp -R "$APP_DIR" /Applications/Blick.app
    /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f /Applications/Blick.app || true
    mkdir -p "$HOME/.local/bin"
    ln -sf /Applications/Blick.app/Contents/MacOS/blick-app "$HOME/.local/bin/blick"
    echo "==> Installed /Applications/Blick.app and CLI symlink ~/.local/bin/blick"
fi
