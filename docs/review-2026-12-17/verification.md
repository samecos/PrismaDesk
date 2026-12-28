# PrismaDesk 验证记录 · 2026-12-17

[返回评估](README.md) · [分派卡](tasks.md) · [任务表](tasks.csv)

基准为 `19ca2ee`。本机 Windows x64，AMD Ryzen 9 9950X，Rust / Cargo 1.97.0，PowerShell 7.7.0。仓库原有测试与下列临时实验分开计数。没有改动产品代码。

## 一、已有验证覆盖哪里

`cargo metadata --locked --no-deps --format-version 1` 确认 8 个工作区包。`cargo check --workspace --locked --all-targets` 通过，含当前平台的测试目标编译。这不包含其他操作系统的条件分支、Flutter Runner 或独立 IDD 驱动构建。

| 选定测试组 | 通过 | 失败 | 忽略 | 能说明什么 |
|---|---:|---:|---:|---|
| 协议与传输 | 40 | 0 | 0 | 协议 7、传输 33，含可靠消息、分片、纠错与回环 |
| serverd | 49 | 0 | 0 | 单测 20、信令 12、中继 7、STUN 3、唤醒流程 7 |
| client-core | 31 | 0 | 0 | 单测 21、非对称会话与中继集成 10 |
| wake-buddy | 25 | 0 | 0 | 单测 10、两组 Webhook 各 5、模拟 WoL 5，收包地址为本机回环 |
| desktop | 63 | 0 | 0 | 选定配置、主控角色、布局、输入映射、像素转换、模拟轨道与时钟 |
| host | 22 | 0 | 1 | 选定显示协调、IDD 回执与回收、色度参考、音频重采样。忽略项需要 D3D11 |
| **合计** | **230** | **0** | **1** | 只统计下方命令选中的用例，未匹配的测试不计入 |

未运行会操作真实桌面的全量套件。未安装服务或驱动，未实际抓屏、注入键鼠、改系统剪贴板、开隐私幕布、唤醒设备或操作电源。未做真实双机、高刷新率、GPU 编解码、跨公网、macOS 和移动真机验证。桌面四轨路由测试使用[模拟解码器](../../crates/desktop-client/src/viewer.rs)，只验证视频分流逻辑。测试参数不代表实际接入的显示设备或实测性能。

<details>
<summary>查看本次筛选命令，从仓库根目录逐条执行</summary>

```powershell
cargo check --workspace --locked --all-targets
cargo test --locked -p prismadesk-proto -p prismadesk-net --lib
cargo test --locked -p prismadesk-serverd --lib --test signaling_flow --test relay_forward --test stun_probe --test wake_flow
cargo test --locked -p prismadesk-client-core --lib --test asymmetric_and_relay_roads
cargo test --locked -p prismadesk-wake-buddy --lib --test webhook_mock --test buddy_webhook --test buddy_wol
cargo test --locked -p prismadesk-desktop --bin prismadesk-desktop -- config::tests:: controller_only ui::tests:: local_displays::tests:: pixel::tests:: input::tests:: av1::tests:: annexb::tests:: mapping_report_selects removed_decoder_track slot_keeps_only monochrome_and_xor pin_bar_ bare_f11_is av_sync_clock_computes ime_result_decoder aspect_viewport_and_pointer empty_active_display_ids
cargo test --locked -p prismadesk-host --lib -- display_reconciler::tests:: idd_copy::tests:: bt709_yuv444_and_dual rtx_5070_ti_blackwell_negotiates wasapi_resampler_44k1 peer_liveness_ends idd_client::tests:: shutdown_unloads_only_session_created legacy_match_client_displays_tracks_only unconfirmed_create_is_tracked
```

本次忽略的是 `capture_dxgi_wgc::idd_copy::tests::offscreen_idd_pixels_and_transfer_time`。不要把整包桌面、宿主硬件或真实端到端测试混入以上筛选。

</details>

<a id="observed"></a>

## 二、五个新增复现场景

这些结果来自现有公共函数和本机回环。脚本打印现象，返回码 0 只表示实验跑完。修复后按卡片条件验收，建议把相应断言移入仓库正式测试。外层会话接口变化时，同步调整实验入口。

| 卡片 | 变量与对照 | 当前观察 | 修复后关注 |
|---|---|---|---|
| [F01](tasks.md#f01) | 三次关键帧请求按 2、1、3 交给 LAN 的底层收包函数，逐个把 ACK 返回发送端 | 3/3 次只回 1、3，发送端待确认数 0。诊断性地再调独立接收接口才能取到 2 | Fed 业务层立即有序交出 1、2、3，不因共享套接字引入第二读取者 |
| [S01](tasks.md#s01) | 主动丢弃首条可靠消息。随后 50 次反向 Ping，周期 10 ms，无其他可靠发送 | 3/3 次在约 492–498 ms 的忙期末未见重发，队列仍有 1 条。转入空闲等待后可见重发 | 持续收包期间也能重发。此实验未测中继续租，需另做模拟时钟测试 |
| [F02](tasks.md#f02) | 使用同一内存注册表，分别测试宿主和唤醒节点。每次注销后分别用原身份和重新构造的对象注册同一测试编号 | 两种角色各 3/3 次首次与复用成功，重建对象失败 | 新进程读取原有身份，同号不同身份依然拒绝。未启动真实宿主，也未执行唤醒 |
| [S02](tasks.md#s02) | 两个子流各 4,200 字节。0% 纠错时先送主流 1 片，20% 时先送 2 片，再送完整辅流及主流剩余所有分片 | 两种纠错率下均为预热 46 后 47/47、预热 47 后 47/48、预热 60 后 60/61。顺序送达对照均完整 | 不丢任何分片时交错与顺序结果一致。继续补字节、双流 PTS 及内存上限断言 |
| [E02](tasks.md#e02) | 使用内置模拟 GPU 档案，固定请求硬件无损，只变客户端能力 | 原生 HEVC 4:4:4 为固定 QP 0。双流和 4:2:0 都是 QP 未指定、低延迟调优，字段仍为 HardwareLossless | 协商、实际码流与显示文案一致。此实验没有调用显卡编码 |

**为什么原有测试能通过**　[原可靠消息测试](../../crates/net-p2p/src/lib.rs#L1045-L1066) 读取两次 `recv_event`，而 [桌面 Fed 路径](../../crates/desktop-client/src/host/session.rs#L693-L707) 逐包调用 `handle_raw_datagram`。原来的 [双流配对测试](../../crates/client-core/src/lib.rs#L142-L180) 先给完主流再交辅流，无法检验长时间运行后交错抵达的情况。新增场景在入口和时序上补足了这些差异。

<a id="bench"></a>

## 三、S03 纠错分片基准

**建议先优化发送端的分片和校验计算。** 在 256 KiB、20% 纠错、不丢片这组数据里，打包 p95 为 1.9519 ms，重组 p95 为 0.0786 ms。三轮打包 p95 分别为 1.8995、1.9519、2.2405 ms。0% 是成本对照，不能据此决定关闭弱网保护。

| 每帧负载 | 纠错配置 | 每帧丢数据片数 | 发出分片数 | 打包 p50 ms | 打包 p95 ms | 重组 p50 ms | 重组 p95 ms |
|---|---:|---:|---:|---:|---:|---:|---:|
| 64 KiB | 0% | 0 | 52 | 0.0040 | 0.0074 | 0.0053 | 0.0077 |
| 64 KiB | 20% | 0 | 63 | 0.2141 | 0.2559 | 0.0068 | 0.0128 |
| 64 KiB | 20% | 1 | 63 | 0.2131 | 0.2353 | 0.0304 | 0.0396 |
| 256 KiB | 0% | 0 | 205 | 0.0215 | 0.0268 | 0.0282 | 0.0339 |
| 256 KiB | 20% | 0 | 247 | 1.6157 | 1.9519 | 0.0457 | 0.0786 |
| 256 KiB | 20% | 1 | 247 | 1.6121 | 1.9322 | 0.0907 | 0.1353 |

- 单线程、Release、确定性合成字节，每组预热 50 帧后记录 200 帧，整组做 3 轮。每轮按排序后第 100、190 个样本取 p50、p95，表格按列取 3 轮中位数。
- 发送计时仅包含 `packetize_frame_with_pts`。接收计时包含遍历各片并调用 `push_shard`。丢片组固定跳过第 2 个数据片。每帧在计时后按字节核对，计时不含核对成本。
- 纠错率为配置比例，分块取整使分片数略有差异。丢片发生在发送计时之后，两种丢片条件下的发送差异包含机器波动。
- 不含真实编码、加密、套接字、渲染和显示器。没有锁定核心、频率或后台负载。比较改动前后要同机、同帧数据、同纠错率重新跑对照，不能把这里的数字当作远程操作延迟。

## 四、复核脚本

在仓库根目录的 PowerShell 7 中按需复制对应代码块。要求本机有 Rust MSVC 工具链、已缓存的锁定依赖和默认 `target` 目录。脚本使用 `--offline`，只在构建目录生成临时源文件与可执行文件。第一段仅创建本机回环 UDP、内存注册表及合成媒体数据。第二段只做内存计算。

<details>
<summary>复核五个场景，约数秒，首次编译另计</summary>

```powershell
$reviewDir = New-Item -Path 'target' -Name ('review-' + [guid]::NewGuid().ToString('N')) -ItemType Directory
$source = Join-Path $reviewDir.FullName 'review.rs'
$exe = Join-Path $reviewDir.FullName 'review.exe'
@'
mod transport {
    use prismadesk_net::{
        DeviceIdentity, HybridSessionTransport as T, InboundMediaEvent, SessionCipher,
    };
    use prismadesk_proto::{ControlMessage as C, TransportTier, VideoFeedback};
    use std::{
        sync::Arc,
        time::{Duration as D, Instant},
    };
    use tokio::{net::UdpSocket, time::timeout};
    fn keyframe(id: u32) -> C {
        C::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: id as _ })
    }
    fn id(event: InboundMediaEvent) -> u64 {
        if let InboundMediaEvent::Control(C::VideoFeedback(VideoFeedback::RequestKeyframe {
            track_id: v,
        })) = event
        {
            v as _
        } else {
            0
        }
    }
    async fn pair() -> (T, T, Arc<UdpSocket>, Arc<UdpSocket>) {
        let (a, b) = (DeviceIdentity::generate(), DeviceIdentity::generate());
        let s1 = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let s2 = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let l = T::new(
            s1.clone(),
            42,
            "a",
            Arc::new(SessionCipher::from_ecdh(&a, &b.public_bytes(), 42, true).unwrap()),
            1,
        );
        let r = T::new(
            s2.clone(),
            42,
            "b",
            Arc::new(SessionCipher::from_ecdh(&b, &a.public_bytes(), 42, false).unwrap()),
            1,
        );
        l.set_direct_peer(s2.local_addr().unwrap(), TransportTier::LanDirect);
        r.set_direct_peer(s1.local_addr().unwrap(), TransportTier::LanDirect);
        (l, r, s1, s2)
    }
    async fn fed() {
        let (l, r, s1, s2) = pair().await;
        let mut messages = Vec::new();
        for n in 1..=3 {
            l.send_control(&keyframe(n)).await.unwrap();
            let mut bytes = vec![0u8; 4096];
            let (len, addr) = s2.recv_from(&mut bytes).await.unwrap();
            bytes.truncate(len);
            messages.push((bytes, addr));
        }
        let mut out = vec![];
        for n in [2, 1, 3] {
            let (bytes, addr) = &messages[n - 1];
            if let Some(ev) = r.handle_raw_datagram(bytes, *addr).await.unwrap() {
                out.push(id(ev));
            }
            let mut ack = [0u8; 4096];
            let (len, addr) = s1.recv_from(&mut ack).await.unwrap();
            let _ = l.handle_raw_datagram(&ack[..len], addr).await.unwrap();
        }
        let tail = timeout(D::from_millis(20), r.recv_event())
            .await
            .ok()
            .map(|e| id(e.unwrap()));
        println!(
            "fed inputs [2,1,3] | delivered {:?} | pending sender {} | separate recv_event() returned {:?}",
            out,
            l.pending_reliable_control_count(),
            tail
        );
    }
    async fn busy() {
        let (l, r, _s1, s2) = pair().await;
        l.send_control(&keyframe(9)).await.unwrap();
        let mut dropped = [0; 4096];
        s2.recv_from(&mut dropped).await.unwrap();
        let start = Instant::now();
        let ping = tokio::spawn(async move {
            let mut t = tokio::time::interval(D::from_millis(10));
            for n in 0..50 {
                t.tick().await;
                r.send_control(&C::Ping { client_send_us: n })
                    .await
                    .unwrap();
            }
        });
        for _ in 0..50 {
            let _ = l.recv_event().await.unwrap();
        }
        ping.await.unwrap();
        let mut bytes = [0u8; 4096];
        println!(
            "first outgoing dropped | 50 incoming Ping over {:?} | retries visible {} | sender pending {}",
            start.elapsed(),
            s2.try_recv_from(&mut bytes).is_ok(),
            l.pending_reliable_control_count()
        );
        let quiet = Instant::now();
        let _ = timeout(D::from_millis(110), l.recv_event()).await;
        println!(
            "quiet interval {:?} | retry visible {}",
            quiet.elapsed(),
            s2.try_recv_from(&mut bytes).is_ok()
        );
    }
    pub fn run() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                timeout(D::from_secs(15), async {
                    for _ in 0..3 {
                        fed().await;
                        busy().await;
                    }
                })
                .await
                .unwrap()
            });
    }
}
mod identity {
    use prismadesk_host::{HostConfig, HostRuntime};
    use prismadesk_proto::{DeviceRole, NatType};
    use prismadesk_serverd::signaling::{PeerRegistry, RegisteredPeer};
    use prismadesk_wake_buddy::{BuddyConfig, WakeBuddy};
    fn register_pair(role: DeviceRole, make: fn() -> [u8; 32]) {
        let r = PeerRegistry::new(None);
        let (tx, _) = tokio::sync::mpsc::channel(5);
        let peer = |conn_id, pk| RegisteredPeer {
            conn_id,
            device_id: "test-unit".into(),
            device_name: "test-unit".into(),
            role: role.clone(),
            public_key_x25519: pk,
            observed_addr: "127.0.0.1:12345".parse().unwrap(),
            nat_type: NatType::OpenInternet,
            candidates: vec![],
            host_mac_addrs: vec![],
            last_heartbeat: std::time::Instant::now(),
            last_heartbeat_unix_ms: 1,
            tx: tx.clone(),
        };
        let original = make();
        let first = r.try_register(peer(1, original)).is_ok();
        r.unregister("test-unit", 1);
        let same = r.try_register(peer(2, original)).is_ok();
        r.unregister("test-unit", 2);
        let fresh = r.try_register(peer(3, make())).is_ok();
        println!("{role:?}: first={first} reused={same} reconstructed={fresh}");
    }
    pub fn run() {
        for _ in 0..3 {
            register_pair(DeviceRole::WindowsHost, || {
                HostRuntime::new(HostConfig::default())
                    .identity()
                    .public_bytes()
            });
            register_pair(DeviceRole::LanWakeBuddy, || {
                WakeBuddy::new(BuddyConfig::default()).public_key()
            });
        }
    }
}
mod media {
    use prismadesk_client_core::{MultiTrackVideoDemuxer, encode_format_tag};
    use prismadesk_host::{ClientCodecCaps, GpuCapabilityProfile, NvencSessionConfig};
    use prismadesk_net::FecVideoPacketizer;
    use prismadesk_proto::{ChromaFormat, EncodeQualityMode, VideoCodec};
    fn video(warm: u32, swap: bool, fec: u8) {
        let mut d = MultiTrackVideoDemuxer::new();
        let p = FecVideoPacketizer::new(fec);
        let tag = encode_format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444DualNv12);
        let mut delivered = 0;
        for n in 1..=warm + 1 {
            let packets = |sub| {
                p.packetize_frame_with_pts(
                    2,
                    sub,
                    n,
                    true,
                    false,
                    700,
                    tag,
                    n as u64 * 8000,
                    &vec![17 + sub; 4200],
                )
                .unwrap()
            };
            let mut a = packets(0);
            let b = packets(1);
            if swap && n == warm + 1 {
                let at = if fec == 0 { 1 } else { 2 };
                a.splice(at..at, b);
            } else {
                a.extend(b);
            }
            for s in a {
                for f in d
                    .push_shard(1000, 1800, s.header, s.payload)
                    .unwrap()
                    .frames
                {
                    assert_eq!(f.capture_pts_us, n as u64 * 8000);
                    assert_eq!(f.frame_id, n);
                    delivered += 1;
                }
            }
        }
        println!(
            "fec={fec} warmup={warm} interleave={swap} delivered={delivered}/{}",
            warm + 1
        );
    }
    pub fn run() {
        for fec in [0, 20] {
            for n in [0, 46, 47, 60] {
                for swap in [false, true] {
                    video(n, swap, fec)
                }
            }
        }
        for (hevc, dual) in [(true, true), (false, true), (false, false)] {
            let caps = ClientCodecCaps {
                supports_hevc_444_hw: hevc,
                supports_av1_444_hw: false,
                supports_dual_nv12_shader: dual,
                supports_hdr10: false,
                max_refresh_hz: 120,
            };
            let cfg = NvencSessionConfig::negotiate(
                &GpuCapabilityProfile::rtx_5070_ti(),
                &caps,
                EncodeQualityMode::HardwareLossless,
                1920,
                1080,
                60,
                70000,
            );
            println!(
                "client hevc444={hevc} dual={dual}: {:?} {:?} {:?} qp={:?} tuning={:?}",
                cfg.codec, cfg.chroma, cfg.quality_mode, cfg.const_qp, cfg.tuning_info
            );
        }
    }
}
fn main() {
    transport::run();
    identity::run();
    media::run();
}
'@ | Set-Content -LiteralPath $source -Encoding utf8NoBOM

$libs = 'tokio','prismadesk_proto','prismadesk_net','prismadesk_host','prismadesk_serverd','prismadesk_wake_buddy','prismadesk_client_core'
$artifacts = cargo build --offline --locked --lib -p prismadesk-client-core -p prismadesk-host -p prismadesk-serverd -p prismadesk-wake-buddy --message-format=json
if ($LASTEXITCODE -ne 0) { throw "Build failed" }
$flags = @()
foreach ($item in $artifacts) {
    $artifact = $item | ConvertFrom-Json
    if ($artifact.reason -eq 'compiler-artifact' -and $artifact.target.name -in $libs) {
        $rlib = $artifact.filenames | Where-Object { $_ -like '*.rlib' } | Select-Object -First 1
        if ($rlib) { $flags += @('--extern', "$($artifact.target.name)=$rlib") }
    }
}
rustc --edition 2024 $source -L dependency=target/debug/deps @flags -o $exe
if ($LASTEXITCODE -ne 0) { throw "Probe compilation failed" }
& $exe
if ($LASTEXITCODE -ne 0) { throw "Probe failed" }
```

</details>

<details>
<summary>重跑纠错分片基准，原始输出单位为纳秒</summary>

```powershell
$reviewDir = New-Item -Path 'target' -Name ('metrics-' + [guid]::NewGuid().ToString('N')) -ItemType Directory
$source = Join-Path $reviewDir.FullName 'measure.rs'
$exe = Join-Path $reviewDir.FullName 'measure.exe'
@'
use prismadesk_net::{FecFrameAssembler, FecVideoPacketizer};
use std::{hint::black_box, time::Instant};
fn quant(v: &mut [u128]) -> (u128, u128) {
    v.sort_unstable();
    (v[v.len() / 2 - 1], v[v.len() * 95 / 100 - 1])
}
fn sample(kib: usize, fec: u8, missing: bool) {
    let data: Vec<u8> = (0..kib * 1024)
        .map(|n| ((n * 73 + n / 19 + 13) % 256) as u8)
        .collect();
    let mut assembler = FecFrameAssembler::new(48);
    let pkt = FecVideoPacketizer::new(fec);
    let (mut tx, mut rx) = (vec![], vec![]);
    let mut np = 0;
    for fid in 1..=250 {
        let t = Instant::now();
        let shards = pkt
            .packetize_frame_with_pts(1, 0, fid, true, false, 100, 0, 100, black_box(&data))
            .unwrap();
        let t1 = t.elapsed().as_nanos();
        np = shards.len();
        let r = Instant::now();
        let mut f = None;
        for (ix, s) in shards.into_iter().enumerate() {
            if missing && ix == 1 {
                continue;
            }
            if let Some(b) = assembler.push_shard(s.header, s.payload).unwrap() {
                assert!(f.is_none());
                f = Some(b)
            }
        }
        let t2 = r.elapsed().as_nanos();
        assert_eq!(f.as_ref().unwrap().as_ref(), data.as_slice());
        if fid > 50 {
            tx.push(t1);
            rx.push(t2)
        }
    }
    println!(
        "{kib:3} KiB fec={fec:2} loss={} n={np:3} tx_ns(p50,p95)={:?} rx_ns(p50,p95)={:?}",
        missing as u8,
        quant(&mut tx),
        quant(&mut rx)
    );
}
fn main() {
    for round in 1..=3 {
        println!("round {round}");
        for size in [64, 256] {
            sample(size, 0, false);
            sample(size, 20, false);
            sample(size, 20, true);
        }
    }
}
'@ | Set-Content -LiteralPath $source -Encoding utf8NoBOM

cargo build --offline --release --locked -p prismadesk-net --lib
if ($LASTEXITCODE -ne 0) { throw "Build failed" }
rustc --edition 2024 $source -O -L dependency=target/release/deps --extern "prismadesk_net=target/release/libprismadesk_net.rlib" -o $exe
if ($LASTEXITCODE -ne 0) { throw "Benchmark compilation failed" }
& $exe
if ($LASTEXITCODE -ne 0) { throw "Benchmark failed" }
```

</details>

---

## 五、P0 / P1 离线收口复核记录（2026-12-28）

基于 `main`（起点 `69cd8fb`），本机 Windows x64、Rust / Cargo `1.97.0`。本轮完成全部 P0/P1 离线缺口收口与 CI 补齐，**未运行会操作真实桌面的套件，未变更系统显示/服务/音频/剪贴板设置**。

### 5.1 离线测试与 CI 覆盖汇总

- `cargo check --workspace --locked --all-targets`：**0 error、0 warning**（清理 `crates/desktop-client/src/host/session.rs` 测试代码 2 处编译告警）。
- `.\drivers\prismadesk-idd\scripts\test-driver.ps1`（F07 驱动纯离线 C++17 测试，已接入 `.github/workflows/ci.yml`）：**通过**（`Idle retries in 1000 ms: event loop=0`、`Synthetic handoff p50=1.80 µs / p95=4.40 µs`、`25 reconnects/stats/stop/restart passed`）。
- Rust 离线安全测试总计（已全部纳入 `.github/workflows/ci.yml`）：
  - `prismadesk-proto`（18）+ `prismadesk-net`（`--lib` 48 + `fec_packetize_compat` 3）：**69 通过 / 0 失败**
  - `prismadesk-serverd`（`--lib` 27 + `docs_consistency` 4 + `relay_forward` 7 + `signaling_flow` 12 + `stun_probe` 3 + `wake_flow` 7）：**60 通过 / 0 失败**
  - `prismadesk-wake-buddy`（全套含 `cli_docs`）：**33 通过 / 0 失败**
  - `prismadesk-client-core`（`--lib` 62 + `asymmetric_and_relay_roads` 10）：**72 通过 / 0 失败**
  - `prismadesk-host`（`--bin` 3 + `e02_quality_negotiation` 7 + `e10_codec_negotiation` 10 + 离线 `--lib` 白名单含 `e10_` 322）：**342 通过 / 0 失败**（含本轮修复独立宿主在等待旧端能力期间 `reject_application_capture()` 提前返回导致未清轨的 F05 缺陷）
  - `prismadesk-desktop`（`config::tests::` 16 + 命令行角色 1 + 离线安全模块白名单含 `e10_` 373）：**390 通过 / 0 失败**
  - **Rust 离线安全测试总计**：**966 通过 / 0 失败 / 0 忽略**

### 5.2 S03 纠错分片三轮复测（同机同轮 REF 基线 vs 当前实现）

使用与第三节相同的 Release、单线程、确定性合成字节（预热 50 帧 + 采样 200 帧 × 3 轮取各列中位数）在同一进程中对比 `19ca2ee` 原始基线（`REF`）与当前 `FecVideoPacketizer`（`CUR`）；发送堆分配次数与字节数通过独立 `CountingAlloc` 运行测得（不计入下方无插桩延迟）：

| 每帧负载 | 纠错 | 丢片 | 分片数 | REF 打包 p50 / p95 (ms) | CUR 打包 p50 / p95 (ms) | 打包 p95 降幅 | CUR 重组 p50 / p95 (ms) | 发送堆分配 REF → CUR（次 / 字节） |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| 64 KiB | 0% | 0 | 52 | 0.0038 / 0.0060 | 0.0018 / 0.0019 | -68.3% | 0.0051 / 0.0053 | 106 (138,896 B) → 53 (72,712 B) |
| 64 KiB | 20% | 0 | 63 | 0.2169 / 0.2622 | 0.1281 / 0.1738 | -33.7% | 0.0055 / 0.0116 | 118 (161,638 B) → 64 (86,814 B) |
| 64 KiB | 20% | 1 | 63 | 0.2176 / 0.3051 | 0.1283 / 0.1531 | -49.8% | 0.0286 / 0.0376 | 118 (161,638 B) → 64 (86,814 B) |
| 256 KiB | 0% | 0 | 205 | 0.0152 / 0.0297 | 0.0073 / 0.0107 | -64.0% | 0.0212 / 0.0278 | 413 (546,452 B) → 206 (282,178 B) |
| **256 KiB** | **20%** | **0** | **247** | **1.6425 / 2.0794** | **0.9588 / 1.1445** | **-45.0%** | **0.0267 / 0.0426** | **456 (632,120 B) → 248 (336,022 B)** |
| 256 KiB | 20% | 1 | 247 | 1.6331 / 2.0859 | 0.9587 / 1.1203 | -46.3% | 0.0739 / 0.1029 | 456 (632,120 B) → 248 (336,022 B) |

- 256 KiB、20% 纠错、0 丢片打包 p95 相对同轮基线降低 **45.0%**（相对 2026-12-17 记录基线 `1.9519 ms` 降低 **41.4%**），发送堆分配次数减少 **45.6%**、分配字节减少 **46.8%**；`fec_packetize_compat` 字节一致与单片恢复测试全通过并已加入 CI。

### 5.3 S04 加密回环端到端压测

`host::session::tests::s04_loopback_end_to_end_presentation_p95_within_20pct_and_zero_input_loss` 串联生产 `media_loop`、`TrackScheduler`、`HOST_VIDEO_QUEUE_LIMITS`、`run_egress_task`、E2EE ChaCha20-Poly1305 UDP 回环、`MultiTrackVideoDemuxer`、`MultiTrackSink`（生产 `bounded_decoder_queue`）与 `InputBatch → MediaCmd::Input → inject_input`：

- 正常基线（双轨健康）：健康轨呈现 `79` 帧，稳态间隔 p95 `31.741 ms`，全程 p95 `31.833 ms`，可靠输入送达 `120 / 120`。
- 注入故障（Display 0 延迟 30 ms + 持续失败触发隔离，客户端 Track 1 消费限速 45 ms/帧）：故障轨单独隔离，健康轨呈现 `78` 帧，稳态间隔 p95 `31.682 ms`（**-0.2%**）、全程 p95 `32.194 ms`（**+1.1%**，均 ≤ 20%），可靠输入送达 **`120 / 120`**（零漏发、严格有序）。

### 5.4 合并后的真机 / 隔离双机验收清单（剩余 16 张卡）

以下 16 张 P0/P1 卡的离线代码与断言已全部清零，后续只需在隔离测试机按 4 组场景集中验证即可全部结项：

1. **隔离 Windows 单/双机画质与编码组**（覆盖 `E02`、`E03`、`E10`、`F06`、`E05`）：NVENC 机验证 1px 红蓝字/细线图码流与空轮询关键帧恢复；非 NVENC 机验证独立宿主零合成码流；干净无 FFmpeg 且无 HEVC/AV1 机验证 H.264 首帧；同步验证光标失包、65 形状淘汰与主动隐藏。
2. **隔离 Windows 多屏 / IDD / 卫星窗组**（覆盖 `F04`、`E06`、`E08`、`F07`、`S04`）：物理双屏 + IDD 虚拟屏实测 60+144 Hz、负坐标、热拔插、菜单/快捷键切屏、卫星窗焦点与全屏细字无诊断条遮挡，退出后原有屏保留。
3. **隔离双机隐私、应用边界与剪贴板组**（覆盖 `E01`、`F05`、`F12`、`F02`）：实测幕布遮蔽/紧急退出/断连恢复、双测试图验证应用模式拒绝后无桌面泄露、文件清单不清空系统剪贴板、重启复用持久身份与平台 DPAPI/权限存储。
4. **双机音频与断网恢复组**（覆盖 `E04`、`E07`）：带时间码音源验证 60 s 延迟开声与 5 次静音重开后的音画差 p95（目标 ≤ 30 ms）及欠载；断网/复网验证 5 s 无首帧引导、手动/退避重连单会话且无旧输入回放。
