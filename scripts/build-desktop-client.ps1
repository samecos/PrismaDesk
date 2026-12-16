<#
.SYNOPSIS
    Builds the PrismaDesk desktop client for Windows x86-64.

.DESCRIPTION
    Runs `cargo build -p prismadesk-desktop --target x86_64-pc-windows-msvc` from the
    repository root and verifies that the expected executable was produced.

    The client does not need ffmpeg: Windows encodes and decodes with Media Foundation (and
    NVENC when the GPU has it), macOS with VideoToolbox. ffmpeg is only the last-resort fallback.

.PARAMETER Debug
    Builds the debug profile instead of release; the executable is then expected under
    target\x86_64-pc-windows-msvc\debug\.

.EXAMPLE
    .\scripts\build-desktop-client.ps1
    Builds the release executable.

.EXAMPLE
    .\scripts\build-desktop-client.ps1 -Debug
    Builds the debug executable.

.OUTPUTS
    Prints "[OK] <path>" on success. Throws on a non-zero cargo exit code or a missing binary.

.NOTES
    Requires the Rust MSVC toolchain, the C++ build tools and the Windows SDK. The pinned
    egui 0.38 and parking_lot 0.13 need Rust 1.95 or newer.
#>

param([switch]$Debug)

$ErrorActionPreference = 'Stop'
# Run cargo from the repository root so the workspace manifest is used.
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
