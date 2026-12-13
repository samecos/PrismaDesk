# PrismaDesk 自托管部署指南（无需 Tailscale）

本目录提供 **一键 Docker 部署** 所需的全部文件，让你在任意一台公网 VPS（1 核 512MB 即可）
上自建 PrismaDesk 的 **信令 / 双端口 STUN / 高吞吐中继** 服务，完全替代 Tailscale / DERP。

同时提供局域网 **冷启动唤醒助手（wake-buddy）** 的部署方式，用来在 Windows 主机断电关机时
远程开机。

---

## 1. 架构与端口

| 端口 | 协议 | 用途 | 是否必须 |
| --- | --- | --- | --- |
| `21116` | TCP | Signaling / Rendezvous（设备注册、同时打洞协调、唤醒编排） | 必须 |
| `21117` | UDP | STUN 主端口（探测 NAT 类型与公网映射地址） | 必须 |
| `21118` | UDP | STUN 副端口（与主端口配合测量 **对称 NAT 端口步长**） | 必须 |
| `21119` | UDP | 高吞吐 **零解密** UDP Relay（4K/120fps 4:4:4 媒体流热备/兜底） | 必须 |
| `8443 → 443` | TCP | TCP/443 伪装回退 Relay（酒店/企业网络屏蔽 UDP 时使用） | 推荐 |

> **零知识中继**：Relay 只按 `session_id` 转发 **原始字节**，不持有任何会话密钥，
> 无法解密视频、音频、输入或剪贴板内容（端到端 ChaCha20-Poly1305）。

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

```bash
git clone <your-repo> prismadesk && cd prismadesk

cp deploy/serverd.example.env deploy/serverd.env
# 编辑 deploy/serverd.env：
#   PRISMA_PUBLIC_IP=<你的 VPS 公网 IP>
#   PRISMA_CLUSTER_KEY=$(openssl rand -hex 32)

docker compose -f deploy/docker-compose.yml up -d --build
docker compose -f deploy/docker-compose.yml logs -f serverd
```

启动成功后日志会打印：

```
prismadesk-serverd ready (Ctrl+C to stop)
signaling=0.0.0.0:21116 stun_primary=0.0.0.0:21117 stun_secondary=0.0.0.0:21118
relay_udp=0.0.0.0:21119 relay_tcp=Some(0.0.0.0:443) advertised_relay=203.0.113.10:21119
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

在客户端与 Windows 主机中使用同一份 `ServerClusterConfig`：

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

连接流程：

1. 客户端 / 主机向 `:21116` 注册并周期心跳；
2. 客户端发 `ConnectRequest`；
3. serverd **同一毫秒** 向双方下发 `PunchCoordinate`（含 `session_id`、`punch_token`、
   对方公钥 / NAT 类型 / 候选地址，以及可选的 **Relay 热备票据**）；
4. 双方同时向对方候选地址（含对称 NAT 步长预测端口）发射打洞探测；
5. 打洞失败时立即使用 Relay 票据（Tier 4）传输，打洞成功后 **零丢包热切换** 到 P2P。

---

## 4. 冷启动远程开机（3 种策略）

Windows 主机处于 **关机 / 断电** 状态时，客户端会收到 `PeerOffline`（附带当前在线的
wake-buddy 列表），随后可发起 `WakeHostRequest`，按顺序尝试以下方法：

### 策略 1：局域网 wake-buddy（推荐，零公网暴露）

在 **同一局域网** 的常开设备（OpenWrt 路由器 / NAS / 树莓派 / 家庭服务器）上运行
`prismadesk-wake-buddy`：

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
PRISMA_PROBE_TARGET=192.168.1.10:21116
EOF
  chmod +x /etc/init.d/prismadesk-wake-buddy
  /etc/init.d/prismadesk-wake-buddy enable
  /etc/init.d/prismadesk-wake-buddy start'
```

**NAS / 树莓派 / Linux（systemd）：**

```bash
sudo install -m 0755 target/release/prismadesk-wake-buddy /usr/local/bin/
sudo mkdir -p /etc/prismadesk
sudo cp deploy/wake-buddy.example.env /etc/prismadesk/wake-buddy.env   # 按需修改
sudo cp deploy/systemd/prismadesk-wake-buddy.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now prismadesk-wake-buddy
```

**Windows 主机侧前置条件：**

1. 设备管理器 → 网卡 → 电源管理 → 勾选「允许此设备唤醒计算机」+「只允许幻数据包唤醒计算机」；
2. BIOS/UEFI 开启 **Wake on LAN / PCIe 唤醒**；
3. 记录主机 MAC 与广播地址（如 `192.168.1.255:9`）；
4. 在主机配置中登记 `buddy_device_id`（必须与 `PRISMA_BUDDY_ID` 完全一致）。

唤醒时 wake-buddy 会：

- 发送 3 次 **102 字节** IEEE 802.3 Magic Packet（间隔 15ms，防止交换机/网卡丢包）；
- 上报 `MagicPacketSent`；
- 若配置了 `PRISMA_PROBE_TARGET`，轮询主机 TCP 端口，成功后上报 `LanPingResponding`；
- 主机服务真正上线后，serverd 会自动向客户端推送 `HostServiceOnline`。

### 策略 2：WAN 直连 WoL（需要路由器端口转发 + 静态 ARP）

在路由器上：

1. 为 Windows 主机绑定 **静态 ARP**（DHCP 静态分配 + `ip neigh replace`）；
2. 将 UDP `9` 端口转发到主机 IP（部分路由器需关闭「阻止广播转发」限制）。

随后 serverd 会 **自己** 解析 `ddns_host:port` 并直接向外发送 Magic Packet
（`WakeMethod::WanDirectWol`），无需 wake-buddy。

### 策略 3：智能插座 / HomeAssistant / BMC Webhook

在 **wake-buddy 所在设备** 上执行（凭据不出局域网）：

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

> **注意**：`wake-buddy` 的 HTTP 客户端是 **零依赖** 实现，只支持明文 `http://`；
> 纯 HTTPS 端点请在局域网内加一层反向代理，或使用 HomeAssistant / MQTT 的 HTTP 桥。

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
  "relay_tcp_addr": "0.0.0.0:443",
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
| 全部流量都走中继 | 双方都是对称 NAT / UDP 被封；属预期行为，可用 `--relay-tcp-bind` 走 TCP 443 兜底 |
| 连接提示 `invalid cluster access key` | 客户端 `cluster_access_key` 与 `PRISMA_CLUSTER_KEY` 不一致 |
| 主机显示离线但实际在线 | 心跳间隔大于 `PRISMA_HEARTBEAT_TIMEOUT_SECS`，或中间设备掐断长连接 |
| `PeerOffline` 但唤醒失败 | wake-buddy 未启动 / `buddy_device_id` 不匹配 / 网卡未开启 WoL / 跨网段未广播 |
| 酒店 Wi-Fi 能连但无画面 | 使用 TCP 443 回退：`tls443_endpoint` 指向 `VPS:8443` |
| Docker 内无法绑定 443 | 镜像已 `setcap cap_net_bind_service`；若自行构建，请确认基础镜像含 `libcap2-bin` |

### 5.4 安全建议

1. **务必设置 `PRISMA_CLUSTER_KEY`**，否则任何人都能白嫖你的中继带宽；
2. 客户端与主机之间始终是 **端到端加密**（X25519 ECDH + ChaCha20-Poly1305），
   serverd 即使被攻破也无法解密媒体 / 输入 / 剪贴板；
3. 仅暴露上面列出的 5 个端口，SSH 走密钥登录；
4. 定期轮换 `PRISMA_CLUSTER_KEY`（需同步更新客户端与主机配置）；
5. 智能插座 / HomeAssistant 凭据只保存在 **局域网 wake-buddy** 上，不会经过 VPS。

---

## 6. 文件清单

| 文件 | 说明 |
| --- | --- |
| `Dockerfile` | 多阶段构建：`serverd` 与 `wake-buddy` 两个 slim 运行镜像（非 root + setcap） |
| `docker-compose.yml` | 一键编排，暴露 21116/tcp、21117+21118/udp、21119/udp、8443→443/tcp |
| `serverd.example.env` | serverd 环境变量模板（`PRISMA_PUBLIC_IP`、`PRISMA_CLUSTER_KEY` 等） |
| `wake-buddy.example.env` | wake-buddy 环境变量模板 |
| `systemd/prismadesk-wake-buddy.service` | NAS / 树莓派 / Linux 的 systemd 单元 |
| `openwrt/prismadesk-wake-buddy.init` | OpenWrt procd 启动脚本 |
| `README.md` | 本文档 |
