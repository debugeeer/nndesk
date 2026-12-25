//! Wave 3 主控制台只读「更多」设备分组与只读详情页、异步服务端优先重命名/删除/重新绑定桥接契约回归测试。
//!
//! 覆盖：侧栏主导航标签、全部 `DeviceInfoKind` / 平台 / 在线状态文案、只读导航目标与
//! `ConsoleNav::DeviceInfo` 条目失效后的安全回退、只读视图零操作按钮源码契约，
//! 以及 `InMemoryUiBridge` 的「更多」列表、重新绑定与错误注入原子性。
//!
//! @author kongweiguang

use std::sync::Arc;

use chrono::Utc;
use gpui_kit::AppContext as _;
use nndesk_application::ports::storage::AppSettings;
use nndesk_domain::{Device, DeviceInfoItem, DeviceInfoKind, DeviceOs, EndpointIdentity};
use nndesk_ui::{
    ConsoleNav, InMemoryUiBridge, MainConsoleView, UiAppBridge,
    console::{
        actions::{console_nav_target_exists, resolve_console_fallback_nav},
        device_info_view::{
            DEVICE_INFO_EMPTY_TITLE, DEVICE_INFO_READ_ONLY_NOTICE, kind_label, normalize_platform,
            platform_label, role_label, status_label,
        },
        sidebar::{SIDEBAR_PRIMARY_NAV_LABELS, more_device_nav_target},
    },
};

/// 构造指定标识、类别与平台的只读设备信息条目测试夹具。
fn sample_info_item(
    endpoint: &str,
    kind: DeviceInfoKind,
    platform: &str,
    is_local: bool,
) -> DeviceInfoItem {
    DeviceInfoItem {
        endpoint_id: EndpointIdentity::parse(endpoint).expect("valid endpoint identity"),
        name: "测试设备".to_string(),
        kind,
        platform: platform.to_string(),
        online: Some(true),
        last_seen_at: None,
        relay_url: None,
        direct_addrs: Vec::new(),
        is_local,
        service_mode_summary: None,
    }
}

/// 构造包含单台可操作远端设备的桥接夹具。
fn make_bridge_with_device() -> (InMemoryUiBridge, Device) {
    let local = EndpointIdentity::parse("nnd1localwave03").expect("valid local endpoint");
    let peer = EndpointIdentity::parse("nnd1remote003").expect("valid remote endpoint");
    let device =
        Device::new("办公主机", peer, DeviceOs::Windows, Utc::now()).expect("valid device");
    let bridge = InMemoryUiBridge::new(
        local,
        vec![device.clone()],
        Vec::new(),
        AppSettings::default(),
    );
    (bridge, device)
}

#[test]
fn sidebar_primary_nav_unchanged_and_more_items_only_navigate_to_readonly_info() {
    assert_eq!(SIDEBAR_PRIMARY_NAV_LABELS, ["快速连接"]);

    let item = sample_info_item(
        "nnd1localwave03",
        DeviceInfoKind::LocalHost,
        "windows",
        true,
    );
    let nav = more_device_nav_target(&item);
    assert_eq!(nav, ConsoleNav::DeviceInfo(item.endpoint_id.clone()));
    assert!(
        !matches!(nav, ConsoleNav::Device(_)),
        "只读设备条目绝不能映射为可操作远端设备页"
    );
}

#[test]
fn device_info_labels_cover_all_kinds_platforms_and_statuses() {
    let expected_kinds = [
        (DeviceInfoKind::LocalHost, "本机主机"),
        (DeviceInfoKind::LocalController, "本机主控端"),
        (DeviceInfoKind::MobileController, "手机主控端"),
        (DeviceInfoKind::BrowserController, "浏览器主控端"),
        (DeviceInfoKind::DesktopController, "桌面主控端"),
        (DeviceInfoKind::UnknownController, "主控端"),
    ];
    for (kind, label) in expected_kinds {
        assert_eq!(kind_label(kind), label);
    }

    let expected_roles = [
        (DeviceInfoKind::LocalHost, true, "本机"),
        (DeviceInfoKind::LocalController, true, "本机"),
        (DeviceInfoKind::MobileController, false, "手机主控端"),
        (DeviceInfoKind::BrowserController, false, "浏览器主控端"),
        (DeviceInfoKind::DesktopController, false, "桌面主控端"),
        (DeviceInfoKind::UnknownController, false, "主控端"),
    ];
    for (kind, is_local, label) in expected_roles {
        let item = sample_info_item("nnd1role000001", kind, "windows", is_local);
        assert_eq!(role_label(&item), label);
    }
    // 本机归属优先于客户端形态，避免本机移动端被误展示成普通控制端。
    let local_mobile = sample_info_item(
        "nnd1role000002",
        DeviceInfoKind::MobileController,
        "ios",
        true,
    );
    assert_eq!(role_label(&local_mobile), "本机");

    let expected_platforms = [
        ("windows", "windows", "Windows"),
        ("macos", "macos", "macOS"),
        ("linux", "linux", "Linux"),
        ("android", "android", "Android"),
        ("ios", "ios", "iOS"),
        ("unknown", "unknown", "未知"),
        ("plan9", "unknown", "未知"),
        ("  Windows  ", "windows", "Windows"),
    ];
    for (raw, canonical, label) in expected_platforms {
        assert_eq!(normalize_platform(raw), canonical);
        assert_eq!(platform_label(raw), label);
    }

    assert_eq!(status_label(Some(true)), "在线");
    assert_eq!(status_label(Some(false)), "离线");
    assert_eq!(status_label(None), "状态未知");
    assert_eq!(
        DEVICE_INFO_READ_ONLY_NOTICE,
        "此设备仅展示状态信息，不支持远程控制或设备操作"
    );
    assert_eq!(DEVICE_INFO_EMPTY_TITLE, "未找到该设备信息");
}

#[test]
fn device_info_nav_falls_back_when_item_disappears_after_account_logout() {
    let (bridge, device) = make_bridge_with_device();
    let info_item = sample_info_item(
        "nnd1localwave03",
        DeviceInfoKind::LocalHost,
        "windows",
        true,
    );
    let info_nav = ConsoleNav::DeviceInfo(info_item.endpoint_id.clone());
    let more = vec![info_item];
    let devices = bridge.devices();

    assert!(console_nav_target_exists(&info_nav, &devices, &more));
    assert_eq!(
        resolve_console_fallback_nav(&info_nav, &devices, &more),
        info_nav
    );

    // 账号退出/切换后「更多」列表被清空：只读页不得滞留，自动回退到仍存在的首台设备。
    assert!(!console_nav_target_exists(&info_nav, &devices, &[]));
    assert_eq!(
        resolve_console_fallback_nav(&info_nav, &devices, &[]),
        ConsoleNav::Device(device.id)
    );

    // 无任何设备时回退「快速连接」。
    assert_eq!(
        resolve_console_fallback_nav(&info_nav, &[], &[]),
        ConsoleNav::QuickAssist
    );
    assert_eq!(
        resolve_console_fallback_nav(&ConsoleNav::Device(device.id), &[], &[]),
        ConsoleNav::QuickAssist
    );
}

#[test]
fn device_info_view_source_contract_is_strictly_read_only() {
    let source = include_str!("../src/console/device_info_view.rs");
    assert!(source.contains("DEVICE_INFO_READ_ONLY_NOTICE"));
    assert!(source.contains("device-info-copy-endpoint"));
    assert!(source.contains("console.device_info.copy"));
    assert_eq!(nndesk_ui::i18n::t("console.device_info.copy"), "复制");
    assert_eq!(
        source.matches("Button::new(").count(),
        1,
        "只读设备信息页只允许唯一的 EndpointId 复制按钮"
    );

    for forbidden in [
        "open_session",
        "rename_device",
        "remove_device",
        "toggle_favorite",
        "wake_device",
        "open_terminal",
        "open_port_forward",
        "start_file_upload",
        "send_power_action",
        "launch_quick_app",
        "ConsoleNav::Device(",
        "Button::new(\"device-connect",
    ] {
        assert!(
            !source.contains(forbidden),
            "只读设备信息页不得包含可操作/修改路径：{forbidden}"
        );
    }
}

#[test]
fn wave3_modal_and_rebind_ui_sources_use_nonblocking_server_first_paths() {
    let modals = include_str!("../src/console/modals.rs");
    assert!(modals.contains("background_executor()"));
    assert!(modals.contains("console.modal.saving"));
    assert!(modals.contains("console.modal.deleting"));
    assert_eq!(nndesk_ui::i18n::t("console.modal.saving"), "保存中…");
    assert_eq!(nndesk_ui::i18n::t("console.modal.deleting"), "删除中…");
    assert!(modals.contains("if self.rename_busy || self.delete_busy"));
    assert!(
        !modals.contains("match self.bridge.rename_device("),
        "重命名不得在 GUI 线程同步等待服务端"
    );
    assert!(
        !modals.contains("match view.bridge.remove_device("),
        "删除不得在 GUI 线程同步等待服务端"
    );

    let account = include_str!("../src/console/account_view.rs");
    assert!(account.contains("account-rebind-local-host"));
    assert!(account.contains("console.account.rebind_local_host"));
    assert!(account.contains("console.account.rebinding"));
    assert_eq!(
        nndesk_ui::i18n::t("console.account.rebind_local_host"),
        "重新绑定本机"
    );
    assert_eq!(nndesk_ui::i18n::t("console.account.rebinding"), "绑定中…");
    assert!(account.contains("bridge.rebind_local_host()"));

    let recent = include_str!("../src/console/quick_assist_recent.rs");
    assert!(recent.contains("favorite_pending"));
    assert!(recent.contains("toggle_recent_target_favorite"));
    assert!(recent.contains("background_executor()"));
}

#[test]
fn in_memory_bridge_more_devices_rebind_and_error_injection_contract() {
    let (bridge, device) = make_bridge_with_device();
    assert!(bridge.more_devices().is_empty());

    let local_item = sample_info_item(
        "nnd1localwave03",
        DeviceInfoKind::LocalHost,
        "windows",
        true,
    );
    bridge.set_more_devices(vec![local_item.clone()]);
    assert_eq!(bridge.more_devices(), vec![local_item]);

    // 未登录时明确失败且不伪造成功。
    let err = bridge
        .rebind_local_host()
        .expect_err("must require sign-in");
    assert!(err.contains("登录"));
    assert_eq!(bridge.rebind_local_host_calls(), 1);

    bridge
        .login_account("http://127.0.0.1:8787", "alice", "secret123")
        .expect("login ok");
    bridge.set_account_sync_summary("已同步 1 台设备 · 本机已解绑，请重新绑定");
    assert!(
        bridge
            .account_snapshot()
            .sync_summary
            .contains("本机已解绑")
    );

    // 注入失败：如实返回错误且保留解绑提示。
    bridge.inject_rebind_local_host_error(Some("服务器暂时不可达".to_string()));
    let err = bridge.rebind_local_host().expect_err("injected failure");
    assert_eq!(err, "服务器暂时不可达");
    assert!(
        bridge
            .account_snapshot()
            .sync_summary
            .contains("本机已解绑")
    );

    // 真实成功：清除解绑提示。
    bridge.rebind_local_host().expect("rebind ok");
    assert_eq!(bridge.rebind_local_host_calls(), 3);
    assert!(
        !bridge
            .account_snapshot()
            .sync_summary
            .contains("本机已解绑")
    );
    assert_eq!(bridge.devices().len(), 1);
    assert_eq!(bridge.devices()[0].id, device.id);
}

#[test]
fn in_memory_bridge_rename_and_remove_failures_keep_existing_device_data() {
    let (bridge, device) = make_bridge_with_device();

    bridge.inject_rename_device_error(Some("服务端拒绝重命名".to_string()));
    let err = bridge
        .rename_device(
            device.id,
            "新名称".to_string(),
            bridge.account_snapshot().device_action_context(),
        )
        .expect_err("injected rename failure");
    assert_eq!(err, "服务端拒绝重命名");
    assert_eq!(bridge.devices()[0].name, "办公主机");

    let renamed = bridge
        .rename_device(
            device.id,
            "  新名称  ".to_string(),
            bridge.account_snapshot().device_action_context(),
        )
        .expect("rename ok");
    assert_eq!(renamed.name, "新名称");
    assert_eq!(bridge.devices()[0].name, "新名称");

    bridge.inject_remove_device_error(Some("服务端删除失败".to_string()));
    let err = bridge
        .remove_device(device.id, bridge.account_snapshot().device_action_context())
        .expect_err("injected delete failure");
    assert_eq!(err, "服务端删除失败");
    assert_eq!(bridge.devices().len(), 1);

    bridge
        .remove_device(device.id, bridge.account_snapshot().device_action_context())
        .expect("remove ok");
    assert!(bridge.devices().is_empty());
}

/// 在真实 GPUI 窗口中验证侧栏「更多」默认收起、展开后进入只读详情页且不出现任何远控/修改入口。
#[gpui_kit::test]
fn sidebar_more_group_defaults_collapsed_and_opens_readonly_device_info(
    cx: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::test::TestWindowExt;

    cx.update(gpui_kit::init);
    let local = EndpointIdentity::parse("nnd1localwave03").expect("valid local endpoint");
    let bridge = Arc::new(InMemoryUiBridge::new(
        local.clone(),
        Vec::new(),
        Vec::new(),
        AppSettings::default(),
    ));
    bridge.set_more_devices(vec![DeviceInfoItem {
        endpoint_id: local.clone(),
        name: "我的工作机".to_string(),
        kind: DeviceInfoKind::LocalHost,
        platform: "windows".to_string(),
        online: Some(true),
        last_seen_at: None,
        relay_url: Some("https://relay.example.com".to_string()),
        direct_addrs: vec!["192.168.1.10:51820".to_string()],
        is_local: true,
        service_mode_summary: Some("独立桌面进程".to_string()),
    }]);
    let handle = cx.add_window(|window, cx| MainConsoleView::new(bridge.clone(), window, cx));
    let row_id = format!("sidebar-more-device-{}", local.as_str());
    let row_a = row_id.clone();
    let row_b = row_id.clone();

    cx.update_window(handle.into(), move |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("sidebar-group-more").is_some());
        assert!(
            window.try_find(row_id.clone()).is_none(),
            "更多分组默认必须收起"
        );
        window.click("sidebar-group-more", cx);
        assert!(
            window.try_find(row_a.clone()).is_some(),
            "点击分组标题后应展开只读设备条目"
        );
        window.click(row_b.clone(), cx);
        assert!(window.try_find("console-pane-device-info").is_some());
        assert!(window.try_find("device-info-copy-endpoint").is_some());
        assert!(
            window.try_find("console-pane-device-detail").is_none(),
            "只读设备页不得进入可操作设备详情页"
        );
        for forbidden_id in [
            "device-cmd-connect",
            "device-cmd-viewonly",
            "device-cmd-wol",
            "device-more-menu-trigger",
            "modal-rename-save",
            "modal-del-confirm",
        ] {
            assert!(
                window.try_find(forbidden_id).is_none(),
                "只读详情页不得出现操作入口：{forbidden_id}"
            );
        }
    })
    .unwrap();
}

/// 在真实 GPUI 窗口中验证重命名后台提交：失败保留弹层、输入与内联错误，成功后才关闭并更新设备名。
#[gpui_kit::test]
fn rename_device_modal_keeps_input_on_server_failure_and_closes_after_success(
    cx: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::test::TestWindowExt;

    cx.update(gpui_kit::init);
    let (inner, device) = make_bridge_with_device();
    let inner = Arc::new(inner);
    inner.inject_rename_device_error(Some("服务端拒绝重命名".to_string()));
    let handle = cx.add_window({
        let inner = inner.clone();
        move |window, cx| MainConsoleView::new(inner, window, cx)
    });

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("device-more-menu-trigger", cx);
        window.click("dev-menu-rename", cx);
        assert!(window.try_find("rename_device_input").is_some());
        window.input("新的设备名", cx);
        window.click("modal-rename-save", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, _cx| {
        window.render_frame(_cx);
        assert!(
            window.try_find("rename_device_input").is_some(),
            "服务端失败时必须保留重命名弹层"
        );
        let error = window.find("modal-rename-error");
        assert!(error.visible());
        assert_eq!(error.label(), Some("服务端拒绝重命名"));
        assert_eq!(
            window.find("rename_device_input").value(),
            Some("新的设备名")
        );
    })
    .unwrap();
    assert_eq!(inner.devices()[0].name, "办公主机");

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("modal-rename-save", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("rename_device_input").is_none(),
            "仅服务端确认成功后才关闭重命名弹层"
        );
    })
    .unwrap();
    assert_eq!(inner.devices()[0].name, "新的设备名");
    assert_eq!(inner.devices()[0].id, device.id);
}

/// 在真实 GPUI 窗口中验证删除设备后台提交：失败保留弹层与设备，成功后关闭弹层并移除设备。
#[gpui_kit::test]
fn delete_device_modal_keeps_device_on_server_failure_and_removes_after_success(
    cx: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::test::TestWindowExt;

    cx.update(gpui_kit::init);
    let (inner, device) = make_bridge_with_device();
    let inner = Arc::new(inner);
    inner.inject_remove_device_error(Some("服务端删除失败".to_string()));
    let handle = cx.add_window({
        let inner = inner.clone();
        move |window, cx| MainConsoleView::new(inner, window, cx)
    });

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("device-more-menu-trigger", cx);
        window.click("dev-menu-remove", cx);
        assert!(window.try_find("modal-del-confirm").is_some());
        window.click("modal-del-confirm", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("modal-del-confirm").is_some(),
            "服务端删除失败时不得提前关闭确认弹层"
        );
    })
    .unwrap();
    assert_eq!(inner.devices().len(), 1);
    assert_eq!(inner.devices()[0].id, device.id);

    cx.update_window(handle.into(), |_, window, cx| {
        window.click("modal-del-confirm", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("modal-del-confirm").is_none(),
            "服务端确认删除后才关闭弹层"
        );
    })
    .unwrap();
    assert!(inner.devices().is_empty());
}
