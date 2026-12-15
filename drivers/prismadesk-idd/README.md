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
- `ControlPipe.h` / `ControlPipe.cpp`：命名管道服务端（4 个监听线程）和 JSON 行解析。
- `Log.h` / `Log.cpp`：文件日志和调试输出。
- `PrismaDeskIddDriver.inf`：UMDF + IddCx 安装信息。
- `PrismaDeskIddDriver.vcxproj`：Visual Studio 驱动工程（x64）。

## 构建

需要：

- Visual Studio（含 MSVC C++ 工具链）
- Windows Driver Kit 与 Windows SDK `10.0.26100`（`IddCx.h`、`wdf.h`、`iddcxstub.lib` 等）

在 Visual Studio 中打开 `PrismaDeskIddDriver.vcxproj`，选择 `Release | x64` 构建；或使用开发者命令行：

```powershell
msbuild drivers\prismadesk-idd\PrismaDeskIddDriver.vcxproj /p:Configuration=Release /p:Platform=x64
```

当前这台测试机没有安装 WDK，所以源码只用 NuGet 的 WDK 头文件/库做过单独编译和链接检查，尚未在本机生成带签名的驱动安装包。

## 签名、安装与测试签名

驱动需要管理员权限安装，并且必须被 Windows 信任：

- 正式分发：使用 EV 证书或通过 Microsoft Partner Center / Hardware Dev Center 完成 Attestation Signing。
- 本地开发验证：需要自签名证书 + 测试签名：

```powershell
# 管理员 PowerShell：生成测试证书并签名（示例）
# 1. 把构建输出的 PrismaDeskIddDriver.dll 和 PrismaDeskIddDriver.inf 复制到同一个 staging 目录
# 2. 生成带私钥的自签证书（Code Signing EKU）
# 3. inf2cat /driver:drivers\prismadesk-idd\staging /os:10_X64
# 4. signtool sign /fd sha256 /f test.pfx /p <密码> staging\PrismaDeskIddDriver.cat
# 5. bcdedit /set testsigning on
# 6. 关闭 Secure Boot（若已开启）并重启
```

注意：本机当前 `Secure Boot = 1`、测试签名未开启，当前会话也不是管理员（`admin=False`）。因此在本机加载自签驱动需要你先在固件里关闭 Secure Boot、开启测试签名并重启，再用管理员 PowerShell 安装（请在包含 DLL 和 INF 的 staging 目录执行，或把 INF 路径指向该目录）：

```powershell
pnputil /add-driver drivers\prismadesk-idd\PrismaDeskIddDriver.inf /install
```

安装后检查：

```powershell
Get-PnpDevice -Class Display -PresentOnly | Select-Object FriendlyName, Status, InstanceId
Get-Content C:\ProgramData\PrismaDesk\idd-driver.log -Wait
```

## 手动验证管道

管理员或普通用户都可以向管道写入命令（驱动端设置了允许 Authenticated Users 读写）：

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
