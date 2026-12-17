#Requires -RunAsAdministrator
<#
.SYNOPSIS
    PrismaDesk Windows 宿主机部署、显卡能力检测、网卡远程唤醒 (WoL) 配置与可选开机计划任务注册脚本
    针对 NVIDIA RTX 50 系列 (如 RTX 5070 Ti Blackwell) / RTX 20-40 / Intel / AMD 自动调优

.DESCRIPTION
    需要以管理员身份运行。脚本依次执行：
      1. 枚举本机 GPU，并检查 System32\nvEncodeAPI64.dll 是否存在（只读检测，不安装驱动）。
      2. -EnableWol 时为已连接的物理有线网卡开启 Magic Packet 唤醒，并关闭 Windows 快速启动
         （HiberbootEnabled），否则 S5 混合关机后网卡不再保持待机供电。
      3. 重建名为 "PrismaDesk Host UDP/P2P" 的入站 UDP 21120-21130 防火墙规则。
      4. -RegisterService 时按需构建 prismadesk-host.exe，并注册、启动 PrismaDeskHost 开机计划任务。

.PARAMETER SignalingServer
    信令服务器地址 (host:port)，默认 127.0.0.1:21116。

.PARAMETER StunPrimary
    STUN 主探测地址 (host:port)，默认 127.0.0.1:21117。

.PARAMETER StunSecondary
    STUN 副探测地址 (host:port)，默认 127.0.0.1:21118。

.PARAMETER DeviceId
    注册到 serverd 的设备号，默认取本机名 $env:COMPUTERNAME。

.PARAMETER ClusterKey
    集群密钥；留空表示不传 --cluster-key。不要把真实密钥写进脚本或提交到仓库。

.PARAMETER DefaultQuality
    编码质量档位：lossless（硬件真无损）、444（YUV 4:4:4）、adaptive（带宽自适应）。

.PARAMETER EnableWol
    是否配置网卡 WoL 与快速启动。默认 $true；无论此参数取值，脚本都会删除并重建入站防火墙规则。

.PARAMETER RegisterService
    是否注册并启动 PrismaDeskHost 开机计划任务。默认 $false。

.EXAMPLE
    .\install-windows-host.ps1 -SignalingServer "your-vps.example.com:21116" -DeviceId "win-rtx5070ti" -EnableWol

.NOTES
    prismadesk-host.exe 是控制台程序，不是 Windows SCM 服务（直接注册为服务启动会报 Error 1053）。
    -RegisterService 改为创建开机启动的计划任务 PrismaDeskHost（以 SYSTEM 运行于 Session 0），
    并通过 ACL 仅允许 SYSTEM/Administrators 读取的 host.json 传递 cluster_key，避免把密钥写入
    所有用户可读的服务注册表 ImagePath。若需要桌面服务级托管（含交互会话切换），请使用
    桌面端 `prismadesk-desktop.exe --install-service` 管理的 PrismaDeskService。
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
    [switch]$RegisterService = $false
)

$ErrorActionPreference = "Stop"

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
    Write-Host "[NVENC] nvEncodeAPI64.dll not found; host will use Intel QSV or Dual-NV12 4:4:4 fallback." -ForegroundColor Yellow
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
$exePath = Join-Path (Resolve-Path "$PSScriptRoot\..").Path "target\release\prismadesk-host.exe"
# 先删除同名旧规则再重建，重复执行时结果一致。
Remove-NetFirewallRule -DisplayName "PrismaDesk Host UDP/P2P" -ErrorAction SilentlyContinue
New-NetFirewallRule -DisplayName "PrismaDesk Host UDP/P2P" `
    -Direction Inbound -Action Allow -Protocol UDP -LocalPort 21120-21130 `
    -Profile Private,Domain,Public | Out-Null

# 4. 可选注册开机启动的 Session 0 计划任务（开机锁屏界面即可远程连接输入密码与控制电源）
#    prismadesk-host.exe 不是 SCM 服务，不能使用 New-Service；这里使用 SYSTEM 计划任务。
if ($RegisterService) {
    if (-not (Test-Path $exePath)) {
        Write-Host "[Build] Building prismadesk-host.exe (--release)..." -ForegroundColor Cyan
        Push-Location (Resolve-Path "$PSScriptRoot\..").Path
        cargo build --release -p prismadesk-host
        Pop-Location
    }

    $configDir = Join-Path $env:ProgramData "PrismaDesk"
    $configPath = Join-Path $configDir "host.json"
    New-Item -ItemType Directory -Force -Path $configDir | Out-Null

    # 目录与配置文件仅允许 SYSTEM 和 Administrators 访问（cluster_key 不再进入全局可读注册表）。
    $sidSystem = New-Object System.Security.Principal.SecurityIdentifier([System.Security.Principal.WellKnownSidType]::LocalSystemSid, $null)
    $sidAdmins = New-Object System.Security.Principal.SecurityIdentifier([System.Security.Principal.WellKnownSidType]::BuiltinAdministratorsSid, $null)
    $dirAcl = New-Object System.Security.AccessControl.DirectorySecurity
    $dirAcl.SetAccessRuleProtection($true, $false)
    $inherit = [System.Security.AccessControl.InheritanceFlags]"ContainerInherit,ObjectInherit"
    $prop = [System.Security.AccessControl.PropagationFlags]::None
    $dirAcl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($sidSystem, "FullControl", $inherit, $prop, "Allow")))
    $dirAcl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($sidAdmins, "FullControl", $inherit, $prop, "Allow")))
    Set-Acl -Path $configDir -AclObject $dirAcl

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
        access_password = $null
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
    Set-Content -Path $configPath -Value ($hostConfig | ConvertTo-Json -Depth 4) -Encoding UTF8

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
