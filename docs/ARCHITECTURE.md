# PrismaDesk 技术架构规范

**PrismaDesk** 将操作端的显示布局与受控端的实际输出分开处理，让两端在显示设备不对称时也能使用远程桌面。画面按屏幕独立串流，连接可走局域网直连、跨网 UDP 打洞或自托管中继。

---

## 1. 设计目标与核心技术突破

| 核心维度 | 传统 MS-RDP / 常规远程桌面痛点 | PrismaDesk 架构方案 |
| :--- | :--- | :--- |
| **色彩与清晰度** | YUV 4:2:0 色度抽样砍掉 75% 色彩分辨率，红蓝文字发虚 | **原生 HEVC / AV1 4:4:4** + **NVENC 硬件真无损** + **Dual-NV12 双流色度合成 4:4:4**（全显卡/手机通吃） |
| **采集与编码延迟** | 显存拷回 CPU 转格式再编码，单帧延迟 >15ms | **DXGI / WGC 显存纹理 -> D3D11 HLSL Compute Shader -> NVENC 直通注册**，全程 0 CPU 内存回拷（`<1ms`） |
| **鼠标跟手度** | 光标烧录在视频流中，受网络与编解码延迟拖累 | **硬件光标快车道 (`CursorFastPath`)**：位图 CRC32 哈希缓存 + 高频独立坐标包，控制端本地 0ms 原生光标渲染 |
| **两端显示设备不对称** | 两端屏幕数量、分辨率、刷新率、DPI 和相对位置可能不同 | 逐屏串流，操作端可切屏或平铺。按需协商远端布局，Windows 受控端可通过 IDD 补充虚拟屏。 |
| **无 Tailscale 穿透** | 依赖第三方虚拟组网或收费慢速公网中继 | **单二进制自建 `serverd`**（信令 + 双端口 STUN 步长分析 + 五级打洞竞速 + UDP / TCP 回退中继热备秒切；TCP 回退为明文 TCP 帧，不是 TLS） |
| **无痕远端 APP** | 强改 Windows 系统 `termsrv.dll` 或抓单窗口漏掉右键菜单 | **设计目标（v0.1.0 未开放）**：IDD 虚拟隔离沙盒屏 + WGC 窗口显存捕获 + `SetWinEventHook` 弹窗/右键菜单树同步 + 单进程音频隔离；当前仅有协议与部分组件，宿主明确拒绝 `SeamlessApp`（见第 4 节） |
| **远程一键开关机** | 关机后网卡与主机断联，无法远程冷启动 | **三合一唤醒编排（`serverd` + `wake-buddy` + `client-core` `WakeClient`）**：局域网轻量 `wake-buddy` 节点代发 WoL + 公网直发 WoL + 智能插座/HomeAssistant Webhook；v0.1.0 桌面 GUI 尚无唤醒按钮（GUI 仅 `Ctrl+Alt+Del` 与锁定受控机按钮） |

### 两端显示设备不对称时的处理

桌面端默认关闭 `match_client_resolution`，**保留受控端布局**。操作端可以在一个窗口里平铺多块远端屏幕，或只显示选中的屏幕。画面按远端坐标排序。操作端将指针在画面内的位置转换为归一化坐标，把事件发往对应的远端 `display_id`。本机显示器编号与远端屏幕编号各自独立。

默认投射设置使用 `match_client_resolution` 和 `display_modes`。操作端按设备号保存自定义配置 `device_display_profiles`，没有设备号的命令行直连按地址和端口区分。设备选择「使用默认设置」会删除单独配置。[逐屏参数](../crates/desktop-client/src/display_profile.rs)按本机的 Windows GDI 输出名称或 macOS 显示器 ID 保存。操作系统重新分配输出标识后，需重新核对设置。

手动或自动匹配时，[桌面端](../crates/desktop-client/src/viewer.rs)重新枚举本机活动屏幕，逐屏应用所选参数并提交完整列表。只改刷新率或缩放时保留原坐标，改分辨率时按原有邻接关系重排。对声明 `DisplayReconcileV1` 的受控端，`ReconcileClientDisplays` 逐屏携带分辨率、刷新率、DPI、主屏标记和相对坐标。操作端按请求编号关联本机原始屏幕位置，确保自定义远端分辨率后仍能正确放置投送窗口。旧版协议 `MatchClientDisplays` 只传各屏模式，不包含布局和逐屏回报。

[Windows 受控端](../crates/host-win/src/display_reconciler.rs)优先复用已有输出，必要时尝试调整模式或借助 [IDD 驱动](../drivers/prismadesk-idd/README.md)添加虚拟屏。物理屏不会因操作端屏幕较少而被移除。支持逐屏协商时，受控端用 `DisplayMappingReport` 报告每块屏幕的**实际映射结果**。布局或缩放未完全匹配时会标记为降级。操作端按可用映射选择画面，并区分屏幕刷新率和实际视频帧率。

---

## 2. 针对 NVIDIA RTX 5070 Ti (Blackwell) 的零拷贝管线优化

针对宿主机 **NVIDIA GeForce RTX 5070 Ti (Blackwell 第九代 NVENC)**，PrismaDesk 内置三级硬件编码档位自动协商：

1. **Blackwell AV1 YUV 4:4:4 / HEVC YUV 4:4:4 原生直通**
   - `IDXGIOutputDuplication` 或 `Windows.Graphics.Capture` 捕获 `ID3D11Texture2D (BGRA8 / RGB10A2)`。
   - 同一 `ID3D11Device` 调度 `bgra_to_yuv444.hlsl` Compute Shader（`16x16` 线程组，耗时 `<0.25ms`）生成全分辨率 YUV 4:4:4 Planar UAV 纹理。
   - 调用 `nvEncRegisterResource(NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX)` 直接在 GPU 显存内送入 NVENC：
     - **局域网真无损模式 (`HardwareLossless`)**：启用 `NV_ENC_TUNING_INFO_LOSSLESS` + `CQP=0`，实现 CAD、代码编辑器、像素设计的 100% 比特级无损。
     - **超低延迟视觉无损模式 (`VisualLossless444`)**：启用 `NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY`、`P1/P2` 预设、`zeroReorderDelay=1` 与**周期帧内刷新 (Periodic Intra-Refresh)**，彻底消除巨型 IDR 关键帧导致的 UDP 突发抖动；丢包超 FEC 阈值时使用 `nvEncInvalidateRefFrames` 定向失效受损参考帧。

2. **Dual-NV12 双流色度合成 4:4:4（跨平台全硬件兼容兜底）**
   - 当宿主机为不支持 4:4:4 硬编的 AMD 显卡，或访问端为硬解仅支持 4:2:0 的普通 Android 手机时，`bgra_to_dual_nv12.hlsl` 将每个 `2x2` 像素块拆分为两路标准 4:2:0 纹理：
     - **主流 (`substream_id = 0`)**：全分辨率亮度 `Y` + 左上偶采样 `U(0,0), V(0,0)`。
     - **色度辅流 (`substream_id = 1`)**：在其高精度的 `Luma` 平面中紧凑打包该 `2x2` 块剩余的奇采样色度分量。
   - 访问端通过两路普适 4:2:0 硬件解码器解出纹理后，在 `PrismaChroma444.metal` / `PrismaWinChroma444.hlsl` / `PrismaAndroidDual444.glsl` 中 1:1 还原完整 4:4:4 像素。

---

## 3. 无 Tailscale 五级连接竞速与单端口多路复用协议

所有连接共享同一个外层 28 字节 `WireHeader`（Magic `0x5052534D "PRSM"`），并在同一个本地 UDP 套接字上复用 7 类通道：
- `0x01 StunProbe`：双端口 STUN 映射探测与 P2P 打洞心跳。
- `0x02 Handshake`：X25519 密钥协商。
- `0x03 Control`：可靠加密控制信令（输入批处理、窗口树同步、虚拟屏管理、NACK/参考帧反馈）。
- `0x04 VideoShard`：34 字节 `VideoShardHeader` + **GF(2^8) 系统性 Cauchy Reed-Solomon 前向纠错 (FEC)** 分片。
- `0x05 AudioFrame`：48kHz 16-bit 无损 PCM（`PcmI16Lossless`）低延迟音频；`AudioCodec::Opus` 仅为协议预留枚举，当前编码与解码端均未实现 Opus（macOS 主控当前为静音汇、不输出声音）。
- `0x06 CursorFastPath`：0ms 硬件光标坐标与形状更新。
- `0x07 RelayEnvelope`：自建中继会话令牌绑定头。

### 五级 Happy Eyeballs 建连梯队
1. **`Tier 0` 局域网直连 (`LanDirect`)**：交换内网网卡候选地址，`<1ms` 直连跑满百兆无损码率。
2. **`Tier 1` IPv6 公网直连 (`Ipv6Direct`)**：优先探测双端全局单播 IPv6，直接绕过运营商 IPv4 CGNAT。
3. **`Tier 2` NAT-PMP / PCP 映射（代码层级名 `UpnpMapped`）**：向本地默认网关探测 NAT-PMP / PCP 端口映射获取公网候选地址与端口（代码中走 NAT-PMP / PCP 协议而非 UPnP IGD，层级名 `UpnpMapped` 为历史沿用命名）。
4. **`Tier 3` 增强型 IPv4 STUN 打洞 (`Ipv4HolePunch`)**：`serverd` 双端口 STUN (`21117`/`21118`) 自动测量对称型 NAT 的端口递增步长 `port_stride`；当手机 5G（对称 NAT）连接家庭宽带（锥形 NAT）时，自动按预测步长窗口展开并发探测（`expand_hole_punch_targets`）。
5. **`Tier 4` 自建中继热备与无缝升级 (`RelayUdp` / `RelayTls443`)**：建连同时可预绑定自建 Relay 令牌，800ms 内保证秒出画面；后台一旦任意 P2P 探测收到 `PeerPunchPong`，`HybridSessionTransport` **原子切换至 P2P 直连路径，全程不断流、不黑屏**。所有媒体载荷均经 **X25519 + HKDF-SHA256 + ChaCha20-Poly1305** 端到端加密（`WireHeader` 作为 AAD 绑定，带 65536 包滑动防重放窗口），中继服务器无法解密任何内容。`RelayTls443` 仅是代码中的历史层级名：实际封装为带 `u16` 长度前缀的明文 TCP 帧（默认部署映射 `8443/tcp`，裸机可配置 443），**不是 TLS**；`DEFAULT_RELAY_TLS_PORT` 常量同理。

---

## 4. 无痕远端 APP 模式 (Seamless RemoteApp) 机制

> **v0.1.0 状态**：本节为协议设计与部分底层组件说明，**端到端应用窗口串流尚未开放**。
> 仓库目前具备 `SessionViewMode::SeamlessApp`、`SeamlessCommand` / `SeamlessEvent` 协议定义、`SeamlessAppController` 窗口树追踪组件和 WASAPI 进程环回音频组件，但 WGC 单窗口 GPU 捕获绑定到 `track_id` 视频轨道以及主控端「逐应用独立原生窗口」映射尚未接通（`desktop-client` UI 也未接入）。
> 当前两套 Windows 宿主（`desktop-client` 桌面宿主与独立 `host-win`）都会在 `Authenticate` 或 `SwitchViewMode` 收到 `SeamlessApp` 时**明确拒绝**，返回 `"application capture is not supported yet; choose full desktop mode"` 并停止相关轨道/音频，**不会回退为全屏抓屏顶替**。v0.1.0 可用的是整屏/多屏 `FullDesktop`（屏幕墙、单屏切换、独立投送窗口）。下文描述的是设计目标与已有组件职责，不代表当前已可用的端到端能力。

1. **虚拟显示器沙盒隔离**：通过 IDD 虚拟显示器创建一块物理用户不可见的离屏工作区，将目标远端程序移至该虚拟屏运行——既不干扰宿主机物理显示器，又保证 Windows DWM 持续满帧合成该应用的 GPU 显存纹理（避免最小化停帧）。
2. **进程窗口树与弹出菜单同步**：单 `HWND` 的 WGC 捕获不会包含独立弹出的右键菜单。宿主端通过 Win32 窗口钩子与 Owner 链追踪同进程的：
   - 主窗口 (`MainWindow`)
   - Win32/现代 UI 右键上下文菜单 (`#32768` -> `PopupMenu`)
   - 下拉列表 (`ComboDropdown`)、悬浮提示 (`Tooltip`)
   - 模态/非模态子对话框 (`#32770` 文件选择框等 -> `Dialog`)
   桌面控制端（macOS / Windows）将其一一映射为本地无边框原生窗口与相对锚定透明浮层；平板/手机端将其自适应填满平板画布并合成同进程浮层。
3. **按进程音频隔离**：利用 Windows 10/11 WASAPI `ProcessIsolated { root_pid }` 仅捕获该远端应用进程树的声音，宿主机后台其他声音互不串音。
