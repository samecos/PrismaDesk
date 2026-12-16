<#
.SYNOPSIS
Generates the catalog and signs the staged PrismaDesk IDD driver package.

.DESCRIPTION
Generates PrismaDeskIddDriver.cat for the staged package with Inf2Cat (/os:10_X64) and signs
it with signtool using SHA-256. In -Test mode it reuses or creates a self-signed code-signing
certificate under CurrentUser\My and exports its public part to out\certs\PrismaDeskIddTest.cer,
and it can optionally trust that certificate and enable test signing. With
-CertificateThumbprint it uses an existing certificate with a private key from CurrentUser\My
or LocalMachine\My.

System changes:
- -Test creates or reuses a certificate in the current user's personal certificate store and
  writes the exported public certificate under drivers\prismadesk-idd\out\certs.
- -TrustTestCertificate (requires Administrator, -Test only) imports the certificate into the
  LocalMachine Root and TrustedPublisher stores via certutil.
- -EnableTestSigning (requires Administrator, -Test only) runs bcdedit /set testsigning on,
  changing the boot configuration; a reboot is required. It is skipped with a warning when
  Secure Boot is enabled.
The script does not install or remove the device driver itself.

.PARAMETER StagingDir
Directory containing the staged PrismaDeskIddDriver.dll and PrismaDeskIddDriver.inf.
Relative paths are resolved against the current directory. Defaults to
drivers\prismadesk-idd\out\staging.

.PARAMETER Test
Uses a self-signed development certificate (CN=PrismaDesk IDD Test Signing) in CurrentUser\My,
creating one valid for five years if none is present. Mutually exclusive with
-CertificateThumbprint.

.PARAMETER CertificateThumbprint
Thumbprint of an existing production code-signing certificate with a private key, searched in
CurrentUser\My first and then LocalMachine\My. Mutually exclusive with -Test.

.PARAMETER TrustTestCertificate
With -Test: imports the test certificate into LocalMachine Root and TrustedPublisher. Requires
Administrator rights.

.PARAMETER EnableTestSigning
With -Test: enables Windows test signing (bcdedit /set testsigning on) so test-signed driver
packages can load. Requires Administrator rights and a reboot; skipped when Secure Boot is on.

.PARAMETER TimestampUrl
Optional timestamp server URL passed to signtool (/tr <url> /td SHA256). When omitted the
catalog is signed without a timestamp.

.EXAMPLE
.\drivers\prismadesk-idd\scripts\sign-driver.ps1 -Test

Generates and signs the catalog with a self-signed development certificate.

.EXAMPLE
.\drivers\prismadesk-idd\scripts\sign-driver.ps1 -Test -TrustTestCertificate -EnableTestSigning

Development: also trusts the test certificate and enables test signing. Run elevated, then
reboot when prompted.

.EXAMPLE
.\drivers\prismadesk-idd\scripts\sign-driver.ps1 -CertificateThumbprint <thumbprint>

Production: signs with a certificate already installed in CurrentUser\My or LocalMachine\My.
Pass -TimestampUrl to embed a timestamp.

.NOTES
Requires Windows Driver Kit 10.0.26100 (Inf2Cat.exe) and Windows SDK 10.0.26100 (signtool.exe).
Run build-driver.ps1 first; the catalog is written into the staging directory.
#>
[CmdletBinding()]
param(
    [string]$StagingDir = '',
    [switch]$Test,
    [string]$CertificateThumbprint = '',
    [switch]$TrustTestCertificate,
    [switch]$EnableTestSigning,
    [string]$TimestampUrl = ''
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

function Get-TestSigningState {
    # bcdedit output is localized; accept English and Chinese labels for the testsigning setting.
    try {
        $output = (& bcdedit.exe /enum 2>&1) -join "`n"
        if ($output -match '(?im)^\s*(?:testsigning|测试签名)\s+(?:Yes|On|是|启用)\s*$') {
            return $true
        }
        if ($output -match '(?im)^\s*(?:testsigning|测试签名)\s+(?:No|Off|否|禁用)\s*$') {
            return $false
        }
    }
    catch {
    }
    return $null
}

if ($Test -and -not [string]::IsNullOrWhiteSpace($CertificateThumbprint)) {
    throw 'Use either -Test or -CertificateThumbprint, not both.'
}
if (-not $Test -and [string]::IsNullOrWhiteSpace($CertificateThumbprint)) {
    throw 'Provide -CertificateThumbprint <thumbprint> for a production certificate, or -Test for a self-signed development certificate.'
}
if (($TrustTestCertificate -or $EnableTestSigning) -and -not $Test) {
    throw '-TrustTestCertificate and -EnableTestSigning are only valid with -Test.'
}

$dllPath = Join-Path $StagingDir 'PrismaDeskIddDriver.dll'
$infPath = Join-Path $StagingDir 'PrismaDeskIddDriver.inf'
if (-not (Test-Path $dllPath) -or -not (Test-Path $infPath)) {
    throw "staged driver package not found in $StagingDir. Run build-driver.ps1 first."
}

$inf2cat = Find-KitTool -Name 'Inf2Cat.exe' -RelativePatterns @(
    'bin\*\x86\Inf2Cat.exe',
    'bin\*\x64\Inf2Cat.exe'
)
if (-not $inf2cat) {
    throw 'Inf2Cat.exe not found. Install the Windows Driver Kit 10.0.26100.'
}
$signtool = Find-KitTool -Name 'signtool.exe' -RelativePatterns @(
    'bin\*\x64\signtool.exe'
)
if (-not $signtool) {
    throw 'signtool.exe not found. Install the Windows SDK 10.0.26100.'
}

$storeLocation = 'CurrentUser'
$cert = $null
$cerPath = ''

if ($Test) {
    $subject = 'CN=PrismaDesk IDD Test Signing'
    # Reuse an unexpired test certificate with a private key before creating a new one.
    $cert = @(Get-ChildItem 'Cert:\CurrentUser\My' |
        Where-Object { $_.HasPrivateKey -and $_.Subject -eq $subject -and $_.NotAfter -gt (Get-Date) } |
        Sort-Object NotAfter -Descending | Select-Object -First 1)
    if ($cert.Count -gt 0) {
        $cert = $cert[0]
        Write-Host "[Cert] Reusing test certificate $($cert.Thumbprint)"
    }
    else {
        Write-Host '[Cert] Creating self-signed code-signing certificate...'
        # Create a five-year self-signed code-signing certificate with an exportable key.
        $cert = New-SelfSignedCertificate `
            -Type CodeSigningCert `
            -Subject $subject `
            -CertStoreLocation 'Cert:\CurrentUser\My' `
            -KeyUsage DigitalSignature `
            -KeyExportPolicy Exportable `
            -KeyAlgorithm RSA `
            -KeyLength 3072 `
            -NotAfter (Get-Date).AddYears(5)
    }

    $certOutDir = Join-Path $driverDir 'out\certs'
    New-Item -ItemType Directory -Path $certOutDir -Force | Out-Null
    $cerPath = Join-Path $certOutDir 'PrismaDeskIddTest.cer'
    # Export the public certificate for trust import or copying to the test machine.
    Export-Certificate -Cert $cert -FilePath $cerPath -Force | Out-Null

    if ($TrustTestCertificate) {
        if (-not (Test-IsAdministrator)) {
            throw '-TrustTestCertificate requires an elevated (Administrator) PowerShell.'
        }
        # Trust requires importing the certificate into both Root and TrustedPublisher stores.
        & certutil.exe -addstore -f Root $cerPath | Out-Null
        if ($LASTEXITCODE -ne 0) {
            throw "certutil failed to trust test certificate in LocalMachine\Root (exit $LASTEXITCODE)"
        }
        & certutil.exe -addstore -f TrustedPublisher $cerPath | Out-Null
        if ($LASTEXITCODE -ne 0) {
            throw "certutil failed to trust test certificate in LocalMachine\TrustedPublisher (exit $LASTEXITCODE)"
        }
        Write-Host "[Cert] Trusted test certificate: $cerPath"
    }
    else {
        Write-Warning "Test certificate is not trusted automatically. Re-run with -TrustTestCertificate as Administrator, or import $cerPath into LocalMachine Root and TrustedPublisher."
    }
}
else {
    # Normalize the thumbprint and prefer CurrentUser\My, falling back to LocalMachine\My.
    $thumb = $CertificateThumbprint.Replace(' ', '').ToUpperInvariant()
    $cert = Get-Item "Cert:\CurrentUser\My\$thumb" -ErrorAction SilentlyContinue
    if ($cert) {
        $storeLocation = 'CurrentUser'
    }
    else {
        $cert = Get-Item "Cert:\LocalMachine\My\$thumb" -ErrorAction SilentlyContinue
        if ($cert) {
            $storeLocation = 'LocalMachine'
        }
        else {
            throw "Certificate $thumb was not found in CurrentUser\My or LocalMachine\My."
        }
    }
    if (-not $cert.HasPrivateKey) {
        throw "Certificate $thumb has no private key in the selected store."
    }
}

$catPath = Join-Path $StagingDir 'PrismaDeskIddDriver.cat'
# Recreate the catalog so an old signature cannot survive a failed Inf2Cat run.
if (Test-Path $catPath) {
    Remove-Item -Path $catPath -Force
}

Write-Host "[1/3] Generating catalog with $inf2cat"
& $inf2cat "/driver:$StagingDir" '/os:10_X64' /verbose
if ($LASTEXITCODE -ne 0) {
    throw "Inf2Cat failed with exit code $LASTEXITCODE"
}
if (-not (Test-Path $catPath)) {
    throw "Inf2Cat completed but $catPath was not created"
}

Write-Host "[2/3] Signing catalog with $signtool"
$signArgs = @('sign', '/fd', 'SHA256', '/v')
# /sm selects the machine certificate store when the certificate came from LocalMachine\My.
if ($storeLocation -eq 'LocalMachine') {
    $signArgs += '/sm'
}
$signArgs += @('/sha1', $cert.Thumbprint)
if (-not [string]::IsNullOrWhiteSpace($TimestampUrl)) {
    $signArgs += @('/tr', $TimestampUrl, '/td', 'SHA256')
}
$signArgs += $catPath
& $signtool @signArgs
if ($LASTEXITCODE -ne 0) {
    throw "signtool sign failed with exit code $LASTEXITCODE"
}

Write-Host '[3/3] Verifying catalog signature'
& $signtool verify /pa /v $catPath
if ($LASTEXITCODE -ne 0) {
    # Verification can fail while the certificate is still untrusted; warn without failing signing.
    Write-Warning 'signtool verify did not pass yet (the certificate or catalog may not be trusted).'
}
else {
    Write-Host '[OK] Catalog signature verified.'
}

if ($Test) {
    # Secure Boot protects the testsigning BCD setting, so read that state before using bcdedit.
    $secureBootEnabled = $false
    try {
        $sb = Get-ItemProperty -Path 'HKLM:\SYSTEM\CurrentControlSet\Control\SecureBoot\State' -Name 'UEFISecureBootEnabled' -ErrorAction Stop
        $secureBootEnabled = ($sb.UEFISecureBootEnabled -eq 1)
    }
    catch {
    }

    $testSigning = Get-TestSigningState
    $rebootNeeded = $false
    # Changing testsigning edits the boot configuration and requires Administrator rights.
    if ($EnableTestSigning) {
        if (-not (Test-IsAdministrator)) {
            throw '-EnableTestSigning requires an elevated (Administrator) PowerShell.'
        }
        if ($secureBootEnabled) {
            Write-Warning 'Secure Boot is enabled, so Windows protects the testsigning BCD setting and bcdedit cannot enable it. Disable Secure Boot in the firmware (UEFI) first, boot back into Windows, then re-run sign-driver.ps1 -Test -EnableTestSigning (or run bcdedit /set testsigning on as Administrator) and reboot.'
        }
        elseif ($testSigning -ne $true) {
            $bcdOutput = @(& bcdedit.exe /set testsigning on 2>&1)
            if ($LASTEXITCODE -ne 0) {
                $detail = ($bcdOutput | Out-String).Trim()
                throw "bcdedit failed to enable test signing (exit $LASTEXITCODE): $detail"
            }
            Write-Host '[Boot] Enabled testsigning; a reboot is required.'
            $rebootNeeded = $true
            $testSigning = $true
        }
    }

    if ($secureBootEnabled) {
        Write-Warning 'Secure Boot is enabled. Test-signed drivers cannot load until Secure Boot is disabled in the firmware (UEFI) and the PC restarts.'
    }

    if ($testSigning -eq $true) {
        Write-Host '[Boot] testsigning is enabled.'
    }
    elseif ($testSigning -eq $false) {
        Write-Warning 'testsigning is disabled. As Administrator run: bcdedit /set testsigning on (then reboot).'
    }
    else {
        Write-Warning 'Could not determine testsigning state. Verify with: bcdedit /enum'
    }

    if ($rebootNeeded -or $secureBootEnabled) {
        Write-Host 'After disabling Secure Boot (if needed) and rebooting, run install-driver.ps1 as Administrator.'
    }
}

Write-Host "[OK] Signed catalog: $catPath"
Write-Host "Certificate: $($cert.Subject) [$($cert.Thumbprint)] ($storeLocation\My)"
