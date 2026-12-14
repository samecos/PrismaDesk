# Builds the PrismaDesk desktop client for Windows x86-64.
#
#   .\scripts\build-desktop-client.ps1           # release build
#   .\scripts\build-desktop-client.ps1 -Debug    # debug build
#
# The client does not need ffmpeg: Windows encodes and decodes with Media Foundation (and
# NVENC when the GPU has it), macOS with VideoToolbox. ffmpeg is only the last-resort fallback.

param([switch]$Debug)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    if ($Debug) {
        $dirName = 'debug'
    }
    else {
        $dirName = 'release'
    }

    # cargo prints warnings on stderr; do not let PowerShell turn them into terminating errors.
    $ErrorActionPreference = 'Continue'
    if ($Debug) {
        & cargo build -p prismadesk-desktop --target x86_64-pc-windows-msvc
    }
    else {
        & cargo build -p prismadesk-desktop --target x86_64-pc-windows-msvc --release
    }
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build failed with exit code $LASTEXITCODE"
    }
    $ErrorActionPreference = 'Stop'

    $exe = Join-Path $root "target\x86_64-pc-windows-msvc\$dirName\prismadesk-desktop.exe"
    if (-not (Test-Path $exe)) {
        throw "expected binary not found: $exe"
    }
    Write-Host "[OK] $exe"
}
finally {
    Pop-Location
}
