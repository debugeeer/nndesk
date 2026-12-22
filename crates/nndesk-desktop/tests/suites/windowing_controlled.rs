//! 被控胶囊窗注册表编排回归：快照借用释放、失败重建与重入句柄隔离。
//!
//! @author kongweiguang

use std::cell::RefCell;

use super::{
    BannerClearOutcome, ControlledBannerSlot, ExistingBannerOutcome, clear_banner_if_matching,
    sync_existing_banner_slot,
};
use crate::win_window_ops::{MAC_BANNER_BOTTOM_MARGIN_PT, compute_mac_banner_bottom_center_origin};

#[derive(Default)]
struct FakeRegistry {
    controlled_banner: Option<(u32, u32)>,
}

impl ControlledBannerSlot for FakeRegistry {
    type Handle = u32;
    type Banner = u32;

    /// 返回测试槽位的只读引用。
    fn banner_slot(&self) -> &Option<(Self::Handle, Self::Banner)> {
        &self.controlled_banner
    }

    /// 返回测试槽位的可变引用。
    fn banner_slot_mut(&mut self) -> &mut Option<(Self::Handle, Self::Banner)> {
        &mut self.controlled_banner
    }
}

/// 构造包含指定窗口句柄与占位视图句柄的假注册表。
fn registry_with(handle: u32) -> RefCell<FakeRegistry> {
    RefCell::new(FakeRegistry {
        controlled_banner: Some((handle, handle + 100)),
    })
}

/// 既有窗口配置失败时只清理匹配旧句柄，并明确进入下方重建流程。
#[test]
fn configuration_failure_clears_matching_slot_and_rebuilds() {
    let registry = registry_with(7);
    let outcome = sync_existing_banner_slot(&registry, |handle, banner| {
        assert_eq!((*handle, *banner), (7, 107));
        false
    });
    assert_eq!(outcome, ExistingBannerOutcome::Rebuild);
    assert_eq!(registry.borrow().controlled_banner, None);
}

/// 失效 handle 的销毁回调可重入清理注册表；快照 `Ref` 必须已释放，否则此处会确定性 panic。
#[test]
fn invalid_handle_reentrant_cleanup_does_not_panic_and_rebuilds() {
    let registry = registry_with(11);
    let outcome = sync_existing_banner_slot(&registry, |handle, _| {
        assert_eq!(*handle, 11);
        // 模拟 remove_window / 失效 handle 回调在刷新闭包内重新取得可变借用。
        registry.borrow_mut().controlled_banner = None;
        false
    });
    assert_eq!(outcome, ExistingBannerOutcome::Rebuild);
    assert_eq!(registry.borrow().controlled_banner, None);
}

/// 刷新期间重入新建的窗口句柄不同，旧失败路径不得清空它，也不应再发起重复新建。
#[test]
fn mismatched_reentrant_handle_is_preserved_and_not_rebuilt() {
    let registry = registry_with(21);
    let outcome = sync_existing_banner_slot(&registry, |handle, _| {
        assert_eq!(*handle, 21);
        registry.borrow_mut().controlled_banner = Some((22, 122));
        false
    });
    assert_eq!(outcome, ExistingBannerOutcome::Keep);
    assert_eq!(registry.borrow().controlled_banner, Some((22, 122)));
    assert_eq!(
        clear_banner_if_matching(&registry, &21),
        BannerClearOutcome::Replaced
    );
    assert_eq!(registry.borrow().controlled_banner, Some((22, 122)));
}

/// 刷新成功与空槽位分别保留现有窗口、进入首次新建，避免编排辅助改变正常路径。
#[test]
fn successful_refresh_keeps_slot_and_empty_slot_rebuilds() {
    let registry = registry_with(31);
    let outcome = sync_existing_banner_slot(&registry, |_, _| true);
    assert_eq!(outcome, ExistingBannerOutcome::Keep);
    assert_eq!(registry.borrow().controlled_banner, Some((31, 131)));

    let empty = RefCell::new(FakeRegistry::default());
    let outcome = sync_existing_banner_slot(&empty, |_, _| panic!("空槽位不得调用刷新闭包"));
    assert_eq!(outcome, ExistingBannerOutcome::Rebuild);
}

/// 标准 1680×1050 含菜单栏与 Dock 的 macOS 可见区，胶囊应底部居中并留出 16pt 安全边距。
#[test]
fn mac_banner_bottom_center_standard_visible_frame() {
    let (x, y) = compute_mac_banner_bottom_center_origin(
        0.0,
        68.0,
        1680.0,
        957.0,
        388.0,
        44.0,
        MAC_BANNER_BOTTOM_MARGIN_PT,
    );
    assert_eq!((x, y), (646.0, 84.0));
}

/// 窄屏（visible_w < win_w）下水平原点必须夹紧到 visible_x，不向左侧溢出可见区。
#[test]
fn mac_banner_bottom_center_clamps_narrow_screen() {
    let (x, y) = compute_mac_banner_bottom_center_origin(
        10.0,
        40.0,
        300.0,
        600.0,
        388.0,
        44.0,
        MAC_BANNER_BOTTOM_MARGIN_PT,
    );
    assert_eq!((x, y), (10.0, 56.0));
}

/// 矮屏（visible_h < win_h + margin）下垂直原点夹紧到 max_y 或 visible_y，防止顶边被裁出屏幕。
#[test]
fn mac_banner_bottom_center_clamps_short_screen() {
    let (x, y) = compute_mac_banner_bottom_center_origin(
        0.0,
        68.0,
        1280.0,
        50.0,
        388.0,
        44.0,
        MAC_BANNER_BOTTOM_MARGIN_PT,
    );
    assert_eq!((x, y), (446.0, 74.0));

    let (x_ultra, y_ultra) = compute_mac_banner_bottom_center_origin(
        0.0,
        68.0,
        1280.0,
        30.0,
        388.0,
        44.0,
        MAC_BANNER_BOTTOM_MARGIN_PT,
    );
    assert_eq!((x_ultra, y_ultra), (446.0, 68.0));
}

/// 负坐标或非零副屏原点下，结果保持相对于该屏幕 visibleFrame 正确居中与抬高。
#[test]
fn mac_banner_bottom_center_supports_negative_secondary_origin() {
    let (x, y) = compute_mac_banner_bottom_center_origin(
        -1920.0,
        40.0,
        1920.0,
        1000.0,
        388.0,
        44.0,
        MAC_BANNER_BOTTOM_MARGIN_PT,
    );
    assert_eq!((x, y), (-1154.0, 56.0));
}
