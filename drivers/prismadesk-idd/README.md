# PrismaDesk IDD 驱动（Windows 虚拟显示器）

这是一个最小可用的 UMDF 2 + IddCx 间接显示驱动，用于给无物理显示器的被控端创建可被 DXGI Desktop Duplication 采集的虚拟显示器，并通过命名管道接受 PrismaDesk 宿主端的创建、调整尺寸和移除命令。

参考并复用了 Microsoft `Windows-driver-samples` 中 `IddSampleDriver` 的 IddCx / SwapChain 框架（MIT License）。

## 功能

- 命名管道 `\\.\pipe\PrismaDeskIddControl`，按行接收 JSON 命令（与 `crates/host-win/src/virtual_display.rs` 的 `notify_idd_driver` 对应）：
  - `{"op":"create","display_id":100,"width":2560,"height":1440,"refresh_hz":120,"dpi_scale_percent":100,"hdr":false,"sandbox":false}`
  - `{"op":"resize","display_id":0,"width":1920,"height":1080,"refresh_hz":60,"dpi_scale_percent":100}`
  - `{"op":"remove","display_id":100}`
- 最多同时挂载 8 块虚拟显示器（`kMaxMonitors`）。
- 显示器使用无 EDID 方式创建，由驱动直接报告目标分辨率和刷新率，因此支持 640x480 到 7680x4320、24Hz 到 360Hz 的任意组合，不依赖 EDID 的像素时钟/时序限制。
- `resize` 通过“移除显示器再以新模式接入”实现，避免 IddCx 版本兼容问题；Windows 会重新枚举该输出，DXGI 捕获端需要重新绑定 Desktop Duplication。
- 驱动启动时如果没有发现任何其他显示输出，会自动创建一块 `1920x1080@60`、`display_id=0` 的默认虚拟屏，保证无物理显示器的被控端能先启动宿主会话，再接收主控端的 `MatchClientDisplays`（resize）请求；若之后宿主侧 DXGI 序号变化导致对未知 `display_id` 的 resize，驱动会把这块自动创建的虚拟屏重绑定到新 id，而不是再创建一块重复屏幕。
- 控制管道由单个工作线程串行处理（保留一个备用监听实例避免连续命令之间连接丢失），并带 1.5 秒空闲读超时；首个管道实例使用 `FILE_FLAG_FIRST_PIPE_INSTANCE`，模式包含 `PIPE_REJECT_REMOTE_CLIENTS`。
- 设备 D0Entry/D0Exit 会启动/停止控制管道，适配器只初始化一次；移除虚拟屏时按 IddCx 契约调用 `IddCxMonitorDeparture`（该调用自身会销毁 `IDDCX_MONITOR` 对象）。
- 运行日志写入 `C:\ProgramData\PrismaDesk\idd-driver.log`，同时输出到 `OutputDebugStringA`。

## 文件

- `Driver.h` / `Driver.cpp`：IddCx 适配器、动态显示器表、模式回调、SwapChain 消费线程。
- `ControlPipe.h` / `ControlPipe.cpp`：命名管道服务端（单线程串行处理 + 备用监听实例）和 JSON 行解析。
- `Log.h` / `Log.cpp`：文件日志和调试输出。
- `PrismaDeskIddDriver.inf`：UMDF + IddCx 安装信息。
- `PrismaDeskIddDriver.vcxproj`：Visual Studio 驱动工程（x64）。
- `scripts/`：`build-driver.ps1`、`sign-driver.ps1`、`install-driver.ps1`、`uninstall-driver.ps1`。

## 构建

需要：

- Visual Studio（含 MSVC C++ 工具链）
- Windows Driver Kit 与 Windows SDK `10.0.26100`（`IddCx.h`、`wdf.h`、`iddcxstub.lib` 等）

> WDK 10.0.26100 的 IDE/MSBuild 集成只支持 Visual Studio 2022（`WindowsUserModeDriver10.0` 平台工具集），在 VS 2026（v145 工具集）上会报 `MSB8020`。因此本工程显式使用 `v145` 工具集，并直接引用 Windows Kits 下的 WDK `IddCx`/`WDF` 头文件和 `iddcxstub.lib`/`WdfDriverStubUm.lib`，不依赖 WDK 的 VS 平台工具集集成；如在 VS 2022 上构建，请把 `PrismaDeskIddDriver.vcxproj` 中的 `PlatformToolset` 改为 `v143`。

推荐使用脚本：

```powershell
.\drivers\prismadesk-idd\scripts\build-driver.ps1
```

脚本会加载 Visual Studio 开发环境、检查 WDK 的 `IddCx.h`，执行 MSBuild Rebuild，并把 `PrismaDeskIddDriver.dll` 和源 INF 复制到 `drivers\prismadesk-idd\out\staging`（`-Configuration Debug` 可切换配置，`-StagingDir` 可指定输出目录）。中间产物位于 `out\obj` 和 `out\bin`，已被 `.gitignore` 忽略。

也可以直接在 Visual Studio 中打开 `PrismaDeskIddDriver.vcxproj` 选择 `Release | x64` 构建，或手动执行：

```powershell
msbuild drivers\prismadesk-idd\PrismaDeskIddDriver.vcxproj /p:Configuration=Release /p:Platform=x64
```

## 签名与安装（脚本）

脚本都位于 `drivers/prismadesk-idd/scripts/`，编译、签名、安装、卸载互相独立：

1. 编译（无需管理员）：

```powershell
.\drivers\prismadesk-idd\scripts\build-driver.ps1
```

2. 签名：

- 开发自签（管理员 PowerShell，会创建/复用 `CN=PrismaDesk IDD Test Signing` 测试证书，导出到 `out\certs\PrismaDeskIddTest.cer`）：

```powershell
.\drivers\prismadesk-idd\scripts\sign-driver.ps1 -Test -TrustTestCertificate -EnableTestSigning
```

  - 如果 Secure Boot 处于开启状态，Windows 会保护 `testsigning` BCD 设置，`bcdedit` 无法写入；此时脚本只签名并提示，不会强行修改启动配置。
  - 正确顺序：先在固件（UEFI）中关闭 Secure Boot 并保存启动回 Windows，再以管理员运行上面的脚本（或单独执行 `bcdedit /set testsigning on`），然后重启。
  - `-TrustTestCertificate` 会把证书加入本机 `Root` 和 `TrustedPublisher` 存储（需要管理员）。
  - `-EnableTestSigning` 会执行 `bcdedit /set testsigning on` 修改启动配置，必须重启才生效。
  - 如果只传 `-Test`，脚本会签名但不会自动信任证书或修改启动配置，会输出后续手工步骤。

- 正式证书签名（证书需已安装在 `CurrentUser\My` 或 `LocalMachine\My` 且带私钥；可选 `-TimestampUrl`）：

```powershell
.\drivers\prismadesk-idd\scripts\sign-driver.ps1 -CertificateThumbprint <证书指纹>
```

  正式分发需要通过 Microsoft Partner Center / Hardware Dev Center 完成 Attestation Signing 或使用 EV 签名，自签证书仅用于开发机测试签名环境。

3. 安装（管理员 PowerShell）：

```powershell
.\drivers\prismadesk-idd\scripts\install-driver.ps1
```

脚本会调用 WDK 自带的 `devcon.exe`：首次创建根枚举设备 `Root\PrismaDeskIddDriver` 并安装驱动，已有设备时执行更新；随后等待设备进入 `OK` 状态并检查 `\\.\pipe\PrismaDeskIddControl` 是否出现。默认使用 `out\staging`，也可传 `-StagingDir`。

4. 卸载（管理员 PowerShell）：

```powershell
.\drivers\prismadesk-idd\scripts\uninstall-driver.ps1
```

脚本会移除 PrismaDesk IDD 设备并删除 DriverStore 中对应的 `oemXX.inf` 驱动包；不会自动关闭 `testsigning`，需要时手动执行 `bcdedit /set testsigning off` 并重启。

安装后也可以手动检查：

```powershell
Get-PnpDevice -Class Display -PresentOnly | Select-Object FriendlyName, Status, InstanceId
Get-Content C:\ProgramData\PrismaDesk\idd-driver.log -Wait
```

## 手动验证管道

驱动端 DACL 使用 `IU`，交互式登录用户可以写入管道命令：

```powershell
$pipe = New-Object System.IO.Pipes.NamedPipeClientStream('.', 'PrismaDeskIddControl', [System.IO.Pipes.PipeDirection]::Out)
$pipe.Connect(2000)
$writer = New-Object System.IO.StreamWriter($pipe)
$writer.WriteLine('{"op":"resize","display_id":0,"width":2560,"height":1440,"refresh_hz":120,"dpi_scale_percent":100}')
$writer.Flush()
$pipe.Dispose()
```

随后可以查看日志确认 `monitor arrived ... mode=2560x1440@120`，并在系统显示设置或 DXGI 枚举结果中看到新的分辨率。

如果机器上已有其他输出（例如 RDP 会话的 Microsoft Remote Display Adapter），自动默认虚拟屏不会创建；此时先用上面的管道发送 `create`：

```powershell
$writer.WriteLine('{"op":"create","display_id":0,"width":1920,"height":1080,"refresh_hz":60,"dpi_scale_percent":100,"hdr":false,"sandbox":false}')
```

## 已知限制 / 后续配套修改

- `dpi_scale_percent` 和 `hdr` 目前只记录在驱动配置中，未实现 Windows DPI 物理尺寸推导或 HDR10 元数据输出。
- 管道 DACL 允许交互式登录用户（`IU`）写入以便普通桌面权限的 PrismaDesk 宿主使用；阻止了远程客户端和首个实例抢占，但同一交互用户仍可访问该本地管道。
- 没有 EDID，Windows 会显示为通用显示器，无法反映真实厂商/序列号信息。
- `resize` 会触发一次显示器热插拔；宿主端 `WinBackend` 需要能容忍短暂的 Desktop Duplication `ACCESS_LOST` 并重新绑定（现有代码已有重绑逻辑，但还需在真实无显示器环境验证）。
- 宿主端仍需修改：零显示器时允许会话启动、虚拟 display_id 与 DXGI 实际输出序号对齐、主控端上报真实显示器原生分辨率等（见仓库现有 `VirtualDisplayController` / `WinBackend` 代码路径）。
