# PrismaDesk 项目协作指南

PrismaDesk 是远程桌面项目。日常开发和双机试用从 `crates/desktop-client` 开始。它是一个可以切换主控和受控角色的 Rust 桌面应用，局域网直连无需部署服务器。

## 开始任务

- 在仓库根目录执行下列命令。先看 `git status --short`，保留用户已有改动。用 `cargo metadata --locked --no-deps --format-version 1` 核对包名和构建目标。
- [README](README.md) 和 [架构说明](docs/ARCHITECTURE.md) 介绍设计。遇到参数、默认值或协议长度不一致，核对对应的 `main.rs`、配置结构、协议常量和测试。
- 修改时沿用所在模块的写法，保留平台条件编译。改 Rust 时用 `cargo fmt -p 包名 -- --check` 检查相关包，避免批量改写无关文件。完成后检查 `git diff --check` 和 `git status --short`，汇报改动、实际验证结果和未覆盖的平台或硬件。

## 代码入口

根目录 [Cargo.toml](Cargo.toml) 定义 Rust 2024 工作区。下表目录位于 `crates/` 下。用 Cargo 的 `-p` 参数选择包时填写第二列的包名。

| 目录             | Cargo 包名                 | 从哪里开始读                                                                                                                |
| ---------------- | -------------------------- | --------------------------------------------------------------------------------------------------------------------------- |
| `desktop-client` | `prismadesk-desktop`       | `src/main.rs` 解析参数，`config.rs` 管配置，`ui.rs` 管 egui 界面。`viewer.rs` 和 `decode/` 管主控，`host/` 管受控。         |
| `client-core`    | `prismadesk-client-core`   | `src/session.rs` 建立会话并过滤控制消息。`video_pipeline.rs` 重组视频，`ffi.rs` 导出 C ABI。                                |
| `host-win`       | `prismadesk-host`          | `src/session_runner.rs` 实现独立 Windows 宿主。桌面版还复用这里的采集、NVENC、音频与输入模块。                              |
| `proto`          | `prismadesk-proto`         | `src/lib.rs` 定义报文头和端口，`signaling_power.rs` 定义信令与控制消息，`video.rs` 定义视频分片。                           |
| `net-p2p`        | `prismadesk-net`           | `src/punch_transport.rs` 管直连和中继切换。`crypto.rs`、`fec.rs`、`signaling_framing.rs` 分管加密、纠错与信令封装。         |
| `serverd`        | `prismadesk-serverd`       | `src/main.rs` 读取参数及环境变量，`signaling.rs`、`stun.rs`、`relay.rs` 提供注册、地址探测和转发。                          |
| `wake-buddy`     | `prismadesk-wake-buddy`    | `src/main.rs` 提供 `daemon`、`wol`、`webhook`、`selftest`。常驻节点参数为 `daemon --server 主机:21116 --device-id 节点号`。 |
| `client-viewer`  | `prismadesk-client-viewer` | `src/main.rs` 是 Windows 单屏查看器入口。程序名为 `prismadesk-viewer`，解码依赖 FFmpeg。                                    |

排查连接问题时，从 `desktop-client/src/ui.rs` 的 `connect_to_lan_peer` 或 `connect_to_manual_peer` 跟到 `viewer::connect`。这里按路由调用 `ClientSession::connect_direct_lan` 或 `connect_via_cluster`。如果已连接但没有画面，沿 `client-core/src/video_pipeline.rs` 的 `push_shard`、`MultiTrackSink::push_assembled_frame` 和 `decode/` 检查视频流。

`client-flutter/lib/main.dart` 是独立 Flutter 界面，`native-render/` 包含 Apple、Windows 和 Android 的原生桥接与着色器。仓库没有跟踪 Flutter 平台 Runner。`scripts/build-macos-client.sh` 只构建 Rust 动态库和可选 Metal 库。界面显示 `Engine Preview Mode` 时使用模拟数据。

## 构建与连接

Windows x64 使用 Rust MSVC 工具链、C++ 构建工具和 Windows SDK。当前锁定的 `egui` 和 `parking_lot` 要求 Rust 1.95 或更高版本。用 PowerShell 构建并启动桌面端。

```powershell
.\scripts\build-desktop-client.ps1
.\target\x86_64-pc-windows-msvc\release\prismadesk-desktop.exe
```

脚本加 `-Debug` 后产物在同一目标目录的 `debug` 下。Apple Silicon 请在装有 Xcode 命令行工具的 Mac 上执行 `./scripts/build-desktop-client-macos.sh`，打开 `target/aarch64-apple-darwin/release/PrismaDesk.app`。Mac 作为受控机时需要屏幕录制和辅助功能权限。

### 局域网双机

1. 两台电脑运行桌面端。新配置默认仅主控。受控机在「设置」选择「受控主机模式」，访问密码明文显示且可一键复制（也可重新生成或手动修改）；如需无密码访问，勾选「允许无密码访问」或清空「访问密码」即可。点「保存并应用」。已有密码时也可用 `--enable-host` 启动受控端，加 `--no-password` 可允许无密码访问。
2. 主控机保持「严格主控端模式」。先在「设备」页顶部的「连接密码」填入对方受控机「设备」页显示的访问密码（可直接复制）；留空会用主控机自己的访问密码。这个输入框同时用于「附近的受控主机」与跨网手动添加的设备。
3. 回到同页「附近的受控主机」点击目标旁的「连接」，无需手动添加设备。按 `Ctrl+Alt+Shift+Esc` 释放键鼠，点击「断开连接」结束会话。试用结束后可将受控机切回主控模式并保存。

找不到设备时，先检查两端是否在同一广播域、发现端口 UDP `21120` 是否可达。发现后连不上，先核对「连接密码」与受控端「设备」页显示的访问密码是否一致，再检查直连端口（默认 UDP `21121`）与防火墙。`--connect lan:IP:端口` 可跳过发现，仍要提供匹配的密码（可用 `--password` 覆盖）。避免把真实密码写进命令历史。

桌面配置在 Windows 的 `%APPDATA%\PrismaDesk\client.json` 或 macOS 的 `~/Library/Application Support/PrismaDesk/client.json`。用 `--config` 指定独立文件来隔离测试实例。多个受控实例还要用 `--direct-port` 区分端口。配置含密码、`identity_secret` 和集群密钥，不要提交或打印。

### 跨网络连接

在服务器环境中设置 `PRISMA_PUBLIC_IP` 和非空的 `PRISMA_CLUSTER_KEY`，再运行 `cargo run --locked --release -p prismadesk-serverd`。默认信令用 TCP `21116`，STUN 用 UDP `21117/21118`，中继用 UDP `21119`。可选的 `--relay-tcp-bind` 启用 TCP 转发，端口 443 本身不提供 TLS。

两端在「设置」填写同一信令地址，在「高级」填写与服务器一致的集群密钥并保存。主控机按受控机设备号添加连接，仍需受控机访问密码。`--server` 只覆盖信令地址。

部署前核对 [Compose 配置](deploy/docker-compose.yml)。需自行创建 `deploy/serverd.env`，仓库未提供示例文件。`deploy/Dockerfile` 默认 Rust 1.90，构建时需覆盖为满足依赖的版本。当前映射 `8443:443` 与 `serverd` 按监听端口通告的 `443` 不一致，使用 TCP 回退前要对齐外部端口。

## 修改时要保持的约定

- **角色与会话**　仅当 `HostOrPeer` 且 `allow_incoming` 为真时才开启桌面宿主。`ControllerOnly` 仍被动监听发现包，不广播自身，也不接受远控。改受控逻辑时分别核对 `desktop-client/src/host/session.rs` 和 `host-win/src/session_runner.rs`，两者各有会话循环。
- **协议与鉴权**　`WireHeader::LEN` 为 28，`VideoShardHeader::LEN` 为 34。改字段、枚举顺序或 bincode 编码时评估旧端兼容性，补充编解码测试。新增控制消息要检查 `is_host_to_client_allowed`、`requires_authenticated_session` 和客户端剪贴板策略。保持握手、信令密钥与防重放校验。
- **视频与原生接口**　保留 `track_id`、`substream_id` 与 `capture_pts_us`。改 Dual-NV12 布局时同时核对 `host-win/shaders/`、桌面 `decode/` 和 `native-render/`。改 C ABI 时同步检查 `crates/client-core/src/ffi.rs`、`crates/client-core/include/prismadesk_client.h`、`client-flutter/lib/ffi/prismadesk_ffi.dart` 和 Dart 模型。Rust 返回的自有字符串由 `prismadesk_client_free_string` 释放。

## 按改动范围验证

| 验证目标                                         | 从仓库根目录运行                                                                                        |
| ------------------------------------------------ | ------------------------------------------------------------------------------------------------------- |
| 当前平台的工作区编译检查，含测试目标，不执行测试 | `cargo check --workspace --locked --all-targets`                                                        |
| 报文、加密、纠错和传输                           | `cargo test --locked -p prismadesk-proto -p prismadesk-net --lib`                                       |
| 桌面配置、命令行角色和宿主监听                   | `cargo test --locked -p prismadesk-desktop --bin prismadesk-desktop -- config::tests:: controller_only` |
| 信令注册、密钥和设备身份                         | `cargo test --locked -p prismadesk-serverd --test signaling_flow`                                       |
| 会话方向、剪贴板、FFI 和中继切换                 | `cargo test --locked -p prismadesk-client-core --test asymmetric_and_relay_roads`                       |

**真机测试会影响当前桌面。** `cargo test --workspace` 会运行未标记 `#[ignore]` 的 `desktop-client/tests/live_control_machine_e2e.rs` 和 `client-core/tests/end_to_end_cluster.rs`。它们涉及真实进程、抓屏、音频、剪贴板、按键或隐私遮罩。只在任务包含这些操作且环境适合时运行。D3D11、NVENC 和 macOS 平台能力需在对应设备上验证。

**普通试用无需安装服务。** `scripts/install-windows-host.ps1` 默认修改网卡唤醒、快速启动和防火墙。其 `-RegisterService` 分支传入的 `--signaling` 与独立宿主实际接受的 `--server` 不符。区分该脚本的 `PrismaDeskHost` 与桌面端 `--install-service` 管理的 `PrismaDeskService`。不要把安装服务、电源操作或真实设备唤醒用作常规检查。
