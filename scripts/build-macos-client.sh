#!/usr/bin/env bash
# Builds the Flutter-side native pieces of PrismaDesk for macOS (Apple Silicon):
#
#   1. libprismadesk_client_core.dylib — the C ABI exported by crates/client-core/src/ffi.rs
#      (declared in crates/client-core/include/prismadesk_client.h).
#   2. PrismaChroma444.metallib — an optional precompiled Metal shader library. When the Metal
#      compiler is not part of the installed Xcode Command Line Tools the step is skipped and
#      the client compiles the shader source at runtime instead.
#
# This script builds neither the desktop client (see build-desktop-client-macos.sh) nor the
# Flutter application.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# Prepend the usual Homebrew and rustup locations so cargo is found in a non-login shell.
export PATH="/opt/homebrew/opt/rustup/bin:${HOME}/.cargo/bin:${PATH}"

echo "=== Building PrismaDesk Rust Client Core (macOS Apple Silicon / Universal) ==="
cd "${ROOT_DIR}"
cargo build --release -p prismadesk-client-core

DYLIB_PATH="${ROOT_DIR}/target/release/libprismadesk_client_core.dylib"
echo "[OK] Built C-FFI dynamic library: ${DYLIB_PATH}"

SHADER_SRC="${ROOT_DIR}/native-render/apple-metal/PrismaChroma444.metal"
SHADER_OUT="${ROOT_DIR}/target/release/PrismaChroma444.metallib"

# Compile the shader ahead of time only when both the source and the Metal compiler are present.
if [[ -f "${SHADER_SRC}" ]] && xcrun -sdk macosx --find metal >/dev/null 2>&1; then
    echo "=== Compiling Apple Metal 4:4:4 & Dual-NV12 Shader Library ==="
    AIR_TMP="${ROOT_DIR}/target/release/PrismaChroma444.air"
    xcrun -sdk macosx metal -c "${SHADER_SRC}" -o "${AIR_TMP}"
    xcrun -sdk macosx metallib "${AIR_TMP}" -o "${SHADER_OUT}"
    rm -f "${AIR_TMP}"
    echo "[OK] Compiled Metal library: ${SHADER_OUT}"
else
    echo "[Skip] Metal toolchain not active in Xcode CLI tools; runtime shader source compilation will be used."
fi

echo "=== Done ==="
