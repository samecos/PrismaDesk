# PrismaDesk IDD 驱动（Windows 虚拟显示器）

这是一个最小可用的 UMDF 2 + IddCx 间接显示驱动，用于给无物理显示器的被控端创建可被 DXGI Desktop Duplication 采集的虚拟显示器，并通过命名管道接受 PrismaDesk 宿主端的创建、调整尺寸和移除命令。

参考并复用了 Microsoft `Windows-driver-samples` 中 `IddSampleDriver` 的 IddCx / SwapChain 框架（MIT License）。

## 功能与控制协议

- 命名管道 `\\.\pipe\PrismaDeskIddControl` 使用双向字节流；请求和应答均为“一行一个 UTF-8 JSON 对象”。驱动串行处理命令，并按相同顺序逐行写回应答，仍保留备用监听实例避免连续短连接的竞争。
- 请求可携带非负整数 `request_id`（范围 0 到 2^64-1），缺失时为 0；驱动在应答中原样返回。即使 JSON/命令无效也会尽力返回 `op=invalid`、`request_id=0` 的失败应答，因此宿主不能把“写入成功”当作“创建成功”。
- 支持的操作：

  ```json
  {"op":"capabilities","request_id":41}
  {"op":"create","request_id":42,"display_id":100,"width":2560,"height":1440,"refresh_hz":120,"dpi_scale_percent":100,"hdr":false,"sandbox":false}
  {"op":"resize","request_id":43,"display_id":100,"width":1920,"height":1080,"refresh_hz":60,"dpi_scale_percent":100}
  {"op":"remove","request_id":44,"display_id":100}
  ```

- 每个应答都包含 `request_id`、`op`、`display_id`、`ok`、`error`、`max_monitors` 和 `active_monitors`。成功时 `ok=true` 且 `error=""`；失败时 `ok=false` 且 `error` 是稳定的机器可读错误码。
- `capabilities` 可在创建前查询本适配器的连接器预算和当前数量：

  ```json
  {"request_id":41,"op":"capabilities","display_id":0,"ok":true,"error":"","max_monitors":64,"active_monitors":2}
  ```

- `create` 只有在 `IddCxMonitorCreate` 和 `IddCxMonitorArrival` 都成功后才返回成功；相同 `display_id`、相同几何参数的重复创建是幂等成功，并返回现有 arrival 身份。几何参数变化时走“移除后重新 arrival”的替换路径。
- `resize` 只有在替换后的 `IddCxMonitorArrival` 成功后才返回成功。未知 `display_id` 返回 `display_not_found`：不会按 DXGI 枚举顺序猜测旧屏，也不会隐式把 resize 变成 create。相同模式的 resize 仅更新记录并返回现有身份。
- `remove` 只有在 `IddCxMonitorDeparture` 成功后才返回成功。按照 [IddCx 对象生命周期](https://learn.microsoft.com/en-us/windows-hardware/drivers/display/iddcx-objects)，departure 调用会销毁 monitor 对象，所以即使返回错误也会清理旧句柄和槽位，但 `ok=false` 表示 OS 移除未获确认；宿主必须重新枚举，不能重试旧对象。
- 成功的 create/resize 还返回以下可选字段（无可用身份或失败的应答中省略）：
  - `os_adapter_luid_high` / `os_adapter_luid_low` / `os_target_id`：直接来自 `IDARG_OUT_MONITORARRIVAL` 的 `OsAdapterLuid` 和 `OsTargetId`，标识本次 arrival 暴露给 Windows 的显示目标。
  - `connector_index`：传给 `IddCxMonitorCreate` 的稳定连接器索引；不是 DXGI 输出序号，宿主不应自行假定它与 `OsTargetId` 相等。
  - `container_id`：由逻辑 `display_id` 生成的稳定 GUID，在同一驱动实例的重建/resize 间保持不变。

  成功示例（数值仅为协议演示）：

  ```json
  {"request_id":42,"op":"create","display_id":100,"ok":true,"error":"","max_monitors":64,"active_monitors":3,"os_adapter_luid_high":0,"os_adapter_luid_low":123456,"os_target_id":3,"connector_index":2,"container_id":"50524953-4D41-4445-534B-000000000064"}
  ```

  容量耗尽示例：

  ```json
  {"request_id":42,"op":"create","display_id":100,"ok":false,"error":"monitor_limit","max_monitors":64,"active_monitors":64}
  ```

- 常见错误码包括 `invalid_command`、`line_too_long`、`adapter_not_ready`、`invalid_geometry`、`monitor_limit`、`display_not_found`、`iddcx_monitor_create_failed`、`iddcx_monitor_arrival_failed`、`iddcx_monitor_departure_failed` 和 `internal_error`。具体 NTSTATUS 仍写入驱动日志，失败应答不伪造 OS 目标身份。
- 每块屏独立支持 640x480 到 7680x4320、24Hz 到 360Hz 的任意合法组合，不依赖 EDID 像素时钟，也不存在固定“4×4K”模板。
- 驱动启动时如果没有发现任何其他显示输出，会自动创建一块 `1920x1080@60`、`display_id=0` 的默认虚拟屏。宿主后续必须显式使用该逻辑 ID 操作它，而不是使用 DXGI ordinal。
- 控制管道仍由单个工作线程串行处理，带 1.5 秒空闲 I/O 超时；首个实例使用 `FILE_FLAG_FIRST_PIPE_INSTANCE`，模式包含 `PIPE_REJECT_REMOTE_CLIENTS`。
- 设备 D0Entry/D0Exit 启动/停止控制管道；成功移除虚拟屏时调用 `IddCxMonitorDeparture`，不得再次 `WdfObjectDelete` 同一个 monitor 对象。
- 运行日志写入 `C:\ProgramData\PrismaDesk\idd-driver.log`，同时输出到 `OutputDebugStringA`。

## 容量声明与显示身份

`IDDCX_ADAPTER_CAPS.MaxMonitorsSupported` 的含义是“可同时连接的显示器上限”，而本机 WDK 10.0.26100.0 的 `IddCx.h` 和 Microsoft 文档都明确要求 `ConnectorIndex` 位于 `0..MaxMonitorsSupported-1`。因此不能通过把数组换成 `vector` 就诚实宣称“无限显示器”：

- [IDDCX_ADAPTER_CAPS](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/iddcx/ns-iddcx-iddcx_adapter_caps)
- [IDDCX_MONITOR_INFO / ConnectorIndex](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/iddcx/ns-iddcx-iddcx_monitor_info)

本驱动将 `MaxMonitorsSupported` 声明为 **64 个虚拟连接器/适配器**。这是有意的驱动资源预算：每个活动显示器可能持有一个 D3D11 设备和一个 SwapChain 消费线程，不能接受本地管道客户端无上限地增长这些资源。它不是 Microsoft 公布的 Windows 硬上限，也不代表任何 GPU 都能以任意模式流畅运行 64 屏；实际创建可能更早因 IddCx、WDF、D3D11、渲染 GPU 或内存资源失败。宿主应先查询 `capabilities`，并以每条命令的真实失败应答降级。

显示器表使用 `std::vector<MonitorSlot>`，创建时复用空槽或按需追加，删除时清空槽位而不移动其他槽的 `ConnectorIndex`。容量判断与 IddCx 声明使用同一个 `kMaxMonitors`，不会再出现固定 8 项数组与能力声明脱节。

`OsAdapterLuid + OsTargetId` 是 IddCx 官方提供给配套应用的身份通道；Microsoft 特别说明驱动不应依赖 `ConnectorIndex` 到 `OsTargetId` 的内部映射：[IDARG_OUT_MONITORARRIVAL](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/iddcx/ns-iddcx-idarg_out_monitorarrival)。该身份对应**某次 arrival**，resize 的热插拔/回滚可能改变目标标识，宿主必须重新枚举。驱动不生成、不猜测也不返回 DXGI ordinal。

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

## 手动验证管道（仅限获批测试机）

以下操作会改变测试机的真实显示拓扑，本次源码改造不执行该步骤。驱动端 DACL 允许交互式登录用户读写管道；客户端必须使用 `PipeDirection.InOut`，发送一行后读取一行应答：

```powershell
$pipe = [System.IO.Pipes.NamedPipeClientStream]::new(
    '.',
    'PrismaDeskIddControl',
    [System.IO.Pipes.PipeDirection]::InOut)
$pipe.Connect(2000)
$writer = [System.IO.StreamWriter]::new($pipe)
$reader = [System.IO.StreamReader]::new($pipe)
$writer.WriteLine('{"op":"capabilities","request_id":41}')
$writer.Flush()
$reader.ReadLine()
$writer.WriteLine('{"op":"create","request_id":42,"display_id":100,"width":2560,"height":1440,"refresh_hz":120,"dpi_scale_percent":100,"hdr":false,"sandbox":false}')
$writer.Flush()
$response = $reader.ReadLine()
$response
$pipe.Dispose()
```

只有 `$response` 中 `request_id=42`、`op=create`、`display_id=100` 且 `ok=true` 才能认定创建成功。应再检查日志中的 `monitor arrived ... mode=2560x1440@120`，并用 QueryDisplayConfig 验证 LUID/TargetId 关联。返回 `ok=false` 或读取/连接超时时均按失败处理，不得仅依据 `WriteLine` 成功发布虚拟屏。

纯编译验证（不安装、不签名、不改变显示状态）：

```powershell
.\drivers\prismadesk-idd\scripts\build-driver.ps1
```

预期脚本以退出码 0 完成，MSBuild 报告 0 错误，并在 `out\staging` 生成 DLL 和 INF。该检查不能替代真机热插拔、DXGI Desktop Duplication 重绑、资源耗尽和多客户端协议测试。

## 宿主集成注意点 / 已知限制

1. **宿主代码必须同步升级读写路径。** 当前历史客户端只以 write 方式打开管道；与本驱动配套时应改为 read/write，维护 `request_id` 关联，并等待匹配且 `ok=true` 的应答后再更新 `DisplayTopology`。`create`、`resize`、`remove` 的失败都不能被忽略。
2. **不要再用 DXGI ordinal 当 `display_id`。** 首选直接用 `DISPLAYCONFIG_PATH_TARGET_INFO.adapterId`（LUID 高低两部分）与 `id` 匹配应答中的 `OsAdapterLuid/OsTargetId`。需要跨 arrival 关联时，用 `QueryDisplayConfig` + `DisplayConfigGetDeviceInfo` 取得 target 的 `DevicePath`，再通过 CfgMgr/SetupAPI 查询 monitor 的 `ContainerId`，与应答的 `container_id` 对照。枚举序号只可用于本次遍历，不可持久化。
3. **resize 是热插拔。** 宿主的 Desktop Duplication 必须容忍 `ACCESS_LOST` 并重新绑定。新模式 arrival 失败时驱动会尝试恢复旧模式，但应答仍为 `ok=false`，且恢复后的 target 也可能重新枚举；旧模式 departure 失败时则直接中止替换，避免可能重复接入。任何替换失败后都应重新 QueryDisplayConfig，而不是沿用旧 ordinal/target。`ok=true` 仅证明 IddCx 已接受 arrival，不等于 SwapChain/DXGI 采集已经就绪。
4. **按真实能力失败降级。** `monitor_limit` 表示本 IDD 适配器 64 个连接器的明确预算已耗尽；其他 `iddcx_*_failed` 或资源异常也必须减少虚拟屏或改用已有真实输出。不得预先按 4 屏、4K 或同质化分辨率拒绝合法请求，也不得在失败后继续通告一个无法采集的逻辑屏。
5. `dpi_scale_percent` 和 `hdr` 目前只记录在驱动配置中，未实现 Windows DPI 物理尺寸推导或 HDR10 元数据输出。
6. 管道 DACL 允许交互式登录用户（`IU`）读写，以便普通桌面权限的 PrismaDesk 宿主使用；阻止了远程客户端和首个实例抢占，但同一交互用户仍可访问该本地管道。
7. 没有 EDID，Windows 会显示为通用显示器，无法反映真实厂商/序列号信息。
8. 本次纵向改造只覆盖驱动侧。零显示器会话启动、主控异构模式上报、宿主拓扑提交和采集端稳定身份绑定仍需在对应宿主模块落地并做真机验证。
