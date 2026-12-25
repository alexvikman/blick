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

# Generate a clean 1024x1024 macOS app icon (slate squircle + dual display frame & lens)
TMP_ICON_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_ICON_DIR"' EXIT

BASE_PNG="$TMP_ICON_DIR/icon_1024.png"
python3 - "$BASE_PNG" <<'PY'
import math, struct, sys, zlib

out_path = sys.argv[1]
size = 1024
buf = bytearray(size * size * 4)

def clamp(v, lo=0.0, hi=1.0):
    return lo if v < lo else (hi if v > hi else v)

def smoothstep(e0, e1, x):
    t = clamp((x - e0) / (e1 - e0))
    return t * t * (3.0 - 2.0 * t)

def sd_round_rect(px, py, cx, cy, hw, hh, r):
    dx = abs(px - cx) - (hw - r)
    dy = abs(py - cy) - (hh - r)
    return math.hypot(max(dx, 0.0), max(dy, 0.0)) + min(max(dx, dy), 0.0) - r

half = size / 2.0
r_box = half - 100.0
corner = 185.0

for y in range(size):
    row_off = y * size * 4
    for x in range(size):
        sd = sd_round_rect(x + 0.5, y + 0.5, half, half, r_box, r_box, corner)
        if sd > 1.5:
            continue
        alpha = clamp(0.5 - sd / 1.5)

        ty = (y - 100.0) / (size - 200.0)
        br = 12.0 + 12.0 * (1.0 - clamp(ty))
        bg = 15.0 + 16.0 * (1.0 - clamp(ty))
        bb = 22.0 + 24.0 * (1.0 - clamp(ty))

        # Subtle cool cobalt ambient glow
        gx = (x - 512.0) / 420.0
        gy = (y - 440.0) / 420.0
        glow = max(0.0, 1.0 - math.hypot(gx, gy)) ** 2.0
        br += 16.0 * glow
        bg += 46.0 * glow
        bb += 92.0 * glow

        # Inner 1px specular rim
        rim = smoothstep(-6.0, -1.5, sd) * (1.0 - smoothstep(-1.5, 0.5, sd))
        br += 60.0 * rim
        bg += 74.0 * rim
        bb += 96.0 * rim

        # Display bezel outline
        d_frame = abs(sd_round_rect(x + 0.5, y + 0.5, 512.0, 480.0, 260.0, 185.0, 44.0)) - 18.0
        frame_a = smoothstep(2.0, -2.0, d_frame)
        if frame_a > 0.0:
            br = br * (1.0 - frame_a) + 88.0 * frame_a
            bg = bg * (1.0 - frame_a) + 166.0 * frame_a
            bb = bb * (1.0 - frame_a) + 255.0 * frame_a

        # Stand pill beneath display
        d_stand = sd_round_rect(x + 0.5, y + 0.5, 512.0, 725.0, 96.0, 16.0, 14.0)
        stand_a = smoothstep(2.0, -2.0, d_stand)
        if stand_a > 0.0:
            br = br * (1.0 - stand_a) + 148.0 * stand_a
            bg = bg * (1.0 - stand_a) + 163.0 * stand_a
            bb = bb * (1.0 - stand_a) + 184.0 * stand_a

        # Glowing remote focus lens center
        d_dot = math.hypot(x + 0.5 - 512.0, y + 0.5 - 480.0) - 52.0
        dot_a = smoothstep(2.0, -2.0, d_dot)
        if dot_a > 0.0:
            br = br * (1.0 - dot_a) + 52.0 * dot_a
            bg = bg * (1.0 - dot_a) + 211.0 * dot_a
            bb = bb * (1.0 - dot_a) + 153.0 * dot_a

        idx = row_off + x * 4
        buf[idx] = int(clamp(br / 255.0) * 255.0)
        buf[idx + 1] = int(clamp(bg / 255.0) * 255.0)
        buf[idx + 2] = int(clamp(bb / 255.0) * 255.0)
        buf[idx + 3] = int(alpha * 255.0)

def chunk(tag, data):
    return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xffffffff)

raw_rows = bytearray()
stride = size * 4
for y in range(size):
    raw_rows.append(0)
    raw_rows.extend(buf[y * stride:(y + 1) * stride])

ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(bytes(raw_rows), 6)) + chunk(b"IEND", b"")
with open(out_path, "wb") as f:
    f.write(png)
PY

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
