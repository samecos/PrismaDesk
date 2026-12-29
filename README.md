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
  - **0ms 硬件光标分离**：光标坐标与位图（CRC32 哈希去重）走独立加密快车道，控制端本地驱动原生硬件光标。
  - 每块远端屏幕使用**独立的视频轨道**，可以混用不同的分辨率和刷新率。鼠标输入按画面所在的远端屏幕定位。

- **无 Tailscale 自主 P2P 打洞与极简自建中继**
  - 单二进制自托管服务端 `prismadesk-serverd`（集成 **信令 Rendezvous + 双端口 STUN 对称 NAT 步长分析 + UDP 中继 / TCP 回退中继**），Docker 一键部署。TCP 回退中继是承载端到端加密载荷的明文 TCP 帧（默认 Compose 映射 `8443/tcp`，裸机可配置 443），**不是 TLS**。
  - **五级 Happy Eyeballs 并行建连**：`局域网直连` -> `公网 IPv6 直连` -> `UPnP/NAT-PMP` -> `锥形/对称型 NAT 端口步长预测 UDP 打洞` -> `自建 Relay 热备兜底（后台打通 P2P 后 0 掉帧无缝热切直连）`。
  - **端到端加密与抗丢包**：`X25519 + ChaCha20-Poly1305` AEAD 端到端加密（中继节点不可解密）+ `GF(2^8) Cauchy Reed-Solomon` 自适应前向纠错 (FEC) + 选择性重传 (NACK) + 参考帧定向失效恢复 (`nvEncInvalidateRefFrames`)。

- **无痕远端 APP 模式 (Seamless RemoteApp)**
  - 基于 **IDD 虚拟隔离沙盒屏 + WGC 窗口级显存捕获 + 进程窗口树追踪**，不篡改 Windows 系统文件，完整保留远端软件 D3D/CUDA GPU 硬件加速。
  - 自动追踪并同步同进程的右键菜单 (`#32768`)、下拉框、Tooltip 与“打开/保存文件”子对话框，在 macOS/Windows 控制端映射为本地无边框独立原生窗口，在 iPad/手机端自适应视口交互。
  - 支持 **按进程音频隔离捕获 (WASAPI Process Loopback)**，只传输目标远端软件的声音。

- **双向低延迟音频与全能输入**
  - 48kHz Opus 高保真立体声 / 局域网无损 PCM，无头主机虚拟静音端点兜底。
  - 支持原生相对/绝对鼠标、平滑滚轮、本地输入法 Unicode 直通上屏；协议与 FFI 虽携带多点触控和手写笔信息，但当前 Windows 注入路径按鼠标兼容语义处理，压感/倾角与多指并非原生支持，详见「真实支持矩阵」。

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

> 下面第 1 节只做编译检查和离线/回环测试：不启动受控监听，不抓屏、不注入键鼠、不访问系统剪贴板、不创建隐私幕布，也不执行唤醒或电源操作。真机命令单独放在文末「真机验证（单独执行，会操作真实桌面）」。

### 1. 前置条件

- **Windows x64（桌面端 / 独立宿主）**：Rust MSVC 工具链、C++ 构建工具与 Windows SDK；需要 Rust **1.95+**（`Cargo.lock` 锁定的 `egui 0.38` 与 `parking_lot 0.13` 要求）。`prismadesk-host` 仅支持 Windows。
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
# macOS（Apple Silicon，需在 Mac 上编译）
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
  - 控制端首次连接会记录并固定宿主 X25519 公钥（TOFU pin）；身份轮换或更换设备后需要按 `release-pin` 流程显式恢复，不要静默绕过密钥不匹配。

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

- **裸机单二进制**：

  ```bash
  cargo run --locked --release -p prismadesk-serverd -- \
    --public-relay-ip 203.0.113.10 \
    --cluster-key "my-secret-key" \
    --relay-tcp-bind 0.0.0.0:443   # 可选：仅显式传入才启用 TCP 回退
  ```

  默认监听 `0.0.0.0:21116/tcp`、`0.0.0.0:21117/udp`、`0.0.0.0:21118/udp`、`0.0.0.0:21119/udp`；`--relay-tcp-bind` 默认关闭（Compose 显式设为 `0.0.0.0:8443`），票据通告的端口始终等于实际监听端口，只替换 IP。`PRISMA_PUBLIC_IP` 等价于 `--public-relay-ip`，`PRISMA_CLUSTER_KEY` 等价于 `--cluster-key`。裸机监听 443 需要相应权限/能力，并同步放行防火墙与客户端 TCP 回退端点；协议常量 `DEFAULT_RELAY_TLS_PORT` 与层级名 `RelayTls443` 只是历史命名，线上封装是**明文 TCP 长度前缀帧，不是 TLS**。
- **身份恢复 / 轮换**：`prismadesk-serverd` 另有 `release-pin` 子命令（只从环境读取 `PRISMA_CLUSTER_KEY`）：

  ```bash
  PRISMA_CLUSTER_KEY="my-secret-key" cargo run --locked --release -p prismadesk-serverd -- \
    release-pin --device-id "节点号" --server 127.0.0.1:21116
  ```

  `--server` 默认 `127.0.0.1:21116`。请先核实设备归属并停止旧实例，再对目标设备立即重启完成重新绑定；其他参数以 `cargo run --locked -p prismadesk-serverd -- --help` 为准。
- **客户端配置**：桌面端在「设置」里填写信令地址（`server.signaling`）、`stun_primary`/`stun_secondary`/`relay_udp` 与 `cluster_key`，空字段会按信令主机推导默认端口。当前桌面配置生成单个 UDP 中继条目且 `tls443_endpoint` 为空，TCP 回退需客户端显式提供该端点；完整集群配置字段与 OpenWrt/systemd 部署见 [`deploy/README.md`](deploy/README.md)。

### 5. 部署独立 Windows 宿主（可选）与系统改动

在 Windows 宿主机的**管理员 PowerShell** 中运行（脚本带 `#Requires -RunAsAdministrator`）：

```powershell
cargo build --locked --release -p prismadesk-host
.\scripts\install-windows-host.ps1 `
  -SignalingServer "203.0.113.10:21116" `
  -StunPrimary "203.0.113.10:21117" `
  -StunSecondary "203.0.113.10:21118" `
  -DeviceId "win-rtx5070ti" `
  -ClusterKey "my-secret-key" `
  -DefaultQuality lossless
```

**脚本会改动系统设置，执行前逐项确认**：

- GPU 检测只读（枚举显卡并检查 `System32\nvEncodeAPI64.dll` 是否存在，不安装驱动）。
- `-EnableWol` **默认就是 `$true`**：会对已连接的物理有线网卡启用 Wake-on-Magic-Packet，写注册表 `HiberbootEnabled=0`（关闭快速启动）。不需要这些 WoL/电源改动时显式传 `-EnableWol:$false`。
- **防火墙改动不受 `-EnableWol` 控制**：无论是否传 `-EnableWol:$false`，脚本都会删除/重建入站防火墙规则 `PrismaDesk Host UDP/P2P`（UDP `21120-21130`，Private/Domain/Public）。
- `-RegisterService` 默认为 `$false`；开启后按需构建 `prismadesk-host.exe`，创建受 ACL 保护的 `%ProgramData%\PrismaDesk\host.json`（仅 SYSTEM/Administrators 可读，集群密钥只写在这里），清理旧版错误注册的 SCM 服务 `PrismaDeskHost` 与同名旧计划任务，然后注册并启动开机计划任务 `PrismaDeskHost`。
- **注意区别**：`prismadesk-host.exe` 是控制台程序，不是 Windows SCM 服务；脚本创建的是**计划任务**，参数使用 `--config-json`、`--server`、`--stun-primary`、`--stun-secondary`、`--device-id`、`--device-name`、`--quality`、`--service-mode`（**没有 `--signaling`**）。

| 名称 | 启动/管理方式 | 适用场景与配置 |
| --- | --- | --- |
| `PrismaDeskHost`（计划任务） | `scripts/install-windows-host.ps1 -RegisterService` 注册；`Get-ScheduledTask` / `Start-ScheduledTask` / `Stop-ScheduledTask` 管理 | 独立无界面 `prismadesk-host.exe`，以 SYSTEM 在 Session 0 开机启动；配置在 ACL 保护的 `%ProgramData%\PrismaDesk\host.json` 与计划任务参数中；脚本会清理旧 SCM 服务同名残留 |
| `PrismaDeskService`（Windows 服务） | `prismadesk-desktop.exe --install-service` 安装启动、`--uninstall-service` 卸载；由 SCM 管理 | 桌面客户端无人值守：服务在 Session 0 以 LocalSystem 运行，监督器把 `--console-host` 工作进程放进活动控制台会话（覆盖锁屏/UAC 等场景）；配置沿用桌面端 `client.json`（机密由 DPAPI 保护） |

独立宿主的完整参数以 `cargo run --locked -p prismadesk-host -- --help` 为准（`--config-json`、`--server`、`--stun-primary`、`--stun-secondary`、`--device-id`、`--device-name`、`--cluster-key`、`--password`、`--quality`、`--fps`、`--max-bitrate-kbps`、`--service-mode`、`--require-hardware-encoder`、`--identity-dir`、`--rotate-identity`）。

### 6. 部署局域网冷启动唤醒节点 wake-buddy（可选）

```bash
cargo run --locked --release -p prismadesk-wake-buddy -- daemon \
  --server 203.0.113.10:21116 \
  --device-id home-nas-buddy \
  --cluster-key "my-secret-key"
```

- `daemon` 的真实参数是 `--server`（环境变量 `PRISMA_SERVER`，默认 `127.0.0.1:21116`）和 `--device-id`（环境变量 `PRISMA_BUDDY_ID`，默认 `wake-buddy`，必须与 Windows 主机的 `buddy_device_id` 一致）；**不存在 `--signaling` 或 `--buddy-id`**。其余可选参数包括 `--device-name`、`--cluster-key`（`PRISMA_CLUSTER_KEY`）、`--identity-dir`、`--rotate-identity`、`--heartbeat-secs`、`--probe-target`、`--probe-timeout-secs`、`--wol-source-port`、`--power-cycle-delay-secs`。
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
| `prismadesk-serverd` | 纯 Rust（Linux/Windows/macOS）；信令 TCP、双端口 STUN、UDP 中继、可选 TCP 回退中继（明文 TCP，非 TLS）；`release-pin` 子命令 | Linux 离线/回环测试在 CI 运行；容器镜像需要 Rust 1.95；公网打洞/中继效果需真实网络复核 |
| `prismadesk-desktop` Windows x64 | 默认严格主控；显式开启受控；桌面宿主含 DXGI/WGC + D3D11 + NVENC/Media Foundation 路径 | CI 编译全部目标并运行配置/角色测试；抓屏、D3D11、NVENC、WASAPI、剪贴板注入等只能在真实 Windows 桌面环境按文末真机命令验证 |
| `prismadesk-desktop` macOS Apple Silicon | 主控界面与 ScreenCaptureKit/VideoToolbox 受控代码路径 | CI 仅做 macOS `cargo check`；屏幕录制/辅助功能权限、Metal 解码与受控串流需在 Apple Silicon 真机验证，尚无 CI 运行时覆盖 |
| `prismadesk-host`（独立 Windows 宿主） | Windows x64 控制台程序；由脚本注册为 `PrismaDeskHost` 计划任务（Session 0） | 需要 Windows 桌面会话与可用的采集/编码后端；硬件无损/4:4:4 需实际 NVENC/编码器与驱动支持并通过真机首帧/码流检查；测试/合成码流不得当作生产回退；脚本系统改动见上一节 |
| 硬件编码与画质声明（AV1/HEVC 4:4:4、硬件真无损、Dual-NV12） | 按 GPU/驱动能力协商，协议与编码器能力表在代码中 | 仅在对应 GPU、驱动、编码器与解码端均满足时才可宣称；以连接后实际编码回报、首帧解码与真机码流为准，未验证设备应视为未确认/可能降级 |
| `prismadesk-wake-buddy` | 跨平台 Rust 二进制（OpenWrt/NAS/树莓派/Windows 等）；`daemon`、`wol`、`webhook`、`selftest` | 单元/Webhook 模拟测试可离线运行；真实 WoL 唤醒、网卡/BIOS 设置与智能插座联动需目标硬件与局域网验证 |
| `client-core` / 原生渲染桥接 | 跨平台 Rust 会话内核、C ABI、Apple Metal / Windows D3D11 / Android MediaCodec 源码 | Windows 回环集成测试在 CI 运行；Android/iOS 原生桥接需自备 Runner 与真机验证，当前不能仅凭源码判定移动端可出首帧 |
| `client-flutter` | 界面与 FFI 绑定；无平台 Runner；`Engine Preview Mode` 使用模拟数据 | 需自备平台工程并接入真实原生库；预览模式不作为联网、串流或硬件解码的验证证据 |
| `prismadesk-client-viewer` | Windows 单屏查看器入口（`prismadesk-viewer`），解码依赖 FFmpeg | 需在 Windows 安装 FFmpeg 并单独构建验证；不在离线安全快速开始范围内 |
| 输入能力（键鼠/滚轮/输入法/多点触控/手写笔） | 键鼠、滚轮与 Unicode 输入法直通已实现；多点触控与手写笔字段可经协议/FFI 传输但当前 Windows 注入按鼠标兼容语义处理 | 压感、倾角、多指独立触点尚未达到原生支持验收，需按真机事件记录复核 |
| Linux 桌面 GUI | 仓库未提供受支持的 Linux 桌面客户端构建目标 | 仅 serverd / wake-buddy / 纯 Rust 库可在 Linux 构建，不要将 Flutter 界面或未跟踪 Runner 视为 Linux 桌面客户端 |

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
| **音频同步** | 48kHz 立体声 WASAPI 采集（自动重采样 + 5ms 分包）→ 加密隧道 → WASAPI 渲染；`AvSyncClock` 以 `capture_pts_us` 做 ±2% 自适应漂移重采样，A/V 偏差收敛到 `<10ms` |
| **剪贴板** | Text / HTML / PNG（`CF_UNICODETEXT` / `CF_HTML` / `PNG`+`CF_DIB`），SHA-256 回声抑制；策略 `Bidirectional` / `Push-Only` / `Explicit Pull` / `Off` |
| **同时广播** | `Ctrl+Alt+Shift+B` 开启后，键盘/快捷键/IME/剪贴板**同时**下发到所有已连接主机；`Alt+Tab`、`Win+*` 等系统组合键由 `WH_KEYBOARD_LL` 拦截后转发远端；失焦/释放捕获时自动补发全部修饰键 `key-up` + `ReleaseAllKeys`，永不卡键 |

**主控端操作快捷键**（`Ctrl+Alt+Shift+`）：`Esc` 释放键鼠 · `B` 同时广播 · `P` 远端隐私模式 · `C` 拉取远端剪贴板 · `V` 推送本地剪贴板 · `M` 静音 · `W` 独立窗口（Windows） · `Del/End` 发送 `Ctrl+Alt+Del` · `1..9` 选屏（`0` = 屏幕墙）。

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

## 开源许可

本项目采用 **[MIT License](LICENSE)** 开源协议。
