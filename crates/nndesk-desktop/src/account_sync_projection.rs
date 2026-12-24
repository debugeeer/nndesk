//! 账号与本地设备的只读可操作投影（`account_sync` 子模块）。
//!
//! @author kongweiguang

use nndesk_application::ports::{storage::DeviceRepository, transport::LanDiscovery};
use nndesk_domain::{Device, DeviceDiscoverySource, DeviceStatus};
use uuid::Uuid;

use super::{AccountIdentityState, AccountSyncManager};

impl AccountSyncManager {
    /// 按身份三态读取可操作设备投影；身份待确认时返回空列表，绝不回退本地或旧账号来源。
    /// 账号态仅以 mDNS 补全匹配端点的在线与直连地址，不改写服务端名称/收藏/WoL，也不注入无关局域网节点。
    pub(crate) async fn load_actionable_devices(&self) -> Result<Vec<Device>, String> {
        let runtime = self.runtime_weak.get().and_then(std::sync::Weak::upgrade);
        let scope = match self.account_identity_state() {
            AccountIdentityState::Confirmed { scope, .. } => Some(scope),
            AccountIdentityState::SignedOut { .. } => None,
            AccountIdentityState::PendingIdentity { .. } => return Ok(Vec::new()),
        };
        if let Some(scope) = scope {
            let mut devices = self
                .device_repo
                .list_account_devices(&scope)
                .await
                .map_err(|err| format!("读取账号设备列表失败：{err}"))?;
            if let Some(rt) = &runtime
                && let Some(mdns) = &rt.lan_discovery
            {
                let discovery: &dyn LanDiscovery = mdns.as_ref();
                if let Ok(peers) = discovery.discovered_peers().await {
                    for peer in peers {
                        if let Some(dev) = devices
                            .iter_mut()
                            .find(|dev| dev.endpoint_id == peer.endpoint_id)
                        {
                            dev.mark_online(peer.addresses, peer.discovered_at);
                        }
                    }
                }
            }
            sort_actionable_devices(&mut devices);
            return Ok(devices);
        }

        // 未登录时只读取显式本地/旧版本地来源，再与实时 mDNS 局域网节点合并；
        // 绝不把账号隔离的 `account_only` 设备泄漏到离线列表。
        let mut devices = self
            .device_repo
            .list_local_devices()
            .await
            .map_err(|err| format!("读取本地设备列表失败：{err}"))?;
        if let Some(rt) = &runtime
            && let Some(mdns) = &rt.lan_discovery
        {
            let discovery: &dyn LanDiscovery = mdns.as_ref();
            if let Ok(peers) = discovery.discovered_peers().await {
                for peer in peers {
                    let clean_lan_name = nndesk_application::clean_peer_display_name_for_os(
                        &peer.device_name,
                        peer.os,
                    );
                    if let Some(existing) = devices
                        .iter_mut()
                        .find(|dev| dev.endpoint_id == peer.endpoint_id)
                    {
                        existing.mark_online(peer.addresses, peer.discovered_at);
                        if nndesk_application::is_placeholder_device_name(&existing.name)
                            && !nndesk_application::is_placeholder_device_name(&peer.device_name)
                            && existing.name != clean_lan_name
                        {
                            existing.name = clean_lan_name;
                        }
                    } else if let Ok(mut discovered) = Device::new(
                        clean_lan_name,
                        peer.endpoint_id.clone(),
                        peer.os,
                        peer.discovered_at,
                    ) {
                        let identity = blake3::hash(peer.endpoint_id.as_str().as_bytes());
                        discovered.id = nndesk_domain::DeviceId(Uuid::from_bytes(
                            *identity
                                .as_bytes()
                                .first_chunk::<16>()
                                .expect("BLAKE3 固定 32 字节"),
                        ));
                        discovered.discovery_source = DeviceDiscoverySource::LanMdns;
                        discovered.status = DeviceStatus::Online;
                        discovered.lan_addresses = peer.addresses;
                        discovered.last_seen_at = Some(peer.discovered_at);
                        devices.push(discovered);
                    }
                }
            }
        }
        sort_actionable_devices(&mut devices);
        Ok(devices)
    }
}

/// 设备列表统一排序：收藏置顶、在线优先、名称不区分大小写。
fn sort_actionable_devices(devices: &mut [Device]) {
    devices.sort_by(|lhs, rhs| {
        rhs.favorite
            .cmp(&lhs.favorite)
            .then_with(|| {
                (rhs.status == DeviceStatus::Online).cmp(&(lhs.status == DeviceStatus::Online))
            })
            .then_with(|| lhs.name.to_lowercase().cmp(&rhs.name.to_lowercase()))
    });
}
