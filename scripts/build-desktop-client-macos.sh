#!/usr/bin/env bash
# Builds the PrismaDesk desktop client for macOS (Apple Silicon).
#
# Run this on a Mac with the Rust toolchain and Xcode Command Line Tools; the Apple SDK and
# the system frameworks (ScreenCaptureKit, VideoToolbox, CoreGraphics) only exist there.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export PATH="/opt/homebrew/bin:${HOME}/.cargo/bin:${PATH}"
cd "${ROOT_DIR}"

rustup target add aarch64-apple-darwin >/dev/null 2>&1 || true
cargo build --release -p prismadesk-desktop --target aarch64-apple-darwin

BIN="${ROOT_DIR}/target/aarch64-apple-darwin/release/prismadesk-desktop"
# Apple Silicon only runs signed binaries; an ad-hoc signature is enough for local use.
codesign --force --sign - "${BIN}"
echo "[OK] ${BIN}"
