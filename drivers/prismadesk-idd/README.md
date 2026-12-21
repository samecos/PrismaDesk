# PrismaDesk IDD 驱动（Windows 虚拟显示器）

这是一个 UMDF 2 + IddCx 间接显示驱动。PrismaDesk 宿主通过命名管道管理虚拟屏，通过 DXGI Desktop Duplication 采集画面。驱动本身不做读回、缩放或视频编码。

参考并复用了 Microsoft `Windows-driver-samples` 中 `IddSampleDriver` 的 IddCx / SwapChain 框架（MIT License）。

## 功能与控制协议

- 命名管道 `\\.\pipe\PrismaDeskIddControl` 使用双向字节流；请求和应答均为“一行一个 UTF-8 JSON 对象”。驱动串行处理命令，并按相同顺序逐行写回应答，仍保留备用监听实例避免连续短连接的竞争。
- 请求必须携带非零整数 `request_id`（范围 1 到 2^64-1），驱动在应答中原样返回。缺失或为 0 时返回 `request_id_required`，且不会执行命令；即使 JSON/命令无效也会尽力返回失败应答，因此宿主不能把“写入成功”当作“创建成功”。
- 支持的操作：

  ```json
  {"op":"capabilities","request_id":41}
  {"op":"stats","request_id":45,"display_id":100}
  {"op":"create_owned","request_id":42,"display_id":100,"width":2560,"height":1440,"refresh_hz":120,"dpi_scale_percent":100,"hdr":false,"sandbox":false,"owner_token":"example-session-a"}
  {"op":"resize_owned","request_id":43,"display_id":100,"width":1920,"height":1080,"refresh_hz":60,"dpi_scale_percent":100,"owner_token":"example-session-a"}
  {"op":"remove_owned","request_id":44,"display_id":100,"owner_token":"example-session-a"}
  ```

- 每个应答都包含 `request_id`、`op`、`display_id`、`ok`、`error`、`max_monitors` 和 `active_monitors`。成功时 `ok=true` 且 `error=""`；失败时 `ok=false` 且 `error` 是稳定的机器可读错误码。外部 `create` / `create_owned` / `resize` / `resize_owned` / `remove` / `remove_owned` / `stats` 的 `display_id` 必须是非零无符号 32 位整数；0 仅限驱动内部 headless 引导，不对外开放。`capabilities` 的 `display_id` 可省略（默认 0），显式提供时必须是无符号 32 位整数 0；负数、非数字、错误类型或非零值均在执行前拒绝。
- `capabilities` 可在创建前查询本适配器的连接器预算和当前数量：

  ```json
  {"request_id":41,"op":"capabilities","display_id":0,"ok":true,"error":"","max_monitors":16,"active_monitors":2}
  ```

- 外部创建只支持 `create_owned`，并遵循“仅新增”语义：只要驱动槽位中已经存在相同 `display_id`，就在任何几何修改或 IddCx 调用之前返回 `display_already_exists`；即使几何参数相同也不会覆盖、复用或取得该屏。无同号槽位时，`create_owned` 缺失或非法 `owner_token` 在解析阶段返回 `invalid_command`，旧 `create` 在执行前返回 `ownership_required`，只有驱动内部 headless 引导可以不携带令牌；通过租约检查后才校验几何，非法时返回 `invalid_geometry`。需要改变模式时必须显式使用 `resize_owned`。创建只有在 `IddCxMonitorCreate` 和 `IddCxMonitorArrival` 都成功后才返回成功；若 arrival 后响应构造抛异常，只要匹配活动槽位仍存在就保留原租约，使未确认创建的补偿删除仍可执行。
- `create_owned` 必须额外携带 `owner_token`。令牌是 1 到 128 字节的 ASCII 字母、数字、`-`、`_` 组合，代表一次宿主会话租约；驱动把它绑定到新创建的槽位，并在最终删除或设备关闭时清除。令牌用于防止新旧宿主交接时的误删，不是身份认证密钥，也不能替代管道 DACL。
- `remove_owned` 必须携带与当前槽位完全相同的 `owner_token`；`remove_owned` 缺失、为空或携带非法令牌时在解析阶段返回 `invalid_command`，目标 `display_id` 不存在时返回 `display_not_found`；同号存在时旧 `remove`（不携带令牌）返回 `ownership_required`，`remove_owned` 槽位没有租约或令牌不匹配返回 `ownership_mismatch`。以上拒绝都不会执行 departure。因此创建应答丢失后，旧会话只能用原令牌补偿清理自己的输出，不能凭数字 ID 删除新会话输出。
- 新旧版本兼容：旧驱动不认识 `create_owned` / `resize_owned` / `remove_owned`，会返回 `invalid_command`；新版宿主不得回退到可能覆盖、替换或误删的旧动词。旧宿主对新驱动使用旧 `create` / `resize` / `remove` 会得到 `ownership_required`，但同号已存在、缺失目标或几何/解析错误可能先命中各自校验，并非一律 `ownership_required`。旧解析器可能在解析 `display_id` 前拒绝未知动词，因此新版宿主仅当原始 JSON 回执显式存在 `display_id=0`（数值 0，不是默认缺省）、显式存在 `ok=false`、`request_id` 非零且匹配请求、owned op 匹配且 `error="invalid_command"` 时，才归类为 `ownership_protocol_unsupported` 执行前拒绝。其他错误码、非零或不匹配的 `display_id`/`request_id`/op，以及缺少显式 `display_id` 或 `ok` 字段的原始回执均按未确认写入处理：不建立会话所有权、不发布到广告拓扑，但新建 ID 会登记一次同租约原 ID 的补偿清理（与宿主 `virtual_display.rs` 语义对齐），并非完全不触发清理。旧只写管道没有应答，任何写入仍只算未确认。
- `resize_owned` 必须携带当前槽位的同一 `owner_token`；`resize_owned` 缺失、为空或携带非法令牌在解析阶段返回 `invalid_command`，几何参数非法先返回 `invalid_geometry`，未知 `display_id` 返回 `display_not_found`（不会隐式把 resize 变成 create）。同号存在时旧 `resize`（不携带令牌）返回 `ownership_required`，`resize_owned` 槽位没有租约或令牌不匹配返回 `ownership_mismatch`。授权在配置复制、DPI 更新或任何 IddCx departure 之前完成，因此“模式不变、只改 DPI”也不能绕过租约。只有授权后才执行替换，且只有在替换后的 `IddCxMonitorArrival` 成功时才返回成功；成功替换或成功回滚后仍保留原租约。替换 departure 失败或回滚失败后槽位清空时，异常安全清理守卫会删除该槽位租约，即使错误字符串构造抛异常也不会遗留租约侧表项。
- 宿主 legacy `MatchClientDisplays` 遇到预存或其他会话的虚拟屏时跳过模式调整，保留原模式并通过警告报告降级；只有本会话拥有的屏才发送 `resize_owned`。这意味着旧客户端不再能借 legacy 匹配改变预存屏模式，但屏幕数量不足时仍可通过 `create_owned` 新建本会话自有屏。
- 通过上述所有权校验后，`remove_owned` 只有在 `IddCxMonitorDeparture` 成功后才返回成功。按照 [IddCx 对象生命周期](https://learn.microsoft.com/en-us/windows-hardware/drivers/display/iddcx-objects)，departure 调用会销毁 monitor 对象，所以即使返回错误也会清理旧句柄和槽位，但 `ok=false` 表示 OS 移除未获确认；宿主必须重新枚举，不能重试旧对象。
- 成功的 create/resize 还返回以下可选字段（无可用身份或失败的应答中省略）：
  - `os_adapter_luid_high` / `os_adapter_luid_low` / `os_target_id`：直接来自 `IDARG_OUT_MONITORARRIVAL` 的 `OsAdapterLuid` 和 `OsTargetId`，标识本次 arrival 暴露给 Windows 的显示目标。
  - `connector_index`：传给 `IddCxMonitorCreate` 的稳定连接器索引；不是 DXGI 输出序号，宿主不应自行假定它与 `OsTargetId` 相等。
  - `container_id`：由逻辑 `display_id` 生成的稳定 GUID，在同一驱动实例的重建/resize 间保持不变。

  成功示例（数值仅为协议演示）：

  ```json
  {"request_id":42,"op":"create_owned","display_id":100,"ok":true,"error":"","max_monitors":16,"active_monitors":3,"os_adapter_luid_high":0,"os_adapter_luid_low":123456,"os_target_id":3,"connector_index":2,"container_id":"50524953-4D41-4445-534B-000000000064"}
  ```

  容量耗尽示例：

  ```json
  {"request_id":42,"op":"create_owned","display_id":100,"ok":false,"error":"monitor_limit","max_monitors":16,"active_monitors":16}
  ```

- 常见错误码包括 `invalid_command`、`request_id_required`、`line_too_long`、`adapter_not_ready`、`invalid_geometry`、`monitor_limit`、`display_already_exists`、`ownership_required`、`ownership_mismatch`、`display_not_found`、`iddcx_monitor_create_failed`、`iddcx_monitor_arrival_failed`、`iddcx_monitor_departure_failed` 和 `internal_error`。具体 NTSTATUS 仍写入驱动日志，失败应答不伪造 OS 目标身份。
- 每块虚拟屏按操作端请求独立设置模式。驱动接受 640x480 到 7680x4320、24Hz 到 360Hz 范围内的合法组合，不依赖 EDID 像素时钟。各屏可以使用不同的分辨率和刷新率。
- 驱动只在成功枚举且显示输出数为零时自动创建 `1920x1080@60`、`display_id=0` 的默认虚拟屏。[Session 0 下 EnumOutputs 可能不可用](https://learn.microsoft.com/en-us/windows/win32/api/dxgi/nf-dxgi-idxgiadapter-enumoutputs)，此时保留显式创建路径。
- 控制管道仍由单个工作线程串行处理，带 1.5 秒空闲 I/O 超时；首个实例使用 `FILE_FLAG_FIRST_PIPE_INSTANCE`，模式包含 `PIPE_REJECT_REMOTE_CLIENTS`。
- 设备 D0Entry/D0Exit 启动/停止控制管道；成功移除虚拟屏时调用 `IddCxMonitorDeparture`，不得再次 `WdfObjectDelete` 同一个 monitor 对象。
- 运行日志写入 `C:\ProgramData\PrismaDesk\idd-driver.log`，同时输出到 `OutputDebugStringA`。

## 容量声明与显示身份

`IDDCX_ADAPTER_CAPS.MaxMonitorsSupported` 的含义是“可同时连接的显示器上限”，而本机 WDK 10.0.26100.0 的 `IddCx.h` 和 Microsoft 文档都明确要求 `ConnectorIndex` 位于 `0..MaxMonitorsSupported-1`。因此不能通过把数组换成 `vector` 就诚实宣称“无限显示器”：

- [IDDCX_ADAPTER_CAPS](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/iddcx/ns-iddcx-iddcx_adapter_caps)
- [IDDCX_MONITOR_INFO / ConnectorIndex](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/iddcx/ns-iddcx-iddcx_monitor_info)

本驱动将 `MaxMonitorsSupported` 声明为 **16 个虚拟连接器/适配器**。这是 IddCx 的运行时上限：`IddCxAdapterInitAsync` 在 `MaxMonitorsSupported` 大于 16 时返回 `STATUS_INVALID_PARAMETER`（在 `IddCx.dll` 10.0.26100.9818 上实测，Microsoft 文档没有写明这个上限）。每块活动屏仍独占交换链、缓冲区和消费线程。同一适配器内，渲染 LUID 相同的活动屏共享 D3D11 设备。实际可用屏数取决于 IddCx、WDF、GPU 和内存资源。宿主应先查询 `capabilities`，再按逐屏应答降级。

显示器表使用 `std::vector<MonitorSlot>`，创建时复用空槽或按需追加，删除时清空槽位而不移动其他槽的 `ConnectorIndex`。容量判断与 IddCx 声明使用同一个 `kMaxMonitors`，不会再出现固定 8 项数组与能力声明脱节。

`OsAdapterLuid + OsTargetId` 是 IddCx 官方提供给配套应用的身份通道；Microsoft 特别说明驱动不应依赖 `ConnectorIndex` 到 `OsTargetId` 的内部映射：[IDARG_OUT_MONITORARRIVAL](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/iddcx/ns-iddcx-idarg_out_monitorarrival)。该身份对应**某次 arrival**，resize 的热插拔/回滚可能改变目标标识，宿主必须重新枚举。驱动不生成、不猜测也不返回 DXGI ordinal。

## 性能目标和验证

[ToDesk 性能页](https://www.todesk.com/special_superperformance.html)列出 8K、360 FPS、4:4:4 和低于 3 ms 的端到端延迟。这里单独验收驱动和采集阶段。模式上限不能直接换算成客户端帧率。驱动内计时不包含编码、网络、解码和显示。

| 场景 | 验收目标 | 验证方式 |
| --- | --- | --- |
| 静止桌面 | 等待期间 0 次定时重试 | 帧泵收到 `E_PENDING` 后只等[可用帧事件](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/iddcx/ns-iddcx-idarg_in_setswapchain)或停止事件。管道连接也由事件唤醒。 |
| 同卡多屏 | 每个有效渲染 LUID 复用一个设备 | 设备池只保存弱引用。最后一条链结束后释放设备。设备被移除或绑定失败时，后续分配重新创建。 |
| 连续更新 | 稳态 99% 以上的成功帧处理耗时不超过 250 µs | 在装有新版驱动的测试机上采样。另查失败数、重新分配次数和实际更新率。 |
| 文本、窗口移动 | 局部复制与整帧复制的 BGRA 逐字节一致 | 用非对齐宽度、4K 和 8K 离屏图，分别验证同设备复制和经暂存纹理上传。 |

多显卡主机只有一张 NVIDIA 硬件显卡时，驱动在首屏接入前按宿主 NVENC 偏好设置[渲染适配器提示](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/iddcx/nf-iddcx-iddcxadaptersetrenderadapter)。每条链仍以 Windows 实际指定的 LUID 为准。双显卡笔记本的独显功耗需要实机测量。

宿主只对身份已确认、未旋转的 PrismaDesk 输出启用局部复制。宿主从[当前 DXGI 桌面图](https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/desktop-dup-api)读取脏矩形和移动目标的外接矩形。没有上一帧、尺寸变化、受保护内容被遮盖、元数据异常、移动矩形超过 32 个或外接矩形占半屏以上时走整帧。仅光标变化时保留已有画面。复制失败会使旧图失效。再次绑定同一输出失败时，宿主间隔 100 ms 重试。显式刷新 IDD 身份后可立即重试。

### 离屏测试

在仓库根目录运行以下命令。第一条只需要 MSVC 和 Windows SDK，管道使用进程专属名称。第二条附加真实 D3D11 设备创建测试。最后一条运行独立的合成纹理测试。它们均不需要安装驱动或捕获用户桌面。

```powershell
.\drivers\prismadesk-idd\scripts\test-driver.ps1
.\drivers\prismadesk-idd\scripts\test-driver.ps1 -Gpu
cargo test --locked -p prismadesk-host --lib -- capture_dxgi_wgc:: display_reconciler::tests:: idd_client::tests::
cargo test --locked --release -p prismadesk-host --lib capture_dxgi_wgc::idd_copy::tests::offscreen_idd_pixels_and_transfer_time -- --ignored --exact --nocapture
```

4K 测试交替复制整帧和 192×64 小块。每条路径预热 10 次，计时 100 次，包含一次同步单像素读回。暂存测试创建两个 D3D11 设备，它们可以位于同一张显卡上。全屏游戏或视频仍然需要整帧复制。

`-Gpu` 还会在两个新进程中分别测试四路独立设备和四路共享设备。输出的内存增量来自进程 `PrivateUsage` 和 DXGI 本地内存段 `CurrentUsage`。这里没有创建真实交换链，也不含每屏的图像和编码缓冲区。

### 真机只读统计

对已创建的逻辑屏执行以下命令。每次查询只读一次应答，随后立即断开连接，采样间隔内不占用管道。

```powershell
.\drivers\prismadesk-idd\scripts\measure-driver.ps1 -DisplayId 100 -Seconds 30
```

`stats` 的计数从本次 arrival 开始。未知屏返回 `display_not_found`。脚本校验请求和显示器身份，遇到 `arrival_qpc` 变化时丢弃整段采样。各计数独立读取，采样边界上可能相差一帧。宜使用较长的采样窗口。

| 应答中 `stats` 的字段 | 含义 |
| --- | --- |
| `running`、`assignments`、`device_reuses` | 当前交换链是否工作、已分配次数及其中的设备复用次数 |
| `frames`、`waits` | 成功完成的帧数及进入事件等待的次数。桌面静止时可以没有新帧。 |
| `processing_us`、`over_250_us` | 从成功取帧调用开始到报告完成的累计微秒数，以及超过 250 µs 的帧数。排除等待时间。 |
| `failures`、`last_failure` | 设备或处理失败次数及最近一次 HRESULT。热插拔期间应结合重新分配次数判断。 |

建议分别测静态文字、连续滚动和全屏运动，逐屏记录实际分辨率、刷新率、帧数和超时比例。单独验证 1080p 高刷、4K 120 Hz 和 8K 低刷。另用两端一致的输入和画面标记测量端到端延迟。

## 文件

- `Driver.h` / `Driver.cpp`：IddCx 适配器、动态显示器表、模式回调、SwapChain 消费线程。
- `FramePump.h`、`RenderDevice.h` / `RenderDevice.cpp`：帧事件、耗时计数和 D3D11 设备复用。
- `ControlPipe.h` / `ControlPipe.cpp`：命名管道服务端（单线程串行处理 + 备用监听实例）和 JSON 行解析。
- `Log.h` / `Log.cpp`：文件日志和调试输出。
- `PrismaDeskIddDriver.inf`：UMDF + IddCx 安装信息。1.0.1.0 起直接从 [Driver Store](https://learn.microsoft.com/en-us/windows-hardware/drivers/develop/run-from-driver-store) 加载 DLL。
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
$writer.WriteLine('{"op":"create_owned","request_id":42,"display_id":100,"width":2560,"height":1440,"refresh_hz":120,"dpi_scale_percent":100,"hdr":false,"sandbox":false,"owner_token":"manual-test-session"}')
$writer.Flush()
$response = $reader.ReadLine()
$response
$pipe.Dispose()
```

只有 `$response` 中 `request_id=42`、`op=create_owned`、`display_id=100` 且 `ok=true` 才能认定创建成功。应再检查日志中的 `monitor arrived ... mode=2560x1440@120`，并用 QueryDisplayConfig 验证 LUID/TargetId 关联。返回 `ok=false` 或读取/连接超时时均按失败处理，不得仅依据 `WriteLine` 成功发布虚拟屏。

纯编译验证（不安装、不签名、不改变显示状态）：

```powershell
.\drivers\prismadesk-idd\scripts\build-driver.ps1
```

预期脚本以退出码 0 完成，MSBuild 报告 0 错误，并在 `out\staging` 生成 DLL 和 INF。该检查不能替代真机热插拔、DXGI Desktop Duplication 重绑、资源耗尽和多客户端协议测试。

## 宿主集成注意点 / 已知限制

1. **同时更新驱动和宿主。** 设备复用和等待逻辑在驱动内。局部复制在 `crates/host-win/src/capture_dxgi_wgc/idd_copy.rs`，桌面端与独立宿主共用。新客户端必须等待匹配且 `ok=true` 的管道应答，并核实 OS 身份后再使用该屏。
2. **不要再用 DXGI ordinal 当 `display_id`。** 首选直接用 `DISPLAYCONFIG_PATH_TARGET_INFO.adapterId`（LUID 高低两部分）与 `id` 匹配应答中的 `OsAdapterLuid/OsTargetId`。需要跨 arrival 关联时，用 `QueryDisplayConfig` + `DisplayConfigGetDeviceInfo` 取得 target 的 `DevicePath`，再通过 CfgMgr/SetupAPI 查询 monitor 的 `ContainerId`，与应答的 `container_id` 对照。枚举序号只可用于本次遍历，不可持久化。
3. **resize 是热插拔。** 宿主的 Desktop Duplication 必须容忍 `ACCESS_LOST` 并重新绑定。新模式 arrival 失败时驱动会尝试恢复旧模式，但应答仍为 `ok=false`，且恢复后的 target 也可能重新枚举；旧模式 departure 失败时则直接中止替换，避免可能重复接入。任何替换失败后都应重新 QueryDisplayConfig，而不是沿用旧 ordinal/target。`ok=true` 仅证明 IddCx 已接受 arrival，不等于 SwapChain/DXGI 采集已经就绪。
4. **按实际能力逐屏降级。** `monitor_limit` 表示本 IDD 适配器的 16 个虚拟连接器已耗尽。遇到 `iddcx_*_failed` 或资源不足时，减少虚拟屏或改用已有的可采集输出。两端物理屏数量或规格不一致时，仍需逐屏判断请求。创建失败后不得通告无法采集的逻辑屏。
5. `dpi_scale_percent` 和 `hdr` 目前只记录在驱动配置中，未实现 Windows DPI 物理尺寸推导或 HDR10 元数据输出。
6. 管道 DACL 允许交互式登录用户（`IU`）读写，以便普通桌面权限的 PrismaDesk 宿主使用；阻止了远程客户端和首个实例抢占，但同一交互用户仍可访问该本地管道。
7. 没有 EDID，Windows 会显示为通用显示器，无法反映真实厂商/序列号信息。
8. 离屏基准不能覆盖真机的热插拔、跨物理 GPU 传输、桌面合成和双机串流。
