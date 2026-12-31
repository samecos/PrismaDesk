# PrismaDesk

**PrismaDesk** 是一款开源远程桌面工具，重点解决**操作端与受控端显示设备不对称**的问题。两边的屏幕数量、分辨率、刷新率、缩放比例和排列方式都可以不同。

用笔记本连接多屏工作站时，你可以在一个窗口里查看所有远端屏幕，也可以只看其中一块。回到多屏工位后，即使远端电脑只接了一块屏幕，你也可以请求它通过虚拟副屏扩展桌面。

## 两端的屏幕怎么配合

操作端（主控端）是你正在使用的设备，受控端（宿主机）是你连接的远端电脑。桌面客户端默认保留受控端的显示设置。

| 使用场景 | 在操作端怎么做 |
| --- | --- |
| 受控端的屏幕更多 | 用「屏幕墙」在同一窗口平铺远端画面，或从菜单选择一块屏幕单独操作。切换视图不会改变远端屏幕布局。 |
| 操作端的屏幕更多 | 点击「匹配本机屏幕」。如果 Windows 受控端已安装 [PrismaDesk IDD 驱动](drivers/prismadesk-idd/README.md)，就可以尝试创建缺少的虚拟副屏。未安装驱动时仍可使用已有屏幕。 |
| 屏幕数量相同，但分辨率、横竖排列或缩放不同 | 选「适应窗口」只调整本地画面。需要远端也调整时，再点击「匹配本机屏幕」。 |

### 设置每块屏幕的刷新率

1. 在「设备」页找到受控端，点「投射设置」。也可以在「设置 → 默认投射设置」中为未单独配置的设备设定默认值。
2. 在对应屏幕点选刷新率，或通过「自定义 Hz」输入 24–360 的整数。分辨率和缩放可分别选择，也可以保持「跟随本机」。例如选中 144 Hz 后，点「全部设为 144 Hz」只复制刷新率。
3. 需要连接后自动应用时，勾选「连接时自动匹配本机屏幕」再保存。关闭时仍可在会话中点「匹配本机屏幕」，按已保存的参数请求匹配。
4. 已连接时，从工具栏或主窗口全屏连接栏打开「投射设置」，点「保存并立即匹配」。此按钮只对当前设备生效。广播模式下的「匹配本机屏幕」会按各设备自己的设置分别请求。

匹配会请求更改受控端的显示设置。支持[逐屏协商](docs/ARCHITECTURE.md#两端显示设备不对称时的处理)的受控端会回报实际模式和精确匹配、降级或失败状态。显示器刷新率（Hz）和视频帧率（fps）分别设置。即使远端采用 144 Hz，实际视频帧率也受双方上限、编解码能力和网络影响。

PrismaDesk 使用 Rust 和原生 GPU 编解码管线，支持局域网直连与跨网自建中继。Windows、macOS 桌面端与移动端的可用范围见[真实支持矩阵](#真实支持矩阵)。

---

## 核心特性

- **局域网极致画质（真无损 / YUV 4:4:4 + 高刷多屏）**
  - **全程显存零拷贝**：`DXGI Desktop Duplication / WGC` -> `D3D11 HLSL Compute Shader` -> `NVENC` 硬件编码（无 NVENC 时按平台回退到 Media Foundation 等编码路径，见「真实支持矩阵」），不回拷 CPU 内存。
  - **三级 4:4:4 画质引擎**：按 GPU 与驱动实际能力协商 **AV1 4:4:4**、**HEVC 4:4:4**、**NVENC 硬件真无损 (`Lossless CQP=0`)**，以及面向不支持 4:4:4 硬编设备的 **Dual-NV12 双流色度重建 4:4:4**。硬件档位、无损与 4:4:4 声明取决于实际设备与驱动能力，必须通过连接后的实际编码回报或真机码流验证；不满足时按能力降级，不能仅凭本页名称推断。
  - **硬件光标快车道（`CursorFastPath`）**：光标坐标与位图（CRC32 哈希去重）走独立加密快车道，控制端本地驱动原生硬件光标。
  - 每块远端屏幕使用**独立的视频轨道**，可以混用不同的分辨率和刷新率。鼠标输入按画面所在的远端屏幕定位。

- **无 Tailscale 自主 P2P 打洞与极简自建中继**
  - 单二进制自托管服务端 `prismadesk-serverd`（集成 **信令 Rendezvous + 双端口 STUN 对称 NAT 步长分析 + UDP 中继 / TCP 回退中继**），Docker 一键部署。TCP 回退中继是承载端到端加密载荷的明文 TCP 帧（默认 Compose 映射 `8443/tcp`，裸机可配置 443），**不是 TLS**。
  - **五级 Happy Eyeballs 并行建连**：`局域网直连` -> `公网 IPv6 直连` -> `NAT-PMP/PCP`（代码层级名 `UpnpMapped`） -> `锥形/对称型 NAT 端口步长预测 UDP 打洞` -> `自建 Relay 热备兜底（后台打通 P2P 后 0 掉帧无缝热切直连）`。
  - **端到端加密与抗丢包**：`X25519 + ChaCha20-Poly1305` AEAD 端到端加密（中继节点不可解密）+ `GF(2^8) Cauchy Reed-Solomon` FEC 前向纠错（桌面端默认固定 20% 冗余，协议可配上限 50%，非按丢包自适应调节）+ 选择性重传 (NACK) + 参考帧定向失效恢复 (`nvEncInvalidateRefFrames`)。

- **双向低延迟音频与全能输入**
  - 48kHz 立体声 16-bit 无损 PCM（`PcmI16Lossless`，未实现 Opus 编解码，`AudioCodec::Opus` 协议枚举仅预留）：Windows 受控端 WASAPI 采集，Windows 主控端 WASAPI 播放（无播放端点时回退虚拟静音汇）；**macOS 主控当前仅使用虚拟静音汇、无可闻声音输出**。
  - 原生鼠标（相对/绝对）、平滑滚轮、本地输入法 Unicode 文本直通上屏已实现；协议与 FFI 虽携带多点触控和手写笔字段，但当前 Windows 注入路径按鼠标兼容语义处理，压感/倾角与多指并非原生支持，详见「真实支持矩阵」。

- **锁屏解锁 / SAS 与唤醒基础设施（唤醒尚未接入桌面 GUI）**
  - **锁屏/登录界面连接与解锁**：Session 0 下的计划任务 `PrismaDeskHost`（独立宿主）与 SCM 服务 `PrismaDeskService`（桌面端 `--install-service`）支持在开机锁屏/登录界面连接；`SendCtrlAltDel` 的 SAS（`Ctrl+Alt+Del`）仅在 Session 0 宿主生效。桌面会话栏提供 `Ctrl+Alt+Del` 与「锁定受控机」（`LockWorkstation`）按钮；`Shutdown` / `Reboot` / `Sleep` / `Hibernate` 等电源命令已在协议与 Windows 执行器（`input_power.rs`）中实现，但 v0.1.0 桌面 GUI 未提供对应按钮。
  - **冷启动唤醒链路（`serverd` + `wake-buddy` + `client-core`）**：`serverd`、`prismadesk-wake-buddy` 与 `client-core` 的 `WakeClient` / `WakeHostPlan`（Rust API 与 C ABI `prismadesk_client_trigger_wake_json`）实现了三条冷启动链路——**局域网 `wake-buddy` 代发 WoL**（轻量常驻，可跑在 OpenWrt 路由器/NAS 上）、**公网直发 WoL**（`WanDirectWol`）、以及**智能插座 / HomeAssistant / MQTT Webhook** 硬件通电联动。注意 **v0.1.0 桌面 GUI 设备页尚无唤醒按钮**，也未调用 `WakeClient`（当前仅 `client-flutter` 调用，且无跟踪的平台 Runner）；可直接使用 `prismadesk-wake-buddy` 的 `wol` / `webhook` / `daemon` CLI，或通过 `client-core` API 触发唤醒计划。

---

## 下载与安装（预编译 Release 包）

预编译包发布在 GitHub Releases：<https://github.com/samecos/PrismaDesk/releases>（首个公开版本 [`v0.1.0`](https://github.com/samecos/PrismaDesk/releases/tag/v0.1.0)，发布说明见 [`docs/releases/v0.1.0.md`](docs/releases/v0.1.0.md)）。也可按下文从源码自行构建。

| 资产文件 | 内容与适用对象 |
| --- | --- |
| `PrismaDesk-v0.1.0-windows-x86_64.zip` | Windows 10/11 x64 桌面客户端 `prismadesk-desktop.exe`（默认仅主控，受控需显式开启；非 N 卡也可使用，编码按设备能力回退到 Media Foundation）+ `README.md` + `LICENSE`。 |
| `PrismaDesk-v0.1.0-host-windows-x86_64.zip` | 独立无界面 Windows 宿主 `prismadesk-host.exe`（需要 NVIDIA NVENC 显卡）+ 同目录可直接使用的 `install-windows-host.ps1` + `README.md` + `LICENSE`；默认拒绝无密码启动。 |
| `PrismaDesk-v0.1.0-serverd-windows-x86_64.zip` | 自托管信令/STUN/中继单二进制 `prismadesk-serverd.exe` + `serverd.example.env` + `README.md` + `LICENSE`。 |
| `PrismaDesk-v0.1.0-serverd-linux-x86_64-musl.tar.gz` | Linux x86_64 静态链接（musl）`prismadesk-serverd`（可在常见发行版或 OpenWrt x86_64 软路由直接运行）+ `serverd.example.env` + `README.md` + `LICENSE`。 |
| `PrismaDesk-v0.1.0-wake-buddy-windows-x86_64.zip` | Windows x64 `prismadesk-wake-buddy.exe` + `wake-buddy.example.env` + `README.md` + `LICENSE`。 |
| `PrismaDesk-v0.1.0-wake-buddy-linux-x86_64-musl.tar.gz` | Linux x86_64 静态 `prismadesk-wake-buddy` + `wake-buddy.example.env` + systemd unit + OpenWrt procd init 脚本 + `README.md` + `LICENSE`（非 x86_64 架构如 ARM 树莓派/OpenWrt 需按源码交叉编译，或使用 `deploy/Dockerfile` 通过 buildx 构建对应架构镜像）。 |
| `PrismaDesk-v0.1.0-macos-aarch64.zip` | macOS Apple Silicon（M 系列芯片）`PrismaDesk.app`（最低系统 macOS 13.0；ad-hoc 签名，未公证；v0.1.0 定位为 macOS 主控端，受控代码路径未经真机验收）。 |
| `SHA256SUMS.txt` | 上述 7 个压缩包的 SHA-256 校验和汇总（此外 Releases 还附带每个压缩包各自的 `.sha256` 小文件；Linux 用 `sha256sum -c SHA256SUMS.txt` 或 macOS 用 `shasum -a 256 -c SHA256SUMS.txt` 校验，Windows PowerShell 用 `Get-FileHash` 对照）。 |

**解压目录结构**：Windows 的 zip 与 Linux 的 tar.gz 解压后，顶层是一个与压缩包同名的目录（例如 `PrismaDesk-v0.1.0-host-windows-x86_64/`），二进制与附带文档都在该目录内（不是直接散在当前目录）；macOS 的 zip 解压后直接得到 `PrismaDesk.app`（`README.md` 与 `LICENSE` 已封装在 `PrismaDesk.app/Contents/Resources/` 内）。

**下载与首次运行注意事项**：

- **Windows SmartScreen**：预编译 exe 未做 Authenticode 代码签名，首次运行可能出现 SmartScreen 提示（「更多信息 → 仍要运行」）。请先核对来源与 `SHA256SUMS.txt`（PowerShell 可执行 `Get-FileHash .\PrismaDesk-v0.1.0-windows-x86_64.zip -Algorithm SHA256` 对照），或按本 README 从源码构建。
- **默认仅主控与显式受控**：桌面端双击默认是仅主控（`ControllerOnly`）。要让本机被连接，需在「设置」开启受控或运行 `prismadesk-desktop.exe --enable-host`（首次自动生成访问密码）；无人值守锁屏托管可用 `prismadesk-desktop.exe --install-service`。独立宿主需 NVENC 显卡，并在解压目录用管理员 PowerShell 直接运行 `install-windows-host.ps1`（默认生成随机访问密码并在控制台打印一次；执行脚本前务必阅读下文第 5 节的 `-EnableWol` 默认开启与防火墙变更说明）。
- **macOS Gatekeeper**：因无 Apple Developer ID 公证，从浏览器下载后首次打开可能被 Gatekeeper 拦截。解压后将 `PrismaDesk.app` 移到 `/Applications`，执行下面命令（或在「系统设置 → 隐私与安全性」中允许打开）：

  ```bash
  xattr -cr /Applications/PrismaDesk.app
  ```

  macOS 主控当前无音频播放输出（仅虚拟静音汇）；macOS 若作为受控需授予「屏幕录制」和「辅助功能」权限，且受控能力边界有限，见「真实支持矩阵」。
- **`serverd` 与 Docker Compose**：预编译二进制可直接裸机运行（公网部署务必设置强 `PRISMA_CLUSTER_KEY`，并用云安全组/防火墙限制 TCP `21116` 来源或连接数——见文末「已知安全边界与加固说明（v0.1.0）」一节）。Docker Compose 使用源码构建镜像，需先克隆源码仓库再执行 Compose（不要在没有 `Cargo.toml`/`crates` 源码的预编译二进制目录里直接跑 Compose）：

  ```bash
  git clone https://github.com/samecos/PrismaDesk.git
  ```
- **FFmpeg 说明**：桌面端默认走系统 Media Foundation / VideoToolbox 硬件解码，无需 FFmpeg 即可运行；仅当硬件解码不可用回退或需要软解 AV1/HEVC 等场景会调用外部 `ffmpeg` 可执行文件（加入 `PATH` 或在设置中填写路径）。极简单屏工具 `prismadesk-viewer.exe` 运行时依赖外部 `ffmpeg` 进程（`--ffmpeg` 参数），v0.1.0 未预编译分发 viewer，需要者从源码执行 `cargo build --release -p prismadesk-client-viewer` 构建。

---

## 仓库目录结构

```text
PrismaDesk/
├── Cargo.toml                  # Rust Workspace 根工程
├── crates/
│   ├── proto/                  # 单端口多路复用报文头、音视频分片、NAT信令、无痕窗口与唤醒协议
│   ├── net-p2p/                # X25519+ChaCha20-Poly1305、GF(256) FEC、双端口STUN、五级打洞与中继热切
│   ├── serverd/                # 单二进制自托管服务端 (Signaling + 双端口STUN + UDP/TCP 回退 Relay，非 TLS)
│   ├── wake-buddy/             # 极轻量局域网开机唤醒守护进程与智能插座 Webhook 执行器
│   ├── host-win/               # Windows 宿主核心 (DXGI/WGC + D3D11 HLSL 4:4:4 + RTX 50系 NVENC + IDD + WASAPI)
│   ├── client-core/            # 跨平台客户端 Rust 会话内核与 Flutter C-ABI FFI 桥接层
│   └── desktop-client/         # 桌面图形对等客户端 (Windows x86-64 / macOS Apple Silicon)：设备列表 + 远程桌面
├── native-render/              # 各平台零拷贝硬解与 4:4:4 GPU 着色器桥接
│   ├── apple-metal/            # macOS / iOS / iPadOS: VideoToolbox + Metal 4:4:4 / Dual-NV12 + IOSurface
│   ├── win-d3d11/              # Windows: D3D11VA + DXGI Shared Texture + 原生无边框多窗口
│   └── android-mediacodec/     # Android: MediaCodec 低延迟硬解 + GLES3 Dual-NV12 4:4:4 合成着色器
├── client-flutter/             # Flutter 客户端界面与 FFI 绑定（平台 Runner 未跟踪；无原生引擎时为模拟预览模式）
├── deploy/                     # 自建服务端与 Wake-Buddy 的 Dockerfile & docker-compose 一键部署配置
├── scripts/                    # Windows RTX 宿主机安装/WoL配置脚本与 macOS 客户端构建脚本
└── docs/ARCHITECTURE.md        # 详细架构与协议设计文档
```

---

## 快速开始（安全路径：只编译与离线验证）

> 下面第 1 节只做编译检查和离线/回环测试：不启动受控监听，不抓屏、不注入键鼠、不访问系统剪贴板、不创建隐私幕布，也不执行唤醒或电源操作。真机命令单独放在文末「真机验证」一节。

### 1. 前置条件

- **Windows x64（桌面端 / 独立宿主）**：Rust MSVC 工具链、C++ 构建工具与 Windows SDK；需要 Rust **1.95+**（`Cargo.lock` 锁定的 `egui 0.38` 与 `parking_lot 0.13` 要求）。`prismadesk-host` 仅支持 Windows，且独立 `prismadesk-host.exe` 需要 NVIDIA NVENC 显卡（Intel/AMD 显卡请用桌面端 `prismadesk-desktop.exe --enable-host` 或 `--install-service`）。
- **macOS（控制端）**：Apple Silicon + Xcode 命令行工具；编译系统只存在于 macOS 上。作为受控机时需在「系统设置 → 隐私与安全性」授予**屏幕录制**与**辅助功能**权限。
- **Linux / 容器（serverd、wake-buddy）**：纯 Rust 目标可构建；容器镜像默认使用 `RUST_VERSION=1.95`。
- 首次构建需要联网拉取 crates；仓库已提交 `Cargo.lock`，以下命令统一加 `--locked`。

### 2. 离线编译检查与安全测试

```powershell
# 编译全部工作区目标（不运行任何测试）
cargo check --locked --workspace --all-targets

# 离线/回环测试：报文、加密、纠错与传输
cargo test --locked -p prismadesk-proto -p prismadesk-net --lib

# 离线/回环测试：serverd 信令/中继/STUN/唤醒 + 文档参数一致性
cargo test --locked -p prismadesk-serverd --lib --test signaling_flow --test relay_forward --test stun_probe --test wake_flow --test docs_consistency

# 离线/本地回环测试：wake-buddy（含 CLI 帮助与文档一致性检查）
cargo test --locked -p prismadesk-wake-buddy

# 桌面端配置、命令行角色（仅测试，不连接真实桌面）
cargo test --locked -p prismadesk-desktop --bin prismadesk-desktop -- config::tests::
cargo test --locked -p prismadesk-desktop --bin prismadesk-desktop -- cli_flags_enforce_controller_only_and_enable_host_cleanly
```

> `cargo test --workspace` **不是安全默认值**：它会运行未标记 `#[ignore]` 的 `desktop-client/tests/live_control_machine_e2e.rs` 和 `client-core/tests/end_to_end_cluster.rs`，操作真实桌面。详见文末真机验证一节。

### 3. 桌面对等客户端（`prismadesk-desktop`）：默认仅主控，受控显式开启

```powershell
# Windows：构建到 target\x86_64-pc-windows-msvc\release\prismadesk-desktop.exe
.\scripts\build-desktop-client.ps1        # 加 -Debug 构建调试版
```

```bash
# macOS（Apple Silicon，需在 Mac 上编译；默认部署目标 macOS 13.0，README/LICENSE 会封入 .app）
./scripts/build-desktop-client-macos.sh     # -> target/aarch64-apple-darwin/release/PrismaDesk.app
```

- **默认行为（仅主控）**：`prismadesk-desktop` 默认使用 `RoleMode::ControllerOnly`：零入站 UDP 监听、零信令宿主注册、零局域网信标广播，仅被动监听发现包；额外传 `--controller-only` 可强制该模式（与受控开关同时出现时它优先）。运行示例：`prismadesk-desktop [--connect lan:IP:21121 | 设备号]`（或直接打开 `PrismaDesk.app`）。配置文件位于 `%APPDATA%\PrismaDesk\client.json`（Windows）或 `~/Library/Application Support/PrismaDesk/client.json`（macOS），含访问密码、`identity_secret` 与集群密钥，**不要提交、打印或写进命令历史**。
- **明确开启受控（只在你希望被别人连接的机器上使用）**：只有受控模式才会开启桌面宿主并接受入站连接，入口为 `--enable-host`、`--smoke-host`、`--console-host`（Windows 内部参数）或 `--install-service`（Windows），也可以在设置页开启。首次运行会自动生成 8 位随机访问密码（或在「设置」页勾选「允许无密码访问」/清空密码 / 加 `--no-password`）。例如：

  ```powershell
  .\target\x86_64-pc-windows-msvc\release\prismadesk-desktop.exe --enable-host --config .\host-client.json
  ```

  同一台机器跑两个实例时必须分别传 `--config` 并在设置或 `--direct-port` 指定不同直连端口。
- **双机前置条件（真机使用前核对，不属于离线验证）**：
  - 局域网直连：两台机器处于可互通的同一局域网，发现端口 UDP `21120` 与直连端口 UDP `21121`（`DEFAULT_DIRECT_PORT`，可被配置或 `--direct-port` 改写）未被防火墙拦截；一方显式开启受控。
  - 跨网经 serverd：先按下一节部署 `prismadesk-serverd`；双机配置相同的信令/STUN/中继地址与 `cluster_key`；受控机显式开启受控；客户端与被控端 `device_id` 必须不同（serverd 每个设备号只保留一条信令连接）；云安全组/防火墙放行 `21116/tcp`、`21117/udp`、`21118/udp`、`21119/udp`，启用 TCP 回退时再放行部署端口（默认 `8443/tcp`）。
  - **主机公钥钉扎（TOFU）与适用范围**：跨网/集群路由（以及已保存且非纯局域网的 `manual_peers`）首次连接成功后会持久化主机 X25519 公钥 TOFU 钉扎（`manual_peers[].pinned_host_pubkey`），后续在派生密钥与鉴权前校验，公钥不符会在握手前拒绝（`HostKeyMismatch`）；纯局域网直连（`Route::Lan` / `lan:IP:PORT`）使用信标/握手公钥做前向安全握手，不写入该持久钉扎，抗被动嗅探但不能防御局域网内主动中间人（不可信 Wi-Fi/ARP 欺骗环境请优先走带 `cluster_key` 与钉扎的跨网/信令路由，或在可信三层 VPN 上连接）。身份密钥轮换/重装后须先核实设备归属：在 serverd 主机（回环）执行 `prismadesk-serverd release-pin --device-id <id>`（仅释放服务端内存中的设备号注册钉扎），并在主控端「设备」页对该手动设备点击「重置主机公钥钉扎」清除本地 `pinned_host_pubkey` 后再重连；不要静默绕过密钥不匹配。

### 4. 部署 serverd（信令 + 双端口 STUN + 中继）

- **Docker Compose（推荐）**：先复制 `deploy/serverd.example.env` 为 `deploy/serverd.env`，填入 `PRISMA_PUBLIC_IP` 与 `PRISMA_CLUSTER_KEY`（该文件已被 `.gitignore` 忽略，切勿提交），然后：

  ```bash
  docker compose -f deploy/docker-compose.yml up -d --build
  docker compose -f deploy/docker-compose.yml logs -f serverd
  ```

  默认端口与映射（`deploy/docker-compose.yml` 与协议常量一致）：

  | 宿主机:容器映射 | 协议 | 用途 |
  | --- | --- | --- |
  | `21116:21116/tcp` | TCP | Signaling / Rendezvous（注册、打洞协调、唤醒编排） |
  | `21117:21117/udp` | UDP | STUN 主端口 |
  | `21118:21118/udp` | UDP | STUN 副端口（对称 NAT 端口步长分析） |
  | `21119:21119/udp` | UDP | 高吞吐零解密 UDP 中继 |
  | `8443:8443/tcp` | TCP | TCP 回退中继（容器内外同为 8443，票据按监听端口通告；明文 TCP 帧承载端到端加密载荷，**不是 TLS**） |

- **`cluster_key` 安全说明（公网必读）**：`cluster_key` 是**集群共享对称密钥（非逐设备账号）**，所有客户端、宿主与 wake-buddy 必须持有同一个值。请用 `openssl rand -hex 32` 生成一次（64 位十六进制），填入各端同一密钥，切勿把下面示例中的占位字符串直接用于公网，也不要在每个节点各自执行一次随机生成（会导致各端密钥不同）。同一集群任何持有者都可注册设备与请求连接；`serverd` 信令加密只防外部窃听/篡改，不替代每台宿主自己的访问密码；不要把 `cluster_key` 分享给不可信第三方。
  - `PRISMA_CLUSTER_KEY` / `--cluster-key` 为空白或纯空白字符串时会直接报错拒绝启动（避免 `PRISMA_CLUSTER_KEY=""` 造成「以为加密、实则开放」的半加密死锁态）。
  - 未设 `cluster_key` 的是开放集群（启动时输出醒目告警）：任何人可注册设备并使用信令/中继，且 `release-pin` 在开放集群上禁用。所有**非回环来源**的 `WakeHostRequest` 一律要求走加密信令且服务端配置了非空 `cluster_key`（开放集群上的非回环明文唤醒请求会被直接拒绝）。
  - 配置了 `cluster_key` 时，信令连接在收到首 4 字节头部即拒绝非加密帧（不再先读入最大 4 MiB 明文载荷），降低未认证大帧消耗内存的风险；但 `serverd` 仍未内置完整的按 IP 连接数/速率限制，公网仍建议限制 TCP `21116` 来源或速率（见文末「已知安全边界与加固说明（v0.1.0）」）。

- **裸机单二进制**：

  ```bash
  cargo run --locked --release -p prismadesk-serverd -- \
    --public-relay-ip 203.0.113.10 \
    --cluster-key "replace-with-strong-cluster-key" \
    --relay-tcp-bind 0.0.0.0:443   # 可选：仅显式传入才启用 TCP 回退
  ```

  默认监听 `0.0.0.0:21116/tcp`、`0.0.0.0:21117/udp`、`0.0.0.0:21118/udp`、`0.0.0.0:21119/udp`；`--relay-tcp-bind` 默认关闭（Compose 显式设为 `0.0.0.0:8443`），票据通告的端口始终等于实际监听端口，只替换 IP。`PRISMA_PUBLIC_IP` 等价于 `--public-relay-ip`，`PRISMA_CLUSTER_KEY` 等价于 `--cluster-key`。裸机监听 443 需要相应权限/能力，并同步放行防火墙；协议常量 `DEFAULT_RELAY_TLS_PORT` 与层级名 `RelayTls443` 只是历史命名，线上封装是**明文 TCP 长度前缀帧，不是 TLS**。
- **身份恢复 / 轮换**：`prismadesk-serverd` 另有 `release-pin` 子命令（只从环境读取 `PRISMA_CLUSTER_KEY`，且必须与运行中的 serverd 一致；`--server` 只接受回环地址）：

  ```bash
  PRISMA_CLUSTER_KEY="replace-with-strong-cluster-key" cargo run --locked --release -p prismadesk-serverd -- \
    release-pin --device-id "节点号" --server 127.0.0.1:21116
  ```

  `--server` 默认 `127.0.0.1:21116`。它只释放运行中 serverd 内存里的设备号身份钉扎，不会清除主控端已保存的 `pinned_host_pubkey`。请先核实设备归属并停止旧实例，再执行释放并立即重启目标设备（不要在重启目标设备时额外加 `--rotate-identity`，除非本来就要再次更换身份）。其他参数以 `cargo run --locked -p prismadesk-serverd -- --help` 为准。
- **客户端配置**：桌面端在「设置」里填写信令地址（`server.signaling`）、`stun_primary`/`stun_secondary`/`relay_udp` 与 `cluster_key`，空字段会按信令主机推导默认端口。当前桌面 `AppConfig` 生成单个 UDP 中继条目且 `RelayNodeConfig.tls443_endpoint` 为空；但只要 `serverd` 开启 `--relay-tcp-bind`（Compose 默认 `0.0.0.0:8443`），中继票据就会携带 `tcp_public_addr`（票据字段 `relay_tls_addr`），客户端在 UDP 被封（`UdpBlocked`）或直连与 UDP 中继均失败时会自动回退到 TCP 中继；只有票据未携带该地址时，才需要在 `ServerClusterConfig` 中显式配置 `tls443_endpoint`（历史命名，封装为明文 TCP 长度前缀帧承载端到端加密载荷，不是 TLS）。完整集群配置字段与 OpenWrt/systemd 部署见 [`deploy/README.md`](deploy/README.md)。

### 5. 部署独立 Windows 宿主（可选）与系统改动

> **显卡要求**：独立 `prismadesk-host.exe` 依赖 NVIDIA NVENC（`nvEncodeAPI64.dll`），不实现 Intel QSV / AMD AMF 编码。Intel / AMD 显卡主机请改用桌面端 `prismadesk-desktop.exe --enable-host` 或 `prismadesk-desktop.exe --install-service`（桌面宿主在无 NVENC 时可走 GDI 采集 + Media Foundation H.264 等编码路径；是否支持 Dual-NV12 / 4:4:4 取决于实际编码器与驱动能力协商，非 N 卡未经真机码流确认不要预设 4:4:4）。

在 Windows 宿主机的**管理员 PowerShell** 中运行（脚本带 `#Requires -RunAsAdministrator`）。下面示例显式传入 `-AccessPassword`；也可以省略 `-AccessPassword`，脚本会自动生成 20 位随机密码并在控制台打印一次：

```powershell
cargo build --locked --release -p prismadesk-host
.\scripts\install-windows-host.ps1 `
  -SignalingServer "203.0.113.10:21116" `
  -StunPrimary "203.0.113.10:21117" `
  -StunSecondary "203.0.113.10:21118" `
  -DeviceId "win-rtx5070ti" `
  -ClusterKey "<替换为 openssl rand -hex 32 生成的集群密钥>" `
  -AccessPassword "<设置该宿主独立的访问密码>" `
  -DefaultQuality lossless
```

**使用预编译宿主压缩包（无需安装 Rust / cargo）**：下载 `PrismaDesk-v0.1.0-host-windows-x86_64.zip` 后解压，进入解压出来的 `PrismaDesk-v0.1.0-host-windows-x86_64/` 目录——`install-windows-host.ps1` 与 `prismadesk-host.exe` 就在该目录的**同一层级**（扁平布局，脚本会自动找到同目录 exe，绝不调用 cargo）。在管理员 PowerShell 中进入该目录后直接执行：

```powershell
Set-ExecutionPolicy -Scope Process Bypass -Force   # 仅对当前 PowerShell 窗口放宽脚本执行策略
.\install-windows-host.ps1 `
  -SignalingServer "203.0.113.10:21116" `
  -DeviceId "win-rtx5070ti" `
  -ClusterKey "<替换为 openssl rand -hex 32 生成的集群密钥>" `
  -DefaultQuality lossless
```

也可以把脚本放在任意目录、用 `-HostExePath "D:\tools\prismadesk-host.exe"` 显式指定预编译 `prismadesk-host.exe` 路径；只要脚本解析到了已存在的 exe 就不会运行 `cargo`。

**脚本会改动系统设置，执行前逐项确认**：

- GPU 检测只读（枚举显卡并检查 `System32\nvEncodeAPI64.dll` 是否存在，不安装驱动）。
- `-EnableWol` **默认就是 `$true`**：会对已连接的物理有线网卡启用 Wake-on-Magic-Packet，写注册表 `HiberbootEnabled=0`（关闭快速启动）。不需要这些 WoL/电源改动时显式传 `-EnableWol:$false`。
- **防火墙改动不受 `-EnableWol` 控制**：无论是否传 `-EnableWol:$false`，脚本都会删除/重建入站防火墙规则 `PrismaDesk Host UDP/P2P`（UDP `21120-21130`，Private/Domain/Public）。
- `-RegisterService` 默认为 `$false`；开启后会：
  1. **在改动 WoL / 防火墙之前先解析 `prismadesk-host.exe`**：依次检查 `-HostExePath`、`$PSScriptRoot\prismadesk-host.exe`（预编译 zip 扁平布局）、`$PSScriptRoot\..\prismadesk-host.exe`、`<repo>\target\release\prismadesk-host.exe`、`<repo>\target\x86_64-pc-windows-msvc\release\prismadesk-host.exe`。找到即直接使用、不调用 cargo；都找不到但 `<repo>\Cargo.toml` 存在时才执行 `cargo build --locked --release -p prismadesk-host`（并检查退出码）；否则立即报错退出，不改系统设置。
  2. **写入 ACL 保护的 `%ProgramData%\PrismaDesk\host.json`**（仅 SYSTEM/Administrators 可访问；使用 `[System.IO.File]::WriteAllText` 写为 **UTF-8 无 BOM**，宿主解析时也兼容带 BOM 的输入）。集群密钥 `cluster_key` 与访问密码 `access_password` 只保存在该 ACL 保护文件中，**密码绝不会出现在计划任务 `$taskArgs` 命令行里**。
  3. 清理旧版错误注册的 SCM 服务 `PrismaDeskHost` 与同名旧计划任务，然后注册并启动开机**计划任务** `PrismaDeskHost`（SYSTEM、`AtStartup`）。
- **访问密码策略（独立宿主默认拒绝无密码启动）**：`prismadesk-host.exe` 现在默认要求非空密码。脚本按以下优先级生成 `host.json` 的 `access_password`：
  1. 传 `-AllowPasswordless`：显式允许免密（`access_password = $null`），脚本输出红色醒目警告；与 `-AccessPassword` 互斥，同时传会报错。
  2. 传非空 `-AccessPassword "<密码>"`（别名 `-Password`）：写入指定密码。
  3. 都不传：若已有 `host.json` 含非空 `access_password`，**保留原密码**（重复执行脚本不再把密码清空为免密）；否则用 `RNGCryptoServiceProvider`（拒绝采样）生成 20 位加密随机密码，**只在管理员控制台打印一次**，请立即记录保存。
- **注意区别**：`prismadesk-host.exe` 是控制台程序，不是 Windows SCM 服务；脚本创建的是**计划任务**，参数使用 `--config-json`、`--server`、`--stun-primary`、`--stun-secondary`、`--device-id`、`--device-name`、`--quality`、`--service-mode`（**没有 `--signaling`**）。

| 名称 | 启动/管理方式 | 适用场景与配置 |
| --- | --- | --- |
| `PrismaDeskHost`（计划任务） | `scripts/install-windows-host.ps1 -RegisterService` 注册；`Get-ScheduledTask` / `Start-ScheduledTask` / `Stop-ScheduledTask` 管理 | 独立无界面 `prismadesk-host.exe`（需 NVENC），以 SYSTEM 在 Session 0 开机启动；`server_addr`、`cluster_key`、`access_password` 等敏感配置放在 ACL 保护的 `%ProgramData%\PrismaDesk\host.json`，命令行只传 `--config-json` 等参数；脚本会清理旧 SCM 服务同名残留 |
| `PrismaDeskService`（Windows 服务） | `prismadesk-desktop.exe --install-service` 安装启动、`--uninstall-service` 卸载；由 SCM 管理 | 桌面客户端无人值守（不强制要求 NVENC，按编码能力回退）：服务在 Session 0 以 LocalSystem 运行，监督器把 `--console-host` 工作进程放进活动控制台会话（覆盖锁屏/UAC 等场景）；配置沿用桌面端 `client.json`（机密在 Windows 由 DPAPI 保护） |

独立宿主的完整参数以 `cargo run --locked -p prismadesk-host -- --help` 为准（`--config-json`、`--server`、`--stun-primary`、`--stun-secondary`、`--device-id`、`--device-name`、`--cluster-key`、`--password`、`--no-password`、`--quality`、`--fps`、`--max-bitrate-kbps`、`--service-mode`、`--require-hardware-encoder`、`--identity-dir`、`--rotate-identity`）。

- **密码必填与 `--no-password`**：省略 `--password` 且 `--config-json` 未设非空 `access_password` 时，宿主默认拒绝启动（`anyhow::bail!` 报错退出），报错会提示传入 `--password <password>` 或在 JSON 中设置 `access_password`；确实需要免密时必须显式传 `--no-password`。注意独立宿主的 `--no-password` **只是放行启动时的密码检查、不会清除已配置的 `access_password`**（若 JSON 里已有密码，仍会按该密码校验，与桌面端 `--no-password` 的语义略有不同）。`--help` / `--version` / `--rotate-identity` 不受该检查影响。`--config-json` 读取时会自动剥离开头的 UTF-8 BOM。
- **`--require-hardware-encoder`**：为旧配置兼容保留项。生产会话始终要求硬件编码轨道，无可用硬件编码器时报错而不回退合成码流，与该开关取值无关。
- **`--quality` 取值说明**：`--quality adaptive`（对应 `AdaptiveWan`）当前按宿主编码器与主控解码能力交集选择编码组合（如 AV1 → HEVC → H.264 优先级回退）并使用配置码率上限，**尚未实现按实时 RTT / 丢包自动升降码率**。`lossless` / 4:4:4 档位同样需硬件支持，未满足时按能力协商或报错。

### 6. 部署局域网冷启动唤醒节点 wake-buddy（可选）

```bash
cargo run --locked --release -p prismadesk-wake-buddy -- daemon \
  --server 203.0.113.10:21116 \
  --device-id home-nas-buddy \
  --cluster-key "replace-with-strong-cluster-key"
```

- `daemon` 的真实参数是 `--server`（环境变量 `PRISMA_SERVER`，默认 `127.0.0.1:21116`）和 `--device-id`（环境变量 `PRISMA_BUDDY_ID`，默认 `wake-buddy`）；**不存在 `--signaling` 或 `--buddy-id`**。`--device-id` 是该 wake-buddy 在 `serverd` 上注册的设备号，客户端唤醒计划中 `WakeMethod::LanWakeBuddy` 的 `buddy_device_id` 字段需指向它（Windows 主机的 `HostConfig` / `client.json` 中并不存在 `buddy_device_id` 字段）。注意 `prismadesk-desktop` GUI 在 v0.1.0 尚未接入唤醒计划触发（`WakeClient` 位于 `client-core`，供 Rust API / C FFI 调用），而本机直接执行 `wol`/`webhook` 子命令或 `daemon` 常驻均可独立工作。其余可选参数包括 `--device-name`、`--cluster-key`（`PRISMA_CLUSTER_KEY`）、`--identity-dir`、`--rotate-identity`、`--heartbeat-secs`、`--probe-target`、`--probe-timeout-secs`、`--wol-source-port`、`--power-cycle-delay-secs`。
- **身份目录持久化**：身份密钥目录默认按用户数据目录解析，也可用 `--identity-dir` 或环境变量 `PRISMADESK_IDENTITY_DIR` 显式指定。仓库的 systemd unit / OpenWrt init / Docker 镜像默认配置已指向持久目录；**手动部署（尤其容器、临时用户或 `DynamicUser` 场景）务必指定持久可写目录**，否则重启后身份密钥变化会触发 `serverd` 的设备钉扎拒绝（内存钉扎默认 TTL 30 天），需要走 `release-pin` 恢复。
- 身份轮换：先运行 `prismadesk-wake-buddy daemon --device-id 节点号 --rotate-identity`（只轮换身份并打印下一步，不注册），再到 serverd 主机执行 `prismadesk-serverd release-pin --device-id 节点号`，确认后以相同 `--device-id` 与身份目录重启节点（不要带 `--rotate-identity`）。
- 其他子命令：`wol --mac AA:BB:CC:DD:EE:FF [--target 255.255.255.255:9] [--source-port 9]`、`webhook --provider home-assistant|mqtt-bridge|generic --url http://... --entity ... [--bearer TOKEN] [--power-cycle]`、`selftest`。查看帮助：`cargo run --locked -p prismadesk-wake-buddy -- --help` 与 `... -- daemon --help`。环境变量模板见 `deploy/wake-buddy.example.env`。

### 7. 构建客户端原生内核与 Flutter 界面（预览说明）

```bash
./scripts/build-macos-client.sh   # 只构建 Flutter 用的原生 FFI 动态库与可选 Metal 库，不产出桌面端
cd client-flutter
flutter run
```

- 仓库没有跟踪 Flutter 平台 Runner（Android/iOS/桌面工程需自备）；缺少原生引擎库时界面会显示 **Engine Preview Mode**，此时所有数据来自内存模拟（mock FFI），**只能验证界面交互，不能据此判断真实串流、硬件解码或移动端可用性**。iOS/Android 真机首帧与触控/手写笔支持仍以对应设备实测为准。

### 真实支持矩阵

| 组件 / 能力 | 仓库内实际范围 | 验证条件与已知边界 |
| --- | --- | --- |
| `prismadesk-serverd` | 纯 Rust（Linux/Windows/macOS）；信令 TCP、双端口 STUN、UDP 中继、可选 TCP 回退中继（明文 TCP，非 TLS）；`release-pin` 子命令 | Linux 离线/回环测试在 CI 运行；容器镜像需要 Rust 1.95；公网打洞/中继效果需真实网络复核；公网裸跑仍需自行限制 TCP `21116` 来源/连接速率 |
| `prismadesk-desktop` Windows x64 | 默认严格主控；显式开启受控；桌面宿主含 DXGI/WGC + D3D11 + NVENC 路径，无 NVENC 时可回退 GDI 采集 + Media Foundation H.264 等 | CI 编译全部目标并运行配置/角色测试；抓屏、D3D11、NVENC、WASAPI、剪贴板同步等只能在真实 Windows 桌面环境按文末真机命令验证；非 N 卡回退路径的 4:4:4 / 无损档位以实际编码回报为准 |
| `prismadesk-desktop` macOS Apple Silicon | 主控界面（当前无音频播放输出，仅虚拟静音汇）与受控代码路径（ScreenCaptureKit + VideoToolbox HEVC/H.264，8-bit SDR YUV 4:2:0，无 4:4:4 / AV1） | CI 仅做 macOS `cargo check`，无运行时 CI 覆盖；v0.1.0 对 macOS 的定位以**主控端（观看/控制远端 Windows）**为主。macOS 受控不含音频采集、剪贴板同步、隐私幕布、虚拟副屏（IDD）、远程电源命令与显示拓扑协商，触控/手写笔事件不注入（仅键盘/鼠标/滚轮/Unicode 文本注入），受控运行时支持范围有限、未在真机验收。真机运行需 Apple Silicon；若作受控还需授予屏幕录制与辅助功能权限，且其视频编码为 4:2:0 |
| `prismadesk-host`（独立 Windows 宿主） | Windows x64 控制台程序；由脚本注册为 `PrismaDeskHost` 计划任务（Session 0）；默认拒绝无密码启动（须显式 `--no-password`） | 需要 NVIDIA NVENC 显卡（`nvEncodeAPI64.dll`；不支持 Intel QSV / AMD AMF）与可用的 Windows 采集会话；硬件无损/4:4:4 需实际 NVENC 编码器与驱动支持并通过真机首帧/码流检查；生产会话不回退测试合成码流；脚本系统改动与访问密码策略见上一节 |
| 硬件编码与画质声明（AV1/HEVC 4:4:4、硬件真无损、Dual-NV12） | 按 GPU/驱动能力协商，协议与编码器能力表在代码中 | 仅在对应 GPU、驱动、编码器与解码端均满足时才可宣称；以连接后实际编码回报、首帧解码与真机码流为准，未验证设备应视为未确认/可能降级 |
| 无痕 APP（Seamless RemoteApp） | 协议消息与部分底层组件（窗口树追踪、进程音频采集）存在，v0.1.0 未开放应用窗口串流 | 两套 Windows 宿主在认证或 `SwitchViewMode` 时明确拒绝 `SeamlessApp` 并提示 `application capture is not supported yet; choose full desktop mode`，不抓全屏顶替；v0.1.0 可用的是整屏/多屏 `FullDesktop`（屏幕墙、单屏切换、独立窗口） |
| `prismadesk-wake-buddy` | 跨平台 Rust 二进制（OpenWrt/NAS/树莓派/Windows 等）；`daemon`、`wol`、`webhook`、`selftest`；配合 `client-core` `WakeClient`（API/FFI）做唤醒编排 | 单元/Webhook 模拟测试可离线运行；`prismadesk-desktop` GUI v0.1.0 无唤醒按钮（`WakeClient` 仅由 `client-flutter` 或无 Runner 环境外代码调用）；真实 WoL 唤醒、网卡/BIOS 设置与智能插座联动需目标硬件与局域网验证 |
| `client-core` / 原生渲染桥接 | 跨平台 Rust 会话内核、C ABI（含 `WakeClient` 唤醒 FFI）、Apple Metal / Windows D3D11 / Android MediaCodec 源码 | Windows 回环集成测试在 CI 运行；Android/iOS 原生桥接需自备 Runner 与真机验证，当前不能仅凭源码判定移动端可出首帧 |
| `client-flutter` | 界面与 FFI 绑定；无平台 Runner；`Engine Preview Mode` 使用模拟数据 | 需自备平台工程并接入真实原生库；预览模式不作为联网、串流或硬件解码的验证证据 |
| `prismadesk-client-viewer` | Windows 单屏查看器入口（`prismadesk-viewer`），解码依赖外部 FFmpeg 进程（`--ffmpeg`） | 需在 Windows 安装 FFmpeg 并单独构建验证（v0.1.0 未预编译分发）；不在离线安全快速开始范围内 |
| 输入能力（键鼠/滚轮/输入法/多点触控/手写笔） | 键鼠、滚轮与 Unicode 输入法直通已实现；多点触控与手写笔字段可经协议/FFI 传输但当前 Windows 注入按鼠标兼容语义处理（macOS 受控亦不注入触控/手写笔） | 压感、倾角、多指独立触点尚未达到原生支持验收，需按真机事件记录复核 |
| Linux 桌面 GUI | 仓库未提供受支持的 Linux 桌面客户端构建目标 | 仅 serverd / wake-buddy / 纯 Rust 库可在 Linux 构建，不要将 Flutter 界面或未跟踪 Runner 视为 Linux 桌面客户端 |

> **关于无痕 APP（Seamless RemoteApp）的边界**：仓库保留了 `SessionViewMode::SeamlessApp`、`SeamlessCommand` / `SeamlessEvent` 协议定义、窗口树追踪组件和 WASAPI 进程环回采集组件，但 WGC 单窗口 GPU 捕获绑定到视频轨道、以及端到端「按应用独立原生窗口串流」尚未接通（桌面端 UI 也未接入）。因此两套 Windows 宿主在 `Authenticate` / `SwitchViewMode` 收到 `SeamlessApp` 时会停止轨道/音频并明确拒绝，**不会悄悄退回全屏抓屏冒充窗口捕获**。v0.1.0 请使用 `FullDesktop` 整屏/多屏模式（屏幕墙、单屏切换或 `Ctrl+Alt+Shift+W` 独立窗口投送）。

## 8. 桌面端操作与权限

`prismadesk-desktop` 默认以**仅主控模式**（Controller-Only）启动，可以连接远端，本机不接受受控连接。连接权限与[两端的屏幕配置](#两端的屏幕怎么配合)相互独立。

| 能力 | 实现 |
| --- | --- |
| **仅主控模式** | 默认关闭受控监听、宿主注册和局域网信标广播。`--controller-only` 优先于受控开关。`ClientSession` 丢弃宿主发来的 `InputBatch` / `Power` / `VirtualDisplay` / `SeamlessCommand` / `SwitchViewMode`，并按 `ClipboardPolicy` 过滤宿主剪贴板 |
| **显式开启被控** | `--enable-host`（或 `--smoke-host` / `--console-host` / `--install-service`）才允许被连；首次运行自动生成 8 位随机访问密码，在「设备」页与「设置」页明文可见并可一键复制。允许无密码访问：在「设置」页勾选「允许无密码访问」（或清空访问密码 / 加 `--no-password`），空密码即开放连接 |
| **全路径端到端加密隧道** | 局域网 **临时 X25519 前向安全握手**（`ChannelKind::Handshake`，空密码也不可被嗅探解密）、双栈 IPv6 直连、NAT-PMP/PCP、`PeerPunchPingAuth/PongAuth` 认证打洞、UDP 中继热备（`BindAck` 重试 + 死路自动回退）、**TCP 回退中继**（UDP 被封网络；默认 Compose 映射 `8443/tcp`，裸机可配置 443 或 8443；载荷仍为端到端 AEAD，封装是明文 TCP 帧而非 TLS），65536 包抗重放窗口 |
| **信令加密** | 配置 `cluster_key` 后，所有信令帧（注册、打洞坐标、中继票据、设备身份与 MAC）均为 ChaCha20-Poly1305 加密；服务端**拒绝明文信令** |
| **多屏显示** | 屏幕墙按当前显示的远端屏幕数量自动分格。Windows 操作端还可按 `Ctrl+Alt+Shift+W` 为已订阅的远端屏幕打开独立窗口。编码帧率上限可设为 15–360 fps，实际帧率取决于采集、编解码和网络条件。 |
| **Dual-NV12 4:4:4 GPU 硬解** | Windows 主控端用 Media Foundation 硬解两路 NV12 子流，再由 `CS_DualNv12To444Rgba` D3D11 计算着色器 1:1 还原 4:4:4（无需 `ffmpeg` CPU 管道） |
| **隐私模式** | Windows 受控端可用 `WDA_EXCLUDEFROMCAPTURE` 黑色遮罩遮挡物理屏幕，并通过低级钩子拦截本地键鼠。屏幕覆盖和输入拦截状态以受控端回报为准。 |
| **音频同步** | 48kHz 立体声 16-bit PCM 采集（Windows WASAPI，5ms 分包；未实现 Opus，`AudioCodec::Opus` 仅为预留枚举）→ 加密隧道 → Windows 主控 WASAPI 播放（无播放端点或 macOS 主控时为虚拟静音汇，macOS 主控无可闻声音）；`AvSyncClock` 以 `capture_pts_us` 做 ±2% 自适应漂移补偿并在 \|skew\|>15ms 时快速重锁（合成时钟单测中 +35ms 偏移收敛至 <10ms，真机端到端音画偏差 p95 尚待实测） |
| **剪贴板** | Text / HTML / PNG（Windows `CF_UNICODETEXT` / `CF_HTML` / `PNG`+`CF_DIB`），SHA-256 回声抑制；策略 `ClipboardPolicy::Bidirectional` / `ClientToHostOnly` / `ExplicitPullFromHost` / `Disabled`；不支持文件剪贴板（`CF_HDROP`），当前仅 Windows 宿主/桌面实现（macOS 受控不同步剪贴板） |
| **同时广播** | `Ctrl+Alt+Shift+B` 开启后，键盘/快捷键/IME/剪贴板**同时**下发到所有已连接主机；`Alt+Tab`、`Win+*` 等系统组合键由 `WH_KEYBOARD_LL` 拦截后转发远端；失焦/释放捕获时自动补发全部修饰键 `key-up` + `ReleaseAllKeys`，永不卡键 |

**主控端操作快捷键**（`Ctrl+Alt+Shift+`）：`Esc` 释放键鼠 · `B` 同时广播 · `P` 远端隐私模式 · `C` 拉取远端剪贴板 · `V` 推送本地剪贴板 · `M` 静音 · `W` 独立窗口（Windows） · `F` 无边框全屏（焦点在独立窗口时切换该窗口全屏，否则切换主控主窗口全屏；裸 `F11` 不拦截、仍发往远端） · `Del/End` 发送 `Ctrl+Alt+Del` · `1..9` 选屏（`0` = 屏幕墙）。

### 真机验证（单独执行，会操作真实桌面）

> **警告**：以下命令**不属于安全快速开始**，会拉起真实受控进程、抓屏、编码/解码、访问音频与剪贴板、注入键鼠或创建隐私幕布，并可能干扰当前桌面。只在专门用于验证且具备相应硬件的机器上按需运行；不要在正在使用或无人值守的桌面执行，也不要放进默认 CI。
>
> 验证条件：交互式 Windows 桌面会话（抓屏/输入/剪贴板/隐私幕布）；`--ignored` 硬件测试需要真实 D3D11/NVENC 设备与驱动；`live_control_machine_e2e` 会启动真实的 `prismadesk-desktop.exe` 受控端与 `--controller-only` 主控端进程；macOS、D3D11/NVENC 与硬件无损能力只能在对应设备上核实。

```powershell
cargo test --workspace                     # 会运行 live_control_machine_e2e 与 end_to_end_cluster，操作真实桌面
cargo test --locked -p prismadesk-host -- --ignored # 真实 D3D11 / NVENC 硬件测试
cargo test --locked -p prismadesk-desktop -- --ignored
cargo test --locked -p prismadesk-desktop --test live_control_machine_e2e -- --nocapture
```

`live_control_machine_e2e` 会拉起真实的 `prismadesk-desktop.exe` 受控端与 `--controller-only` 主控端进程，实测局域网前向安全握手、集群打洞/中继、每块真实显示器的 Dual-NV12 GPU 硬解帧落盘、音频 PTS、剪贴板往返、隐私模式、多主机同时广播，以及**恶意宿主反向控制被客户端防火墙拒绝**。该测试通过只代表执行它的那台机器、那次硬件/桌面环境的结果；硬件编码、真无损与 4:4:4 声明仍需在目标设备上按实际编码回报或码流复核。

---

## 已知安全边界与加固说明（v0.1.0）

以下边界面向从 Release 包部署或自行构建的使用者，请在把端口暴露到公网或跨不可信网络前逐条核对：

- **`client.json` 与 `host.json` 秘密保护**：Windows 上 `client.json` 中的 `password`、`identity_secret`、`server.cluster_key` 用机器范围 DPAPI（`CRYPTPROTECT_LOCAL_MACHINE | CRYPTPROTECT_UI_FORBIDDEN`）加密存为 `dpapi:v1:<hex>`，以便 Session 0 的 LocalSystem 服务读取——**同一台机器上的其他登录用户/进程若在本机调用 DPAPI 也可能解密**，请保护好本机账户与远程桌面权限。macOS/Linux 下 `client.json` 为明文 JSON 存储，v0.1.0 已收紧为 `0600` 文件权限（密钥目录 `0700`），**尚未接入 macOS Keychain**。独立宿主的 `host.json` 含明文 `access_password` 与 `cluster_key`，依赖安装脚本设置的 ACL（仅 SYSTEM/Administrators）。
- **局域网直连与跨网集群的安全边界不同**：
  - 局域网直连（`Route::Lan`、`lan:IP:PORT`、自动发现的局域网卡片直连）使用临时 X25519 握手，能防被动嗅探，但**无持久身份钉扎**，不能阻止局域网内的主动中间人转发/降级。
  - 跨网集群会话经 X25519 ECDH + HKDF-SHA256 + ChaCha20-Poly1305 加密媒体载荷，但会话密钥目前由双方**长期身份密钥 ECDH + `session_id` 派生**（非临时前向保密 PFS），且 `peer_pubkey` 由 `serverd` 转发：已固定 `pinned_host_pubkey` 的对端能拒绝被替换的公钥；**未钉扎的首次连接在 `serverd` 被攻陷时存在公钥替换中间人的理论风险**（长期 `identity_secret` 泄露且对端未钉扎时，历史录包也存在被解密的理论风险）。因此 `cluster_key` 要足够强且只给可信成员，重要连接应核对并固定 `pinned_host_pubkey`。
- **`serverd` 公网抗 DoS 边界**：v0.1.0 `serverd` 在配置 `cluster_key` 时已在收到首 4 字节头部即拒绝明文信令帧（不再先读入最大 4 MiB 明文载荷），但仍**未内置完整的按 IP 并发连接数/新连接速率限制**。暴露在公网时建议在云安全组限制 TCP `21116` 来源 IP，或用 `nftables` / `iptables` 的 `connlimit` / `recent` 限制每 IP 并发连接与新连接速率。`serverd` 的设备身份钉扎保存在内存中（默认 TTL 30 天，`PRISMA_OFFLINE_TTL_SECS`），**重启 `serverd` 会清空内存钉扎**。`serverd` 是单部署共享 PSK 模型，不是多租户隔离系统。
- **唤醒链路安全边界**：`serverd` + `wake-buddy` 委托唤醒要求请求来自已认证注册连接；**所有非回环来源的 `WakeHostRequest` 都要求加密信令且 `serverd` 配置了非空 `cluster_key`**（开放集群或非加密连接发来的非回环唤醒请求一律拒绝）；单次唤醒方法数限制为 1..=64 条、`serverd` 内存中 pending wake 上限 4096（TTL 120 秒，非回环请求满额即拒绝）、`wake-buddy` 并发执行命令上限 16（超出直接丢弃）、webhook URL / token 拒绝 ASCII 控制字符且错误回报不回显对端响应正文；`WanDirectWol` 在发包前会解析并校验目标 IP 必须为公网地址（拒绝内网/环回/组播/保留地址以防 UDP SSRF），最多向排序后的前 4 个公网解析地址发包。但请注意：
  - `cluster_key` 持有者仍可通过 `SmartPlugWebhook` 让在线 wake-buddy 向其局域网可达的 `http://` 地址发起 POST（`serverd` 把委托 webhook 发给字典序第一个在线 `LanWakeBuddy`），因此 `cluster_key` 只能共享给完全可信的设备。
  - 委托 webhook 的 `bearer_token` 会从客户端经 `serverd`（在内存中解密后再以集群密钥加密转发给 wake-buddy；`serverd` 不落盘、不打印该 token，wake-buddy 也不持久化且 `Debug` 脱敏）到达 wake-buddy。若要求 HomeAssistant token 绝不经过 VPS，请只在局域网本机执行 `prismadesk-wake-buddy webhook`。
  - `wake-buddy` HTTP 客户端只支持明文 `http://`：token 在局域网 HTTP 请求头中以明文传输，可能被同局域网嗅探者看到；请在可信局域网内使用，或按需用本机反向代理隔离。
- **Flutter / 移动端**：仓库未跟踪 Flutter 平台 Runner；显示 `Engine Preview Mode` 时全为模拟数据，不可作为移动端联网、串流、唤醒或硬解能力的依据。

---

## 开源许可

本项目采用 **[MIT License](LICENSE)** 开源协议。
