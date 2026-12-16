<#
.SYNOPSIS
Removes PrismaDesk IDD driver devices and driver packages.

.DESCRIPTION
Enumerates display devices whose hardware IDs contain Root\PrismaDeskIddDriver and removes
each with pnputil /remove-device, then waits up to 10 seconds for them to disappear. It
then collects the published oemNN.inf name reported by pnputil /enum-drivers for
PrismaDeskIddDriver.inf as well as each removed device's DriverInfPath, and deletes each
package with pnputil /delete-driver <oemNN.inf> /uninstall /force.

System changes: this script modifies device and driver state on the machine (it removes
the PrismaDesk IDD device and its driver package from the Driver Store). It leaves test
signing, Secure Boot and trusted certificates unchanged; disable test signing manually if
needed. Run from an elevated (Administrator) PowerShell.

.EXAMPLE
.\drivers\prismadesk-idd\scripts\uninstall-driver.ps1

Run from an elevated PowerShell to remove all PrismaDesk IDD devices and driver packages.

.NOTES
To turn off test signing afterwards, run bcdedit /set testsigning off as Administrator and
reboot. pnputil failures are reported as warnings; a device that fails to disappear within
the timeout is an error.
#>

[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'

$hardwareId = 'Root\PrismaDeskIddDriver'

function Test-IsAdministrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Get-PrismaDeskDevices {
    # Match display devices by hardware id; instance ids and friendly names vary between installs.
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

function Get-PrismaDeskPublishedInfs {
    # pnputil prints one block per published package; find our INF and capture its oemNN.inf name.
    $published = @()
    try {
        $output = (@(& pnputil.exe /enum-drivers 2>&1) -join "`n")
        foreach ($block in ($output -split "`r?`n`r?`n")) {
            if ($block -notmatch '(?i)prismadeskidddriver\.inf') {
                continue
            }
            $m = [regex]::Match($block, '(?i)oem\d+\.inf')
            if ($m.Success) {
                $published += $m.Value
            }
        }
    }
    catch {
    }
    return $published
}

if (-not (Test-IsAdministrator)) {
    throw 'Uninstallation requires an elevated (Administrator) PowerShell.'
}

$publishedInfs = @()

$devices = @(Get-PrismaDeskDevices)
if ($devices.Count -eq 0) {
    Write-Host "No PrismaDesk IDD device ($hardwareId) is currently present."
}
else {
    foreach ($device in $devices) {
        # Remember the published INF before removing the device so its package can be deleted below.
        $infProp = Get-PnpDeviceProperty -InstanceId $device.InstanceId -KeyName 'DEVPKEY_Device_DriverInfPath' -ErrorAction SilentlyContinue
        if ($null -ne $infProp -and -not [string]::IsNullOrWhiteSpace($infProp.Data)) {
            $publishedInfs += $infProp.Data
        }

        Write-Host "Removing device $($device.InstanceId)..."
        & pnputil.exe /remove-device $device.InstanceId
        if ($LASTEXITCODE -ne 0) {
            Write-Warning "pnputil /remove-device $($device.InstanceId) returned exit code $LASTEXITCODE"
        }
    }
}

# Give Plug and Play time to complete removal; fail if the device is still present.
$deadline = (Get-Date).AddSeconds(10)
$remaining = @(Get-PrismaDeskDevices)
while ($remaining.Count -gt 0 -and (Get-Date) -lt $deadline) {
    Start-Sleep -Milliseconds 500
    $remaining = @(Get-PrismaDeskDevices)
}
if ($remaining.Count -gt 0) {
    $ids = ($remaining | ForEach-Object { $_.InstanceId }) -join ', '
    throw "PrismaDesk IDD device(s) still present after removal: $ids"
}

# Include packages reported by removed devices and any published PrismaDesk package found now.
$publishedInfs += @(Get-PrismaDeskPublishedInfs)
$publishedInfs = @($publishedInfs | Where-Object { -not [string]::IsNullOrWhiteSpace($_) } | Select-Object -Unique)

if ($publishedInfs.Count -eq 0) {
    Write-Host 'No staged PrismaDesk IDD driver package was found to delete.'
}
else {
    # Failures are warnings so one stuck package does not stop the remaining deletions.
    foreach ($published in $publishedInfs) {
        Write-Host "Deleting driver package $published..."
        & pnputil.exe /delete-driver $published /uninstall /force
        if ($LASTEXITCODE -ne 0) {
            Write-Warning "pnputil /delete-driver $published returned exit code $LASTEXITCODE"
        }
    }
}

Write-Host '[OK] PrismaDesk IDD driver removal finished.'
Write-Host 'Test signing settings were left unchanged. Disable manually if needed: bcdedit /set testsigning off'
