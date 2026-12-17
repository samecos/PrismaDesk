# PrismaDesk 全维度架构短板深度盘点与演进路线图

> **当前派工入口**　请先看 [2026-12-17 功能、性能与效果评估](review-2026-12-17/README.md) 和 [任务分派表](review-2026-12-17/tasks.csv)。下文保留历史诊断和第十一节落地记录，部分早期问题已有实现。

> **审计基准**：基于仓库全量跟踪源码（`crates/*`、`drivers/prismadesk-idd`、`client-flutter`、`native-render`、`deploy`、`scripts`）的逐行交叉核验。
> **核心原则**：一切以真实编译与运行时代码路径为准，剥离 [README.md](../README.md) 与 [ARCHITECTURE.md](ARCHITECTURE.md) 中的远期愿景及原型桩代码（Stub），精准定位架构断层、硬编码限制、静默回退与安全隐患，并给出可逐项勾选落地的补足清单。
> **图表兼容**：本文档所有 Mermaid 图表均严格兼容 **Mermaid 10.9.3**。

---

## 目录

1. [全栈成熟度全景图（源码真相 vs 文档口径）](#一-全栈成熟度全景图源码真相-vs-文档口径)
2. [首要痛点深挖：多显示器与全屏幕状态为何残缺？](#二-首要痛点深挖多显示器与全屏幕状态为何残缺)
   - [2.1 全屏幕状态（Fullscreen）的 4 重结构性缺陷](#21-全屏幕状态fullscreen的-4-重结构性缺陷)
   - [2.2 多显示器（Multi-Monitor）在全链路上的 7 大断层](#22-多显示器multi-monitor在全链路上的-7-大断层)
   - [2.3 多屏与全屏的标杆级补足架构设计](#23-多屏与全屏的标杆级补足架构设计)
3. [屏幕采集、硬件编解码、0ms 光标与 Session 0 宿主服务](#三-屏幕采集硬件编解码0ms-光标与-session-0-宿主服务)
4. [无痕远端 APP 模式（Seamless RemoteApp）：端到端未闭环](#四-无痕远端-app-模式seamless-remoteapp端到端未闭环)
5. [音频、全能输入、剪贴板与文件传输](#五-音频全能输入剪贴板与文件传输)
6. [网络传输协议与弱网可靠性 (`net-p2p` / `client-core`)](#六-网络传输协议与弱网可靠性-net-p2p--client-core)
7. [安全与密码学鉴权体系（高危安全红线）](#七-安全与密码学鉴权体系高危安全红线)
8. [服务端 (`serverd`)、远程唤醒 (`wake-buddy`) 与部署运维](#八-服务端-serverd远程唤醒-wake-buddy-与部署运维)
9. [跨平台矩阵、Flutter 移动端与产品化工程体系](#九-跨平台矩阵flutter-移动端与产品化工程体系)
10. [分阶段补足路线图与可执行核查清单（P0 -> P3）](#十-分阶段补足路线图与可执行核查清单p0---p3)

---

## 一、 全栈成熟度全景图（源码真相 vs 文档口径）

从整体代码质量看，PrismaDesk 在 **NVIDIA 显卡 Dual-NV12 YUV444 编码管线、单端口多路复用 UDP P2P 打洞竞速框架、Windows 原生驾驶舱骨架** 上拥有扎实的自研底座；但在**沉浸式全屏与多显示器生产力工作流、非 N 卡硬件回退、控制通道可靠性、密码学安全边界、跨平台对等能力及移动端闭环**上存在明显的“原型期断层”。

```mermaid
flowchart TD
    subgraph ClientLayer["客户端交互与渲染层"]
        C1["desktop-client 驾驶舱 - 核心可用但缺全屏与悬浮栏"]
        C2["Windows 卫星多窗 - 半成品: 劫持F11/无IME/跨屏拖拽锁死"]
        C3["prismadesk-viewer - 极简可用: 仅单屏/无全屏/无音频"]
        C4["client-flutter 与 native-render - 原型空壳: 无法编译且纹理未接通"]
    end

    subgraph MediaLayer["采集、编解码与外设重定向层"]
        M1["NVIDIA NVENC Dual-NV12 - 已闭环但客户端回读CPU非零拷贝"]
        M2["Intel QSV 与 AMD AMF - 未实现: 回退GDI抓屏或假彩条流"]
        M3["IDD 虚拟屏与拓扑对齐 - 半成品: 缺坐标DPI落地且断开泄漏幽灵屏"]
        M4["音频、剪贴板与文件 - 半成品: 无Opus/macOS静音/无文件传输"]
        M5["Seamless 无痕APP - 断链不可用: WGC窗口捕获为空壳且未解析lnk"]
    end

    subgraph NetSecLayer["网络传输、服务端与安全鉴权层"]
        N1["UDP P2P 打洞与中继 - 核心可用但120秒后中继热备失效"]
        N2["Control 控制通道 - 严重缺陷: 300ms强行跳号伪造ACK丢指令"]
        N3["密码学与权限安全 - 高危短板: LAN离线爆破/跨网无PFS/无防暴破"]
        N4["serverd 与 wake-buddy - 存在隐患: 端口漂移自锁/连接泄漏/唤醒断链"]
    end

    ClientLayer --> MediaLayer
    MediaLayer --> NetSecLayer

    classDef partial fill:#fef3c7,stroke:#d97706,color:#78350f
    classDef broken fill:#fee2e2,stroke:#dc2626,color:#7f1d1d
    class C1,C3,M1,N1 partial
    class C2,C4,M2,M3,M4,M5,N2,N3,N4 broken
```

| 技术维度 | 宣传/设计目标 | 源码真实完备度 | 核心差距一句话总结 |
| :--- | :--- | :---: | :--- |
| **全屏幕与沉浸式 UI** | 生产力级无感远程桌面 | **15%** | 主窗与 Viewer 0% 全屏支持；130px 顶栏焊死；卫星窗全屏无 OSD、吞 `F11`、无中文输入法 |
| **多显示器协同** | 物理多屏与虚拟屏无缝映射 | **35%** | 缺一对一多屏全屏绑定；跨屏拖拽窗口被锁死；虚拟屏不设坐标/DPI 且**断开后永久残留泄漏** |
| **采集与硬件编解码** | NVENC/QSV/AMF 全零拷贝 + HDR | **50%** | 仅 NVENC 可用（无 QSV/AMF）；非 N 卡回退 GDI 或假彩条；客户端每帧 33MB 回拷 CPU；0% HDR |
| **无痕 APP (Seamless)** | 单应用窗口像素级抠图流化 | **10%** | `desktop-client` 0% 接入；`host-win` 未解析 `.lnk`、WGC 窗口捕获是空壳 Stub 回退抓全屏 |
| **音频/输入/剪贴板/文件** | Opus 音频、压感触控、文件互传 | **30%** | 无 Opus（裸 PCM 恒占 1.69Mbps）；macOS/Linux 静音；触控压感全丢弃；无文件传输；无相对鼠标 |
| **网络传输与弱网抗性** | 可靠控制 + FEC + 443 TLS 兜底 | **55%** | 控制通道 300ms 跳号丢指令；大包击穿 4096 抗重放窗口；120s 后中继热备失效；443 无真 TLS |
| **安全与鉴权体系** | 端到端加密与零信任接入 | **25%** | 局域网握手可单包离线爆破密码；跨网无 PFS 与公钥钉扎；无防暴破限流；明文存私钥；无被控横幅 |
| **服务端、唤醒与部署** | 高可用中继集群与全场景唤醒 | **50%** | 端口漂移/TCP 回退自我占满中继槽位；信令连接泄漏；主力端不报 MAC 无唤醒按钮；部署脚本开箱即崩 |
| **跨平台与 Flutter 端** | Win/Mac/Linux/iOS/Android | **20%** | Flutter 缺各平台工程且 `nativeTextureId` 恒空；Linux 受控 0% / 主控残缺；两套宿主引擎严重分叉 |

---

## 二、 首要痛点深挖：多显示器与全屏幕状态为何残缺？

「不支持多个显示器、不支持全屏幕状态使用」是当前桌面端最突出的体验瓶颈。深入源码可见，这并非漏掉一两个开关，而是贯穿**窗口视口管理、UI 布局架构、鼠标坐标捕获、D3D11 纹理共享及宿主机 IDD 虚拟显示器生命周期**的系统性断层。

### 2.1 全屏幕状态（Fullscreen）的 4 重结构性缺陷

1. **主力客户端 (`desktop-client` 主窗口) 全屏能力为 0%**
   - **源码证据**：[main.rs](../crates/desktop-client/src/main.rs#L260-L265) 创建 `eframe` 视口时仅设置了默认窗口尺寸 `1280.0 x 800.0`；全仓检索**零处调用** `egui::ViewportCommand::Fullscreen(true)`。[ui.rs](../crates/desktop-client/src/ui.rs#L2160-L2370) 的三排控制栏没有全屏切换按钮，[hotkey_grab.rs](../crates/desktop-client/src/hotkey_grab.rs#L51-L84) 的 `OperatorHotkeyAction` 枚举也未定义全屏快捷键。
2. **顶部 4 层厚重 UI 栏永久焊死，毫无沉浸态与悬浮顶栏机制**
   - **源码证据**：在 [ui.rs](../crates/desktop-client/src/ui.rs#L2668-L2676) 与 [ui.rs](../crates/desktop-client/src/ui.rs#L2073-L2370) 中，进入远程会话后顶部始终常驻 **4 层固定面板**：全局 `top_bar`（品牌与连接/被控 Tab）+ 会话标签栏（Row 1）+ 遥测与缩放布局栏（Row 2）+ 隐私/音频/剪贴板/系统键栏（Row 3），硬生生占用纵向 **~130px** 空间。
   - **实际影响**：用 1080p 显示器连 1080p 远端（或 4K 连 4K）时，即使最大化窗口，选 `FitWindow` 画面必被纵向缩小并在左右留黑边，文字因非整数缩放而发虚；选 `PixelExact1To1` 则底部任务栏被裁切，**无法实现 1:1 点对点全屏工作**。
3. **独立查看器 (`prismadesk-viewer`) 同样不支持全屏**
   - **源码证据**：[window.rs](../crates/client-viewer/src/window.rs#L532-L546)（D3D11 窗口）与 [window.rs](../crates/client-viewer/src/window.rs#L784-L798)（GDI 窗口）均硬编码 `WS_OVERLAPPEDWINDOW` 样式及主显示器 85% 宽高，未实现全屏切换状态机。
4. **Windows 独立卫星窗口 (`satellite_win.rs`) 虽有 `WS_POPUP` 切换，但存在 6 大硬伤**
   - **硬伤 ① 默认不全屏**：点击 `"Pop-Out All Native Screens"` 时，[ui.rs](../crates/desktop-client/src/ui.rs#L831-L843) 硬编码传入 `borderless_fullscreen: false`，弹出的仍是带标题栏边框的普通窗口。
   - **硬伤 ② 劫持裸 `F11` 破坏远端正常工作**：[satellite_win.rs](../crates/desktop-client/src/satellite_win.rs#L1889-L1899) 无条件拦截无修饰键的 `VK_F11` 用于切换自身窗口全屏，导致用户**完全无法向远端发送 `F11`**（远端浏览器全屏、终端全屏、VS Code / Visual Studio 单步步入调试全部失效）。
   - **硬伤 ③ 全屏后沦为“操控孤岛”**：卫星窗口只是纯 Win32 D3D11 SwapChain 画布，切入无边框全屏后**没有任何顶部自动弹出的 OSD 悬浮控制条**——无法断开连接、无法静音、无法发 `Ctrl+Alt+Del`、无法同步剪贴板或切换画质，只能靠切回主驾驶舱窗口操作。
   - **硬伤 ④ 卫星窗口完全无法使用中文输入法 (IME)**：`satellite_wnd_proc`（[satellite_win.rs](../crates/desktop-client/src/satellite_win.rs#L1742-L1923)）仅转发原始 `WM_KEYDOWN` / `WM_KEYUP` 扫描码，未处理 `WM_IME_COMPOSITION` 或 `WM_CHAR`，在卫星全屏窗口内无法输入中文。
   - **硬伤 ⑤ macOS / Linux 上是空壳且触发“假成功提示” Bug**：[satellite_win.rs](../crates/desktop-client/src/satellite_win.rs#L2166-L2404) 在 `#[cfg(not(windows))]` 下全为空操作（no-op），但 [ui.rs](../crates/desktop-client/src/ui.rs#L2337-L2348) 未按平台隐藏按钮，macOS 用户点击后 [ui.rs](../crates/desktop-client/src/ui.rs#L854-L860) 竟提示*“已弹出 N 个原生 D3D11 Flip-Model 独立显示器窗口”*，实际无任何窗口生成。
   - **硬伤 ⑥ CPU + GPU 双份 4K 纹理拷贝浪费**：当卫星窗口开启时，[ui.rs](../crates/desktop-client/src/ui.rs#L1338-L1375) 依然每帧向已被遮挡的 `egui` 主窗口上传全尺寸 RGBA 纹理；同时卫星窗口自己新建了独立的第二个 `ID3D11Device`（[satellite_win.rs](../crates/desktop-client/src/satellite_win.rs#L580)），迫使解码器先把 GPU 纹理回读到 CPU 内存再二次 `UpdateSubresource` 上传 GPU（[satellite_win.rs](../crates/desktop-client/src/satellite_win.rs#L787-L804)、[satellite_win.rs](../crates/desktop-client/src/satellite_win.rs#L1051-L1065)）。

### 2.2 多显示器（Multi-Monitor）在全链路上的 7 大断层

1. **单窗缩略墙反直觉，缺乏“远端 N 屏 -> 本机 M 屏”一对一全屏映射工作流**
   - **源码证据**：默认多屏视图 `MonitorViewLayout::AllScreensWall`（[ui.rs](../crates/desktop-client/src/ui.rs#L3149-L3221)）将多块屏幕机械塞进 `2x1` / `2x2` 等分网格。两块 16:9 屏幕并排塞进一个 16:10 窗口内，有效显示面积缩水至 25%，文字无法正常阅读；且完全无视远端物理屏幕的真实空间排布（如左横屏 + 右竖屏、上下屏、错位对齐）。同时缺乏显示器绑定面板（例如将“远端屏 1、2”一键无边框全屏精确投射到“本机物理屏 A、B”）。
2. **跨显示器拖拽窗口在所有视图下均被物理锁死**
   - **源码证据**：
     - 在 `AllScreensWall` 平铺模式下，两块屏之间存在 `2.0pt` 的 `gutter` 缝隙及各自的上下黑边（`letterbox`），按住鼠标左键拖着远端窗口跨屏经过缝隙时，`map_pointer_to_tile`（[ui.rs](../crates/desktop-client/src/ui.rs#L2794-L2807)、[ui.rs](../crates/desktop-client/src/ui.rs#L3244-L3265)）返回 `None`，跨屏移动轨迹中断。
     - 在卫星多窗口模式下，按下鼠标左键即调用 `SetCapture(hwnd)`（[satellite_win.rs](../crates/desktop-client/src/satellite_win.rs#L1828-L1831)），且 `normalize_client_point`（[satellite_win.rs](../crates/desktop-client/src/satellite_win.rs#L2147-L2163)）将归一化坐标硬性 `.clamp(0.0, 1.0)` 锁死在当前 `display_id` 内——**即使鼠标已经移到隔壁第二块卫星窗口上，远端光标也被卡在第一块屏幕边缘，无法跨屏拖拽任何窗口或文件**。
3. **无手动增删虚拟副屏控制，未装未签名 IDD 驱动即无法扩展多屏**
   - **源码证据**：`match_client_resolution` 默认关闭（[config.rs](../crates/desktop-client/src/config.rs#L265)）；双屏主控机连接单屏受控机时，即便手动开启分辨率匹配，若受控机未安装需测试签名模式的 `prismadesk-idd` 驱动，系统无法扩展第 2 块屏。而对于已安装 IDD 驱动的主机，[ui.rs](../crates/desktop-client/src/ui.rs) 也未提供**“+ 添加虚拟副屏 / - 移除虚拟副屏 / 选择副屏分辨率与刷新率”**的交互入口。
4. **虚拟屏拓扑未落地 OS 坐标/主屏/DPI，且断开连接后“幽灵虚拟屏”永久泄漏**
   - **源码证据**：
     - **致命资源泄漏**：`VirtualDisplayController`（[virtual_display.rs](../crates/host-win/src/virtual_display.rs#L210-L229)）**没有实现 `Drop` 清理通过 `IddPipeClient` 动态挂载的虚拟显示器**（`DisplayModeRestoreGuard` 仅恢复被改过分辨率的物理显示器，不管新建虚拟屏）。会话断开后，受控机永久残留多块看不见的“幽灵扩展屏”，本地打开的应用窗口极易掉入虚拟屏无法找回。
     - **坐标与 DPI 未落地**：[virtual_display.rs](../crates/host-win/src/virtual_display.rs#L318-L360) 与 [virtual_display.rs](../crates/host-win/src/virtual_display.rs#L999-L1144) 只修改单屏宽高刷新率，从未调用 `SetDisplayConfig` 或 `ChangeDisplaySettingsExW(CDS_UPDATEREGISTRY | DM_POSITION | CDS_SET_PRIMARY)` 排列多显示器相对位置与主屏，也未设置系统 DPI 缩放，导致 [display_reconciler.rs](../crates/host-win/src/display_reconciler.rs#L171-L261) 对账常年处于 `Degraded`。
     - **macOS Retina 100% DPI 错配 Bug**：macOS 主控端 [local_displays.rs](../crates/desktop-client/src/local_displays.rs#L383-L387) 用 `CGDisplayModeGetPixelWidth` 上报 Retina 物理像素（如 `3024x1964`），却硬编码 `dpi_scale_percent: 100`；一旦触发匹配，远端 Windows 被设为 3K/4K @ 100% 缩放，界面缩成蚂蚁字。
5. **单线程串行抓编多屏 + 全局单一帧率拖累异构高刷屏**
   - **源码证据**：[session.rs](../crates/desktop-client/src/host/session.rs#L1105-L1160) 与 [session_runner.rs](../crates/host-win/src/session_runner.rs#L1294-L1315) 在**单一线程**内按固定全局 `period` 循环串行抓取和编码所有显示器。既不支持“主屏 144Hz + 副屏 60Hz 静止降频至 5fps”的独立轨道节拍，也会在非 N 卡 GDI 回退路径下每 tick 串行全屏 `BitBlt` 所有显示器导致 CPU 打满、帧率腰斩。
6. **任一副屏解码异常“连坐”踢掉整场远程会话**
   - **源码证据**：[ui.rs](../crates/desktop-client/src/ui.rs#L1380-L1382) 轮询多屏解码槽位时，只要任意一个副屏 `slot.error()` 非空（如副屏拔插或旋转重配瞬时报错），立即调用 `self.disconnect_session(...)` 强制断开整场会话，而非局部重置该副屏解码器。
7. **多端多屏能力分裂**
   - **源码证据**：[main.rs](../crates/client-viewer/src/main.rs#L168-L173)（`client-viewer`）写死只取第 1 块屏幕，其余轨道丢弃；[remote_desktop_screen.dart](../client-flutter/lib/screens/remote_desktop_screen.dart#L56-L66)（`client-flutter`）多屏切换只是假 `SnackBar`；macOS 受控端 [macos.rs](../crates/desktop-client/src/host/macos.rs#L686-L768) 仅会话启动时枚举一次屏幕，不支持会话内热插拔更新。

### 2.3 多屏与全屏的标杆级补足架构设计

> [!IMPORTANT]
> **目标体验（对标 Parsec / Moonlight / Windows App）**
> 1. **主窗口真·全屏 + 顶部边缘触发悬浮控制条（Auto-hide Pin Bar）**：接入 `ViewportCommand::Fullscreen`，全屏态下收起全部 4 层顶栏，把 100% 像素交给远程桌面；仅当鼠标触碰屏幕顶部中心 `4px` 热区维持 `180ms`（或按下防冲突热键 `Ctrl+Alt+Shift+F`）时滑出半透明胶囊工具条（支持图钉固定、一键切屏、动态增删虚拟副屏、发送系统键、音频/剪贴板开关与退出全屏）。
> 2. **多显示器一对一全屏投射矩阵 + 跨窗无缝鼠标移交**：新增“多屏全屏投射”面板，支持记忆“远端显示器 ID -> 本机物理显示器 ID”映射并一键在对应物理屏铺开无边框全屏卫星窗；在卫星窗 `SetCapture` 拖拽期间，若光标越过当前窗口边界落入相邻卫星窗，自动按远端全局虚拟桌面坐标换算目标 `display_id` 与新窗口归一化坐标，实现丝滑跨屏拖窗；同时为卫星窗补齐 IME 输入法转发与顶部悬浮胶囊栏，改用 `DXGI Shared Handle` 共享主解码 D3D11 纹理并暂停被遮挡主窗的 `egui` 纹理上传。
> 3. **IDD 虚拟屏全生命周期托管与拓扑落地**：在 `VirtualDisplayController::drop` 及 Session 0 守护服务中强制回收所有会话期挂载的虚拟屏；调用 `SetDisplayConfig` 同步多屏相对坐标与主屏标志，修复 macOS `backingScaleFactor` DPI 采集。

```mermaid
flowchart LR
    A["发起或处于远程会话"] --> B{"检测主控与受控屏幕拓扑"}
    B -->|"单屏对单屏"| C["主窗口真全屏 + 顶部自动隐藏悬浮控制条"]
    B -->|"多屏对多屏"| D["显示器映射矩阵: 一键1对1全屏铺满本机多屏"]
    B -->|"主控多屏连受控单屏"| E["按需挂载IDD虚拟副屏并同步OS坐标与DPI"]
    C --> F["边缘悬停唤出Pin栏 + Ctrl+Alt+Shift+F防冲突热键"]
    D --> G["共享D3D11/Metal设备零拷贝渲染 + 跨窗无缝鼠标移交"]
    E --> H["会话断开或异常退出时由守护进程自动销毁虚拟副屏"]
```

---

## 三、 屏幕采集、硬件编解码、0ms 光标与 Session 0 宿主服务

### 3.1 Intel QSV / AMD AMF 硬件零拷贝管线完全缺失
- **缺陷现象**：全仓无任何 Intel oneVPL/QSV 或 AMD AMF SDK 对接代码。在非 NVIDIA 显卡机器上：
  1. 独立宿主 `prismadesk-host`（[encode_nvenc.rs](../crates/host-win/src/encode_nvenc.rs#L2214-L2231)、[session_runner.rs](../crates/host-win/src/session_runner.rs#L620-L645)）直接回退到 `SyntheticVideoEncoder`，**向客户端推送无法解码的假测试字节流**。
  2. 主力桌面端 `WinBackend`（[win.rs](../crates/desktop-client/src/host/win.rs#L176-L254)）只要 `NvencDualEncoder` 初始化失败，**连 DXGI 桌面复制与 Dual-NV12 架构也一并放弃**，整体退化为 CPU `GdiCapture`（`BitBlt`）+ `MfEncoder`（[win_mf.rs](../crates/desktop-client/src/host/win_mf.rs#L515-L583) 在 CPU 做 BGRA->NV12 转换并每帧重新 `CreateTexture2D` 上传，且关闭了 `MF_LOW_LATENCY` 与 `RealTime` 低延迟属性，仅限 H.264 4:2:0）。
- **补足方案**：将采集与编码解耦——即便无 NVENC，也保留 `DxgiDesktopDuplicator` + HLSL Compute Shader（[bgra_to_dual_nv12.hlsl](../crates/host-win/shaders/bgra_to_dual_nv12.hlsl)）在 GPU 上生成 NV12 纹理，通过 `IMFDXGIDeviceManager` 直通送入开启 `MF_LOW_LATENCY` 的异步硬件 MFT（或接入 AMF / oneVPL 原生 D3D11 纹理输入），彻底移除 `GdiCapture` 与 `SyntheticVideoEncoder`。

### 3.2 解码渲染与跨显卡 IDD 采集并非真正零拷贝
- **缺陷现象**：
  - 客户端 D3D11 色彩合成（[d3d11_csc.rs](../crates/desktop-client/src/decode/d3d11_csc.rs#L383-L402)）和 macOS Metal 合成（[metal_csc.rs](../crates/desktop-client/src/decode/metal_csc.rs#L479-L620)）在 GPU 合成出 RGBA8 纹理后，每帧都同步 `Map` 阻塞流水线并将 **33MB（4K 帧）拷回 CPU `Vec<Color32>`**，再由 `eframe` 重新从 CPU 上传回 GPU 渲染。
  - 双显卡（核显 + 独显）跨适配器抓取 IDD 虚拟屏时，[idd_copy.rs](../crates/host-win/src/capture_dxgi_wgc/idd_copy.rs#L164-L222) 也经由 CPU Staging 内存中转。
- **补足方案**：通过 `eframe` 底层 `wgpu` / `glow` 原生外部纹理注册接口（配合 `IDXGIResource1::CreateSharedHandle` / macOS `IOSurface`）直接将解码合成后的 GPU 纹理绑定为 UI 图层，消除每帧 66MB 的往返内存带宽消耗。

### 3.3 HDR / 10-bit 空白、AV1 4:4:4 与 ABR 动态码率未闭环
- **HDR 过曝/发灰**：[capture_dxgi_wgc.rs](../crates/host-win/src/capture_dxgi_wgc.rs#L1601) 使用旧版 `IDXGIOutput1::DuplicateOutput`（不支持 `DXGI_FORMAT_R16G16B16A16_FLOAT` 线性色彩抓取与 SDR 白电平读取），[capture_dxgi_wgc.rs](../crates/host-win/src/capture_dxgi_wgc.rs#L2281) 与 [viewer.rs](../crates/desktop-client/src/viewer.rs#L832) 全链路硬编码 `hdr_enabled: false` / 8-bit SDR。受控机开启 Windows HDR 时画面严重过曝发灰。应升级至 `IDXGIOutput5::DuplicateOutput1`，支持 P010 10-bit HEVC/AV1 直通及 GPU HLSL HDR-to-SDR 色调映射。
- **AV1 4:4:4 与 `LosslessDirtyTile` 未闭环**：[mf.rs](../crates/desktop-client/src/decode/mf.rs#L251-L259) 无原生 AV1 4:4:4 硬解（需外部 `ffmpeg.exe` 子进程软解，且 [ffmpeg.rs](../crates/desktop-client/src/decode/ffmpeg.rs#L168) 硬编码 `capture_pts_us = 0` 破坏音画同步）；`LosslessDirtyTile`（`substream_id == 2`）无编码实现且解码直接报错。
- **零 ABR 拥塞控制 & 免 IDR 参考帧失效被短路**：无根据 RTT 梯度/丢包率动态调节码率与帧率的控制器，且 [nvenc_api.rs](../crates/host-win/src/nvenc_api.rs#L1493) 未绑定 `nvEncReconfigureEncoder`（改码率只能销毁重建编码器）。此外，[viewer.rs](../crates/desktop-client/src/viewer.rs#L793-L810) 请求参考帧失效时硬编码传 `last_good_frame_id: 0` 并紧跟发送 `RequestKeyframe`，触发宿主 [win.rs](../crates/desktop-client/src/host/win.rs#L680) 短路强制编出大体积 IDR 关键帧，使 `nvEncInvalidateRefFrames` 平滑恢复失效。

### 3.4 0ms 硬件光标退化与非 N 卡光标彻底消失 Bug
- **主力窗口实为 1×RTT 延迟软光标**：[ui.rs](../crates/desktop-client/src/ui.rs#L2528-L2583) 与 [ui.rs](../crates/desktop-client/src/ui.rs#L2657-L2659) 隐藏本地系统光标，将远端光标作为 `egui` 贴图按服务端回传坐标绘制——光标跟手度受网络 RTT 与 UI 帧率双重拖累，未捕获时还会出现双光标重叠。应像 `client-viewer`（[window.rs](../crates/client-viewer/src/window.rs#L949-L989)）一样通过 `CreateIconIndirect` / `NSCursor` 将远端光标位图注册为**本地 OS 硬件光标**，实现真正的 0ms 物理跟手。
- **非 N 卡受控机远端完全看不见鼠标**：`GdiCapture` 回退路径（[win.rs](../crates/desktop-client/src/host/win.rs#L658)、[win.rs](../crates/desktop-client/src/host/win.rs#L1484)）既不采集 `CursorFastPath`，`BitBlt` 也不包含系统鼠标层（未叠加 `DrawIconEx`），导致非 N 卡 Windows 受控机连接后远端彻底看不见鼠标光标。

### 3.5 Session 0 服务、隐私幕布与 IDD 驱动工程缺陷
1. **`Ctrl+Alt+Del` (`SendSAS`) 权限错位失效**：`--console-host` 运行在交互式用户会话（Session 1+），直接在子进程调用 `sas.dll!SendSAS(0)`（[input_power.rs](../crates/host-win/src/input_power.rs#L1146-L1168)）不满足 Windows Session 0 SYSTEM 服务调用要求且未检查返回值。需在 Session 0 `PrismaDeskService`（[service_win.rs](../crates/desktop-client/src/service_win.rs)）中通过受 ACL 保护的命名管道代发 `SendSAS(FALSE)`。
2. **粗暴 `TerminateProcess` 跳过清理**：控制台会话切换时，[service_win.rs](../crates/desktop-client/src/service_win.rs#L1412) 与 [service_win.rs](../crates/desktop-client/src/service_win.rs#L1475) 直接 `TerminateProcess` 强杀宿主子进程，导致分辨率恢复、虚拟屏卸载、修饰键抬起与隐私幕布解除全部被跳过。
3. **隐私模式锁屏失效与本地静音“连坐”远端无声**：[privacy_curtain.rs](../crates/host-win/src/privacy_curtain.rs#L1117) 的黑屏遮罩窗口与低级键鼠钩子在切入 `Winlogon` 锁屏或 UAC 安全桌面时立即失效；且 [privacy_curtain.rs](../crates/host-win/src/privacy_curtain.rs#L987-L1053) 调用 `IAudioEndpointVolume::SetMute(true)` 静音物理扬声器时，会在多数声卡驱动上导致 WASAPI Loopback 抓到的远端音频一并静音。
4. **IDD 驱动安装门槛高且切分辨率黑屏闪烁**：[PrismaDeskIddDriver.inf](../drivers/prismadesk-idd/PrismaDeskIddDriver.inf#L16) 要求 Win11 (`Build 22000+`) 且无 WHQL/Attestation 签名（需关 Secure Boot 开 `testsigning`），[install-driver.ps1](../drivers/prismadesk-idd/scripts/install-driver.ps1#L130) 强依赖 WDK `devcon.exe`（应改用系统内置 `pnputil /add-driver` + `SwDeviceCreate`）；且 [Driver.cpp](../drivers/prismadesk-idd/Driver.cpp#L1344) 单连接器仅上报 1 个模式，每次 `UpdateMode` 都靠 `IddCxMonitorDeparture` + `Arrival` 模拟物理拔插，引起整套桌面闪烁重排。

---

## 四、 无痕远端 APP 模式（Seamless RemoteApp）：端到端未闭环

尽管协议层定义了完整的 `SeamlessCommand` / `SeamlessEvent`，但该特性目前在工程上**尚不可用**：
1. **主力客户端 `desktop-client` 双侧 0% 接入**：[viewer.rs](../crates/desktop-client/src/viewer.rs#L879) 硬编码请求 `SessionPresentationMode::FullDesktop`；[ui.rs](../crates/desktop-client/src/ui.rs) 无远端应用抽屉或独立无边框应用窗口渲染；桌面受控端 [session.rs](../crates/desktop-client/src/host/session.rs#L787) 对收到的 `SeamlessCommand` 直接忽略。
2. **独立宿主 `host-win` 存在 4 处致命断链**：
   - **`.lnk` 直接 `CreateProcess` 必败**：[seamless_app.rs](../crates/host-win/src/seamless_app.rs#L176-L197) 扫描开始菜单收集的是 `.lnk` 快捷方式，启动时（[seamless_app.rs](../crates/host-win/src/seamless_app.rs#L705-L716)）未用 COM `IShellLinkW` 解析目标 `.exe` 也未调 `ShellExecuteExW`，直接 `Command::new(".lnk").spawn()` 必报 `OS error 193`；且应用图标 `icon_png` 恒为空。
   - **窗口从未移入虚拟沙盒屏**：虽在 `x >= 16384` 创建了离屏 IDD 沙盒，但 [seamless_app.rs](../crates/host-win/src/seamless_app.rs#L544-L598) 发现新进程窗口后从未调用 `SetWindowPos` 将其迁入沙盒屏。
   - **WGC 单窗口捕获是空壳 Stub**：[capture_dxgi_wgc.rs](../crates/host-win/src/capture_dxgi_wgc.rs#L1658-L1662) 与 [capture_dxgi_wgc.rs](../crates/host-win/src/capture_dxgi_wgc.rs#L2174-L2187) 仅打印日志，遇到 `CaptureTarget::SeamlessWindow` 时在 [capture_dxgi_wgc.rs](../crates/host-win/src/capture_dxgi_wgc.rs#L2530-L2536) **直接回退成抓取主显示器全屏 (`display_id = 0`)**。
   - **多窗口轨道脱节**：[session_runner.rs](../crates/host-win/src/session_runner.rs#L505-L512) 在 `SeamlessApp` 模式下仅创建 1 条 `target_id = 0` 轨道，与 `SeamlessAppManager` 分配的 `video_track_id = 10+` 未建立映射。

---

## 五、 音频、全能输入、剪贴板与文件传输

### 5.1 音频管线：无 Opus 压缩、macOS/Linux 假同步真静音、无反向麦克风
- **全仓零 Opus 实现，恒定消耗 1.69 Mbps 裸 PCM**：全工作区 [Cargo.toml](../Cargo.toml) 未引入 `opus` 依赖；宿主 [audio_wasapi.rs](../crates/host-win/src/audio_wasapi.rs#L72) 与 [audio_wasapi.rs](../crates/host-win/src/audio_wasapi.rs#L968) 永远发送 48kHz 双声道 `i16` 裸 PCM（每秒 200 包，完全静音时也无 VAD/DTX 停发，固定消耗 1.69 Mbps 上行带宽）；客户端 [audio_out.rs](../crates/desktop-client/src/audio_out.rs#L656-L660) 收到 `AudioCodec::Opus` 直接 `return` 丢弃。
- **macOS / Linux 主控端完全无声但 UI 伪装正常**：[audio_out.rs](../crates/desktop-client/src/audio_out.rs#L620-L632) 在非 Windows 平台进入 `run_virtual_headless_loop` 虚拟吞包循环，状态栏照常显示 `🔊 Audio Sync` 计数递增，但扬声器 **0 声音输出**（未接入 CoreAudio / CPAL / PipeWire）；macOS 受控端 [macos.rs](../crates/desktop-client/src/host/macos.rs) 亦无系统音频采集。
- **无默认声卡热切换、无真虚拟声卡、无麦克风直通**：Windows 宿主切换耳机/音箱后不会通过 `IMMNotificationClient` 自动重绑 WASAPI 端点；无头机器无物理音频端点时 `VirtualSilentAudioCapturer`（[audio_wasapi.rs](../crates/host-win/src/audio_wasapi.rs#L516)）仅在进程内造静音包，远端应用因系统无声卡仍无法发声；**客户端麦克风 -> 受控端虚拟麦克风**反向语音流 0% 实现。

### 5.2 输入控制：缺相对鼠标、压感触控全丢弃、macOS 受控无法拖拽窗口
- **无相对鼠标锁定模式（3D 建模/CAD/FPS 游戏不可用）**：客户端全程仅发 `MouseMoveAbsolute`，未监听 `WM_INPUT` 原始相对位移并配合 `ClipCursor` 发送 `MouseMoveRelative`，导致 Blender / Unreal / CAD 旋转视角或 FPS 游戏撞到屏幕边缘即卡死。
- **手写笔压感与多点触控是“假实现”**：协议虽定义了 `TouchPointer` / `StylusPen` 的 `pressure`、`tilt_x`、`tilt_y`，但宿主注入层 [input_power.rs](../crates/host-win/src/input_power.rs#L901-L934) 用 `..` **将压感、倾角、`pointer_id` 100% 丢弃**，直接退化为单点鼠标左键模拟（未调用 Win32 `CreateSyntheticPointerDevice` / `InjectSyntheticPointerInput`）；桌面主控端 [input.rs](../crates/desktop-client/src/input.rs#L539) 也丢弃了触控板双指缩放与多点触控事件；手柄（XInput / ViGEmBus）重定向 0% 实现。
- **macOS 受控端 4 个致命输入 Bug（[macos.rs](../crates/desktop-client/src/host/macos.rs)）**：
  1. [macos.rs](../crates/desktop-client/src/host/macos.rs#L1039-L1052) 按住鼠标按键移动时仍发送 `CGEventType::MouseMoved` 而非 `LeftMouseDragged` / `RightMouseDragged`，导致 **macOS 受控机完全无法拖动任何窗口、无法框选文字或拖拽图标**。
  2. [macos.rs](../crates/desktop-client/src/host/macos.rs#L1089) `ReleaseAllKeys` 是空代码块 `{}`，断线或切屏时极易将 `Cmd`/`Shift`/`Ctrl` 永久卡死在按下状态。
  3. [macos.rs](../crates/desktop-client/src/host/macos.rs#L1119) 漏映射通用修饰键 VK `0x10/0x11/0x12` 与数字小键盘；[macos.rs](../crates/desktop-client/src/host/macos.rs#L821) 单次 `CGEventKeyboardSetUnicodeString` 超过 20 个 UTF-16 字符会被 macOS 截断。

### 5.3 文件传输 0% 实现 & 剪贴板高清截图必败 Bug
- **无文件传输能力**：缺少独立的文件分块流协议、目录树同步、拖拽发送（Drag & Drop）、双栏文件传输管理器、进度条及断点续传；唯一的 `ClipboardPayload::FileDropOffer` 在 [clipboard_win.rs](../crates/host-win/src/clipboard_win.rs#L9) 明文注释不读写，[ui.rs](../crates/desktop-client/src/ui.rs#L1258) 收到也直接丢弃。
- **手写“零压缩 PNG 编码器”导致 2K/4K 截图复制必败**：[clipboard_win.rs](../crates/host-win/src/clipboard_win.rs#L236-L292) 的 `encode_rgba_to_png` 使用 **`BTYPE=00` 未压缩 Stored DEFLATE 块**编码 PNG：一张 2K 截图编出 **14.7 MB**，一张 4K 截图编出 **33.2 MB**，直接超过客户端 `MAX_CLIPBOARD_PAYLOAD_BYTES`（8 MiB，[session.rs](../crates/client-core/src/session.rs#L81)）被静默丢弃。换用标准 `png` / `flate2` 压缩库后体积可缩减 10~30 倍。
- **macOS / Linux 剪贴板严重残缺**：macOS 主控端仅每秒调外部 `pbpaste` 子进程读纯文本（[ui.rs](../crates/desktop-client/src/ui.rs#L3316)），收到远端图片/HTML 静默丢弃（[ui.rs](../crates/desktop-client/src/ui.rs#L1429)）；macOS 受控端与 Linux 主控端剪贴板支持均为 0%。

---

## 六、 网络传输协议与弱网可靠性 (`net-p2p` / `client-core`)

> [!WARNING]
> 以下前 3 项属于**协议层结构性 Bug**，在轻微弱网丢包或连接持续满 2 分钟后会直接引发建连僵死、远端卡键、视频包被抗重放窗口误杀或断流无法回退中继。

1. **`ChannelKind::Control` 是“有损半可靠（Leaky ARQ）”——满 300ms 强行跳号并伪造累积 ACK**
   - **源码证据**：[punch_transport.rs](../crates/net-p2p/src/punch_transport.rs#L1239-L1271)（`flush_aged_out_of_order_control`）与 [punch_transport.rs](../crates/net-p2p/src/punch_transport.rs#L1740-L1759)。当某条控制消息丢包且后续有新控制包到达（如高频鼠标包），只要等待满 **300ms** 或乱序缓存满 **64 包**（1000Hz 鼠标下仅需 **64ms**），接收端直接推进 `expected_in_seq` **永久跳过丢失序号，并向发送端回发跳号后的累积 `ack_seq`**，使发送端误以为丢包已被确认并清除重传队列。
   - **严重后果**：`Authenticate` / `AuthResult` 丢包导致建连僵死 10s 超时；`KeyUp` 丢包导致远端永久卡键；`ConfigureVideoTrack` 丢包导致分辨率回退默认 `1920x1080`（[video_pipeline.rs](../crates/client-core/src/video_pipeline.rs#L258)）。**修复方向**：将鉴权、键盘边沿、轨道配置、剪贴板等状态消息放入严格有序不跳号的可靠流，仅对高频指针坐标做最新值覆盖（Latest-State Wins）。
2. **大剪贴板无分片级 SACK 引发重传风暴，且瞬间击穿 4096 包抗重放滑窗**
   - **源码证据**：[punch_transport.rs](../crates/net-p2p/src/punch_transport.rs#L1104-L1142) 将 6 MiB 图片切成 **~5,462 个 UDP 分片**共用同一个 `reliable_seq`，无分片级位图 SACK（丢 1 片即全量重发 5,462 片），且无发送 Pacing 瞬间灌入 Socket。瞬间推进 5,462 个全局 `packet_seq` 会直接击穿 `SessionCipher` 仅 **4,096 包**的抗重放滑窗（[crypto.rs](../crates/net-p2p/src/crypto.rs#L40)、[crypto.rs](../crates/net-p2p/src/crypto.rs#L293)），导致同一时刻在途的音视频分片全部被误判为 `ReplayRejected` 丢弃。
3. **120 秒后中继热备彻底失效 Bug**
   - **源码证据**：[punch_transport.rs](../crates/net-p2p/src/punch_transport.rs#L473-L481) 的 `has_valid_relay_ticket` 按票据初始存入时间 `stored_at.elapsed() < ttl`（默认 120s）判定有效性，收到 `BindAck` 或发保活时**从未刷新续期**。任何会话连满 **2 分钟**后即停止向 `serverd` 发送中继保活，30s 后服务端回收会话——此后一旦 P2P 路径中断，“2.5s 自动无缝切回中继”机制 100% 失效。
4. **主控端缺失静默断线检测 + 无网络切换自动重连**
   - **源码证据**：[session.rs](../crates/client-core/src/session.rs#L1478-L1628) 无入站包超时检测，受控机断电或崩溃后主控端画面永久定格且状态仍显示 `Connected`；建连拿到 `PunchCoordinate` 后即销毁信令连接（[session.rs](../crates/client-core/src/session.rs#L1109)），网络切换或休眠唤醒后无 ICE Restart 自动重连。
5. **缺 UPnP IGD、TCP-443 无真实 TLS 1.3 且单流队头阻塞、FEC 末尾零字节污染**
   - [stun_nat.rs](../crates/net-p2p/src/stun_nat.rs#L71-L250) 仅实现了 NAT-PMP/PCP，未实现家用路由器主流的 **UPnP IGD**，且网关地址仅硬猜 `/24` 的 `.1` 和 `.254`。
   - `RelayTls443`（[punch_transport.rs](../crates/net-p2p/src/punch_transport.rs#L582)）在 443 端口裸跑自定义 `PRSM` 明文帧头而**无 `rustls` 真 TLS 1.3 握手**，易被企业防火墙 DPI 拦截；单 TCP 流混传视频（未关 20% FEC 与 80ms UDP ARQ）与键鼠产生严重队头阻塞；且桌面端 [config.rs](../crates/desktop-client/src/config.rs#L157) 硬编码 `tls443_endpoint: None`，并未启用 443 回退。
   - 视频 FEC 开销静态写死 20%（[mod.rs](../crates/desktop-client/src/host/mod.rs#L79)）；桌面受控端 [session.rs](../crates/desktop-client/src/host/session.rs#L626-L636) 处理 `SelectiveNackSubstream` 用 `..` 丢弃了 `substream_id`；[fec.rs](../crates/net-p2p/src/fec.rs#L478-L483) 恢复末尾短分片时会混入最多 1,281 字节 `0x00` 填充污染码流尾部；主收包循环持锁同步做标量 GF(256) 高斯消元（[session.rs](../crates/client-core/src/session.rs#L1488)）在 4K 丢包时易阻塞 UDP 收包缓冲。

---

## 七、 安全与密码学鉴权体系（高危安全红线）

> [!CAUTION]
> 若将当前版本暴露于公网信令集群或不可信局域网（如公共 Wi-Fi / 大型办公园区网），以下密码学与鉴权短板可导致访问密码被离线秒破或会话被透明中间人劫持。

1. **局域网直连握手“单包离线 GPU 爆破神谕”漏洞**
   - **源码位置**：[crypto.rs](../crates/net-p2p/src/crypto.rs#L609-L715)（`DirectHandshakeHost::respond`）。宿主收到任意匿名 `ClientHello` 后，直接将 `SHA-256(password)` 混入 HKDF 并在未加密的 `HostHello` 中返回明文 `host_ephemeral_pub`、`host_nonce` 与 `transcript_tag`。局域网任意攻击者只需发 1 个 UDP 包即可在本地用 GPU 离线穷举（单卡百亿次/秒，默认的 8 位字母数字密码不到 1 小时可破），且受控端无任何失败告警。**必须升级为 SPAKE2+ 或 OPAQUE（PAKE）协议。**
2. **跨网集群会话无前向保密（No PFS）+ 无 TOFU 公钥指纹钉扎（可被透明 MITM）**
   - **源码位置**：[session.rs](../crates/client-core/src/session.rs#L1147-L1152) 直接使用双方长期静态 `IdentityKeypair` 做 X25519 ECDH（无临时会话密钥交换，一旦未来 `client.json` 泄露，历史抓包流量可被全部回溯解密）。同时 `ManualPeer`（[config.rs](../crates/desktop-client/src/config.rs#L168)）不持久化保存对端首次连接公钥指纹（TOFU），完全盲信 `serverd` 下发的 `peer_pubkey`——若 `serverd` 被攻破，可双向替换公钥并转发 `password_proof_sha256` 实施完整中间人窃听与控制。
3. **零防暴力破解限流（同连接内万次/秒在线撞库）**
   - **源码位置**：全仓无 IP 级或设备级失败计数与退避锁定；`prismadesk-host`（[session_runner.rs](../crates/host-win/src/session_runner.rs#L808-L856)）返回 `AuthResult { accepted: false }` 后**甚至不关闭当前传输会话**，允许攻击者复用同一加密通道以万次/秒高速在线撞库（且密码哈希为无盐单轮 `SHA-256`，非 Argon2id）。
4. **敏感凭证明文落盘 & 密码留空默认外发本机密码隐患**
   - `client.json` 明文保存长期私钥 `identity_secret`、本机受控密码 `password` 与 `cluster_key`（未接入 Windows DPAPI / macOS Keychain / Linux Secret Service）；且根目录 [.gitignore](../.gitignore) 未忽略 `*client*.json`。
   - **危险默认行为**：[ui.rs](../crates/desktop-client/src/ui.rs#L628-L634) 在用户输入远端设备 ID 连接但密码留空时，默认读取**本机自己的访问密码**发往远端鉴权。
5. **受控端无防静默窥屏横幅、无弹窗确认授权、无细粒度权限沙盒**
   - 后台服务被连入时，受控桌面**无任何置顶提示横幅（如“正在被 xxx 远程控制 [立即断开]”）**；不支持“请求机主点击同意”或“一次性会话密码”；未区分“仅观看 / 禁剪贴板 / 禁系统电源键 / 禁启动任意进程”权限。

---

## 八、 服务端 (`serverd`)、远程唤醒 (`wake-buddy`) 与部署运维

### 8.1 `serverd` 中继与信令的 4 项稳定性缺陷
1. **`RelaySession` 忽略 `device_id` 导致 NAT 端口漂移必断 & UDP->TCP 回退自锁 Bug**：[relay.rs](../crates/serverd/src/relay.rs#L238-L260) 与 [relay.rs](../crates/serverd/src/relay.rs#L580-L596) 绑定中继会话时忽略了请求中的 `device_id`，仅按来源 `SocketAddr` / `conn_id` 占满 `peer_a`、`peer_b` 两个槽位。一旦某端发生 NAT 端口漂移，或客户端因未收到 UDP `BindAck` 同时回退连接 TCP-443 中继，**同一客户端的 UDP 与 TCP 会自己占满全部 2 个槽位并自我回环**，把真正的对端以 `SessionFull` 拒之门外。
2. **半开 TCP 信令连接永久泄漏协程与 FD + `offline` 表无限增长 OOM**：[signaling.rs](../crates/serverd/src/signaling.rs#L685-L776) 未开启 TCP Keepalive 且 `read_frame` 无读超时；客户端断电或移动网络闪断后，`prune_stale` 虽移除了在线表记录，但 `handle_connection` 协程与 Socket FD 永久挂死泄漏。同时 `offline` 离线表无 TTL 与容量上限。
3. **设备一关机即可被抢注 `device_id` 劫持**：[signaling.rs](../crates/serverd/src/signaling.rs#L287-L325) 的 `try_register` 仅在设备当前在线时校验公钥；宿主机一关机离线，任意持有集群密钥的节点即可用新密钥对抢注该 `device_id`。
4. **缺少运维可观测性与防护**：单 UDP Socket 串行收发；无单会话带宽配额限速；无 Prometheus `/metrics` 接口（且 [relay.rs](../crates/serverd/src/relay.rs#L385) 流量统计在会话过期移除后反而倒退）；`WanDirectWol` 未过滤内网/回环 IP，存在 UDP SSRF 风险。

### 8.2 远程唤醒链路 4 处断链
1. **主力客户端不上报 MAC 且无唤醒 UI**：`desktop-client` 受控代理 [agent.rs](../crates/desktop-client/src/host/agent.rs#L344) 注册信令时硬编码 `host_mac_addrs: Vec::new()`，且 UI 设备卡片上无“远程开机 (Wake)”按钮。
2. **IPv6 Webhook 地址解析损坏**：[webhook.rs](../crates/wake-buddy/src/webhook.rs#L79-L81) 剥离 IPv6 方括号后在 [webhook.rs](../crates/wake-buddy/src/webhook.rs#L116-L129) 拼出非法 `"::1:8080"` 导致必败。
3. **HomeAssistant 智能插座调用必报 `HTTP 400`**：[wake_client.rs](../crates/client-core/src/wake_client.rs#L558-L563) 调用 `/api/services/switch/turn_on` 时多传了非法字段 `"state": "on"`。
4. **缺外网委托 `wake-buddy` 调局域网 Webhook 协议**：协议仅有 `BuddyBroadcastWol`，缺少 `BuddyExecuteWebhook`，外网主控无法驱动宿主机内网的智能插座。

### 8.3 部署与安装脚本开箱即崩
- **Docker 构建必败与端口错位**：[Dockerfile](../deploy/Dockerfile#L13) 默认 `ARG RUST_VERSION=1.90`（低于 `Cargo.lock` 要求的 `1.95+`），[docker-compose.yml](../deploy/docker-compose.yml) 未传 `args` 覆盖，`docker compose up --build` 必编译失败；缺失文档引用的 `deploy/serverd.example.env`；`docker-compose.yml` 映射 `8443:443` 但 `serverd` 硬编码下发 `:443` 票据导致容器 TCP 中继必败。
- **Windows 安装脚本无法启动服务**：[install-windows-host.ps1](../scripts/install-windows-host.ps1#L116-L130) 传入了不存在的 `--signaling` 参数（实为 `--server`），且将未接入 Windows SCM 的控制台程序 `prismadesk-host.exe` 直接注册为服务（启动必报 `Error 1053`），同时将 `--cluster-key` 明文写进全局可读注册表。

---

## 九、 跨平台矩阵、Flutter 移动端与产品化工程体系

### 9.1 `client-flutter` 与 `native-render` 尚未跑通（纹理渲染闭环 0%）
- **无法直接编译**：`client-flutter/` 缺失全部 5 大平台 Runner 目录（`ios/`, `android/`, `macos/`, `windows/`, `linux/`），且 [pubspec.yaml](../client-flutter/pubspec.yaml#L8-L13) 引用了不存在的 `material_ui: ^1.14.0` 与 `flutter: ">=3.47.0"`。
- **界面全为 Mock 假数据，视频纹理恒为 `null`**：[main.dart](../client-flutter/lib/main.dart#L60) 的 `nativeTextureId` 从未赋值；主机列表、硬编码密码 `'studio-session-password'`（[main.dart](../client-flutter/lib/main.dart#L111)）、无痕应用目录全为写死假数据；中继设置页（[network_relay_settings_screen.dart](../client-flutter/lib/screens/network_relay_settings_screen.dart#L64-L66)）用 `math.Random()` 伪造延迟测速。
- **FFI 与三端原生渲染桥断链**：[prismadesk_client.h](../crates/client-core/include/prismadesk_client.h) 漏声明剪贴板导出函数，[prismadesk_ffi.dart](../client-flutter/lib/ffi/prismadesk_ffi.dart) 漏绑 `poll_video_frame`、`send_keyboard` 等 6 个核心函数；移动端无软键盘唤出控件，外接键盘误将 USB HID 码当作 PS/2 扫描码发送；Windows [PrismaWinD3D11Bridge.cpp](../native-render/win-d3d11/PrismaWinD3D11Bridge.cpp#L250-L302) 无解码器只建空纹理，Apple [PrismaAppleVideoBridge.m](../native-render/apple-metal/PrismaAppleVideoBridge.m#L351) 未做 Annex-B -> AVCC 转换，Android [PrismaAndroidDecoderPlugin.kt](../native-render/android-mediacodec/PrismaAndroidDecoderPlugin.kt#L140-L154) 无 JNI 桥且把 `SurfaceTexture` 错绑到要求 4 张独立 Y/UV 平面的 [PrismaAndroidDual444.glsl](../native-render/android-mediacodec/PrismaAndroidDual444.glsl)。

### 9.2 Linux 平台支持近乎空白
- Linux **受控端 0% 实现**（[mod.rs](../crates/desktop-client/src/host/mod.rs#L111) 直接返回不支持）。
- Linux **主控端高度残缺**：无 VAAPI/NVDEC 硬件解码（仅靠外部 `ffmpeg` 软解）、无音频播放、无剪贴板、无本地多屏拓扑枚举（[local_displays.rs](../crates/desktop-client/src/local_displays.rs#L406) 返回空）、无系统热键拦截。

### 9.3 代码双轨分叉与工程化短板
1. **两套宿主会话引擎千行重复且能力分叉**：[session_runner.rs](../crates/host-win/src/session_runner.rs) 与 [session.rs](../crates/desktop-client/src/host/session.rs) 各自独立维护了一整套音视频发送、FEC 打包、重传缓存、鉴权与心跳循环，两边修复与特性严重不同步，亟需合并下沉为单一 `host-core` crate。
2. **Windows Release 双击弹出黑色 CMD 控制台窗口**：[main.rs](../crates/desktop-client/src/main.rs) 与 [main.rs](../crates/client-viewer/src/main.rs) 均漏加 `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]`（对 `--service` / `--smoke` 等 CLI 模式配合 `AttachConsole(ATTACH_PARENT_PROCESS)` 即可兼顾）。
3. **日志、CI/CD、安装打包与仓库卫生缺失**：
   - 全仓无 `tracing-appender` 滚动文件日志与“一键导出诊断包”（Session 0 后台服务异常直接丢失）。
   - 无 `.github/workflows` 自动化 CI 流水线。
   - 无正式签名安装包（Windows MSI/WiX、macOS `.dmg` Notarization 公证）与自动更新。
   - 冒烟测试临时产物 `crates/desktop-client/target/smoke/mf-encoder-*.png/ppm` 被误提交进 Git 仓库；[ui.rs](../crates/desktop-client/src/ui.rs#L3445) 加载中文字体时一次性将 30~70MB `.ttc` 读入进程堆内存。

---

## 十、 分阶段补足路线图与可执行核查清单（P0 -> P3）

```mermaid
flowchart LR
    P0["P0 止血修复与安全加固"] --> P1["P1 全屏多屏与全显卡零拷贝闭环"]
    P1 --> P2["P2 宿主内核统一与音频文件外设"]
    P2 --> P3["P3 无痕APP、移动端、Linux与产品化"]

    classDef p0 fill:#fee2e2,stroke:#dc2626,color:#7f1d1d
    classDef p1 fill:#fef3c7,stroke:#d97706,color:#78350f
    classDef p2 fill:#dbeafe,stroke:#2563eb,color:#1e3a8a
    classDef p3 fill:#dcfce7,stroke:#16a34a,color:#14532d
    class P0 p0
    class P1 p1
    class P2 p2
    class P3 p3
```

### P0：止血级 Bug 修复与高危安全加固（最高优先级）
- [x] **P0-1 拆分可靠控制通道**：修复 [punch_transport.rs](../crates/net-p2p/src/punch_transport.rs#L1239-L1271) 300ms/64 包跳号伪造 ACK 逻辑，确保鉴权、按键抬起、轨道配置、剪贴板 100% 严格有序可靠送达。
- [x] **P0-2 修复 120s 中继热备失效**：在收到中继 `BindAck` / 保活响应时刷新 `RelayTicket` 有效期或改为独立会话活跃态追踪（[punch_transport.rs](../crates/net-p2p/src/punch_transport.rs#L473-L481)）。
- [ ] **P0-3 大包分片 SACK + 扩大抗重放滑窗**：为分片可靠包增加位图 SACK 与发送 Pacing，并将 [crypto.rs](../crates/net-p2p/src/crypto.rs#L40) 抗重放窗口从 `4096` 扩大至 `65536`（或按通道独立序号空间）。
- [ ] **P0-4 主控端静默断线检测**：在 [session.rs](../crates/client-core/src/session.rs#L1478-L1628) 增加入站心跳超时判定与自动重连状态机。
- [x] **P0-5 修复 `serverd` 中继槽位自锁与连接泄漏**：[relay.rs](../crates/serverd/src/relay.rs#L238-L260) 按认证 `device_id` 绑定和更新客户端地址；[signaling.rs](../crates/serverd/src/signaling.rs#L685-L776) 开启 TCP Keepalive + 读超时，持久化绑定离线 `device_id` 公钥防抢注。
- [x] **P0-6 修复虚拟副屏残留泄漏**：为 `VirtualDisplayController`（[virtual_display.rs](../crates/host-win/src/virtual_display.rs#L210-L229)）及服务守护进程补齐会话断开时的虚拟显示器自动卸载与优雅停机。
- [ ] **P0-7 密码学与权限止血**：局域网握手升级为 SPAKE2+ 防离线爆破；跨网握手引入临时 X25519 密钥（PFS）与客户端 TOFU 公钥指纹钉扎；鉴权失败限流断连；移除密码留空外发本机密码逻辑；`client.json` 敏感字段接入系统凭据库并在 [.gitignore](../.gitignore) 忽略 `*client*.json`；受控端增加置顶“正在被远程控制”提示横幅。
- [x] **P0-8 桌面端与部署即刻止血**：[clipboard_win.rs](../crates/host-win/src/clipboard_win.rs#L236-L292) 接入压缩 PNG；GDI 回退路径补绘鼠标光标；macOS 受控端修复 `MouseDragged` 拖窗与 `ReleaseAllKeys`；Windows Release 隐藏黑色 CMD 控制台；修复 [Dockerfile](../deploy/Dockerfile#L13) Rust 版本与 [install-windows-host.ps1](../scripts/install-windows-host.ps1#L116-L130) 参数。

### P1：真·全屏沉浸模式、多显示器生产力闭环与全显卡零拷贝
- [ ] **P1-1 真·全屏与自动隐藏悬浮胶囊栏（Auto-hide Pin Bar）**：主窗口、卫星窗与 `client-viewer` 统一支持无边框全屏；全屏态隐藏全部 4 层固定栏，支持屏幕顶部边缘悬停滑出 Pin Bar 及无冲突热键 `Ctrl+Alt+Shift+F`（释放裸 `F11` 给远端）。
- [ ] **P1-2 多显示器一对一全屏绑定与跨窗无缝拖窗**：提供“远端 N 屏 -> 本机 M 屏”可视化映射矩阵与一键全屏铺满；重构卫星窗鼠标捕获逻辑以支持跨屏无缝拖拽窗口；补齐卫星窗中文 IME 输入法；按平台隐藏非 Windows 卫星按钮或实现 macOS 原生多窗。
- [ ] **P1-3 零拷贝渲染与卫星纹理共享**：消除客户端解码合成后的 33MB CPU 回拷（直绑 `wgpu`/D3D11/IOSurface 纹理）；卫星窗通过 `DXGI Shared Handle` 共享主解码设备纹理并暂停被遮挡主窗渲染；启用本地 OS 0ms 硬件光标形状替换。
- [ ] **P1-4 多屏拓扑落地与独立采集线程**：调用 `SetDisplayConfig` 落地多屏相对坐标、主屏与系统 DPI（修复 macOS Retina 100% DPI 上报）；UI 增加手动增删虚拟副屏控件；每块屏幕独立采集编码节拍且单副屏解码报错仅局部恢复不踢掉整场会话。
- [ ] **P1-5 非 N 卡硬件管线、HDR 与 ABR**：解耦 DXGI 采集与编码，非 N 卡走 DXGI + Compute Shader + 异步低延迟硬件 MFT / AMF / oneVPL；升级 `DuplicateOutput1` 支持 HDR 10-bit 与色调映射；绑定 `nvEncReconfigureEncoder` 实现动态 ABR 并修复 `nvEncInvalidateRefFrames` 短路 Bug；Session 0 服务通过命名管道代发 `SendSAS`。

### P2：宿主内核收敛、Opus 音频、文件传输、专业输入与唤醒闭环
- [ ] **P2-1 合并双轨宿主会话引擎**：将 `host-win/src/session_runner.rs` 与 `desktop-client/src/host/session.rs` 统一收敛为 `crates/host-core`。
- [ ] **P2-2 Opus 低延迟音频与跨平台收放音**：集成 `opus`（含静音 DTX）、补齐 macOS CoreAudio 播放与 ScreenCaptureKit 音频采集、Windows `IMMNotificationClient` 默认声卡热切换及反向麦克风语音流。
- [ ] **P2-3 拖拽文件与目录传输系统**：设计独立的分块文件流消息与流控通道，支持拖拽上传、剪贴板文件粘贴（`CF_HDROP` / NSPasteboard）、目录传输、进度条与断点续传，补齐 macOS 富格式剪贴板。
- [ ] **P2-4 专业输入与远程唤醒闭环**：实现 `WM_INPUT` 相对鼠标锁定（3D/CAD/FPS）、Win32 `InjectSyntheticPointerInput` 真多点触控与压感倾角注入；修复 `desktop-client` 网卡 MAC 上报、UI 唤醒按钮、IPv6 Webhook、HomeAssistant Body 与 `BuddyExecuteWebhook` 协议。

### P3：无痕远端 APP、Flutter 移动端、Linux 桌面与商业级交付
- [ ] **P3-1 打通 Seamless RemoteApp**：`IShellLinkW` 解析 `.lnk` 与高清图标、真实 WGC `HWND` 单窗口显存捕获、沙盒屏窗口自动迁入与 `desktop-client` 本地无边框应用窗口渲染。
- [ ] **P3-2 Flutter 移动端与原生渲染桥闭环**：补齐 iOS / Android Runner 工程，修复 `pubspec.yaml` 与 FFI 符号绑定，打通 VideoToolbox / MediaCodec -> Dual-NV12 Shader -> Flutter `TextureRegistry` 零拷贝渲染及移动端软键盘/触控手势。
- [ ] **P3-3 Linux 桌面支持**：基于 PipeWire ScreenCast + VAAPI/NVENC + `libei`/`uinput` 实现 Linux 主受控对等能力。
- [ ] **P3-4 产品化工程基础设施**：建立 GitHub Actions 多平台 CI、滚动日志落盘与一键诊断包、真实 `rustls` TLS 1.3 443 隧道（TCP 模式下自动关闭冗余 FEC/UDP ARQ）+ UPnP IGD、清理 `target/smoke/` 误跟踪文件、构建 MSI/DMG 代码签名与自动更新流水线。

---

## 十一、本次蜂群落地快照（2026-12-16）

> 本节记录本轮按 P0→P3 清单实际落地的改动与仍待跟进的条目；未勾选条目仍为后续工作项。

### 已完成/基本完成（含验证）
- **P0-1 可靠控制通道**：移除 300ms/64 包强制跳号与伪造 ACK；状态控制消息严格按序重传，纯指针 `InputBatch` 走 latest-state-wins 不可靠路径；发送前校验尺寸/队列上限避免永久序号空洞；Ping/Pong 走不可靠 liveness 路径避免被大消息阻塞；大消息重组超时按分片进度刷新。
- **P0-2 中继热备续期**：UDP/TCP `BindAck` 与周期/回退 `BindSession` 成功时刷新有效票据时间戳，过期票据不会复活；补齐 TCP relay 断链后回退 UDP relay 与 keepalive 回退。
- **P0-3 抗重放窗口**：`ReplayWindow` 扩大至 65536 包并加入随机对照测试；大消息分片发送加入分批 yield/pacing；分片级位图 SACK 尚未实现（见下文剩余项）。
- **P0-4 静默断线检测**：`ClientSession` 加入默认 10s（可配置、下限 2s）入站活动 watchdog，仅认证成功后启用，超时幂等置 `Failed`、发一次性 `ConnectionStateChanged/StatsUpdated`、停止任务并释放 transport；自动重连状态机尚未实现。
- **P0-5 serverd 稳定性与安全**：中继按 `device_id` 绑定槽位并更新 NAT 漂移源地址（同设备 UDP/TCP 共享槽、旧连接解绑不误清）；TCP 信令 keepalive + 读/写超时 + oneshot 关闭；离线表 TTL/容量与公钥钉扎（内存保留，未落盘）并修复注册/离线转换竞态与容量驱逐绕过；WanDirectWol 严格公网地址过滤（含 IPv6 过渡前缀与全部 DNS 结果）；中继累计统计不倒退；TCP relay writer 超时与 shutdown 回收。
- **P0-6 虚拟副屏回收**：`VirtualDisplayController::shutdown/Drop` 逆序按 `display_id` 移除本会话创建/挂载的虚拟屏与沙盒屏（保留用户原有屏），未确认 create 也会追踪并在 teardown 重试清理；物理模式恢复 guard 保持生效。
- **P0-7 安全止血**：
  - 局域网握手去除密码依赖（仅临时 X25519 ECDH + transcript），消除单包离线爆破神谕；密码由加密通道内 `Authenticate` 校验。
  - 受控端鉴权失败节流并断连（host-win 与 desktop 宿主两端；按来源/全局桶修复轮换 `device_id` 绕过与受害者锁定 DoS；保留每会话上限与拒绝后 flush/CloseSession）；拒绝回复先发出再释放连接。
  - 跨网 TOFU：`ConnectOptions.expected_host_pubkey` 常量时间校验 + `ClientError::HostKeyMismatch`；`ManualPeer.pinned_host_pubkey` 持久化、首次连接自动钉扎、不匹配提前中止、设备页可重置钉扎。
  - Windows `client.json` 密码/私钥/集群密钥使用 DPAPI 机器范围加密落盘（兼容旧明文；损坏 token 备份不覆盖原文件；机器范围局限已文档化）。
  - 移除“密码留空使用本机访问密码”回退；`.gitignore` 忽略 `*client*.json`；受控端已认证会话显示置顶点击穿透“正在被远程控制”横幅（未实现点击一键断开）。
  - 说明：未引入 SPAKE2+/OPAQUE 与跨网会话 PFS（静态 ECDH 未改动）；这两项仍为后续安全加固项。
- **P0-8 桌面与部署止血**：剪贴板 PNG 改用 `png` 0.18 标准压缩（2K 约 0.66 MiB / 4K 约 1.29 MiB，远低于 8 MiB 限制）；GDI 回退路径 `DrawIconEx` 叠加光标；macOS 受控端修复拖拽事件、`ReleaseAllKeys`（含鼠标）、通用修饰键/小键盘键码、Unicode 20 单元分块；Windows release 子系统属性 + CLI `AttachConsole`；Docker Rust 1.95/8443:8443、示例 env 文件、安装脚本改用计划任务 + ACL 保护 host.json + `--server` 参数。

### 部分完成 / 后续跟进
- **P1-1**：主窗口真全屏（隐藏 4 层栏、顶部边缘悬停 180ms 悬浮胶囊、固定/退出/静音/隐私/断开/CAD、`Ctrl+Alt+Shift+F`、裸 `F11` 透传）、`client-viewer` 无边框全屏、卫星窗默认全屏与焦点路由已完成；卫星窗内部悬浮 OSD 尚未实现。
- **P1-2**：卫星窗中文 IME（IMM32 提交转发/候选窗定位/去重）、按平台隐藏卫星按钮已完成；多屏 1:1 映射矩阵与跨窗鼠标移交尚未实现。
- **P1-4**：单副屏解码异常局部重置（不再踢掉整场会话）、macOS Retina DPI 比例上报已修复；SetDisplayConfig 多屏坐标/DPI 落地、手动增删虚拟副屏 UI、按屏独立采集节拍未做。
- **P2-4**：唤醒闭环已补 IPv6 Webhook、HomeAssistant body、`BuddyExecuteWebhook` 协议/serverd 派发/wake-buddy 执行/客户端本地失败委托（仅在配置集群密钥时外发凭据）、GenericJsonPost 负载统一、宿主 `host_mac_addrs` 真实 MAC 上报；UI 唤醒按钮、相对鼠标与真多点触控/压感未做。
- **P3-4**：已新增 GitHub Actions 多平台 CI（只跑安全离线测试）、清理误跟踪 `crates/desktop-client/target/smoke/` 并加入 `.gitignore`；滚动日志/诊断包、TLS 1.3、UPnP IGD、MSI/DMG 签名与自动更新未做。
- **未开始/规模较大**：分片级 SACK、P0-4 自动重连、SPAKE2+/PFS、P1-3 零拷贝纹理、P1-5 非 N 卡管线/HDR/ABR、P2-1 host-core 合并、P2-2 Opus/跨平台音频、P2-3 文件传输、P3-1 Seamless RemoteApp、P3-2 Flutter、P3-3 Linux。

