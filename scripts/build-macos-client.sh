#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export PATH="/opt/homebrew/opt/rustup/bin:${HOME}/.cargo/bin:${PATH}"

echo "=== Building PrismaDesk Rust Client Core (macOS Apple Silicon / Universal) ==="
cd "${ROOT_DIR}"
cargo build --release -p prismadesk-client-core

DYLIB_PATH="${ROOT_DIR}/target/release/libprismadesk_client_core.dylib"
echo "[OK] Built C-FFI dynamic library: ${DYLIB_PATH}"

SHADER_SRC="${ROOT_DIR}/native-render/apple-metal/PrismaChroma444.metal"
SHADER_OUT="${ROOT_DIR}/target/release/PrismaChroma444.metallib"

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
