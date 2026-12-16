<#
.SYNOPSIS
Builds and runs the offline user-mode tests for the PrismaDesk IDD driver.

.DESCRIPTION
Compiles tests\DriverTests.cpp with ControlPipe.cpp and RenderDevice.cpp using cl.exe
(C++17, /W4 /WX) into out\tests\DriverTests.exe and runs it. The default run covers the frame
pump and control pipe tests. With -Gpu it also runs the three device modes: --gpu checks
shared device reuse and retirement, while --independent and --pooled measure memory for four
outputs in fresh processes.

Build user-mode tests in isolation. No WDF, desktop capture, driver install or topology
changes. Only files under drivers\prismadesk-idd\out\tests are created or replaced; no driver
is signed or installed, no desktop is captured and display topology or modes are not changed.
No Administrator rights are required.

.PARAMETER Gpu
Also runs the device tests (--gpu, --independent, --pooled). These require a working D3D11
adapter; the memory measurements also require the adapter to expose IDXGIAdapter3 (DXGI 1.4).

.EXAMPLE
.\drivers\prismadesk-idd\scripts\test-driver.ps1

Builds and runs the default frame pump and control pipe tests.

.EXAMPLE
.\drivers\prismadesk-idd\scripts\test-driver.ps1 -Gpu

Also runs the D3D11 device reuse and memory measurement modes.

.NOTES
Requires MSVC x64 build tools (Visual Studio with the C++ x64 toolset) and the Windows SDK.
If cl.exe is not already available, the script locates Visual Studio through vswhere and
loads its developer environment.
#>
[CmdletBinding()]
param([switch]$Gpu)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$out = Join-Path $root 'out\tests'
New-Item -ItemType Directory -Force -Path $out | Out-Null
# Enter the x64 MSVC developer environment when cl.exe is not already set up for x64.
if (-not (Get-Command cl.exe -ErrorAction SilentlyContinue) -or $env:VSCMD_ARG_TGT_ARCH -ne 'x64') {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vs = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if (-not $vs) { throw 'MSVC x64 build tools not found' }
    Import-Module (Join-Path $vs 'Common7\Tools\Microsoft.VisualStudio.DevShell.dll') -Force
    Enter-VsDevShell -VsInstallPath $vs -SkipAutomaticLocation -DevCmdArguments '-arch=amd64 -host_arch=amd64' | Out-Null
}

# Build inside out\tests so cl.exe writes its intermediate .obj files there.
Push-Location $out
try {
    $sources = @("$root\tests\DriverTests.cpp", "$root\ControlPipe.cpp", "$root\RenderDevice.cpp")
    & cl.exe /nologo /std:c++17 /EHsc /O2 /W4 /WX /MT /DNOMINMAX "/I$root" @sources /Fe:DriverTests.exe /link d3d11.lib dxgi.lib advapi32.lib psapi.lib
    if ($LASTEXITCODE -ne 0) { throw 'Failed to compile driver tests' }
    & .\DriverTests.exe
    if ($LASTEXITCODE -ne 0) { throw "Driver tests failed ($LASTEXITCODE)" }
    if ($Gpu) {
        # Each device mode runs in its own process so memory measurements start clean.
        foreach ($mode in @('--gpu', '--independent', '--pooled')) {
            & .\DriverTests.exe $mode
            if ($LASTEXITCODE -ne 0) { throw "Device test $mode failed ($LASTEXITCODE)" }
        }
    }
    Write-Host 'Driver tests passed'
}
finally {
    Pop-Location
}
