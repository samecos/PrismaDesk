<#
.SYNOPSIS
Installs the signed PrismaDesk IDD driver package as a root-enumerated display device.

.DESCRIPTION
Uses devcon.exe from the Windows Driver Kit to create the root-enumerated device
Root\PrismaDeskIddDriver and install the staged INF (devcon install) on first use, or to
update the existing device with the new package (devcon update). After devcon returns, the
script waits up to 15 seconds for a matching display device to report Status OK, then up to
10 seconds for the control pipe \\.\pipe\PrismaDeskIddControl to appear.

System changes: this script modifies device and driver state on the machine (it creates or
updates a root display device and registers the driver package). It does not trust
certificates or change test signing; the catalog must already be signed and acceptable to
the machine's signing policy, otherwise the device cannot start. Run from an elevated
(Administrator) PowerShell.

Prerequisites: Administrator rights; Windows Driver Kit 10.0.26100 devcon.exe; a signed
staging directory from build-driver.ps1 and sign-driver.ps1 containing
PrismaDeskIddDriver.inf, PrismaDeskIddDriver.dll and PrismaDeskIddDriver.cat.

.PARAMETER StagingDir
Directory containing the staged driver package. Relative paths are resolved against the
current directory. Defaults to drivers\prismadesk-idd\out\staging.

.EXAMPLE
.\drivers\prismadesk-idd\scripts\install-driver.ps1

Installs the driver from the default staging directory, or updates an existing device.

.EXAMPLE
.\drivers\prismadesk-idd\scripts\install-driver.ps1 -StagingDir .\out\staging-exp

Installs or updates the driver from .\out\staging-exp.

.NOTES
Run sign-driver.ps1 before this script. A devcon exit code of 2 is reported as a warning
that a reboot was requested. The driver writes its log to
C:\ProgramData\PrismaDesk\idd-driver.log.
#>

[CmdletBinding()]
param(
    [string]$StagingDir = ''
)

$ErrorActionPreference = 'Stop'

$driverDir = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($StagingDir)) {
    $StagingDir = Join-Path $driverDir 'out\staging'
}
elseif (-not [System.IO.Path]::IsPathRooted($StagingDir)) {
    $StagingDir = Join-Path (Get-Location) $StagingDir
}
$StagingDir = [System.IO.Path]::GetFullPath($StagingDir)

$hardwareId = 'Root\PrismaDeskIddDriver'
$pipeName = 'PrismaDeskIddControl'
$logPath = 'C:\ProgramData\PrismaDesk\idd-driver.log'

function Test-IsAdministrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Find-KitTool {
    param(
        [string]$Name,
        [string[]]$RelativePatterns
    )

    $cmd = Get-Command $Name -ErrorAction SilentlyContinue
    if ($cmd) {
        return $cmd.Source
    }

    foreach ($root in @(
            (Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10'),
            (Join-Path $env:ProgramFiles 'Windows Kits\10'))) {
        if (-not (Test-Path $root)) {
            continue
        }
        foreach ($relative in $RelativePatterns) {
            # Sort descending by full path to prefer the newest Windows Kits version.
            $found = @(Get-ChildItem -Path (Join-Path $root $relative) -File -ErrorAction SilentlyContinue |
                Sort-Object FullName -Descending | Select-Object -First 1)
            if ($found.Count -gt 0) {
                return $found[0].FullName
            }
        }
    }
    return $null
}

function Get-PrismaDeskDevices {
    $result = @()
    foreach ($device in @(Get-PnpDevice -Class Display -ErrorAction SilentlyContinue)) {
        $hardwareIds = Get-PnpDeviceProperty -InstanceId $device.InstanceId -KeyName 'DEVPKEY_Device_HardwareIds' -ErrorAction SilentlyContinue
        if ($null -eq $hardwareIds -or $null -eq $hardwareIds.Data) {
            continue
        }
        foreach ($id in @($hardwareIds.Data)) {
            if ($id -ieq $hardwareId) {
                $result += $device
                break
            }
        }
    }
    return $result
}

if (-not (Test-IsAdministrator)) {
    throw 'Installation requires an elevated (Administrator) PowerShell.'
}

$infPath = Join-Path $StagingDir 'PrismaDeskIddDriver.inf'
$dllPath = Join-Path $StagingDir 'PrismaDeskIddDriver.dll'
$catPath = Join-Path $StagingDir 'PrismaDeskIddDriver.cat'
foreach ($required in @($infPath, $dllPath)) {
    if (-not (Test-Path $required)) {
        throw "staged driver file not found: $required. Run build-driver.ps1 first."
    }
}
if (-not (Test-Path $catPath)) {
    throw "catalog not found: $catPath. Run sign-driver.ps1 first."
}

# devcon comes from the Windows Driver Kit; installation, update and removal use it.
$devcon = Find-KitTool -Name 'devcon.exe' -RelativePatterns @(
    'Tools\*\x64\devcon.exe',
    'Tools\x64\devcon.exe',
    'bin\*\x64\devcon.exe'
)
if (-not $devcon) {
    throw 'devcon.exe not found under Windows Kits\10\Tools. Install the Windows Driver Kit 10.0.26100.'
}

# First install creates the root device; an existing device is updated in place.
$existing = @(Get-PrismaDeskDevices)
if ($existing.Count -eq 0) {
    Write-Host "[1/2] Creating root device '$hardwareId' and installing driver..."
    $devconArgs = @('install', $infPath, $hardwareId)
}
else {
    Write-Host "[1/2] Updating existing device driver ($($existing[0].InstanceId))..."
    $devconArgs = @('update', $infPath, $hardwareId)
}

& $devcon @devconArgs
$devconExit = $LASTEXITCODE
if ($devconExit -eq 2) {
    Write-Warning 'devcon requested a reboot (exit code 2).'
}
elseif ($devconExit -ne 0) {
    throw "devcon $($devconArgs[0]) failed with exit code $devconExit. Check that the catalog is signed and that test signing/Secure Boot are configured for development packages."
}

# Wait up to 15 seconds for Windows to bind the driver and report the device as OK.
$deadline = (Get-Date).AddSeconds(15)
$readyDevices = @()
do {
    Start-Sleep -Milliseconds 500
    $devices = @(Get-PrismaDeskDevices)
    $readyDevices = @($devices | Where-Object { $_.Status -eq 'OK' })
} while ($readyDevices.Count -eq 0 -and (Get-Date) -lt $deadline)

if ($readyDevices.Count -eq 0) {
    $found = @(Get-PrismaDeskDevices)
    if ($found.Count -eq 0) {
        throw "device $hardwareId did not appear after installation."
    }
    $details = ($found | ForEach-Object { "$($_.InstanceId) [$($_.Status)]" }) -join ', '
    throw "device appeared but is not in OK state: $details"
}

# The driver creates its control pipe once the device starts; poll the explicit pipe name.
$pipeReady = $false
$deadline = (Get-Date).AddSeconds(10)
do {
    try {
        $pipes = [System.IO.Directory]::GetFiles('\\.\pipe\')
        $matching = @($pipes | Where-Object { [System.IO.Path]::GetFileName($_) -eq $pipeName })
        if ($matching.Count -gt 0) {
            $pipeReady = $true
            break
        }
    }
    catch {
        # The pipe namespace may be unreadable briefly while the device starts.
    }
    Start-Sleep -Milliseconds 500
} while ((Get-Date) -lt $deadline)

Write-Host '[2/2] Device status:'
$readyDevices | Select-Object FriendlyName, Status, InstanceId | Format-Table -AutoSize | Out-String | Write-Host

if ($pipeReady) {
    Write-Host "[OK] Control pipe is available: \\.\pipe\$pipeName"
}
else {
    Write-Warning "Device is present but \\.\pipe\$pipeName was not found. Check $logPath and the device status."
}
Write-Host "Driver log: $logPath"
