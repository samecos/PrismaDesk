#!/usr/bin/env bash
# Builds the PrismaDesk desktop client for macOS (Apple Silicon) and packages PrismaDesk.app.
#
# Run this on a Mac with the Rust toolchain and Xcode Command Line Tools; the Apple SDK and
# the system frameworks (ScreenCaptureKit, VideoToolbox, Metal, CoreGraphics) only exist there.
#
# The result is ad-hoc signed (`codesign --sign -`): there is no Developer ID identity and no
# notarization. Info.plist declares LSMinimumSystemVersion 13.0 and carries
# NSScreenCaptureUsageDescription, because a Mac acting as the controlled machine has to be
# granted Screen Recording permission.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export PATH="/opt/homebrew/opt/rustup/bin:/opt/homebrew/bin:${HOME}/.cargo/bin:${PATH}"
# Keep the linker deployment target aligned with LSMinimumSystemVersion in Info.plist.
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-13.0}"
cd "${ROOT_DIR}"

# Best effort: the target is usually installed already, and a failure here is not fatal.
rustup target add aarch64-apple-darwin >/dev/null 2>&1 || true
cargo build --locked --release -p prismadesk-desktop --target aarch64-apple-darwin

BIN="${ROOT_DIR}/target/aarch64-apple-darwin/release/prismadesk-desktop"
# Ad-hoc sign the bare binary before it is copied into the bundle.
codesign --force --sign - "${BIN}"
echo "[OK] ${BIN}"

APP_DIR="${ROOT_DIR}/target/aarch64-apple-darwin/release/PrismaDesk.app"
rm -rf "${APP_DIR}"
mkdir -p "${APP_DIR}/Contents/MacOS" "${APP_DIR}/Contents/Resources"
cp "${BIN}" "${APP_DIR}/Contents/MacOS/prismadesk-desktop"
# Bundle license and README before codesign so they are sealed inside the signature.
cp "${ROOT_DIR}/LICENSE" "${APP_DIR}/Contents/Resources/LICENSE"
cp "${ROOT_DIR}/README.md" "${APP_DIR}/Contents/Resources/README.md"
cat > "${APP_DIR}/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>zh_CN</string>
    <key>CFBundleDisplayName</key>
    <string>PrismaDesk</string>
    <key>CFBundleExecutable</key>
    <string>prismadesk-desktop</string>
    <key>CFBundleIdentifier</key>
    <string>com.prismadesk.desktop</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>PrismaDesk</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>0.1.0</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSPrefersDisplaySafeAreaCompatibilityMode</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
    <key>NSScreenCaptureUsageDescription</key>
    <string>PrismaDesk 需要屏幕录制权限以向远端控制设备传输本机画面。</string>
</dict>
</plist>
PLIST
# Sign the finished bundle, including the nested executable.
codesign --force --deep --sign - "${APP_DIR}"
echo "[OK] ${APP_DIR}"
