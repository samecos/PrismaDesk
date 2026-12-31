# PrismaDesk 自托管部署指南（无需 Tailscale）

本目录提供 **一键 Docker 部署** 所需的全部文件，让你在任意一台公网 VPS（1 核 512MB 即可）
上自建 PrismaDesk 的 **信令 / 双端口 STUN / 高吞吐中继** 服务，完全替代 Tailscale / DERP。

同时提供局域网 **冷启动唤醒助手（wake-buddy）** 的部署方式，用来在 Windows 主机断电关机时
远程开机。项目仓库：<https://github.com/samecos/PrismaDesk>，预编译二进制发布页：
<https://github.com/samecos/PrismaDesk/releases>。

---

## 1. 架构与端口

| 端口 | 协议 | 用途 | 是否必须 |
| --- | --- | --- | --- |
| `21116` | TCP | Signaling / Rendezvous（设备注册、同时打洞协调、唤醒编排） | 必须 |
| `21117` | UDP | STUN 主端口（探测 NAT 类型与公网映射地址） | 必须 |
| `21118` | UDP | STUN 副端口（与主端口配合测量 **对称 NAT 端口步长**） | 必须 |
| `21119` | UDP | 高吞吐 **零解密** UDP Relay（4K/120fps 4:4:4 媒体流热备/兜底） | 必须 |
| `8443` | TCP | TCP 回退 Relay（Compose 容器内外均监听/映射 8443，票据通告端口一致；裸机可改 443，代码历史名 `RelayTls443` / `tls443_endpoint`，**不是 TLS**） | 推荐 |

> **零知识中继**：Relay 只按 `session_id` 转发 **原始字节**，不持有媒体会话密钥，
> 无法直接解密已加密的视频、音频、输入或剪贴板内容（端到端 ChaCha20-Poly1305）。
> 但 TCP 回退封装本身是 **明文 TCP 长度前缀帧**（不是 TLS 握手），只是里面装的媒体载荷仍是端到端加密。

```
┌──────────────┐        TCP 21116         ┌───────────────────────────┐
│ 客户端 (Mac/  │ ───────────────────────► │      prismadesk-serverd    │
│ iPad/Windows) │ ◄─────────────────────── │  signaling + STUN + relay  │
└──────┬───────┘   PunchCoordinate 同步   └────────┬─────────┬────────┘
       │                                            │         │ UDP 21119 / TCP 443
       │  UDP 打洞成功 → 直连 P2P（零中继）           │         │
       │                                            │         │
       │              ┌─────────────────────────────┘         │
       │              ▼                                       ▼
       │      ┌───────────────┐                      ┌────────────────┐
       └─────►│ Windows 主机   │◄─── LAN 广播 WoL ───│ wake-buddy     │
              │ (host-win)     │                      │ (OpenWrt/NAS)  │
              └───────────────┘                      └────────────────┘
```

---

## 2. 一键部署 serverd（公网 VPS）

### 2.1 准备

- 一台拥有 **独立公网 IPv4** 的 VPS（推荐 1 vCPU / 1GB RAM / 10Mbps+；中继带宽按需）。
- 已安装 Docker 与 Docker Compose v2。
- 放行安全组 / 防火墙端口（见 2.4）。

### 2.2 启动

Docker Compose 使用 `deploy/Dockerfile` **从源码构建镜像**，因此需要先克隆完整源码仓库
（不能在只有预编译二进制的目录里直接跑 Compose）：

```bash
git clone https://github.com/samecos/PrismaDesk.git prismadesk && cd prismadesk

cp deploy/serverd.example.env deploy/serverd.env
# 编辑 deploy/serverd.env：
#   PRISMA_PUBLIC_IP=<你的 VPS 公网 IP>
#   PRISMA_CLUSTER_KEY=$(openssl rand -hex 32)

docker compose -f deploy/docker-compose.yml up -d --build
docker compose -f deploy/docker-compose.yml logs -f serverd
```

`PRISMA_CLUSTER_KEY` 请用 `openssl rand -hex 32` 生成一次并填入所有端；空白或纯空白字符串会被
`serverd` 直接拒绝启动（避免 `PRISMA_CLUSTER_KEY=""` 误开成半加密状态）。不使用 Docker 且运行在
x86_64 Linux 上时，也可直接从 Releases 下载 `PrismaDesk-v0.1.0-serverd-linux-x86_64-musl.tar.gz`
（静态链接；解压后进入顶层的 `PrismaDesk-v0.1.0-serverd-linux-x86_64-musl/` 目录即可看到 `prismadesk-serverd`
二进制与 `serverd.example.env`）。

启动成功后日志会打印：

```
prismadesk-serverd ready (Ctrl+C to stop)
signaling=0.0.0.0:21116 stun_primary=0.0.0.0:21117 stun_secondary=0.0.0.0:21118
relay_udp=0.0.0.0:21119 relay_tcp=Some(0.0.0.0:8443) advertised_relay=203.0.113.10:21119
```

健康检查读取 `/var/lib/prismadesk/status.json`（每 10 秒刷新一次的 JSON 快照）：

```bash
docker compose -f deploy/docker-compose.yml ps
docker exec prismadesk-serverd cat /var/lib/prismadesk/status.json
```

### 2.3 不使用 Docker（裸机）

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --release -p prismadesk-serverd

PRISMA_PUBLIC_IP=203.0.113.10 \
PRISMA_CLUSTER_KEY="$(openssl rand -hex 32)" \
./target/release/prismadesk-serverd --relay-tcp-bind 0.0.0.0:443
```

> 若以非 root 运行且需要监听 443：
> `sudo setcap 'cap_net_bind_service=+ep' ./target/release/prismadesk-serverd`

### 2.4 防火墙 / 云安全组

```bash
# UFW
sudo ufw allow 21116/tcp
sudo ufw allow 21117/udp
sudo ufw allow 21118/udp
sudo ufw allow 21119/udp
sudo ufw allow 8443/tcp
```

云厂商安全组同理：**21116/tcp、21117/udp、21118/udp、21119/udp、8443/tcp**。
**不要** 放行其他端口，也**不要** 对 21116 之外的端口做 NAT 端口转发。

> **信令端口来源限制（公网强烈建议）**：v0.1.0 的 `serverd` 在配置了 `PRISMA_CLUSTER_KEY` 时会在
> 收到首 4 字节头部就拒绝明文信令帧（避免未认证方先塞入最大 4 MiB 载荷消耗内存），但 **尚未内置完整的
> 按 IP 并发连接数 / 新连接速率限制**。如果只有你自己的固定公网 IP / 出口网段需要接入，请在云安全组把
> `21116/tcp` 来源限制为可信网段；需要对外开放时，建议在 VPS 上用 `nftables` / `iptables` 的
> `connlimit` / `recent` 限制单 IP 并发连接与建连速率。

### 2.5 UDP 缓冲区调优（中继高码率必做）

```bash
sudo tee /etc/sysctl.d/99-prismadesk.conf >/dev/null <<'EOF'
net.core.rmem_max = 16777216
net.core.wmem_max = 16777216
net.core.rmem_default = 4194304
net.core.wmem_default = 4194304
EOF
sudo sysctl --system
```

`docker-compose.yml` 已通过 `ulimits` 放宽文件描述符上限；`net.core.*` 需要在 **宿主机**
上设置（容器内直接设置 `net.core.rmem_max` 在部分内核上会报错）。

---

## 3. 客户端 / Windows 主机配置

下面这段 JSON 是网络层线协议结构 **`ServerClusterConfig`**（`proto/src/signaling_power.rs`）的序列化格式，
供 `client-core` / 嵌入式调用方使用；它 **不是** 桌面端 `client.json` 或独立宿主 `host.json` 的磁盘格式
（`tls443_endpoint` 字段名为历史命名，TCP 回退封装不是 TLS）：

```jsonc
{
  "signaling_endpoint": "203.0.113.10:21116",
  "stun_primary":      "203.0.113.10:21117",
  "stun_secondary":    "203.0.113.10:21118",
  "relay_nodes": [
    {
      "region_name":    "self-vps",
      "udp_endpoint":   "203.0.113.10:21119",
      "tls443_endpoint": "203.0.113.10:8443"
    }
  ],
  "cluster_access_key": "与 serverd 的 PRISMA_CLUSTER_KEY 一致"
}
```

- 只要 `serverd` 开启了 `--relay-tcp-bind`（Docker Compose 默认 `0.0.0.0:8443`），中继票据就会自动
  携带 `tcp_public_addr`（票据字段 `relay_tls_addr`），客户端在 UDP 被封（`UdpBlocked`）或直连与
  UDP 中继均失败时自动回退 TCP 中继。`tls443_endpoint` 仅在票据未携带该地址时作为客户端侧兜底。

映射到各程序的实际配置方式：

1. **桌面端 `prismadesk-desktop`**：在「设置」页填写，或直接改 `client.json` 中的 `server` 对象
   （`ServerSettings`，字段是 `signaling`、`stun_primary`、`stun_secondary`、`relay_udp`、`cluster_key`）。
   空白的 `stun_primary` / `stun_secondary` / `relay_udp` 会按信令主机自动补默认端口 `21117` / `21118` / `21119`；
   桌面端据此生成单个 UDP 中继条目（`tls443_endpoint` 为 `null`，依赖票据里的 `relay_tls_addr` 走 TCP 回退）。
   Windows 上 `password` 与 `server.cluster_key` 在 `client.json` 中以机器范围 DPAPI（`dpapi:v1:`）加密保存；
   macOS/Linux 为明文 JSON（文件权限 `0600`）。
2. **独立 Windows 宿主 `prismadesk-host.exe`**：`host.json` 对应字段是 `server_addr`、`stun_primary`、
   `stun_secondary`、`device_id`、`cluster_key`、`access_password`、`default_quality`。推荐用脚本写入
   （集群密钥与访问密码只写进 ACL 保护的 `host.json`，不进计划任务命令行；不传 `-AccessPassword` 时默认
   保留已有密码或生成 20 位随机密码并打印一次，默认拒绝无密码启动）：

   ```powershell
   .\scripts\install-windows-host.ps1 `
     -SignalingServer "203.0.113.10:21116" `
     -StunPrimary "203.0.113.10:21117" `
     -StunSecondary "203.0.113.10:21118" `
     -ClusterKey "<与 serverd 一致的 PRISMA_CLUSTER_KEY>" `
     -AccessPassword "<该宿主独立的访问密码>" `
     -DefaultQuality lossless -RegisterService
   ```

连接流程：

1. 客户端 / 主机向 `:21116` 注册并周期心跳；
2. 客户端发 `ConnectRequest`；
3. serverd **同一毫秒** 向双方下发 `PunchCoordinate`（含 `session_id`、`punch_token`、
   对方公钥 / NAT 类型 / 候选地址，以及可选的 **Relay 热备票据**）；
4. 双方同时向对方候选地址（含对称 NAT 步长预测端口）发射打洞探测；
5. 打洞失败时立即使用 Relay 票据（Tier 4）传输，打洞成功后 **零丢包热切换** 到 P2P。

> **注意桌面 GUI 的唤醒入口边界**：下面 3 种冷启动策略的协议与后端已在内核实现，但
> `prismadesk-desktop` GUI 在 v0.1.0 **尚未提供唤醒按钮或调用 `WakeClient`**（会话栏只有
> `Ctrl+Alt+Del` 和「锁定受控机」；`Shutdown`/`Reboot` 等命令虽在 Windows 执行器中存在，桌面 GUI 也没有按钮）。
> 触发 `WakeHostRequest` 编排目前可通过 `client-core` `WakeClient`（Rust API / C FFI
> `prismadesk_client_trigger_wake_json`，供 Flutter 界面等调用）或直接在局域网机器上执行
> `prismadesk-wake-buddy wol` / `webhook` CLI 完成。

---

## 4. 冷启动远程开机（3 种策略）

Windows 主机处于 **关机 / 断电** 状态时，客户端会收到 `PeerOffline`（附带当前在线的
wake-buddy 列表），随后可发起 `WakeHostRequest`，按顺序尝试以下方法（触发方式见上一节的 GUI 边界说明）。

### 策略 1：局域网 wake-buddy（推荐，零公网暴露）

在 **同一局域网** 的常开设备（OpenWrt 路由器 / NAS / 树莓派 / 家庭服务器）上运行
`prismadesk-wake-buddy`：

- **x86_64 设备**（OpenWrt x86_64 软路由、x86 NAS、Linux x86_64）：可直接从 GitHub Releases 下载
  `PrismaDesk-v0.1.0-wake-buddy-linux-x86_64-musl.tar.gz`（静态 musl 链接，不依赖系统 glibc）。解压后进入
  顶层的 `PrismaDesk-v0.1.0-wake-buddy-linux-x86_64-musl/` 目录，把里面的 `prismadesk-wake-buddy`
  上传到目标机的 `/usr/bin/prismadesk-wake-buddy`；该目录内也附带 `wake-buddy.example.env`、
  `prismadesk-wake-buddy.service`（systemd unit）、`prismadesk-wake-buddy.init`（OpenWrt init 脚本）
  以及 `README.md` 和 `LICENSE`（若直接用包内脚本，上传到 `/etc/init.d/prismadesk-wake-buddy` 时请改名为
  `prismadesk-wake-buddy`）。
- **ARM / MIPS 等设备**（如 ARM 树莓派、ARM/MIPS OpenWrt 路由器）：v0.1.0 未预编译对应架构二进制，
  需交叉编译（`cargo build --release --target <目标三元组> -p prismadesk-wake-buddy`）或用 Docker buildx
  构建对应架构镜像（`docker buildx build --platform linux/arm64 -f deploy/Dockerfile --target wake-buddy ...`），
  再把二进制传到设备上。

```bash
cargo build --release -p prismadesk-wake-buddy
scp target/release/prismadesk-wake-buddy root@192.168.1.1:/usr/bin/
```

**OpenWrt（procd）：**

```bash
scp deploy/openwrt/prismadesk-wake-buddy.init root@192.168.1.1:/etc/init.d/prismadesk-wake-buddy
ssh root@192.168.1.1 '
  cat > /etc/prismadesk.env <<EOF
PRISMA_SERVER=203.0.113.10:21116
PRISMA_BUDDY_ID=openwrt-buddy
PRISMA_CLUSTER_KEY=<与 serverd 一致>
EOF
  chmod 0755 /usr/bin/prismadesk-wake-buddy
  chmod +x /etc/init.d/prismadesk-wake-buddy
  echo "/etc/prismadesk.env" >> /etc/sysupgrade.conf
  echo "/etc/prismadesk/identity" >> /etc/sysupgrade.conf
  /etc/init.d/prismadesk-wake-buddy enable
  /etc/init.d/prismadesk-wake-buddy start'
```

- **身份持久化**：更新后的 init 脚本默认把节点身份密钥写到 `/etc/prismadesk/identity`
  （即 `PRISMADESK_IDENTITY_DIR=/etc/prismadesk/identity`），重启后不丢密钥。上面已把它和
  `/etc/prismadesk.env` 加入 `/etc/sysupgrade.conf`，使刷机升级（保留配置）后仍能保留；也可在 LuCI
  「系统 → 备份与闪存固件 → 自定义备份文件列表」中确认这两项。若改动或丢失身份目录，重启换钥会触发
  `serverd` 的设备钉扎拒绝（默认 30 天），需按 §5.4 执行 `release-pin`。
- **可选 `PRISMA_PROBE_TARGET`（不要默认写 `21116`）**：如需唤醒后探测局域网 TCP 服务连通性，在
  `/etc/prismadesk.env` 里另加一行 `PRISMA_PROBE_TARGET=192.168.1.10:3389`（指向被唤醒机上 **已在监听的
  TCP 服务**，例如开启远程桌面后的 `3389`）。**不要** 写 `192.168.1.10:21116`（公网 `serverd` 的 `21116`
  在家庭 LAN 内网 IP 上并没有监听者）或 UDP 直连端口 `21121`（它是 UDP 端口，TCP 连接探测打不通）；
  一旦配置了该探测而超时未连通，wake-buddy 会上报终态 `Failed` 并取消本次唤醒的 `HostServiceOnline` 跟踪。
- **可选参数不要传空串**：更新后的 init 脚本只对非空可选参数（`PRISMA_CLUSTER_KEY`、`PRISMA_PROBE_TARGET`、
  `PRISMA_WOL_SOURCE_PORT`）注入环境变量。手动改脚本或裸跑时请注意
  `PRISMA_WOL_SOURCE_PORT=""` 这类空串会让 clap 解析 `u16` 失败导致进程直接退出（不用指定源端口时留空变量、不要写 `KEY=`）。
  另外若服务端开启了集群密钥，`/etc/prismadesk.env` 里的 `PRISMA_CLUSTER_KEY` 也不能为空（空值不会被注入，等同于不携带密钥连接，会连不上加密集群）。

**NAS / 树莓派 / Linux（systemd）：**

```bash
sudo install -m 0755 target/release/prismadesk-wake-buddy /usr/local/bin/
sudo mkdir -p /etc/prismadesk
sudo cp deploy/wake-buddy.example.env /etc/prismadesk/wake-buddy.env   # 按需修改
sudo cp deploy/systemd/prismadesk-wake-buddy.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now prismadesk-wake-buddy
```

- 仓库的 systemd unit 使用 `DynamicUser=yes`（无固定系统用户）配合 `StateDirectory=prismadesk-wake-buddy`：
  systemd 会自动创建并授权 `/var/lib/prismadesk-wake-buddy`，即使设了 `ProtectSystem=strict` 该目录仍可写。
  unit 内默认 `Environment=PRISMADESK_IDENTITY_DIR=/var/lib/prismadesk-wake-buddy/identity`，身份密钥持久保存在这里。
- **覆盖优先级提醒**：`EnvironmentFile=-/etc/prismadesk/wake-buddy.env` 中的同名变量会 **覆盖**
  unit 里的 `Environment=`。如果你在 `wake-buddy.env` 中把 `PRISMADESK_IDENTITY_DIR` 改到别的路径（如
  `/etc/prismadesk/identity`），必须同时在 unit 的 `[Service]` 中加 `ReadWritePaths=<该路径>`（或 systemd drop-in）
  放行写权限并预先 `chown` / 确认可写，否则 `ProtectSystem=strict` 会让它写入失败。最省心的做法是保持默认路径。

**Windows 主机侧前置条件：**

1. 设备管理器 → 网卡 → 电源管理 → 勾选「允许此设备唤醒计算机」+「只允许幻数据包唤醒计算机」；
2. BIOS/UEFI 开启 **Wake on LAN / PCIe 唤醒**（若用 `install-windows-host.ps1` 脚本默认 `-EnableWol $true` 也会配置网卡并关闭快速启动）；
3. 记录主机 MAC 与广播地址（如 `192.168.1.255:9`）；
4. **唤醒请求里的 buddy 设备号对齐**：客户端唤醒计划 `WakeHostPlan` 中 `WakeMethod::LanWakeBuddy { buddy_device_id, ... }`
   的 `buddy_device_id` 字段必须等于 wake-buddy 启动时的 `daemon --device-id`（即环境变量 `PRISMA_BUDDY_ID`，例如上面的 `openwrt-buddy`）。
   Windows 主机的 `HostConfig` 和桌面 `client.json` 里 **都没有** `buddy_device_id` 配置项；唤醒计划由 `client-core`
   的 `WakeClient`（Rust API 或 C FFI `prismadesk_client_trigger_wake_json`）构造并发出，桌面 GUI v0.1.0 尚未接入该入口。
   本地直接运行 `prismadesk-wake-buddy wol` / `webhook` 子命令不依赖 `buddy_device_id`，可独立使用。

唤醒时 wake-buddy / serverd 的实际行为：

- wake-buddy 发送 **102 字节** IEEE 802.3 Magic Packet（多发以对抗局域网丢包），并向 serverd 上报 **`MagicPacketSent`**（非终态进度）；
- **未配置 `PRISMA_PROBE_TARGET`**：wake-buddy 上报 `MagicPacketSent` 后不主动探测端口。之后被唤醒主机真正启动并以 `WindowsHost` 角色向 `serverd` 完成注册时，`serverd` 会向 **仍处于连接状态且存在 pending wake** 的请求方推送 `HostServiceOnline`；
- **配置了 `PRISMA_PROBE_TARGET`**：wake-buddy 轮询该 TCP 端口，连通后上报 `LanPingResponding`（非终态），主机向 `serverd` 注册后由 `serverd` 推送 `HostServiceOnline`；若探测超时仍未连通，则上报 **终态 `Failed`**，并取消该次唤醒后续的 `HostServiceOnline` 跟踪；
- **`WakeClient` 监听时间窗限制**：`WakeClient`（C FFI / Flutter 唤醒步骤器）在临时注册的 `{requester_id}-wake` 连接上只监听 `server_listen_secs`（默认约 **6 秒**，钳制在 `1..=30` 秒）等待进度更新，到点就断开该临时连接。较慢的冷启动（机械硬盘/POST 超过十几秒）往往在该窗口结束后才上线，因此调用方可能收不到后来的 `HostServiceOnline` 推送——**这不影响主机本身继续开机和随后正常建立远程桌面连接**，可在稍后刷新设备在线状态确认。

### 策略 2：WAN 直连 WoL（需要路由器端口转发 + 静态 ARP）

在路由器上：

1. 为 Windows 主机绑定 **静态 ARP**（DHCP 静态分配 + `ip neigh replace`）；
2. 将 UDP `9` 端口转发到主机 IP（部分路由器需关闭「阻止广播转发」限制）。

随后 serverd 会 **自己** 解析 `ddns_host:port` 并直接向外发送 Magic Packet
（`WakeMethod::WanDirectWol`），无需 wake-buddy。

### 策略 3：智能插座 / HomeAssistant / BMC Webhook

**本地执行方式（凭据不出本机/局域网，不经过 VPS）**：直接在 **局域网内** 的常开设备上手动执行下面命令：

```bash
# HomeAssistant
prismadesk-wake-buddy webhook \
  --provider home-assistant \
  --url http://homeassistant.local:8123 \
  --entity switch.prismadesk_pc \
  --bearer <LONG_LIVED_TOKEN>

# MQTT HTTP 桥
prismadesk-wake-buddy webhook \
  --provider mqtt-bridge \
  --url http://mqtt.local:8080/publish \
  --entity home/office/pc/power

# 通用 JSON POST
prismadesk-wake-buddy webhook \
  --provider generic --url http://plug.local/on --entity plug-1

# 强制断电重启（救活死机 / 蓝屏主机，需 BIOS 开启 "Restore on AC Power Loss"）
prismadesk-wake-buddy webhook \
  --provider home-assistant --url http://ha.local:8123 \
  --entity switch.pc --bearer <TOKEN> --power-cycle --cycle-delay-secs 5
```

> **委托路径与本地路径的区别（重要）**：如果是通过 `WakeMethod::SmartPlugWebhook` 委托 `serverd` 唤醒，
> `endpoint_url` 和 `bearer_token` 会从控制器经公网 VPS 上的 `serverd` 内存转发给在线的 `wake-buddy`
> （不落盘、不写日志，但仍会在 VPS 内存里经手），详见 §5.5 第 6 条。若要求 HomeAssistant token 绝不接触 VPS，
> 只用上面的本机 CLI 方式。
>
> **HTTP 客户端限制**：`wake-buddy` 的 HTTP 客户端是 **零依赖** 实现，只支持明文 `http://`；纯 HTTPS 端点请
> 在局域网内加一层反向代理，或使用 HomeAssistant / MQTT 的 HTTP 桥。因为请求是局域网明文 HTTP，
> 请求头里的 `--bearer` token 对同局域网能抓包的人也是可见的，请放在可信局域网内使用。

单次手动唤醒（不依赖 serverd）：

```bash
prismadesk-wake-buddy wol --mac AA:BB:CC:DD:EE:FF --target 255.255.255.255:9
# 某些路由器只转发源端口为 9 的 WoL 包：
prismadesk-wake-buddy wol --mac AA:BB:CC:DD:EE:FF --target 192.168.1.255:9 --source-port 9
```

---

## 5. 运维与排障

### 5.1 常用命令

```bash
docker compose -f deploy/docker-compose.yml ps
docker compose -f deploy/docker-compose.yml logs -f serverd
docker compose -f deploy/docker-compose.yml restart serverd
docker compose -f deploy/docker-compose.yml down            # 停止（保留数据卷）
```

### 5.2 状态快照

```json
{
  "signaling_addr": "0.0.0.0:21116",
  "stun_primary_addr": "0.0.0.0:21117",
  "stun_secondary_addr": "0.0.0.0:21118",
  "relay_udp_addr": "0.0.0.0:21119",
  "relay_tcp_addr": "0.0.0.0:8443",
  "advertised_relay_udp_addr": "203.0.113.10:21119",
  "online_devices": 2,
  "online_wake_buddies": ["openwrt-buddy"],
  "relay_sessions": 1,
  "relay_packets_forwarded": 184523,
  "relay_bytes_forwarded": 210934812,
  "pending_wakes": 0,
  "uptime_secs": 86400
}
```

### 5.3 常见问题

| 现象 | 原因 / 处理 |
| --- | --- |
| 客户端探测结果为 `UdpBlocked` | 云安全组/防火墙未放行 `21117/udp` 与 `21118/udp`，或 VPS 运营商屏蔽 UDP |
| 全部流量都走中继 | 双方都是对称 NAT / UDP 被封；属预期行为，可用 `--relay-tcp-bind` 走 TCP 回退中继兜底 |
| 连接提示 `invalid cluster access key` | 客户端 `cluster_access_key` / `cluster_key` / `--cluster-key` 与 `PRISMA_CLUSTER_KEY` 不一致 |
| `device_id already registered by another identity key` | 同一设备号以新身份密钥注册，撞上 `serverd` 内存里旧钉扎；按 §5.4 核实归属后用 `release-pin` 释放 |
| `serverd` 启动报集群密钥为空/空白错误 | `PRISMA_CLUSTER_KEY` 被设成了 `""` 或纯空格；改成 `openssl rand -hex 32` 生成的非空强密钥，或真正删掉该变量（不推荐用于公网） |
| `release-pin` 报错 `pin release requires a loopback address...` 或未被确认 | `--server` 必须指向回环地址（默认 `127.0.0.1:21116`）且在 serverd 本机/容器内执行；`PRISMA_CLUSTER_KEY` 环境变量需非空且与运行中的 serverd 一致；开放集群禁用 `release-pin` |
| 主机显示离线但实际在线 | 心跳间隔大于 `PRISMA_HEARTBEAT_TIMEOUT_SECS`，或中间设备掐断长连接 |
| `PeerOffline` 但唤醒失败 | wake-buddy 未启动 / 唤醒计划里的 `buddy_device_id` 与 wake-buddy `--device-id` 不一致 / 网卡未开启 WoL / 跨网段未广播 / `PRISMA_PROBE_TARGET` 配错导致超时判 `Failed` |
| 唤醒后没收到 `HostServiceOnline` | 请求方在唤醒上线前已断开；或使用 `WakeClient` 时 6 秒默认监听窗口已过（见策略 1 说明），稍等后直接连接即可 |
| 酒店 Wi-Fi 能连但无画面 | 确认 `serverd` 已开启 `--relay-tcp-bind`（Compose 默认 `0.0.0.0:8443`）且放行 `8443/tcp`：中继票据会自动带 `relay_tls_addr`，客户端在 UDP 被封或直连/UDP 中继失败时自动回退 TCP 中继；只有票据不带 TCP 地址时才需手动在 `ServerClusterConfig` 设 `tls443_endpoint: "VPS:8443"`（**不是 TLS**） |
| 桌面 GUI 找不到「唤醒」「关机/重启」按钮 | v0.1.0 桌面 GUI 未接入这些按钮（只有 `Ctrl+Alt+Del` 和「锁定受控机」）；唤醒用 `WakeClient` API/FFI 或 `prismadesk-wake-buddy` CLI |
| 独立宿主启动提示要求密码 / `-AllowPasswordless` 与 `-AccessPassword` 冲突 | `prismadesk-host` 默认拒绝无密码启动：传 `--password` / `install-windows-host.ps1 -AccessPassword` 设置密码，或显式 `-AllowPasswordless`（CLI 对应 `--no-password`）才允许免密；两个密码参数不可同时传 |
| Docker 内无法绑定 443 | **只有 `serverd` 镜像**做了 `setcap cap_net_bind_service=+ep`（`wake-buddy` 镜像没有）；Compose 默认内外都是 8443 用不到特权端口，若手动把 `PRISMA_RELAY_TCP_BIND` 改为 `:443` 请保留该 capability（自行构建裸机二进制需 `sudo setcap 'cap_net_bind_service=+ep' ./prismadesk-serverd`） |

### 5.4 设备身份钉扎与 `release-pin`（身份轮换 / 换钥恢复）

- **为什么会撞钉扎**：`serverd` 在 **内存** 中把已注册设备的 `device_id` 钉扎到其首次注册的 X25519 身份公钥上，
  离线/钉扎记录默认保留 `PRISMA_OFFLINE_TTL_SECS`（默认 `2592000` 秒 = **30 天**；`serverd` 重启会清空内存钉扎）。
  在旧钉扎仍存活期间，同一 `device_id` 换了新的 `identity_secret` 再注册会被拒绝，报
  `device_id already registered by another identity key`。常见诱因：删除/丢失了身份目录、
  `PRISMADESK_IDENTITY_DIR` 指向非持久目录（如容器未挂卷、临时目录、systemd `DynamicUser` 未配 `StateDirectory`）导致重启后重建密钥，或手动执行了 `--rotate-identity`。
- **`release-pin` 的作用范围**：它 **只释放 `serverd` 上的注册钉扎**，不会改任何磁盘密钥文件，也 **不会清除主控端保存的
  主机公钥 TOFU 钉扎（`manual_peers[].pinned_host_pubkey`）**。如果变更的是 **被控主机** 的身份密钥，且主控端之前已经钉扎了该主机公钥，
  还需要在主控桌面端「设备」页找到该手动设备并点击 **「重置主机公钥钉扎」** 清除本地钉扎后再重连（唤醒节点 `wake-buddy` 的身份变更不涉及主机的 `pinned_host_pubkey`）。
- **约束（务必满足）**：
  1. 必须在 **运行 `serverd` 的那台机器 / 容器内** 执行，`--server` 只能是回环地址（默认 `127.0.0.1:21116`）；
  2. 环境变量 `PRISMA_CLUSTER_KEY` 必须非空且与正在运行的 `serverd` 一致——`release-pin` 只从环境变量 `PRISMA_CLUSTER_KEY` 读取密钥（不接受 `--cluster-key` 命令行参数）；
  3. 开放集群（未设 `cluster_key` 的 `serverd`）**完全禁用** `release-pin`。

- **Docker Compose 部署**：容器名是 `prismadesk-serverd`，二进制位于 `/usr/local/bin/prismadesk-serverd`，
  Compose 已通过 `env_file` 把 `PRISMA_CLUSTER_KEY` 注入容器环境，`docker exec` 会继承该环境变量，因此直接执行：

  ```bash
  # 先停掉占用该设备号的旧实例（按你实际的停服方式操作）
  docker exec prismadesk-serverd /usr/local/bin/prismadesk-serverd release-pin --device-id '<设备号>'
  ```

  （`/usr/local/bin` 在容器默认 `PATH` 内，写成 `docker exec prismadesk-serverd prismadesk-serverd release-pin --device-id '<设备号>'` 也可以。）

- **裸机 / systemd 部署**（按实际二进制安装路径调整；若用 systemd `EnvironmentFile` 管理密钥，需先 `set -a; . /path/to/serverd.env; set +a` 导入环境）：

  ```bash
  PRISMA_CLUSTER_KEY='<与 serverd 一致的密钥>' /usr/local/bin/prismadesk-serverd release-pin --device-id '<设备号>' --server 127.0.0.1:21116
  ```

- **标准操作顺序**：① 核实该设备号归属 → ② 停止旧实例（避免旧进程仍占用在线连接）→ ③ 执行上面的 `release-pin` → ④ 立即启动/重启你真正要用的目标设备完成重新绑定。
  注意 `prismadesk-wake-buddy` 的 `--rotate-identity` **只轮换本地身份密钥并打印操作指引、不发起注册**；除非你有意更换本地密钥，否则不要在日常重启时加它（加过一次后，后续重启务必去掉，否则又会生成另一把新密钥）。

### 5.5 安全建议

1. **务必设置强随机 `PRISMA_CLUSTER_KEY`**（`openssl rand -hex 32` 生成一次，所有端共用同一个值；切勿填示例占位串，也不要每个节点各生成一次）。
   - **不设它的后果远不止「被白嫖中继带宽」**：开放集群里信令帧 **不加密**（暴露 IP、设备号等元数据，且任何能访问 `21116/tcp` 的人都可向你的主机发起连接请求——是否能进桌面还取决于宿主自己的访问密码，但若宿主是弱密码或免密就会直接暴露）；任何人均可注册任意未占用的 `device_id`（受内存钉扎表约束）、消耗信令与中继带宽、触发 `WanDirectWol` 让 VPS 向外发送 UDP WoL 包；同时开放集群上 `serverd` 还会禁用 `release-pin`（并且非回环 `WakeHostRequest` 一律要求加密信令 + 非空 `cluster_key`，开放集群的远程唤醒请求也会被拒）。
   - **永远不要写 `PRISMA_CLUSTER_KEY=""` 或全空格**：v0.1.0 会在启动时直接报错拒绝这种空白配置（防止误以为开了加密、实际处于不一致状态）。
2. **`cluster_key` 是整套部署共享的单一对称 PSK，不是按设备/多租户划分的账号体系**：同一集群里的每个控制器、宿主和 `wake-buddy daemon` 都持有这把密钥；任何持有者都可以注册 `DeviceRole::LanWakeBuddy`、向其它设备发 `ConnectRequest` 或 `WakeHostRequest`（包括委托智能插座 Webhook）。因此 **`cluster_key` 只能分享给完全可信的设备**，不能当作「只给某台机器用的独立密码」分发。
3. **端到端加密与 TOFU 钉扎的边界**：视频、音频、输入、剪贴板载荷在端到端层用 X25519 + HKDF-SHA256 + ChaCha20-Poly1305 加密，中继不会直接看到载荷明文。但要注意：
   - 跨网集群会话密钥当前由双方 **长期身份密钥 ECDH + `session_id` 派生**，没有临时密钥的前向保密（PFS）：若某设备长期 `identity_secret` 泄露且对端未钉扎它的公钥，历史抓包存在被解密的理论风险。
   - `serverd` 负责在对等双方之间转发 `peer_pubkey`：**已固定 `pinned_host_pubkey`（「设备」页主机公钥钉扎）的对端能拒绝被替换的公钥**；而 **尚未钉扎的首次连接，在 `serverd` 被攻陷时可能遭遇公钥替换中间人**。因此首次跨网连接请核对并固定主机公钥钉扎。
   - 局域网直连（`Route::Lan` / `lan:IP:PORT`）使用临时 X25519 握手（防被动嗅探）但 **不做持久钉扎**，不能抵御不可信 Wi-Fi 下的 ARP 欺骗/主动中间人。
4. **端口最小暴露与抗 DoS 边界**：只开放上文 5 个端口（UDP `21119` 与中继 TCP `8443` 按实际启用情况放行），SSH 仅密钥登录。即使配置了 `cluster_key`（首 4 字节即拒绝非加密信令帧只是部分缓解），v0.1.0 `serverd` TCP `21116` 仍 **缺少完整的按 IP 并发连接数 / 建连速率限制**——公网部署尽量在云安全组限制 TCP `21116` 来源 IP，或用 `nftables`/`iptables` `connlimit`/`recent` 做四层限流。设备身份钉扎只存内存（默认 30 天 TTL），`serverd` 重启即清空。
5. **定期轮换 `PRISMA_CLUSTER_KEY`**：需同步更新所有客户端（`server.cluster_key` / 设置页）、独立宿主 `host.json`（重跑脚本 `-ClusterKey`）与 `wake-buddy` 的环境变量，并重启相关服务；轮换集群密钥本身不改变各端身份密钥，一般不需要 `release-pin`（但若同时轮换了某台设备的身份密钥，则需按 §5.4 处理）。
6. **智能插座 / HomeAssistant 凭据是否会经过 VPS——取决于执行路径**：
   - **本地执行路径（token 不经过 VPS）**：在局域网机器上直接运行 `prismadesk-wake-buddy webhook ...` 子命令，或由 `WakeClient` 在本地直接执行 webhook 尝试。注意 `WakeClient` 的逻辑是 **先在控制器本地尝试执行 SmartPlug Webhook，只有本地执行失败**、且 `ServerClusterConfig` 同时配置了非空 `signaling_endpoint` 与非空 `cluster_access_key`（确保携带 token 的信令帧加密）时，才把失败的那条 webhook **委托** 给在线的 `wake-buddy` 经 `serverd` 执行；未设 `cluster_key` 的开放集群不会走 `WakeClient` 的 webhook 委托。
   - **委托路径（token 会在 VPS 内存中经手）**：一旦进入上述委托分支（或直接构造 `WakeHostRequest` 发出 `WakeMethod::SmartPlugWebhook`），`endpoint_url` 和 `bearer_token` 随请求到达 `serverd`；`serverd` 在内存中解密后再用 `cluster_key` 重新加密成 `BuddyExecuteWebhook` 发给被选中的在线 `wake-buddy`（当前选取逻辑是 **字典序排序后第一个在线的 `LanWakeBuddy`**，不是按设备归属或地理位置挑选）。这些字段 **不会写入 `serverd` 磁盘文件或日志**，`wake-buddy` 侧 `Debug` 对 `bearer_token` 脱敏且从不持久化——但 `serverd` 进程本身（或被攻破的 VPS）在转发瞬间能在内存里看到 token。
   - 结论：如果 HomeAssistant 长期 token 绝不能上 VPS，请只用局域网本机执行 `prismadesk-wake-buddy webhook`。另外该 HTTP 请求是 **明文 `http://`**，token 在局域网请求头中也不加密，请确保执行设备与目标插座/HA 之间的局域网可信。

---

## 6. 文件清单

| 文件 | 说明 |
| --- | --- |
| `Dockerfile` | 多阶段构建：`serverd` 与 `wake-buddy` 两个 slim 运行镜像（均以非 root 用户运行）。**只有 `serverd` 阶段**安装 `libcap2-bin` 并对二进制 `setcap cap_net_bind_service=+ep`（供覆盖到 `:443` 特权端口时使用）；`wake-buddy` 阶段两者都不装，默认用临时源端口发 WoL 无需任何特权——若你在 Docker 里给 WoL 指定特权源端口（`PRISMA_WOL_SOURCE_PORT=9` / `--wol-source-port 9`），需给容器加 `cap_add: [NET_BIND_SERVICE]`（或 `docker run --cap-add=NET_BIND_SERVICE`），并挂载持久卷到 `/var/lib/prismadesk`（`WORKDIR` 与 `VOLUME`，镜像已设 `PRISMADESK_IDENTITY_DIR=/var/lib/prismadesk/identity`）以保留身份密钥 |
| `docker-compose.yml` | 一键编排，暴露 21116/tcp、21117+21118/udp、21119/udp、8443/tcp |
| `serverd.example.env` | serverd 环境变量模板（`PRISMA_PUBLIC_IP`、`PRISMA_CLUSTER_KEY` 等） |
| `wake-buddy.example.env` | wake-buddy 环境变量模板 |
| `systemd/prismadesk-wake-buddy.service` | NAS / 树莓派 / Linux 的 systemd 单元 |
| `openwrt/prismadesk-wake-buddy.init` | OpenWrt procd 启动脚本 |
| `README.md` | 本文档 |
