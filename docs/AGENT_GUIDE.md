# PrismaDesk 协作指南

PrismaDesk 是跨平台远程桌面项目：Windows 宿主负责零拷贝 4:4:4 / 硬件真无损采集编码，控制端在 Windows、macOS、iOS、Android 上播放；局域网直连不需要服务器，跨网用自建 `prismadesk-serverd`（信令 + STUN + 中继）完成打洞。日常开发和双机试用从 `crates/desktop-client` 开始。

本文件是仓库唯一的协作规则来源，[CLAUDE.md](../CLAUDE.md) 与 [AGENTS.md](../AGENTS.md) 都只引用这里。要加约定、改命令或补注意事项，只改本文件，不要让两个入口各长出一份。

## 开始任务

- 在仓库根目录执行命令，先看 `git status --short`，保留用户已有改动。
- 用 `cargo metadata --locked --no-deps --format-version 1` 核对包名和构建目标。
- [README](../README.md) 和 [架构说明](ARCHITECTURE.md) 介绍设计。遇到参数、默认值或协议长度不一致，以对应的 `main.rs`、配置结构、协议常量和测试为准。
- 沿用所在模块的写法，保留平台条件编译。改 Rust 后用 `cargo fmt -p <包名> -- --check` 检查相关包，避免批量改写无关文件。
- 收尾检查 `git diff --check` 和 `git status --short`，汇报改动、实际验证结果，以及未覆盖的平台或硬件。

## 常用命令

### 构建与运行

Windows x64 需要 Rust MSVC 工具链、C++ 构建工具和 Windows SDK。锁定的 `egui 0.38` 与 `parking_lot 0.13` 要求 Rust 1.95 或更高。

```powershell
.\scripts\build-desktop-client.ps1            # release
.\scripts\build-desktop-client.ps1 -Debug     # debug
.\target\x86_64-pc-windows-msvc\release\prismadesk-desktop.exe
```

macOS（Apple Silicon，需要 Xcode 命令行工具）：

```bash
./scripts/build-desktop-client-macos.sh       # -> target/aarch64-apple-darwin/release/PrismaDesk.app
```

Mac 作为受控机时要授予屏幕录制和辅助功能权限。`./scripts/build-macos-client.sh` 只构建 Flutter 用的 `prismadesk-client-core` 动态库和可选 Metal 库，不产出桌面端。macOS 主控 v0.1.0 仅有音频虚拟静音汇（无可闻声音输出），macOS 受控只有 ScreenCaptureKit + VideoToolbox 4:2:0 编码与键鼠/滚轮/Unicode 注入（无音频采集、剪贴板、隐私幕布、虚拟屏、远程电源与拓扑协商），CI 对 macOS 只跑 `cargo check`。

**预编译发布（GitHub Release）**：推送 `v*` 标签触发 `.github/workflows/release.yml`。流程：`preflight` 先核对 tag 版本 = 根 `Cargo.toml` workspace `version` = `scripts/build-desktop-client-macos.sh` 里的 `CFBundleShortVersionString`，且发布说明 `docs/releases/<tag>.md` 存在非空（已发布的同名 Release 拒绝覆盖，只允许更新草稿），再用该说明文件创建/更新草稿 Release；随后 `release-windows`（`windows-latest`）、`release-linux`（`ubuntu-24.04`，`x86_64-unknown-linux-musl` 静态链接）、`release-macos`（`macos-26`，若失败/未分到 runner 则由 `macos-15` 池的 `release-macos-fallback` 自动兜底；两者 `MACOSX_DEPLOYMENT_TARGET` 均为 `13.0`）并行——前两个 job 在打包前各自先跑安全离线测试门禁（绝不跑 `cargo test --workspace`；Windows 还跑 `cargo check --locked --workspace --all-targets` 与 PowerShell 5.1 脚本 UTF-8 BOM + 语法解析检查，macOS job 跑 `cargo check`），编译产物先做 `--help`/`--version` 冒烟与解压回环/哈希/codesign 校验再上传到草稿 Release（每个归档附一个 `.sha256` 边车文件）；最后 `publish` job（仅当 Windows、Linux 成功且 macOS 主或备任一成功时执行）下载全部草稿资产复核 SHA-256、生成 `SHA256SUMS.txt` 并确认非空后才将草稿转为正式 Release（`--draft=false --latest`）。`workflow_dispatch` 手动触发只构建上传 Actions artifacts，不创建或修改任何 GitHub Release。调 `gh release` 的 job 必须显式给 `-R` 或设 `GH_REPO`（不能只依赖 `GITHUB_REPOSITORY`——`gh` 默认读 git remotes，不自动读 `GITHUB_REPOSITORY`）。资产与目录布局（改发布参数、目标或包内容时必须同步更新 [README](../README.md) 的「下载与安装（预编译 Release 包）」表与 `docs/releases/<tag>.md`）：
  - Windows 4 个 zip：`PrismaDesk-v<版本>-windows-x86_64.zip`（`prismadesk-desktop.exe`+`README.md`+`LICENSE`）、`-host-windows-x86_64.zip`（`prismadesk-host.exe` 与同目录 `install-windows-host.ps1`+`README.md`+`LICENSE`）、`-serverd-windows-x86_64.zip`（`prismadesk-serverd.exe`+`serverd.example.env`+文档）、`-wake-buddy-windows-x86_64.zip`（`prismadesk-wake-buddy.exe`+`wake-buddy.example.env`+文档）。zip 内条目放在 `<stem>/` 顶层目录下，但同一 zip 内 `exe` 与脚本同层扁平，脚本可直接识别同目录 exe 无需 cargo。
  - Linux 2 个静态 musl tar.gz：`PrismaDesk-v<版本>-serverd-linux-x86_64-musl.tar.gz` 与 `-wake-buddy-linux-x86_64-musl.tar.gz`，解包后顶层为 `<stem>/` 目录；后者另含 `prismadesk-wake-buddy.service`（systemd）与 `prismadesk-wake-buddy.init`（OpenWrt procd）及 `wake-buddy.example.env`。
  - macOS `PrismaDesk-v<版本>-macos-aarch64.zip`：zip 根目录直接是 `PrismaDesk.app`（ad-hoc 签名，`LICENSE`/`README.md` 在 `Contents/Resources/`）。外加 `publish` 生成的 `SHA256SUMS.txt`（共 7 个归档 + 7 个 `.sha256` + 1 个汇总 = 15 个非空资产）。`.github/workflows/ci.yml` 保持独立不变。

### 编译检查与格式

```bash
cargo check --workspace --locked --all-targets
cargo fmt -p prismadesk-desktop -- --check
```

### 测试

按改动范围选一条，不要默认跑 `cargo test --workspace`：

| 验证目标                                         | 命令                                                                                                    |
| ------------------------------------------------ | ------------------------------------------------------------------------------------------------------- |
| 报文、加密、纠错和传输                           | `cargo test --locked -p prismadesk-proto -p prismadesk-net --lib`                                       |
| 桌面配置、命令行角色和宿主监听                   | `cargo test --locked -p prismadesk-desktop --bin prismadesk-desktop -- config::tests:: controller_only` |
| 信令注册、密钥和设备身份                         | `cargo test --locked -p prismadesk-serverd --test signaling_flow`                                       |
| 文档参数、端口与协议常量一致性                   | `cargo test --locked -p prismadesk-serverd --test docs_consistency`                                     |
| 中继转发、STUN 与唤醒                            | `cargo test --locked -p prismadesk-serverd --test relay_forward --test stun_probe --test wake_flow`     |
| 会话方向、剪贴板、FFI 和中继切换                 | `cargo test --locked -p prismadesk-client-core --test asymmetric_and_relay_roads`                       |
| 唤醒节点与 Webhook                               | `cargo test --locked -p prismadesk-wake-buddy`                                                          |

只跑一个模块或一个用例：

```bash
cargo test --locked -p prismadesk-desktop --bin prismadesk-desktop -- config::tests::
cargo test --locked -p prismadesk-desktop --bin prismadesk-desktop -- config::tests::empty_password_means_passwordless_access_and_survives_save_load --exact
cargo test --locked -p prismadesk-serverd --test signaling_flow -- cluster_key_is_enforced_on_register --exact
```

**真机测试会影响当前桌面。** `cargo test --workspace` 会运行未标记 `#[ignore]` 的 `desktop-client/tests/live_control_machine_e2e.rs` 和 `client-core/tests/end_to_end_cluster.rs`，涉及真实进程、抓屏、音频、剪贴板、按键和隐私遮罩。只在任务包含这些操作且环境适合时运行。`cargo test -p prismadesk-host -- --ignored` 还会碰真实 D3D11 / NVENC；D3D11、NVENC 和 macOS 平台能力只能在对应设备上验证。

### 服务端、唤醒节点与部署

```bash
PRISMA_PUBLIC_IP=203.0.113.10 PRISMA_CLUSTER_KEY="..." cargo run --locked --release -p prismadesk-serverd
PRISMA_CLUSTER_KEY="..." cargo run --locked --release -p prismadesk-serverd -- release-pin --device-id 节点号 --server 127.0.0.1:21116
cargo run --locked --release -p prismadesk-wake-buddy -- daemon --server 主机:21116 --device-id 节点号
```

`serverd` 的 `release-pin` 子命令只从环境读取 `PRISMA_CLUSTER_KEY`，用于身份轮换前释放已注册设备在运行中 serverd 上的 pin（先核实设备归属并停旧实例，再立即重启目标设备）。`wake-buddy` 的常驻参数是 `--server` 与 `--device-id`（不存在 `--signaling` / `--buddy-id`），另有 `wol`、`webhook`、`selftest` 子命令；`--rotate-identity` 只轮换本地身份并打印 `release-pin` 步骤，不发起注册。部署前核对 [Compose 配置](../deploy/docker-compose.yml) 和 [部署说明](../deploy/README.md)，容器相关的坑见下面「已知陷阱」。

## 代码地图

根目录 [Cargo.toml](../Cargo.toml) 定义 Rust 2024 工作区。下表目录位于 `crates/` 下，用 Cargo 的 `-p` 参数时填第二列的包名。

| 目录             | Cargo 包名                 | 从哪里开始读                                                                                                                |
| ---------------- | -------------------------- | --------------------------------------------------------------------------------------------------------------------------- |
| `desktop-client` | `prismadesk-desktop`       | `src/main.rs` 解析参数，`config.rs` 管配置，`ui.rs` 管 egui 界面。`viewer.rs` 和 `decode/` 管主控，`host/` 管受控。         |
| `client-core`    | `prismadesk-client-core`   | `src/session.rs` 建立会话并过滤控制消息，`video_pipeline.rs` 重组视频，`ffi.rs` 导出 C ABI。                                |
| `host-win`       | `prismadesk-host`          | `src/session_runner.rs` 实现独立 Windows 宿主；桌面版复用这里的采集、NVENC、音频与输入模块。                              |
| `proto`          | `prismadesk-proto`         | `src/lib.rs` 定义报文头和端口，`signaling_power.rs` 定义信令与控制消息，`video.rs` 定义视频分片，`seamless.rs` 定义无痕窗口协议。 |
| `net-p2p`        | `prismadesk-net`           | `src/punch_transport.rs` 管直连和中继切换，`crypto.rs`、`fec.rs`、`signaling_framing.rs` 分管加密、纠错与信令封装。         |
| `serverd`        | `prismadesk-serverd`       | `src/main.rs` 读取参数及环境变量，`signaling.rs`、`stun.rs`、`relay.rs` 提供注册、地址探测和转发。                          |
| `wake-buddy`     | `prismadesk-wake-buddy`    | `src/main.rs` 提供 `daemon`、`wol`、`webhook`、`selftest`；常驻节点用 `daemon --server 主机:21116 --device-id 节点号`。     |
| `client-viewer`  | `prismadesk-client-viewer` | `src/main.rs` 是 Windows 单屏查看器入口，程序名 `prismadesk-viewer`，解码依赖 FFmpeg。                                      |

排查连接问题时，从 `desktop-client/src/ui.rs` 的 `connect_to_lan_peer` 或 `connect_to_manual_peer` 跟到 `viewer::connect`。这里按路由调用 `ClientSession::connect_direct_lan` 或 `connect_via_cluster`。已连接但没有画面时，沿 `client-core/src/video_pipeline.rs` 的 `push_shard`、`MultiTrackSink::push_assembled_frame` 和 `desktop-client/src/decode/` 检查视频流。

`client-flutter/lib/main.dart` 是独立 Flutter 界面，`native-render/` 包含 Apple、Windows 和 Android 的原生桥接与着色器。仓库没有跟踪 Flutter 平台 Runner；界面显示 `Engine Preview Mode` 时使用模拟数据。C ABI 的四个同步点是 `crates/client-core/src/ffi.rs`、`crates/client-core/include/prismadesk_client.h`、`client-flutter/lib/ffi/prismadesk_ffi.dart` 和 `client-flutter/lib/models/prisma_models.dart`。

## 架构要点

### 单端口多路复用

所有连接共享同一个外层 28 字节 `WireHeader`（magic `0x5052534D`，协议版本 1），在同一个 UDP 套接字上复用 7 类通道：`StunProbe 0x01`、`Handshake 0x02`、`Control 0x03`、`VideoShard 0x04`、`AudioFrame 0x05`、`CursorFastPath 0x06`、`RelayEnvelope 0x07`。视频分片头 `VideoShardHeader::LEN` 为 34 字节，UDP 载荷上限 `MAX_SAFE_UDP_MTU` 为 1360 字节；改分片或头部字段时保持这些常量与解包逻辑一致。

默认端口集中在 `proto/src/lib.rs`：信令 TCP `21116`，STUN UDP `21117/21118`，中继 UDP `21119`，TCP 回退 `443`，局域网发现 UDP `21120`。直连端口 `21121` 定义在 `desktop-client/src/config.rs` 的 `DEFAULT_DIRECT_PORT`。TCP 回退只是把同一套端到端加密载荷装进明文 TCP，端口 443 本身不提供 TLS。

### 操作端与受控端的显示设备

PrismaDesk 要解决两端显示设备不对称的问题。操作端（主控端）的屏幕可以比受控端更多或更少，两端的分辨率、刷新率、DPI 和排列也可以不同。默认保留受控端布局，操作端可平铺或切屏。用户请求匹配时才按操作端屏幕逐一协商。测试里的设备数量和规格只代表该用例，不能据此推断用户硬件、设置产品限制或宣称实测性能。

### 连接方向与权限

默认 `RoleMode::ControllerOnly`：零入站监听、零信令宿主注册、零局域网信标广播，但仍被动监听发现包。只有 `HostOrPeer` 且 `allow_incoming` 为真（`--enable-host`、`--smoke-host`、`--console-host`、`--install-service` 或设置页）才开启桌面宿主。控制端在 `client-core/src/session.rs` 用 `is_host_to_client_allowed` 和 `requires_authenticated_session` 丢弃宿主发来的反向控制消息，并按 `ClipboardPolicy` 过滤剪贴板。

### 建连与传输

`ui.rs` 组装 `ConnectRequest` 后交给 `viewer::connect`，按路由调用 `ClientSession::connect_direct_lan`（局域网直连）或 `connect_via_cluster`（信令 + 打洞）。`net-p2p/src/punch_transport.rs` 的 `HybridSessionTransport` 并行尝试局域网、IPv6、NAT-PMP/PCP（层级名 `UpnpMapped`）、UDP 打洞和自建中继；P2P 一旦打通就从 Relay 原子热切，不断流。中继票据携带 `relay_tls_addr`（`tcp_public_addr`）时客户端在 `UdpBlocked` 或直连与 UDP 中继均失败时会自动回退 TCP 中继，只有票据未带该字段才用 `tls443_endpoint` 兜底。媒体载荷用 X25519 + HKDF-SHA256 + ChaCha20-Poly1305 端到端加密，`WireHeader` 作为 AAD；FEC 是 GF(2^8) Cauchy Reed-Solomon（桌面端默认固定 20% 冗余，上限 50%），带 65536 包抗重放窗口。音频只实现 48kHz 16-bit `PcmI16Lossless`（`AudioCodec::Opus` 只是预留枚举，macOS 主控仅静音汇）。

### 会话与视频管线

连上后双方先 `Authenticate` → `AuthResult`，再按活动显示器逐个 `ConfigureVideoTrack`；视频走 FEC 分片，反馈走 `VideoFeedback`，`capture_pts_us` 是 A/V 同步基准。启用主控拓扑映射时，`ReconcileClientDisplays` 携带每块真实屏幕的模式、DPI、刷新率和相对布局，宿主按能力执行并用 `DisplayMappingReport` 逐屏回报；新端只向声明 `DisplayReconcileV1` 的宿主发送该命令，旧宿主回退到 `MatchClientDisplays`。IDD 变更后要按 LUID/target + ContainerId 重读 OS 拓扑，采集、输入与轨道使用同一代实际描述。宿主 `host-win` 用 DXGI Desktop Duplication 或 WGC 采集，D3D11 Compute Shader 转 YUV 4:4:4，无 NVENC 时用 Media Foundation（macOS 用 ScreenCaptureKit + VideoToolbox）。每块屏或窗口一条 `track_id`；Dual-NV12 把每个 2x2 块拆成 `substream_id` 0/1 两路 NV12，控制端在 GPU 着色器里还原 4:4:4。

### 无痕 APP 与唤醒

无痕 APP 模式设计上由 IDD 虚拟屏隔离、WGC 窗口捕获、`SetWinEventHook` 窗口树同步（右键菜单 `#32768`、下拉框、Tooltip、`#32770` 对话框）和 WASAPI 进程隔离音频组成，但 **v0.1.0 端到端未开放**：两套 Windows 宿主（`desktop-client/src/host/session.rs` 与 `host-win/src/session_runner.rs`）在 `Authenticate` / `SwitchViewMode` 收到 `SeamlessApp` 都会明确拒绝（不抓全屏顶替）。`wake-buddy` 是常驻在路由器/NAS 上的轻量节点，连 `serverd` 信令代发 WoL 或调用 Webhook；唤醒编排在 `client-core/src/wake_client.rs`（`WakeClient` / `WakeHostPlan`，Rust API 与 C FFI `prismadesk_client_trigger_wake_json`），`prismadesk-desktop` GUI v0.1.0 尚无唤醒按钮或 `WakeClient` 调用点，会话栏只有 `Ctrl+Alt+Del` 与「锁定受控机」。

## 修改时要保持的约定

- **角色与会话**　改受控逻辑时分别核对 `desktop-client/src/host/session.rs` 和 `host-win/src/session_runner.rs`，两者各有会话循环，线协议必须一致。仅当 `HostOrPeer` 且 `allow_incoming` 为真时才开启宿主。
- **协议与鉴权**　`WireHeader::LEN` 为 28，`VideoShardHeader::LEN` 为 34。改字段、枚举顺序或 bincode 编码时评估旧端兼容性并补编解码测试。新增控制消息要检查 `is_host_to_client_allowed`、`requires_authenticated_session` 和客户端剪贴板策略。保持握手、信令密钥与防重放校验。
- **视频与原生接口**　保留 `track_id`、`substream_id` 与 `capture_pts_us`。改 Dual-NV12 布局时同时核对 `host-win/shaders/`、桌面 `decode/` 和 `native-render/`。改 C ABI 时同步检查 `ffi.rs`、`prismadesk_client.h`、Dart FFI 与模型；Rust 返回的自有字符串由 `prismadesk_client_free_string` 释放。
- **配置与秘密**　桌面配置在 `%APPDATA%\PrismaDesk\client.json` 或 `~/Library/Application Support/PrismaDesk/client.json`。用 `--config` 隔离测试实例，多个受控实例还要用 `--direct-port` 区分端口。文件含访问密码、`identity_secret` 和集群密钥，不要提交或打印。
- **平台条件编译**　Windows 专属代码放在 `#[cfg(windows)]`，macOS 放在 `#[cfg(target_os = "macos")]`。不要在无关平台上搬动或简化这些分支；本机只能验证当前平台。

## 已知陷阱

- **`cargo test --workspace` 不是安全默认值。** 它会运行真机测试，见「测试」一节的警告。
- **安装脚本会改系统设置。** `scripts/install-windows-host.ps1` 含中文非 ASCII 字符，**脚本文件必须保持 UTF-8 with BOM**（无 BOM 时 PS 5.1 按系统 ANSI 代码页解码，英文 Windows cp1252 下语法直接报错；注意这与 `host.json` 写 UTF-8 无 BOM 是两回事，`docs_consistency` 与 `release.yml` 都会卡 BOM）；脚本需管理员运行；`-EnableWol` 默认为 `$true`，会修改有线网卡 WoL、注册表 `HiberbootEnabled=0`（关闭快速启动）；无论 `-EnableWol` 取何值，脚本都会删除并重建入站防火墙规则 `PrismaDesk Host UDP/P2P`（UDP `21120-21130`）；`-RegisterService` 默认为 `$false`，开启后会写 ACL 保护的 `%ProgramData%\PrismaDesk\host.json`、清理旧 SCM 服务残留，并注册/启动开机计划任务 `PrismaDeskHost`（SYSTEM、Session 0，使用 `--config-json`、`--server`、`--stun-primary`、`--stun-secondary`、`--device-id`、`--device-name`、`--quality`、`--service-mode`，**不是 SCM 服务**、也没有 `--signaling`）。`-RegisterService` 下的可执行文件解析发生在改 WoL/防火墙之前：依次找 `-HostExePath`（`-HostExePath <path>`）、`$PSScriptRoot\prismadesk-host.exe`（扁平 zip 布局）、`$PSScriptRoot\..\prismadesk-host.exe`、`<repo>\target\release\prismadesk-host.exe`、`<repo>\target\x86_64-pc-windows-msvc\release\prismadesk-host.exe`，找到就不调用 cargo；都找不到且存在 `<repo>\Cargo.toml` 时才执行 `cargo build --locked --release -p prismadesk-host`（检查退出码），否则报错退出。密码优先级为 `-AllowPasswordless`（`access_password = $null` + 红字警告，与 `-AccessPassword` 互斥）> `-AccessPassword`（别名 `-Password`）> 保留已有 `host.json` 非空密码 > 生成 20 位加密随机密码并只在管理员控制台打印一次。`host.json` 用 `[System.IO.File]::WriteAllText` 写为 UTF-8 无 BOM 且 ACL 限 SYSTEM/Administrators，`cluster_key` 和 `access_password` 只存 `host.json`，密码绝不进 `$taskArgs` 命令行。独立 `prismadesk-host` 默认要求非空 `--password`（或 JSON `access_password`），缺失时 `anyhow::bail!` 拒绝启动，免密必须显式 `--no-password`（注意独立宿主 `--no-password` 只放行启动检查、不清除 JSON 里已有的 `access_password`）；`--config-json` 解析会剥离 UTF-8 BOM；`--require-hardware-encoder` 仅为旧配置兼容保留，生产会话始终要求硬件编码轨道；独立宿主编码仅 NVENC（需 `nvEncodeAPI64.dll`，无 QSV/AMF），非 N 卡应走桌面端 `--enable-host` 或 `--install-service`（可回退 GDI + Media Foundation）。区分脚本注册的计划任务 `PrismaDeskHost`（独立无界面宿主）与桌面端 `--install-service` 注册的 Windows 服务 `PrismaDeskService`（SCM 服务 + 活动控制台 `--console-host` 监督器）；不要把安装服务、电源操作或真实设备唤醒当常规检查。
- **部署镜像的 Rust 版本与端口要对齐。** `deploy/Dockerfile` 默认 `RUST_VERSION=1.95`（Compose 也显式传 1.95），请勿改回低于锁文件要求的版本。`deploy/serverd.example.env` 与 `deploy/wake-buddy.example.env` 是模板，复制为 `deploy/serverd.env` 后填写真实密钥。容器内外 TCP 回退统一监听/映射 `8443`（`8443:8443`），`serverd` 按监听端口在票据中通告 TCP 中继；裸机默认不启用 TCP 回退，需显式传 `--relay-tcp-bind`，若要改回 443 需同时对齐 Compose 端口映射与客户端 `tls443_endpoint`。TCP 回退是明文 TCP 长度前缀帧承载端到端加密载荷，**不是 TLS**（代码名 `RelayTls443` / `DEFAULT_RELAY_TLS_PORT` 只是历史命名）。
- **文档参数以 CLI 源码为准并由测试把关。** `wake-buddy daemon` 的参数是 `--server` 和 `--device-id`（不是 `--signaling` / `--buddy-id`），`serverd` 另有 `release-pin` 子命令；README 的快速开始只列离线/回环验证，`cargo test --workspace` 与 live 测试单独标为真机步骤。改 CLI、协议常量、Compose 端口或安装脚本参数时同步更新 `README.md`、`docs/ARCHITECTURE.md` 与本文件，并运行 `cargo test --locked -p prismadesk-serverd --test docs_consistency` 与 `cargo test --locked -p prismadesk-wake-buddy`（文档参数检查在 CI 中执行）。
- **wake-buddy 身份目录必须持久可写。** 身份密钥目录由 `--identity-dir` 或环境变量 `PRISMADESK_IDENTITY_DIR` 指定，默认按用户数据目录解析。仓库部署配置的默认值：systemd unit 使用 `DynamicUser=yes` 与 `StateDirectory=prismadesk-wake-buddy`（自动创建 `/var/lib/prismadesk-wake-buddy` 可写目录，不受 `ProtectSystem=strict` 影响），并设 `Environment=PRISMADESK_IDENTITY_DIR=/var/lib/prismadesk-wake-buddy/identity`（注意 `EnvironmentFile=-/etc/prismadesk/wake-buddy.env` 优先级高于 `Environment`，若在 env 文件里改身份路径到别处，必须同步用 drop-in 配置 `ReadWritePaths=` 放行；特权 WoL 源端口如 `9` 才需放开 unit 注释的 `AmbientCapabilities=CAP_NET_BIND_SERVICE`）；OpenWrt init 将身份写入 `/etc/prismadesk/identity`（需持久保存，升级固件保留配置需把 `/etc/prismadesk.env` 和 `/etc/prismadesk/identity` 加进 `/etc/sysupgrade.conf`），且只为非空可选参数传环境变量（`PRISMA_CLUSTER_KEY`、`PRISMA_PROBE_TARGET`、`PRISMA_WOL_SOURCE_PORT` 空串都不注入——因为空串如 `PRISMA_WOL_SOURCE_PORT=""` 会让 clap 解析 `u16` 失败导致进程退出）；Docker `wake-buddy` 镜像 `WORKDIR /var/lib/prismadesk`、`VOLUME ["/var/lib/prismadesk"]` 且 `ENV PRISMADESK_IDENTITY_DIR=/var/lib/prismadesk/identity`（compose 注释模板挂载 `wake-buddy-state:/var/lib/prismadesk`）。手动部署（尤其容器、`DynamicUser`、OpenWrt 重启）务必保证身份目录持久可写，否则重启后换钥触发 `serverd` 设备钉扎拒绝（默认 30 天 TTL，`PRISMA_OFFLINE_TTL_SECS`），需 `release-pin`。`serverd` 的设备身份钉扎只在内存中，`serverd` 重启会清空；`release-pin` 只释放服务端钉扎，不会清主控端 `pinned_host_pubkey`（后者在桌面「设备」页点「重置主机公钥钉扎」）。
- **虚拟副屏依赖 IDD 驱动。** `drivers/prismadesk-idd` 是独立的驱动源码，不在 Cargo 工作区里。未安装驱动时，宿主只能使用已有的可采集输出。新版控制管道为双工 JSON，必须收到匹配 `request_id` 且 `ok=true` 的结果才能确认 IddCx arrival。驱动为每个适配器声明 16 个虚拟连接器，本机 IddCx 版本拒绝更大的值。实际可用屏数还取决于 GPU 和采集能力，资源不足时要逐屏回报降级或失败。
- **Flutter 界面不等于桌面端。** 仓库没有跟踪 Flutter 平台 Runner，`client-flutter` 需要自备平台工程；显示 `Engine Preview Mode` 时是模拟数据，不要据此判断流媒体链路。
