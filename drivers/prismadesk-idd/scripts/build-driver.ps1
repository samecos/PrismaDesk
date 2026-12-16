<#
.SYNOPSIS
Builds the PrismaDesk IDD driver with MSBuild + WDK and stages PrismaDeskIddDriver.dll/.inf.

.DESCRIPTION
Rebuilds PrismaDeskIddDriver.vcxproj for x64 in the selected configuration, then recreates
the staging directory and copies PrismaDeskIddDriver.dll and PrismaDeskIddDriver.inf into
it for signing.

This script only writes build output under drivers\prismadesk-idd\out (or -StagingDir); it
does not install or sign the driver, modify the driver store or certificate stores, change
test signing or alter display topology, and it does not require Administrator rights. An
existing staging directory is deleted and recreated.

Requires Visual Studio with the C++ driver toolset (MSBuild) and Windows Driver Kit
10.0.26100 providing um\iddcx\*\IddCx.h.

.PARAMETER Configuration
Build configuration to compile, Debug or Release. Defaults to Release.

.PARAMETER StagingDir
Directory that receives the staged PrismaDeskIddDriver.dll and PrismaDeskIddDriver.inf.
Relative paths are resolved against the current directory. Defaults to
drivers\prismadesk-idd\out\staging.

.EXAMPLE
.\drivers\prismadesk-idd\scripts\build-driver.ps1

Builds Release and stages the driver package in out\staging.

.EXAMPLE
.\drivers\prismadesk-idd\scripts\build-driver.ps1 -Configuration Debug

Builds Debug and stages the driver package in out\staging.

.NOTES
Does not sign the package; run sign-driver.ps1 afterwards. No Administrator rights required.
#>

[CmdletBinding()]
param(
    [ValidateSet('Debug', 'Release')]
    [string]$Configuration = 'Release',
    [string]$StagingDir = ''
)

$ErrorActionPreference = 'Stop'

$driverDir = Split-Path -Parent $PSScriptRoot
$project = Join-Path $driverDir 'PrismaDeskIddDriver.vcxproj'
$infSource = Join-Path $driverDir 'PrismaDeskIddDriver.inf'

if ([string]::IsNullOrWhiteSpace($StagingDir)) {
    $StagingDir = Join-Path $driverDir 'out\staging'
}
elseif (-not [System.IO.Path]::IsPathRooted($StagingDir)) {
    $StagingDir = Join-Path (Get-Location) $StagingDir
}
$StagingDir = [System.IO.Path]::GetFullPath($StagingDir)

function Find-WdkIddCxHeader {
    $roots = @(
        (Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\Include'),
        (Join-Path $env:ProgramFiles 'Windows Kits\10\Include')
    )
    foreach ($root in $roots) {
        if (-not (Test-Path $root)) {
            continue
        }
        # Sort descending by full path to prefer the newest installed Windows Kits version.
        $found = @(Get-ChildItem -Path (Join-Path $root '*\um\iddcx\*\IddCx.h') -File -ErrorAction SilentlyContinue |
            Sort-Object FullName -Descending | Select-Object -First 1)
        if ($found.Count -gt 0) {
            return $found[0].FullName
        }
    }
    return $null
}

function Find-MSBuild {
    $cmd = Get-Command msbuild.exe -ErrorAction SilentlyContinue
    if ($cmd) {
        return $cmd.Source
    }

    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path $vswhere) {
        $installPath = & $vswhere -latest -products * -requires Microsoft.Component.MSBuild -property installationPath
        if ($LASTEXITCODE -eq 0 -and -not [string]::IsNullOrWhiteSpace($installPath)) {
            $candidates = @(
                (Join-Path $installPath 'MSBuild\Current\Bin\amd64\MSBuild.exe'),
                (Join-Path $installPath 'MSBuild\Current\Bin\MSBuild.exe')
            )
            foreach ($candidate in $candidates) {
                if (Test-Path $candidate) {
                    return $candidate
                }
            }
        }
    }

    $patterns = @(
        (Join-Path $env:ProgramFiles 'Microsoft Visual Studio\*\*\MSBuild\Current\Bin\amd64\MSBuild.exe'),
        (Join-Path $env:ProgramFiles 'Microsoft Visual Studio\*\*\MSBuild\Current\Bin\MSBuild.exe'),
        (Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\*\*\MSBuild\Current\Bin\amd64\MSBuild.exe'),
        (Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\*\*\MSBuild\Current\Bin\MSBuild.exe')
    )
    foreach ($pattern in $patterns) {
        $found = @(Get-ChildItem -Path $pattern -File -ErrorAction SilentlyContinue | Select-Object -First 1)
        if ($found.Count -gt 0) {
            return $found[0].FullName
        }
    }
    return $null
}

function Find-VsDevShell {
    $installs = @()
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path $vswhere) {
        $installPath = & $vswhere -latest -products * -property installationPath
        if ($LASTEXITCODE -eq 0 -and -not [string]::IsNullOrWhiteSpace($installPath)) {
            $installs += $installPath
        }
    }

    $patterns = @(
        (Join-Path $env:ProgramFiles 'Microsoft Visual Studio\*\*'),
        (Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\*\*')
    )
    foreach ($pattern in $patterns) {
        foreach ($item in @(Get-ChildItem -Path $pattern -Directory -ErrorAction SilentlyContinue)) {
            $installs += $item.FullName
        }
    }

    foreach ($install in ($installs | Select-Object -Unique)) {
        $module = Join-Path $install 'Common7\Tools\Microsoft.VisualStudio.DevShell.dll'
        if (Test-Path $module) {
            return @{ InstallPath = $install; Module = $module }
        }
    }
    return $null
}

if (-not (Test-Path $project)) {
    throw "project not found: $project"
}
if (-not (Find-WdkIddCxHeader)) {
    throw 'WDK 10.0.26100 (IddCx.h) not found. Install Windows Driver Kit via Visual Studio Installer or: winget install Microsoft.WindowsWDK.10.0.26100'
}
$msbuild = Find-MSBuild
if (-not $msbuild) {
    throw 'MSBuild not found. Install Visual Studio with the C++ driver workload.'
}

# Load the Visual Studio x64 environment when available so MSBuild sees the driver toolset.
$devShell = Find-VsDevShell
if ($devShell) {
    Write-Host "[1/2] Loading Visual Studio dev environment ($($devShell.InstallPath))"
    Import-Module $devShell.Module -Force
    Enter-VsDevShell -VsInstallPath $devShell.InstallPath -SkipAutomaticLocation -DevCmdArguments '-arch=amd64 -host_arch=amd64' | Out-Null
}

# Remember the start time so the DLL search below ignores output from earlier builds.
$buildStart = Get-Date
Write-Host "[1/2] Building $Configuration|x64..."
& $msbuild $project /nologo /t:Rebuild "/p:Configuration=$Configuration" /p:Platform=x64
if ($LASTEXITCODE -ne 0) {
    throw "MSBuild failed with exit code $LASTEXITCODE"
}

# Pick the DLL written by this build, excluding any copy already in the staging directory.
$dllCandidates = @(Get-ChildItem -Path $driverDir -Recurse -Filter 'PrismaDeskIddDriver.dll' -File -ErrorAction SilentlyContinue |
    Where-Object {
        $_.LastWriteTime -ge $buildStart.AddSeconds(-5) -and
        $_.FullName -notlike "$StagingDir*"
    })
if ($dllCandidates.Count -eq 0) {
    throw "build finished but PrismaDeskIddDriver.dll was not found under $driverDir"
}
$builtDll = $dllCandidates | Sort-Object LastWriteTime -Descending | Select-Object -First 1

# Recreate staging so stale files, including an old catalog, are removed before copying.
if (Test-Path $StagingDir) {
    Remove-Item -Path $StagingDir -Recurse -Force
}
New-Item -ItemType Directory -Path $StagingDir | Out-Null
Copy-Item -Path $builtDll.FullName -Destination (Join-Path $StagingDir 'PrismaDeskIddDriver.dll')
Copy-Item -Path $infSource -Destination (Join-Path $StagingDir 'PrismaDeskIddDriver.inf')

Write-Host "[2/2] Staged driver package in $StagingDir"
Get-ChildItem -Path $StagingDir | Select-Object Name, Length | Format-Table -AutoSize | Out-String | Write-Host
Write-Host 'Next: sign the package with sign-driver.ps1'
