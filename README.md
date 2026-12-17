# PrismaDesk

> **极致 4:4:4 / 硬件真无损 · 显存零拷贝串流 · 无 Tailscale 自主 UDP 打洞与自建中继 · 无痕远端 APP · 远程一键开关机**

**PrismaDesk** 是一个使用 **Rust + 原生 GPU 编解码管线 (D3D11/NVENC/Metal/MediaCodec) + Flutter** 构建的开源高性能跨平台远程桌面系统。宿主机面向 **Windows**（针对 **NVIDIA RTX 5070 Ti Blackwell** 及主流 N/I/A 显卡深度优化），控制端支持 **Windows、macOS、iOS、iPadOS 与 Android（手机/平板）**。

---

## 核心特性

- **局域网极致画质（真无损 / YUV 4:4:4 + 高刷多屏）**
  - **全程显存零拷贝**：`DXGI Desktop Duplication / WGC` -> `D3D11 HLSL Compute Shader` -> `NVENC / QSV / AMF` 硬件编码，不回拷 CPU 内存。
  - **三级 4:4:4 画质引擎**：支持 **RTX 50 系 Blackwell 原生 AV1 4:4:4**、**原生 HEVC 4:4:4**、**NVENC 硬件真无损 (`Lossless CQP=0`)**，以及面向 AMD 显卡与普通手机硬解的 **Dual-NV12 双流色度重建 4:4:4**，彻底告别远程写代码/看设计稿红蓝文字边缘发虚。
  - **0ms 硬件光标分离**：光标坐标与位图（CRC32 哈希去重）走独立加密快车道，控制端本地驱动原生硬件光标。
  - **独立多屏流与虚拟显示器 (IDD)**：每个显示器独立编码轨道（支持不同分辨率与 60Hz/120Hz/144Hz 混用）；支持按 iPad Pro / MacBook Retina 原生分辨率动态插拔虚拟扩展屏，支持宿主机物理屏黑屏隐私模式。

- **无 Tailscale 自主 P2P 打洞与极简自建中继**
  - 单二进制自托管服务端 `prismadesk-serverd`（集成 **信令 Rendezvous + 双端口 STUN 对称 NAT 步长分析 + UDP/TCP-443 中继**），Docker 一键部署。
  - **五级 Happy Eyeballs 并行建连**：`局域网直连` -> `公网 IPv6 直连` -> `UPnP/NAT-PMP` -> `锥形/对称型 NAT 端口步长预测 UDP 打洞` -> `自建 Relay 热备兜底（后台打通 P2P 后 0 掉帧无缝热切直连）`。
  - **端到端加密与抗丢包**：`X25519 + ChaCha20-Poly1305` AEAD 端到端加密（中继节点不可解密）+ `GF(2^8) Cauchy Reed-Solomon` 自适应前向纠错 (FEC) + 选择性重传 (NACK) + 参考帧定向失效恢复 (`nvEncInvalidateRefFrames`)。

- **无痕远端 APP 模式 (Seamless RemoteApp)**
  - 基于 **IDD 虚拟隔离沙盒屏 + WGC 窗口级显存捕获 + 进程窗口树追踪**，不篡改 Windows 系统文件，完整保留远端软件 D3D/CUDA GPU 硬件加速。
  - 自动追踪并同步同进程的右键菜单 (`#32768`)、下拉框、Tooltip 与“打开/保存文件”子对话框，在 macOS/Windows 控制端映射为本地无边框独立原生窗口，在 iPad/手机端自适应视口交互。
  - 支持 **按进程音频隔离捕获 (WASAPI Process Loopback)**，只传输目标远端软件的声音。

- **双向低延迟音频与全能输入**
  - 48kHz Opus 高保真立体声 / 局域网无损 PCM，无头主机虚拟静音端点兜底。
  - 支持原生相对/绝对鼠标、平滑滚轮、多点触控、**iPad Apple Pencil / 手写笔压感与倾角**、以及本地输入法 Unicode 直通上屏。

- **远程一键开关机（冷启动三合一唤醒）**
  - **关机/重启/睡眠/休眠/锁屏登录**：宿主端支持 Session 0 系统服务模式，开机锁屏界面即可连接解锁。
  - **冷启动开机**：同时内置 **局域网轻量守护节点 `prismadesk-wake-buddy` 代发 WoL**（`<5MB` 内存，可跑在 OpenWrt 路由器/NAS/树莓派）、**公网直发 WoL**、以及 **智能插座 / HomeAssistant / MQTT Webhook 硬件通电联动**。

---

## 仓库目录结构

```text
PrismaDesk/
├── Cargo.toml                  # Rust Workspace 根工程
├── crates/
│   ├── proto/                  # 单端口多路复用报文头、音视频分片、NAT信令、无痕窗口与唤醒协议
│   ├── net-p2p/                # X25519+ChaCha20-Poly1305、GF(256) FEC、双端口STUN、五级打洞与中继热切
│   ├── serverd/                # 单二进制自托管服务端 (Signaling + 双端口STUN + UDP/TCP-443 Relay)
│   ├── wake-buddy/             # 极轻量局域网开机唤醒守护进程与智能插座 Webhook 执行器
│   ├── host-win/               # Windows 宿主核心 (DXGI/WGC + D3D11 HLSL 4:4:4 + RTX 50系 NVENC + IDD + WASAPI)
│   ├── client-core/            # 跨平台客户端 Rust 会话内核与 Flutter C-ABI FFI 桥接层
│   └── desktop-client/         # 桌面图形对等客户端 (Windows x86-64 / macOS Apple Silicon)：设备列表 + 远程桌面
├── native-render/              # 各平台零拷贝硬解与 4:4:4 GPU 着色器桥接
│   ├── apple-metal/            # macOS / iOS / iPadOS: VideoToolbox + Metal 4:4:4 / Dual-NV12 + IOSurface
│   ├── win-d3d11/              # Windows: D3D11VA + DXGI Shared Texture + 原生无边框多窗口
│   └── android-mediacodec/     # Android: MediaCodec 低延迟硬解 + GLES3 Dual-NV12 4:4:4 合成着色器
├── client-flutter/             # Flutter 全平台客户端 UI (Win / Mac / iOS / iPadOS / Android)
├── deploy/                     # 自建服务端与 Wake-Buddy 的 Dockerfile & docker-compose 一键部署配置
├── scripts/                    # Windows RTX 宿主机安装/WoL配置脚本与 macOS 客户端构建脚本
└── docs/ARCHITECTURE.md        # 详细架构与协议设计文档
```

---

## 快速开始

### 1. 编译与运行全套测试

```bash
cargo test --workspace
```

### 2. 一键自建信令 / STUN / 中继服务器（无需 Tailscale）

```bash
cd deploy
PRISMA_PUBLIC_IP="你的云服务器公网IP" PRISMA_CLUSTER_KEY="你的私有访问密钥" docker compose up -d
```

或直接运行单二进制文件：

```bash
cargo run --release -p prismadesk-serverd -- \
  --public-relay-ip 203.0.113.10 \
  --cluster-key "my-secret-key"
```

### 3. 部署 Windows 宿主机（RTX 5070 Ti 等）

在 Windows 宿主机（管理员 PowerShell）中运行：

```powershell
cargo build --release -p prismadesk-host
.\scripts\install-windows-host.ps1 `
  -SignalingServer "203.0.113.10:21116" `
  -StunPrimary "203.0.113.10:21117" `
  -StunSecondary "203.0.113.10:21118" `
  -DeviceId "win-rtx5070ti" `
  -ClusterKey "my-secret-key" `
  -DefaultQuality lossless `
  -EnableWol
```

### 4. 部署局域网冷启动唤醒节点（可选，跑在路由器/NAS/常开小设备上）

```bash
cargo run --release -p prismadesk-wake-buddy -- daemon \
  --signaling 203.0.113.10:21116 \
  --buddy-id home-nas-buddy \
  --cluster-key "my-secret-key"
```

### 5. 构建客户端原生内核与 Flutter 应用

```bash
./scripts/build-macos-client.sh
cd client-flutter
flutter run
```

### 6. 桌面对等客户端 (`prismadesk-desktop`，Windows x86-64 / macOS Apple Silicon)

同一个可执行文件既能连接别人，也能被别人连接。打开后会自动发现同一局域网内其它打开了客户端的机器，点“连接”即可看到对方桌面并操作键鼠；跨网络时在“设置”里填写自建 `prismadesk-serverd` 的信令地址，按设备号连接。

```powershell
# Windows
.\scripts\build-desktop-client.ps1        # -> target\x86_64-pc-windows-msvc\release\prismadesk-desktop.exe
```

```bash
# macOS（需在 Mac 上编译：Apple SDK 与系统框架只存在于 macOS）
./scripts/build-desktop-client-macos.sh     # -> target/aarch64-apple-darwin/release/{prismadesk-desktop, PrismaDesk.app}
```

- **运行**：`prismadesk-desktop [--connect lan:IP:21121 | 设备号]`（或直接打开 `PrismaDesk.app`）；设置保存在 `%APPDATA%\PrismaDesk\client.json`（Windows）或 `~/Library/Application Support/PrismaDesk/client.json`（macOS）。
- **端口**：局域网发现 UDP `21120`（广播）；被连端的局域网直连 UDP `21121`（可在设置里修改）。同一台机器跑两个实例时用 `--config` 指定不同的配置文件和直连端口。
- **被连（宿主）**：Windows 有 NVIDIA NVENC 时走 DXGI + NVENC 零拷贝；否则 GDI 抓屏 + 系统自带的 Media Foundation H.264 编码器（优先显卡驱动注册的硬件编码器，第一帧编不出来就自动换成微软软件编码器），`ffmpeg` 只是最后的回退。对方不宣称能解 4:4:4 或 Dual-NV12 时统一发 H.264 4:2:0，因为每台 Windows 都自带 H.264 解码器，而 HEVC / AV1 解码要另装扩展。macOS 走 ScreenCaptureKit（Retina 物理像素原生捕获）+ VideoToolbox BT.709 硬件编码，需要在“系统设置 → 隐私与安全性”授予**屏幕录制**和**辅助功能**权限。
- **连接（控制）**：Windows 用系统自带的 Media Foundation 解码（驱动注册的硬件解码器，或微软解码器 + D3D11VA），不需要 `ffmpeg`；只有 4:4:4、AV1 这类它解不了的流才交给 `ffmpeg`（需在 PATH 或在设置里指定路径），没有 `ffmpeg` 时也只宣称能解 4:2:0。**macOS (Apple Silicon)** 运行时自动探测 VideoToolbox 硬件能力，支持 **H.264 / HEVC 4:2:0、HEVC 4:4:4 RExt、HEVC 4:4:4 硬件真无损 (`ConstQP=0`)、M3/M4/M5 硬件 AV1 4:2:0 (`av1C` OBU)** 以及 **Dual-NV12 双硬解流**，通过 `CVMetalTextureCache` 零拷贝绑定 `IOSurface`（含 Apple Silicon `&8v0`/`&8v4`/`&8f0` 硬件无损压缩表面）并由 **Metal GPU 计算着色器**完成精准色彩空间（BT.709/BT.601/BT.2020 Full & Limited）与 1:1 亚像素 4:4:4 重建，支持 Retina 物理像素对齐、`1:1 像素` / `适应窗口`（含 Mipmap 抗闪烁缩放）及远端多显示器切换。
- **当前范围**：画面（含远端多屏同显与 0ms 硬件光标通道）+ 键鼠 + 音频同步 + 剪贴板同步 + 隐私模式 + 同时广播。

---

## 7. 主控机（Matrix 非对称控制）模式 — 默认开启

`prismadesk-desktop` 默认以 **严格非对称主控（Controller-Only）** 启动：**你控制远端，远端绝无可能反向控制本机**。

| 能力 | 实现 |
| --- | --- |
| **非对称安全** | 默认零入站 UDP 监听、零信令宿主注册、零局域网信标广播；`ClientSession` 协议防火墙直接丢弃宿主发来的 `InputBatch` / `Power` / `VirtualDisplay` / `SeamlessCommand` / `SwitchViewMode`，并按 `ClipboardPolicy` 过滤宿主剪贴板 |
| **显式开启被控** | `--enable-host`（或 `--smoke-host` / `--console-host` / `--install-service`）才允许被连；首次运行自动生成 8 位随机访问密码，在「设备」页与「设置」页明文可见并可一键复制。允许无密码访问：在「设置」页勾选「允许无密码访问」（或清空访问密码 / 加 `--no-password`），空密码即开放连接 |
| **全路径端到端加密隧道** | 局域网 **临时 X25519 前向安全握手**（`ChannelKind::Handshake`，空密码也不可被嗅探解密）、双栈 IPv6 直连、NAT-PMP/PCP、`PeerPunchPingAuth/PongAuth` 认证打洞、UDP 中继热备（`BindAck` 重试 + 死路自动回退）、**TCP-443 中继兜底**（UDP 被封网络；载荷仍为端到端 AEAD，端口 443 上的封装是明文 TCP 而非 TLS），65536 包抗重放窗口 |
| **信令加密** | 配置 `cluster_key` 后，所有信令帧（注册、打洞坐标、中继票据、设备身份与 MAC）均为 ChaCha20-Poly1305 加密；服务端**拒绝明文信令** |
| **多屏同显（原生分辨率 / 刷新率）** | 每条显示器轨道独立硬件编解码；主控端同时解码全部屏幕（2×2 驾驶舱墙），或按 `Ctrl+Alt+Shift+W` 为每块屏弹出原生 **D3D11 Flip-Model (`FLIP_DISCARD` + `ALLOW_TEARING`)** 1:1 高刷窗口；帧率上限 15–360 Hz。**虚拟副屏需要安装 PrismaDesk IDD 驱动**：未安装时宿主端拒绝创建无法采集的“假显示器”，拓扑只包含真正可流式传输的屏幕 |
| **Dual-NV12 4:4:4 GPU 硬解** | Windows 主控端用 Media Foundation 硬解两路 NV12 子流，再由 `CS_DualNv12To444Rgba` D3D11 计算着色器 1:1 还原 4:4:4（无需 `ffmpeg` CPU 管道） |
| **隐私模式** | 受控端每块物理屏叠加 `WDA_EXCLUDEFROMCAPTURE` 纯黑幕布（本地旁观者全黑、远端照常 4K 采集），并用 `PRISMA_INJECTED_MAGIC` 过滤的低级钩子锁死受控机物理键鼠；断开自动恢复 |
| **音频同步** | 48kHz 立体声 WASAPI 采集（自动重采样 + 5ms 分包）→ 加密隧道 → WASAPI 渲染；`AvSyncClock` 以 `capture_pts_us` 做 ±2% 自适应漂移重采样，A/V 偏差收敛到 `<10ms` |
| **剪贴板** | Text / HTML / PNG（`CF_UNICODETEXT` / `CF_HTML` / `PNG`+`CF_DIB`），SHA-256 回声抑制；策略 `Bidirectional` / `Push-Only` / `Explicit Pull` / `Off` |
| **同时广播** | `Ctrl+Alt+Shift+B` 开启后，键盘/快捷键/IME/剪贴板**同时**下发到所有已连接主机；`Alt+Tab`、`Win+*` 等系统组合键由 `WH_KEYBOARD_LL` 拦截后转发远端；失焦/释放捕获时自动补发全部修饰键 `key-up` + `ReleaseAllKeys`，永不卡键 |

**主控端操作快捷键**（`Ctrl+Alt+Shift+`）：`Esc` 释放键鼠 · `B` 同时广播 · `P` 远端隐私模式 · `C` 拉取远端剪贴板 · `V` 推送本地剪贴板 · `M` 静音 · `W` 原生多屏窗口 · `Del/End` 发送 `Ctrl+Alt+Del` · `1..9` 选屏（`0` = 全屏墙）。

### 实时端到端验证（本机 RTX 5070 Ti / Windows 11）

```powershell
cargo test --workspace                     # 全部单元 + 集成测试
cargo test -p prismadesk-host -- --ignored # 真实 D3D11 / NVENC 硬件测试
cargo test -p prismadesk-desktop -- --ignored
cargo test -p prismadesk-desktop --test live_control_machine_e2e -- --nocapture
```

`live_control_machine_e2e` 会拉起真实的 `prismadesk-desktop.exe` 受控端与 `--controller-only` 主控端进程，实测局域网前向安全握手、集群打洞/中继、每块真实显示器的 Dual-NV12 GPU 硬解帧落盘、音频 PTS、剪贴板往返、隐私模式、多主机同时广播，以及**恶意宿主反向控制被客户端防火墙拒绝**。

---

## 开源许可

本项目采用 **[MIT License](LICENSE)** 开源协议。
