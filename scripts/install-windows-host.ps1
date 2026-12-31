#Requires -RunAsAdministrator
<#
.SYNOPSIS
    PrismaDesk Windows 独立宿主机部署、显卡能力检测、网卡远程唤醒 (WoL) 配置与可选开机计划任务注册脚本
    独立 prismadesk-host.exe 面向带 NVENC 的 NVIDIA GPU（RTX 20/30/40/50 等）；Intel/AMD 请改用桌面端托管。

.DESCRIPTION
    需要以管理员身份运行。脚本依次执行：
      1. 枚举本机 GPU，并检查 System32\nvEncodeAPI64.dll 是否存在（只读检测，不安装驱动）。
         独立 prismadesk-host.exe 仅支持 NVENC 硬件编码（无 Intel QSV / AMD AMF / Media Foundation 回退）。
      2. -RegisterService 时先解析（必要时构建）prismadesk-host.exe，确保二进制就绪后再修改系统设置。
      3. -EnableWol 时为已连接的物理有线网卡开启 Magic Packet 唤醒，并关闭 Windows 快速启动
         （HiberbootEnabled=0），否则 S5 混合关机后网卡不再保持待机供电。
      4. 重建名为 "PrismaDesk Host UDP/P2P" 的入站 UDP 21120-21130 防火墙规则。
      5. -RegisterService 时写入 ACL 保护的 host.json，并注册、启动 PrismaDeskHost 开机计划任务。
         独立宿主强制要求非空访问密码：默认生成随机强密码或复用已有 host.json 中的密码，
         也可通过 -AccessPassword 指定；只有显式传 -AllowPasswordless 才允许免密运行。

.PARAMETER SignalingServer
    信令服务器地址 (host:port)，默认 127.0.0.1:21116。

.PARAMETER StunPrimary
    STUN 主探测地址 (host:port)，默认 127.0.0.1:21117。

.PARAMETER StunSecondary
    STUN 副探测地址 (host:port)，默认 127.0.0.1:21118。

.PARAMETER DeviceId
    注册到 serverd 的设备号，默认取本机名 $env:COMPUTERNAME。

.PARAMETER ClusterKey
    集群密钥；留空表示不传 cluster_key。公网 serverd 部署应在服务端配置 PRISMA_CLUSTER_KEY 并在此传入相同密钥。
    不要把真实密钥写进脚本或提交到仓库；密钥只写入 ACL 保护的 host.json，不进入计划任务命令行参数。

.PARAMETER DefaultQuality
    编码质量档位：lossless（硬件真无损）、444（YUV 4:4:4）、adaptive（带宽自适应）。

.PARAMETER EnableWol
    是否配置网卡 WoL 与快速启动（写入 HiberbootEnabled=0）。默认 $true；无论此参数取值，脚本都会删除并重建入站防火墙规则。

.PARAMETER RegisterService
    是否注册并启动 PrismaDeskHost 开机计划任务。默认 $false。

.PARAMETER AccessPassword
    主机访问密码（别名 -Password），写入 host.json 的 access_password（SHA-256 proof 校验），不会放进计划任务参数。
    留空（默认）时：若已有 host.json 含非空密码则保留复用，否则自动生成 20 位随机强密码并在控制台显示一次。
    与 -AllowPasswordless 互斥；非空但不能仅为空白字符。

.PARAMETER AllowPasswordless
    显式允许免密远程访问（access_password 写为 null）。危险：任何能连到所配置 serverd 的人都可能直接远控本机（含 SYSTEM 权限电源操作）。
    与 -AccessPassword 互斥，仅在完全可信的隔离测试网络中使用。

.PARAMETER HostExePath
    指定已有的 prismadesk-host.exe 路径。留空（默认）时依次查找：脚本同目录、脚本上级目录、
    <仓库>\target\release、<仓库>\target\x86_64-pc-windows-msvc\release；都找不到且存在 Cargo.toml 时执行
    cargo build --locked --release -p prismadesk-host，否则报错并提示通过本参数或放置二进制解决。

.EXAMPLE
    .\install-windows-host.ps1 -SignalingServer "your-vps.example.com:21116" -DeviceId "win-rtx5070ti" -EnableWol

.EXAMPLE
    .\install-windows-host.ps1 -SignalingServer "your-vps.example.com:21116" -DeviceId "win-rtx5070ti" -RegisterService
    # 自动生成随机访问密码（若已有 host.json 密码则保留复用），并在控制台显示一次。

.EXAMPLE
    .\install-windows-host.ps1 -RegisterService -AccessPassword "YourStrongPassword" -ClusterKey "YourClusterKey" -HostExePath "C:\Tools\prismadesk-host.exe"

.EXAMPLE
    .\install-windows-host.ps1 -RegisterService -AllowPasswordless
    # 仅限隔离可信测试网：显式关闭访问密码保护。

.NOTES
    prismadesk-host.exe 是控制台程序，不是 Windows SCM 服务（直接注册为服务启动会报 Error 1053）。
    -RegisterService 改为创建开机启动的计划任务 PrismaDeskHost（以 SYSTEM 运行于 Session 0），
    并通过 ACL 仅允许 SYSTEM/Administrators 读取的 host.json 传递 cluster_key 与 access_password，
    避免把密钥写进所有用户可读的计划任务参数或注册表 ImagePath。若需要桌面服务级托管（含交互会话切换）
    或 Intel QSV / AMD（Media Foundation 编码回退），请使用桌面端
    `prismadesk-desktop.exe --enable-host` / `prismadesk-desktop.exe --install-service`（PrismaDeskService）。
    安全约定：独立 prismadesk-host 启动时要求非空访问密码，手动直接运行且无密码时需显式加 --no-password；
    用本脚本安装时默认生成/复用密码，只有显式 -AllowPasswordless 才写入免密配置。重复运行脚本默认保留已有密码。
    公网部署请务必在 serverd 设置 PRISMA_CLUSTER_KEY，并在本脚本通过 -ClusterKey 配置相同的集群密钥。
#>

param(
    [string]$SignalingServer = "127.0.0.1:21116",
    [string]$StunPrimary = "127.0.0.1:21117",
    [string]$StunSecondary = "127.0.0.1:21118",
    [string]$DeviceId = $env:COMPUTERNAME,
    [string]$ClusterKey = "",
    [ValidateSet("lossless", "444", "adaptive")]
    [string]$DefaultQuality = "lossless",
    [switch]$EnableWol = $true,
    [switch]$RegisterService = $false,
    [Alias("Password")]
    [string]$AccessPassword = "",
    [switch]$AllowPasswordless,
    [string]$HostExePath = ""
)

$ErrorActionPreference = "Stop"

if ((-not [string]::IsNullOrWhiteSpace($AccessPassword)) -and $AllowPasswordless) {
    throw "参数 -AccessPassword (别名 -Password) 与 -AllowPasswordless 互斥，不能同时指定。"
}
if ($PSBoundParameters.ContainsKey('AccessPassword') -and $AccessPassword -ne '' -and [string]::IsNullOrWhiteSpace($AccessPassword)) {
    throw "参数 -AccessPassword 不能仅包含空白字符；如需免密访问请显式使用 -AllowPasswordless。"
}

Write-Host "=== PrismaDesk Windows Host Setup ===" -ForegroundColor Cyan

# 1. 检测 GPU 硬件与 NVENC 驱动支持 (重点验证 RTX 5070 Ti Blackwell 9th-Gen NVENC)
$gpus = Get-CimInstance Win32_VideoController
foreach ($gpu in $gpus) {
    Write-Host "[GPU] Detected: $($gpu.Name) (Driver: $($gpu.DriverVersion))" -ForegroundColor Green
}

$nvencDll = Join-Path $env:SystemRoot "System32\nvEncodeAPI64.dll"
if (Test-Path $nvencDll) {
    Write-Host "[NVENC] Found $nvencDll -> Zero-copy D3D11 Texture -> NVENC HEVC/AV1 4:4:4 & Hardware Lossless READY!" -ForegroundColor Green
} else {
    Write-Host "[NVENC] nvEncodeAPI64.dll not found: standalone prismadesk-host.exe requires an NVIDIA GPU with NVENC (nvEncodeAPI64.dll)." -ForegroundColor Yellow
    Write-Host "        Standalone prismadesk-host does NOT implement Intel QSV or AMD AMF encoding (it only has NVENC hardware encoding)." -ForegroundColor Yellow
    Write-Host "        For Intel/AMD GPUs use Media Foundation encoding fallback via: prismadesk-desktop.exe --enable-host  or  prismadesk-desktop.exe --install-service" -ForegroundColor Cyan
    if ($RegisterService) {
        Write-Host "!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!" -ForegroundColor Yellow
        Write-Host "WARNING: -RegisterService was requested without NVENC (nvEncodeAPI64.dll missing)." -ForegroundColor Yellow
        Write-Host "The standalone prismadesk-host requires NVENC and is LIKELY TO FAIL track creation" -ForegroundColor Yellow
        Write-Host "on this machine. Prefer 'prismadesk-desktop.exe --install-service' (Media Foundation fallback)." -ForegroundColor Yellow
        Write-Host "!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!" -ForegroundColor Yellow
        Write-Warning "Standalone prismadesk-host requires NVENC; track creation is likely to fail on this non-NVENC machine."
    }
}

# 在修改网卡与防火墙之前先解析（或必要时构建）宿主程序，避免找不到二进制时留下半完成的系统改动。
if ($RegisterService) {
    $root = (Resolve-Path "$PSScriptRoot\..").Path
    if (-not [string]::IsNullOrWhiteSpace($HostExePath)) {
        if (Test-Path -LiteralPath $HostExePath -PathType Leaf) {
            $exePath = (Resolve-Path -LiteralPath $HostExePath).Path
        } else {
            throw "找不到 -HostExePath 指定的文件: $HostExePath"
        }
    } else {
        $exePath = $null
        $candidatePaths = @(
            (Join-Path $PSScriptRoot "prismadesk-host.exe"),
            (Join-Path $PSScriptRoot "..\prismadesk-host.exe"),
            (Join-Path $root "target\release\prismadesk-host.exe"),
            (Join-Path $root "target\x86_64-pc-windows-msvc\release\prismadesk-host.exe")
        )
        foreach ($candidate in $candidatePaths) {
            if (Test-Path -LiteralPath $candidate -PathType Leaf) {
                $exePath = (Resolve-Path -LiteralPath $candidate).Path
                break
            }
        }
        if (-not $exePath) {
            if (Test-Path (Join-Path $root "Cargo.toml")) {
                Write-Host "[Build] Building prismadesk-host.exe (cargo build --locked --release -p prismadesk-host)..." -ForegroundColor Cyan
                Push-Location $root
                try {
                    & cargo build --locked --release -p prismadesk-host
                    if ($LASTEXITCODE -ne 0) {
                        throw "cargo build failed with exit code $LASTEXITCODE"
                    }
                } finally {
                    Pop-Location
                }
                $builtExe = Join-Path $root "target\release\prismadesk-host.exe"
                if (Test-Path -LiteralPath $builtExe -PathType Leaf) {
                    $exePath = (Resolve-Path -LiteralPath $builtExe).Path
                } else {
                    throw "cargo build 已返回成功，但未找到预期产物: $builtExe"
                }
            } else {
                throw "未找到 prismadesk-host.exe（$root 下也没有 Cargo.toml 可供构建）。请将 prismadesk-host.exe 放到脚本同目录（或上级目录），或传入 -HostExePath 指定其完整路径。"
            }
        }
    }
    Write-Host "[HostExe] Using executable: $exePath" -ForegroundColor Green
}

# 2. 自动配置物理有线网卡的 Wake-on-LAN (Magic Packet 魔术包唤醒) 并输出 MAC 地址
if ($EnableWol) {
    Write-Host "`n[WoL] Configuring physical Ethernet adapters for Wake-on-Magic-Packet..." -ForegroundColor Cyan
    $adapters = Get-NetAdapter -Physical | Where-Object { $_.Status -eq "Up" -and $_.MediaType -eq "802.3" }
    foreach ($nic in $adapters) {
        Write-Host "  -> Adapter: $($nic.Name) | MAC: $($nic.MacAddress)" -ForegroundColor Green
        try {
            Enable-NetAdapterPowerManagement -Name $nic.Name -ErrorAction SilentlyContinue
            Set-NetAdapterPowerManagement -Name $nic.Name -WakeOnMagicPacket Enabled -ErrorAction SilentlyContinue
        } catch {
            Write-Host "     (Note: Please also ensure 'ErP Ready = Disabled' & 'PCIe/LAN Wake = Enabled' in BIOS)" -ForegroundColor DarkYellow
        }
    }
    # 关闭 Windows "快速启动" 防止 S5 混合关机锁死网卡 WoL 供电状态
    Write-Host "  -> Disabling Windows Hiberboot (Fast Startup) so NIC retains S5 WoL standby power..." -ForegroundColor Gray
    Set-ItemProperty -Path "HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Power" -Name "HiberbootEnabled" -Value 0 -Type DWord -ErrorAction SilentlyContinue
}

# 3. 配置 Windows 防火墙放行 PrismaDesk 局域网无损直连与 P2P UDP 打洞
Write-Host "`n[Firewall] Configuring Windows Defender Firewall rules for PrismaDesk..." -ForegroundColor Cyan
# 先删除同名旧规则再重建，重复执行时结果一致。
Remove-NetFirewallRule -DisplayName "PrismaDesk Host UDP/P2P" -ErrorAction SilentlyContinue
New-NetFirewallRule -DisplayName "PrismaDesk Host UDP/P2P" `
    -Direction Inbound -Action Allow -Protocol UDP -LocalPort 21120-21130 `
    -Profile Private,Domain,Public | Out-Null

# 4. 可选注册开机启动的 Session 0 计划任务（开机锁屏界面即可远程连接；除显式 -AllowPasswordless 外均使用访问密码鉴权）
#    prismadesk-host.exe 不是 SCM 服务，不能使用 New-Service；这里使用 SYSTEM 计划任务。
if ($RegisterService) {
    $configDir = Join-Path $env:ProgramData "PrismaDesk"
    $configPath = Join-Path $configDir "host.json"
    New-Item -ItemType Directory -Force -Path $configDir | Out-Null

    # 目录与配置文件仅允许 SYSTEM 和 Administrators 访问（cluster_key 与 access_password 不进入全局可读注册表或任务参数）。
    $sidSystem = New-Object System.Security.Principal.SecurityIdentifier([System.Security.Principal.WellKnownSidType]::LocalSystemSid, $null)
    $sidAdmins = New-Object System.Security.Principal.SecurityIdentifier([System.Security.Principal.WellKnownSidType]::BuiltinAdministratorsSid, $null)
    $dirAcl = New-Object System.Security.AccessControl.DirectorySecurity
    $dirAcl.SetAccessRuleProtection($true, $false)
    $inherit = [System.Security.AccessControl.InheritanceFlags]"ContainerInherit,ObjectInherit"
    $prop = [System.Security.AccessControl.PropagationFlags]::None
    $dirAcl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($sidSystem, "FullControl", $inherit, $prop, "Allow")))
    $dirAcl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($sidAdmins, "FullControl", $inherit, $prop, "Allow")))
    Set-Acl -Path $configDir -AclObject $dirAcl

    # 决定访问密码：-AllowPasswordless > 显式 -AccessPassword > 复用已有 host.json 密码 > 生成新的随机强密码。
    # 必须在覆盖 $configPath 之前读取旧配置。
    $effectivePassword = $null
    $passwordSource = $null
    if ($AllowPasswordless) {
        $effectivePassword = $null
        $passwordSource = "passwordless"
        Write-Host ""
        Write-Host "!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!" -ForegroundColor Red
        Write-Host "WARNING: PASSWORDLESS REMOTE ACCESS ENABLED (-AllowPasswordless)!" -ForegroundColor Red
        Write-Host "prismadesk-host will run as SYSTEM with NO access password. Anyone able to reach the" -ForegroundColor Red
        Write-Host "configured serverd ($SignalingServer) can connect, control input, and trigger power actions." -ForegroundColor Red
        Write-Host "!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!" -ForegroundColor Red
        Write-Host ""
    } elseif (-not [string]::IsNullOrWhiteSpace($AccessPassword)) {
        $effectivePassword = $AccessPassword
        $passwordSource = "explicit"
    } elseif (Test-Path -LiteralPath $configPath -PathType Leaf) {
        $oldCfg = $null
        try {
            $raw = [System.IO.File]::ReadAllText($configPath)
            $trimmed = $raw.TrimStart([char]0xFEFF)
            $oldCfg = $trimmed | ConvertFrom-Json
        } catch {
            $oldCfg = $null
        }
        if ($oldCfg -and ($oldCfg.access_password -is [string]) -and (-not [string]::IsNullOrEmpty($oldCfg.access_password))) {
            $effectivePassword = $oldCfg.access_password
            $passwordSource = "existing"
        }
    }

    if (-not $passwordSource) {
        # 使用 RNGCryptoServiceProvider + 拒绝采样（仅接受 < 248 = 62*4 的字节），无取模偏差。
        $alphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789'
        $targetLength = 20
        $chars = New-Object char[] $targetLength
        $rng = New-Object System.Security.Cryptography.RNGCryptoServiceProvider
        $buffer = New-Object byte[] 64
        try {
            $filled = 0
            while ($filled -lt $targetLength) {
                $rng.GetBytes($buffer)
                foreach ($b in $buffer) {
                    if ($b -lt 248) {
                        $chars[$filled] = $alphabet[[int]$b % $alphabet.Length]
                        $filled++
                        if ($filled -ge $targetLength) { break }
                    }
                }
            }
            $effectivePassword = -join $chars
        } finally {
            if ($buffer) { [Array]::Clear($buffer, 0, $buffer.Length) }
            $rng.Dispose()
        }
        $passwordSource = "generated"
    }

    $qualityWire = switch ($DefaultQuality) {
        "lossless" { "HardwareLossless" }
        "adaptive" { "AdaptiveWan" }
        default { "VisualLossless444" }
    }
    $hostConfig = [ordered]@{
        server_addr = $SignalingServer
        stun_primary = $StunPrimary
        stun_secondary = $StunSecondary
        device_id = $DeviceId
        device_name = $DeviceId
        cluster_key = if ($ClusterKey -ne "") { $ClusterKey } else { $null }
        access_password = $effectivePassword
        default_quality = $qualityWire
        target_fps = 120
        max_bitrate_kbps = 150000
        fec_overhead_percent = 20
        retransmit_cache_size = 2048
        service_mode = $true
        dry_run_power = $false
        # Production host must not fall back to the non-decodable synthetic test encoder.
        require_hardware_encoder = $true
    }
    # 使用无 BOM 的 UTF-8 写入，兼容所有 JSON 读取方（PowerShell 5.1 的 Set-Content -Encoding UTF8 会写 BOM）。
    [System.IO.File]::WriteAllText($configPath, ($hostConfig | ConvertTo-Json -Depth 4), (New-Object System.Text.UTF8Encoding($false)))

    switch ($passwordSource) {
        "generated" {
            Write-Host ""
            Write-Host "=================== SAVE YOUR HOST ACCESS PASSWORD ===================" -ForegroundColor Yellow
            Write-Host " Generated host access password (shown once here):" -ForegroundColor Yellow
            Write-Host "   $effectivePassword" -ForegroundColor Cyan
            Write-Host " Save this password now; you will need it to connect to this host." -ForegroundColor Yellow
            Write-Host "=====================================================================" -ForegroundColor Yellow
            Write-Host "Stored in ACL-protected $configPath (not in scheduled task arguments)." -ForegroundColor Gray
        }
        "explicit" {
            Write-Host "[Auth] Access password configured from -AccessPassword / -Password parameter (saved in $configPath)." -ForegroundColor Green
        }
        "existing" {
            Write-Host "[Auth] Preserved existing access password from $configPath (re-running installer does not rotate it)." -ForegroundColor Green
            Write-Host "       Existing access password (for local admin convenience): $effectivePassword" -ForegroundColor Cyan
            Write-Host "       To change it, re-run with -AccessPassword '<new-password>'." -ForegroundColor Gray
        }
        "passwordless" {
            Write-Host "[Auth] Wrote passwordless config (access_password = null) to $configPath due to -AllowPasswordless." -ForegroundColor Red
        }
    }
    Write-Host "[Auth] Note: standalone prismadesk-host requires a non-empty access password unless --no-password is passed (or this script is run with -AllowPasswordless)." -ForegroundColor Gray
    if ([string]::IsNullOrWhiteSpace($ClusterKey)) {
        Write-Warning "cluster_key is not set. On public serverd deployments, set PRISMA_CLUSTER_KEY on serverd and pass -ClusterKey to this script."
    }

    # 清理旧版脚本错误注册的 SCM 服务与同名计划任务。
    sc.exe stop PrismaDeskHost 2>$null | Out-Null
    sc.exe delete PrismaDeskHost 2>$null | Out-Null
    Stop-ScheduledTask -TaskName "PrismaDeskHost" -ErrorAction SilentlyContinue
    Unregister-ScheduledTask -TaskName "PrismaDeskHost" -Confirm:$false -ErrorAction SilentlyContinue

    # CLI 的非可选参数会覆盖 JSON 中的同名值，因此命令行显式传同样内容（含 --device-name）；密钥只留在受 ACL 保护的 JSON 中。
    $taskArgs = "--config-json `"$configPath`" --server `"$SignalingServer`" --stun-primary `"$StunPrimary`" --stun-secondary `"$StunSecondary`" --device-id `"$DeviceId`" --device-name `"$DeviceId`" --quality $DefaultQuality --service-mode"
    Write-Host "[Service] Registering PrismaDeskHost startup scheduled task..." -ForegroundColor Cyan
    $action = New-ScheduledTaskAction -Execute $exePath -Argument $taskArgs
    $trigger = New-ScheduledTaskTrigger -AtStartup
    $principal = New-ScheduledTaskPrincipal -UserId "SYSTEM" -LogonType ServiceAccount -RunLevel Highest
    $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries `
        -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1) -ExecutionTimeLimit ([TimeSpan]::Zero)
    Register-ScheduledTask -TaskName "PrismaDeskHost" -Action $action -Trigger $trigger `
        -Principal $principal -Settings $settings -Force | Out-Null
    Start-ScheduledTask -TaskName "PrismaDeskHost"
    Write-Host "[Service] PrismaDeskHost scheduled task started!" -ForegroundColor Green
}

Write-Host "`nSetup complete! Remember to enable 'Restore on AC Power Loss' in BIOS if using Smart-Plug cold boot." -ForegroundColor Cyan
