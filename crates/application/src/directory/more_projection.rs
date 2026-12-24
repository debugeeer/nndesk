//! 设备只读详情列表的纯展示折叠规则。
//!
//! @author kongweiguang

use std::collections::BTreeSet;

use nndesk_domain::{CloudControllerEntry, DeviceInfoItem, DeviceInfoKind, EndpointIdentity};

/// 合并本机与云端主控端详情；只在展示层折叠已关联主机的控制端。
pub fn build_more_device_info_items(
    mut local_self: DeviceInfoItem,
    self_endpoints: &[EndpointIdentity],
    cloud_host_endpoints: &[EndpointIdentity],
    cloud_controllers: &[CloudControllerEntry],
) -> Vec<DeviceInfoItem> {
    local_self.is_local = true;
    let mut known_hosts: BTreeSet<_> = cloud_host_endpoints.iter().cloned().collect();
    known_hosts.extend(self_endpoints.iter().cloned());
    let self_endpoints: BTreeSet<_> = self_endpoints.iter().cloned().collect();
    let mut seen_controllers = BTreeSet::new();
    let mut items = vec![local_self.clone()];

    for controller in cloud_controllers {
        if self_endpoints.contains(&controller.endpoint_id)
            || controller.endpoint_id == local_self.endpoint_id
            || controller
                .host_endpoint_id
                .as_ref()
                .is_some_and(|host| known_hosts.contains(host))
            || !seen_controllers.insert(controller.endpoint_id.clone())
        {
            continue;
        }
        items.push(DeviceInfoItem {
            endpoint_id: controller.endpoint_id.clone(),
            name: controller.name.clone(),
            kind: controller_kind(controller),
            platform: controller.platform.clone(),
            online: Some(controller.online),
            last_seen_at: controller.last_seen_at,
            relay_url: controller.relay_url.clone(),
            direct_addrs: controller.direct_addrs.clone(),
            is_local: false,
            service_mode_summary: None,
        });
    }

    items[1..].sort_by(|left, right| {
        right
            .online
            .cmp(&left.online)
            .then_with(|| kind_rank(left.kind).cmp(&kind_rank(right.kind)))
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.endpoint_id.cmp(&right.endpoint_id))
    });
    items
}

/// 按客户端声明优先识别移动端与浏览器，避免桌面操作系统覆盖 Web 客户端身份。
fn controller_kind(controller: &CloudControllerEntry) -> DeviceInfoKind {
    let client_kind = controller
        .client_kind
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let platform = controller.platform.trim().to_ascii_lowercase();
    if client_kind == "mobile" || matches!(platform.as_str(), "android" | "ios") {
        DeviceInfoKind::MobileController
    } else if client_kind == "web" {
        DeviceInfoKind::BrowserController
    } else if client_kind == "desktop" {
        DeviceInfoKind::DesktopController
    } else {
        DeviceInfoKind::UnknownController
    }
}

/// 为非本机条目提供契约固定的类别排序，枚举声明顺序不参与 UI 顺序。
const fn kind_rank(kind: DeviceInfoKind) -> u8 {
    match kind {
        DeviceInfoKind::MobileController => 0,
        DeviceInfoKind::BrowserController => 1,
        DeviceInfoKind::DesktopController => 2,
        DeviceInfoKind::UnknownController => 3,
        DeviceInfoKind::LocalHost | DeviceInfoKind::LocalController => 4,
    }
}
