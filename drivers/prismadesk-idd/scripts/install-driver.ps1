# Installs the signed PrismaDesk IDD driver package as a root-enumerated display device.
#
# Run from an elevated (Administrator) PowerShell:
#   .\drivers\prismadesk-idd\scripts\install-driver.ps1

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

$devcon = Find-KitTool -Name 'devcon.exe' -RelativePatterns @(
    'Tools\*\x64\devcon.exe',
    'Tools\x64\devcon.exe',
    'bin\*\x64\devcon.exe'
)
if (-not $devcon) {
    throw 'devcon.exe not found under Windows Kits\10\Tools. Install the Windows Driver Kit 10.0.26100.'
}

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
