#!/usr/bin/env bash
# Builds the PrismaDesk desktop client for macOS (Apple Silicon) and packages PrismaDesk.app.
#
# Run this on a Mac with the Rust toolchain and Xcode Command Line Tools; the Apple SDK and
# the system frameworks (ScreenCaptureKit, VideoToolbox, Metal, CoreGraphics) only exist there.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export PATH="/opt/homebrew/opt/rustup/bin:/opt/homebrew/bin:${HOME}/.cargo/bin:${PATH}"
cd "${ROOT_DIR}"

rustup target add aarch64-apple-darwin >/dev/null 2>&1 || true
cargo build --release -p prismadesk-desktop --target aarch64-apple-darwin

BIN="${ROOT_DIR}/target/aarch64-apple-darwin/release/prismadesk-desktop"
codesign --force --sign - "${BIN}"
echo "[OK] ${BIN}"

APP_DIR="${ROOT_DIR}/target/aarch64-apple-darwin/release/PrismaDesk.app"
mkdir -p "${APP_DIR}/Contents/MacOS" "${APP_DIR}/Contents/Resources"
cp "${BIN}" "${APP_DIR}/Contents/MacOS/prismadesk-desktop"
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
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
    <key>NSScreenCaptureUsageDescription</key>
    <string>PrismaDesk 需要屏幕录制权限以向远端控制设备传输本机画面。</string>
</dict>
</plist>
PLIST
codesign --force --deep --sign - "${APP_DIR}"
echo "[OK] ${APP_DIR}"
