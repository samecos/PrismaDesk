//! 连接中心纯数据融合模型（零原生窗口依赖，便于完整离线单元测试）。
//!
//! 将局域网被动发现的在线设备（`DiscoveredPeer`）与用户保存的设备（`ManualPeer`）
//! 按规范设备键智能融合去重为统一的 `DeviceCardItem`，并提供分类筛选、关键词搜索与排序。

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};

use crate::config::{AppConfig, DEFAULT_DIRECT_PORT, ManualPeer};
use crate::discovery::DiscoveredPeer;

/// 连接中心「所有设备」页的筛选标签。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum DeviceFilterTab {
    /// 全部设备（融合附近在线与已保存）。
    #[default]
    All,
    /// 仅当前在局域网探测到信标的在线设备。
    NearbyOnline,
    /// 仅用户手动保存的设备。
    Saved,
}

/// 连接中心的设备展示视图模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum DeviceViewMode {
    /// PC 卡片网格视图（Windows App 默认）。
    #[default]
    Grid,
    /// 紧凑列表视图。
    List,
}

/// 手动保存跨网设备的公钥钉扎状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PinBadgeState {
    /// 尚未记录钉扎指纹。
    None,
    /// 已记录有效的 64 位 X25519 公钥指纹。
    Pinned,
    /// 已保存的指纹字符串格式异常，需要重置。
    Invalid,
}

/// 当前正在运行的会话摘要（用于置顶设备卡片并显示「会话中」）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ActiveSessionSummary {
    pub session_index: usize,
    pub profile_key: String,
    pub label: String,
    pub route: String,
}

/// 融合后的单张设备卡片模型。
#[derive(Debug, Clone)]
pub(super) struct DeviceCardItem {
    /// 规范存储键：优先使用 `device_id`，纯直连地址条目使用 `lan:<SocketAddr>`。
    pub storage_key: String,
    /// 用于展示的设备主标题（别名 > 手动名称 > 信标名称 > 设备号/地址）。
    pub display_name: String,
    /// 原始设备号（纯 IP 直连条目为空）。
    pub device_id: String,
    /// 副标题信息（设备号、平台、版本或地址）。
    pub subtitle: String,
    /// 主路由简短徽章（如 `局域网直连`、`跨网信令`、`固定 IP 直连`）。
    pub route_badge: String,
    /// 平台简称（如 `Windows`、`macOS`）。
    pub platform_hint: String,
    /// 若在局域网探测到，保留原始发现记录。
    pub lan_peer: Option<DiscoveredPeer>,
    /// 若属于 `cfg.manual_peers`，记录其索引。
    pub manual_index: Option<usize>,
    /// 解析后的固定直连地址（来自 `ManualPeer::direct_addr`）。
    pub manual_direct_addr: Option<SocketAddr>,
    /// 是否局域网在线可见。
    pub is_online_lan: bool,
    /// 局域网信标是否提示对方正在被控制。
    pub is_busy: bool,
    /// 是否已加入收藏。
    pub is_favorite: bool,
    /// 是否在本地保存了访问密码（DPAPI 加密）。
    pub has_saved_password: bool,
    /// 是否明确标记为免密直连。
    pub is_marked_passwordless: bool,
    /// 主机公钥钉扎状态。
    pub pin_state: PinBadgeState,
    /// 是否存在单设备自定义投射设置。
    pub has_custom_projection: bool,
    /// 若当前已有活动会话连接到此设备，记录其在 `sessions` 中的索引。
    pub connected_session_idx: Option<usize>,
    /// 是否同时具备局域网直连与信令服务器两种路由。
    pub can_choose_route: bool,
    /// 用于搜索匹配的附加文本集合（地址、信令、原始名称等）。
    search_haystack: String,
}

impl DeviceCardItem {
    /// 判断该设备当前是否具备至少一种可发起连接的路由。
    pub(super) fn can_connect(&self, has_default_server: bool) -> bool {
        if let Some(peer) = &self.lan_peer
            && (peer.direct_addr().is_some()
                || peer.beacon.signaling.is_some()
                || has_default_server)
        {
            return true;
        }
        if self.manual_direct_addr.is_some() {
            return true;
        }
        self.manual_index.is_some() && !self.device_id.trim().is_empty()
    }
}

/// 解析用户输入或保存的直连地址（支持 `IP:端口`、`[IPv6]:端口` 或裸 `IP`，裸 IP 默认端口 21121）。
pub(super) fn parse_direct_socket_addr(raw: &str) -> Option<SocketAddr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(addr) = trimmed.parse::<SocketAddr>() {
        return Some(addr);
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Some(SocketAddr::new(ip, DEFAULT_DIRECT_PORT));
    }
    None
}

/// 计算设备的规范存储键：优先非空 `device_id`，否则回退为 `lan:<规范直连地址>`。
pub(super) fn peer_storage_key(device_id: &str, direct_addr: &str) -> String {
    let id = device_id.trim();
    if !id.is_empty() {
        return id.to_owned();
    }
    if let Some(addr) = parse_direct_socket_addr(direct_addr) {
        return format!("lan:{addr}");
    }
    let fallback = direct_addr.trim();
    if !fallback.is_empty() {
        format!("lan:{fallback}")
    } else {
        String::new()
    }
}

/// 计算 `ManualPeer` 的规范存储键。
pub(super) fn manual_peer_storage_key(peer: &ManualPeer) -> String {
    peer_storage_key(&peer.device_id, &peer.direct_addr)
}

/// 将 `cfg.manual_peers` 与局域网发现列表融合、筛选并排序为卡片集合。
pub(super) fn build_device_cards(
    cfg: &AppConfig,
    discovered: &[DiscoveredPeer],
    active_sessions: &[ActiveSessionSummary],
    filter_tab: DeviceFilterTab,
    search_query: &str,
) -> Vec<DeviceCardItem> {
    let mut lan_by_id: BTreeMap<String, DiscoveredPeer> = BTreeMap::new();
    for peer in discovered {
        let key = peer.beacon.device_id.trim();
        if !key.is_empty() {
            lan_by_id.insert(key.to_owned(), peer.clone());
        }
    }

    let mut matched_lan_ids = Vec::new();
    let mut items = Vec::new();
    let has_default_server = !cfg.server.signaling.trim().is_empty();

    // 1. 遍历所有手动保存的设备，并与同 device_id 的局域网在线设备融合。
    for (idx, manual) in cfg.manual_peers.iter().enumerate() {
        let storage_key = manual_peer_storage_key(manual);
        if storage_key.is_empty() {
            continue;
        }
        let lan_peer = {
            let trimmed_id = manual.device_id.trim();
            if !trimmed_id.is_empty() {
                let found = lan_by_id.get(trimmed_id).cloned();
                if found.is_some() {
                    matched_lan_ids.push(trimmed_id.to_owned());
                }
                found
            } else {
                None
            }
        };
        items.push(compose_card(
            cfg,
            storage_key,
            Some((idx, manual)),
            lan_peer,
            active_sessions,
            has_default_server,
        ));
    }

    // 2. 加入尚未在 manual_peers 中保存的纯局域网发现设备。
    for (id, peer) in lan_by_id {
        if matched_lan_ids.iter().any(|m| m == &id) {
            continue;
        }
        items.push(compose_card(
            cfg,
            id,
            None,
            Some(peer),
            active_sessions,
            has_default_server,
        ));
    }

    // 3. 分类标签与搜索词过滤。
    let query = search_query.trim().to_lowercase();
    items.retain(|item| {
        let tab_ok = match filter_tab {
            DeviceFilterTab::All => true,
            DeviceFilterTab::NearbyOnline => item.is_online_lan,
            DeviceFilterTab::Saved => item.manual_index.is_some(),
        };
        if !tab_ok {
            return false;
        }
        if query.is_empty() {
            return true;
        }
        item.search_haystack.contains(&query)
    });

    // 4. 排序：活动会话 > 收藏 > 局域网在线 > 显示名称。
    items.sort_by(|a, b| {
        b.connected_session_idx
            .is_some()
            .cmp(&a.connected_session_idx.is_some())
            .then_with(|| b.is_favorite.cmp(&a.is_favorite))
            .then_with(|| b.is_online_lan.cmp(&a.is_online_lan))
            .then_with(|| {
                a.display_name
                    .to_lowercase()
                    .cmp(&b.display_name.to_lowercase())
            })
            .then_with(|| a.storage_key.cmp(&b.storage_key))
    });

    items
}

fn compose_card(
    cfg: &AppConfig,
    storage_key: String,
    manual: Option<(usize, &ManualPeer)>,
    lan_peer: Option<DiscoveredPeer>,
    active_sessions: &[ActiveSessionSummary],
    has_default_server: bool,
) -> DeviceCardItem {
    let manual_index = manual.map(|(i, _)| i);
    let manual_peer = manual.map(|(_, p)| p);
    let manual_direct_addr = manual_peer.and_then(|p| parse_direct_socket_addr(&p.direct_addr));
    let device_id = manual_peer
        .map(|p| p.device_id.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            lan_peer
                .as_ref()
                .map(|p| p.beacon.device_id.trim().to_owned())
        })
        .unwrap_or_default();

    let alias = cfg
        .device_aliases
        .get(&storage_key)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let manual_name = manual_peer.map(|p| p.name.trim()).filter(|s| !s.is_empty());
    let lan_name = lan_peer
        .as_ref()
        .map(|p| p.beacon.device_name.trim())
        .filter(|s| !s.is_empty());
    let display_name = alias
        .or(manual_name)
        .or(lan_name)
        .or_else(|| (!device_id.is_empty()).then_some(device_id.as_str()))
        .or_else(|| {
            manual_peer
                .map(|p| p.direct_addr.trim())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("未命名设备")
        .to_owned();

    let is_online_lan = lan_peer.is_some();
    let is_busy = lan_peer.as_ref().is_some_and(|p| p.beacon.busy);
    let is_favorite = cfg.favorite_devices.contains(&storage_key);
    let has_saved_password = cfg.saved_password_for(&storage_key).is_some();
    let is_marked_passwordless = cfg.passwordless_devices.contains(&storage_key);
    let has_custom_projection = cfg.device_display_profiles.contains_key(&storage_key);

    let pin_state = match manual_peer {
        Some(p) if p.has_pinned_host_pubkey() => {
            if p.pinned_host_pubkey_bytes().is_ok() {
                PinBadgeState::Pinned
            } else {
                PinBadgeState::Invalid
            }
        }
        _ => PinBadgeState::None,
    };

    let has_lan_direct = lan_peer.as_ref().is_some_and(|p| p.direct_addr().is_some());
    let has_cluster_route = manual_peer.is_some_and(|p| {
        !p.device_id.trim().is_empty() && (!p.signaling.trim().is_empty() || has_default_server)
    }) || lan_peer
        .as_ref()
        .is_some_and(|p| p.beacon.signaling.is_some() || has_default_server);
    let can_choose_route = (has_lan_direct || manual_direct_addr.is_some()) && has_cluster_route;

    let route_badge = if has_lan_direct {
        "局域网直连".to_owned()
    } else if manual_direct_addr.is_some() {
        "固定 IP 直连".to_owned()
    } else if let Some(sig) = manual_peer
        .map(|p| p.signaling.trim())
        .filter(|s| !s.is_empty())
    {
        format!("跨网 · {sig}")
    } else if let Some(sig) = lan_peer
        .as_ref()
        .and_then(|p| p.beacon.signaling.as_deref())
    {
        format!("经信令 · {sig}")
    } else if has_default_server {
        "跨网信令".to_owned()
    } else {
        "未配置服务器".to_owned()
    };

    let platform_hint = lan_peer
        .as_ref()
        .map(|p| p.beacon.platform.trim().to_owned())
        .unwrap_or_default();

    let subtitle = if let Some(peer) = &lan_peer {
        format!("{} · {}", peer.addr.ip(), peer.beacon.device_id)
    } else if let Some(addr) = manual_direct_addr {
        if device_id.is_empty() {
            addr.to_string()
        } else {
            format!("{addr} · {device_id}")
        }
    } else {
        device_id.clone()
    };

    let connected_session_idx = active_sessions
        .iter()
        .find(|s| {
            s.profile_key == storage_key
                || (!device_id.is_empty() && s.profile_key == device_id)
                || manual_direct_addr.is_some_and(|addr| s.route.contains(&addr.to_string()))
        })
        .map(|s| s.session_index);

    let mut haystack_parts = vec![
        storage_key.to_lowercase(),
        display_name.to_lowercase(),
        device_id.to_lowercase(),
        route_badge.to_lowercase(),
        platform_hint.to_lowercase(),
    ];
    if let Some(p) = manual_peer {
        haystack_parts.push(p.name.to_lowercase());
        haystack_parts.push(p.signaling.to_lowercase());
        haystack_parts.push(p.direct_addr.to_lowercase());
    }
    if let Some(p) = &lan_peer {
        haystack_parts.push(p.beacon.device_name.to_lowercase());
        haystack_parts.push(p.addr.ip().to_string());
        if let Some(sig) = &p.beacon.signaling {
            haystack_parts.push(sig.to_lowercase());
        }
    }
    let search_haystack = haystack_parts.join(" ");

    DeviceCardItem {
        storage_key,
        display_name,
        device_id,
        subtitle,
        route_badge,
        platform_hint,
        lan_peer,
        manual_index,
        manual_direct_addr,
        is_online_lan,
        is_busy,
        is_favorite,
        has_saved_password,
        is_marked_passwordless,
        pin_state,
        has_custom_projection,
        connected_session_idx,
        can_choose_route,
        search_haystack,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::Beacon;
    use std::time::Instant;

    fn sample_lan_peer(id: &str, name: &str, ip: &str, direct_port: u16) -> DiscoveredPeer {
        DiscoveredPeer {
            addr: format!("{ip}:21120").parse().expect("valid addr"),
            beacon: Beacon {
                magic: crate::discovery::BEACON_MAGIC.into(),
                device_id: id.into(),
                device_name: name.into(),
                platform: "Windows".into(),
                version: "0.1.0".into(),
                direct_port,
                signaling: Some("sig.example:21116".into()),
                has_password: true,
                busy: false,
                public_key_x25519: None,
            },
            last_seen: Instant::now(),
        }
    }

    #[test]
    fn merges_same_device_id_across_lan_discovery_and_manual_peers_without_duplicate_cards() {
        let mut cfg = AppConfig::default();
        cfg.server.signaling = "sig.example:21116".into();
        cfg.manual_peers.push(ManualPeer {
            device_id: "studio-win".into(),
            name: "剪辑工作站".into(),
            signaling: "sig.example:21116".into(),
            direct_addr: String::new(),
            pinned_host_pubkey: String::new(),
        });
        let discovered = vec![sample_lan_peer(
            "studio-win",
            "STUDIO-PC",
            "192.168.1.40",
            21121,
        )];

        let cards = build_device_cards(&cfg, &discovered, &[], DeviceFilterTab::All, "");
        assert_eq!(
            cards.len(),
            1,
            "same device_id must fuse into a single card"
        );
        let card = &cards[0];
        assert_eq!(card.storage_key, "studio-win");
        assert_eq!(card.display_name, "剪辑工作站");
        assert!(card.is_online_lan);
        assert!(card.manual_index == Some(0));
        assert!(card.lan_peer.is_some());
        assert_eq!(card.route_badge, "局域网直连");
        assert!(card.can_choose_route);
    }

    #[test]
    fn favorites_and_active_sessions_sort_first_and_search_filters_by_alias_id_or_ip() {
        let mut cfg = AppConfig::default();
        cfg.manual_peers.push(ManualPeer {
            device_id: "alpha-office".into(),
            name: "Alpha".into(),
            signaling: "sig.example:21116".into(),
            direct_addr: String::new(),
            pinned_host_pubkey: String::new(),
        });
        cfg.manual_peers.push(ManualPeer {
            device_id: String::new(),
            name: "NAS 跳板".into(),
            signaling: String::new(),
            direct_addr: "10.0.0.8".into(),
            pinned_host_pubkey: String::new(),
        });
        cfg.favorite_devices.insert("alpha-office".into());
        cfg.device_aliases
            .insert("lan:10.0.0.8:21121".into(), "内网实验机".into());

        let discovered = vec![sample_lan_peer(
            "zulu-lan",
            "Zulu Box",
            "192.168.1.99",
            21121,
        )];
        let active = vec![ActiveSessionSummary {
            session_index: 0,
            profile_key: "zulu-lan".into(),
            label: "Zulu Box".into(),
            route: "LAN 192.168.1.99:21121".into(),
        }];

        let cards = build_device_cards(&cfg, &discovered, &active, DeviceFilterTab::All, "");
        assert_eq!(cards.len(), 3);
        assert_eq!(
            cards[0].storage_key, "zulu-lan",
            "active session sorts first"
        );
        assert_eq!(cards[1].storage_key, "alpha-office", "favorite sorts next");
        assert_eq!(cards[2].storage_key, "lan:10.0.0.8:21121");
        assert_eq!(cards[2].display_name, "内网实验机");
        assert_eq!(cards[2].route_badge, "固定 IP 直连");

        let filtered_ip =
            build_device_cards(&cfg, &discovered, &active, DeviceFilterTab::All, "10.0.0.8");
        assert_eq!(filtered_ip.len(), 1);
        assert_eq!(filtered_ip[0].storage_key, "lan:10.0.0.8:21121");

        let filtered_alias =
            build_device_cards(&cfg, &discovered, &active, DeviceFilterTab::All, "实验机");
        assert_eq!(filtered_alias.len(), 1);
        assert_eq!(filtered_alias[0].storage_key, "lan:10.0.0.8:21121");

        let nearby_only = build_device_cards(
            &cfg,
            &discovered,
            &active,
            DeviceFilterTab::NearbyOnline,
            "",
        );
        assert_eq!(nearby_only.len(), 1);
        assert_eq!(nearby_only[0].storage_key, "zulu-lan");

        let saved_only = build_device_cards(&cfg, &discovered, &active, DeviceFilterTab::Saved, "");
        assert_eq!(saved_only.len(), 2);

        assert_eq!(
            parse_direct_socket_addr("192.168.1.5"),
            Some("192.168.1.5:21121".parse().unwrap())
        );
        assert_eq!(
            parse_direct_socket_addr("192.168.1.5:22000"),
            Some("192.168.1.5:22000".parse().unwrap())
        );
        assert_eq!(parse_direct_socket_addr("not-an-ip"), None);
    }
}
