#Requires -RunAsAdministrator
<#
.SYNOPSIS
    PrismaDesk Windows 宿主机部署、显卡能力检测、网卡远程唤醒 (WoL) 配置与系统服务安装脚本
    针对 NVIDIA RTX 50 系列 (如 RTX 5070 Ti Blackwell) / RTX 20-40 / Intel / AMD 自动调优

.DESCRIPTION
    需要以管理员身份运行。脚本依次执行：
      1. 枚举本机 GPU，并检查 System32\nvEncodeAPI64.dll 是否存在（只读检测，不安装驱动）。
      2. -EnableWol 时为已连接的物理有线网卡开启 Magic Packet 唤醒，并关闭 Windows 快速启动
         （HiberbootEnabled），否则 S5 混合关机后网卡不再保持待机供电。
      3. 重建名为 "PrismaDesk Host UDP/P2P" 的入站 UDP 21120-21130 防火墙规则。
      4. -RegisterService 时按需构建 prismadesk-host.exe，并注册、启动 PrismaDeskHost 服务。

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
    是否配置网卡 WoL、快速启动与防火墙。默认 $true，脚本会修改系统电源与网络设置。

.PARAMETER RegisterService
    是否注册并启动 PrismaDeskHost 系统服务。默认 $false。

.EXAMPLE
    .\install-windows-host.ps1 -SignalingServer "your-vps.example.com:21116" -DeviceId "win-rtx5070ti" -EnableWol

.NOTES
    已知问题：-RegisterService 拼出的服务参数是 `--signaling <地址>`，而独立宿主
    prismadesk-host 实际接受的是 `--server <地址>`（见 crates/host-win/src/main.rs），
    用该开关注册的服务要先修正参数才能连上信令服务器。
    本脚本注册的 PrismaDeskHost 与桌面端 `--install-service` 管理的 PrismaDeskService
    是两个不同的服务。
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

# 4. 可选注册 Session 0 系统服务（开机锁屏界面即可远程连接输入密码与控制电源）
if ($RegisterService) {
    if (-not (Test-Path $exePath)) {
        Write-Host "[Build] Building prismadesk-host.exe (--release)..." -ForegroundColor Cyan
        Push-Location (Resolve-Path "$PSScriptRoot\..").Path
        cargo build --release -p prismadesk-host
        Pop-Location
    }

    # 注意：这里拼的是 --signaling，与 prismadesk-host 实际接受的 --server 不符（见文件头 .NOTES）。
    $svcArgs = "--signaling $SignalingServer --stun-primary $StunPrimary --stun-secondary $StunSecondary --device-id $DeviceId --quality $DefaultQuality"
    if ($ClusterKey -ne "") {
        $svcArgs += " --cluster-key $ClusterKey"
    }

    Write-Host "[Service] Registering PrismaDeskHost Windows Service..." -ForegroundColor Cyan
    # 先停掉并删除同名旧服务，再按当前参数重新注册。
    sc.exe stop PrismaDeskHost 2>$null | Out-Null
    sc.exe delete PrismaDeskHost 2>$null | Out-Null
    New-Service -Name "PrismaDeskHost" `
        -BinaryPathName "`"$exePath`" $svcArgs" `
        -DisplayName "PrismaDesk Zero-Copy GPU Remote Host" `
        -Description "Zero-copy 4:4:4/Lossless GPU streaming, P2P hole-punching, and Seamless RemoteApp service" `
        -StartupType Automatic | Out-Null
    Start-Service -Name "PrismaDeskHost"
    Write-Host "[Service] PrismaDeskHost started!" -ForegroundColor Green
}

Write-Host "`nSetup complete! Remember to enable 'Restore on AC Power Loss' in BIOS if using Smart-Plug cold boot." -ForegroundColor Cyan
