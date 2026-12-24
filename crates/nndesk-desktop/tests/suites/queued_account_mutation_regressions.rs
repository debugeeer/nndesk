//! 排队设备变更与独立重绑定的跨账号代次隔离回归。
//!
//! @author kongweiguang

use super::*;

/// 设备变更类型，统一驱动改名、删除与 WoL 三条跨账号隔离路径。
#[derive(Clone, Copy)]
enum QueuedDeviceMutation {
    Rename,
    Remove,
    ConfigureWol,
}

/// 在下一次 `sync_lock` 获取前安装可释放门控，返回到达通知与放行句柄。
/// 门控只暂停当前操作，后续切号登录不再消费该观察点，因此无需定时睡眠猜测排队状态。
fn gate_next_sync_lock(
    manager: &nndesk_desktop::account_sync::AccountSyncManager,
) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    manager.set_next_sync_lock_hook_for_test(Arc::new(move || {
        let _ = entered_tx.send(());
        tokio::task::block_in_place(|| {
            let receiver = release_rx.lock().unwrap_or_else(|p| p.into_inner());
            let _ = receiver.recv_timeout(Duration::from_secs(5));
        });
    }));
    (entered_rx, release_tx)
}

/// 验证一个在账号 A 发起、于锁门控期间切到账号 B 的设备变更不会触达 B。
fn run_queued_device_mutation_case(mutation: QueuedDeviceMutation) {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url_a, server_a, task_a) = rt_handle.block_on(spawn_sync_mock());
    let (url_b, server_b, task_b) = rt_handle.block_on(spawn_sync_mock());
    let remote_ep = EndpointIdentity::parse("b".repeat(64)).expect("shared remote ep");
    insert_host(&server_a, &remote_ep, "Remote-Account-A");
    insert_host(&server_b, &remote_ep, "Remote-Account-B");
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let bridge = desktop.ui_bridge();
    bridge
        .register_account(&url_a, "alice", "pass-123", None)
        .expect("register A");
    let device_id = bridge
        .devices()
        .into_iter()
        .find(|device| device.endpoint_id == remote_ep)
        .expect("account A remote device")
        .id;

    let (entered_rx, release_tx) = gate_next_sync_lock(&desktop.account_sync);
    let bridge_operation = Arc::clone(&bridge);
    let operation_handle = std::thread::spawn(move || match mutation {
        QueuedDeviceMutation::Rename => bridge_operation
            .rename_device(device_id, "Queued-OLD-A-Name".to_string())
            .map(|_| ()),
        QueuedDeviceMutation::Remove => bridge_operation.remove_device(device_id),
        QueuedDeviceMutation::ConfigureWol => bridge_operation
            .configure_device_wol(
                device_id,
                Some(WakeOnLanConfig {
                    mac_address: MacAddress::parse("11:22:33:44:55:66").expect("mac"),
                    broadcast_addr: "192.168.50.255".to_string(),
                    port: 9,
                }),
            )
            .map(|_| ()),
    });
    entered_rx
        .recv_timeout(Duration::from_secs(4))
        .expect("operation must reach sync-lock gate");

    // 操作停在锁获取前时完整完成 A→B 切号及 B 的首次同步，构造真实的跨账号排队窗口。
    bridge
        .login_account(&url_b, "bob", "pass-b")
        .expect("login B while old operation is queued");
    assert!(
        desktop
            .account_sync
            .active_account_scope()
            .is_some_and(|scope| scope.user_id == "u-bob")
    );
    let before_b = {
        let guard = server_b.lock().unwrap_or_else(|p| p.into_inner());
        (
            guard.patch_requests.clone(),
            guard.deleted_endpoints.clone(),
            guard.devices.get(remote_ep.as_str()).cloned(),
        )
    };

    release_tx.send(()).expect("release queued operation");
    let operation_result = operation_handle.join().expect("operation thread join");
    let after_b = {
        let guard = server_b.lock().unwrap_or_else(|p| p.into_inner());
        (
            guard.patch_requests.clone(),
            guard.deleted_endpoints.clone(),
            guard.devices.get(remote_ep.as_str()).cloned(),
        )
    };
    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task_a.abort();
    task_b.abort();

    let err = operation_result.expect_err("stale account A mutation must be rejected");
    assert!(err.contains("账号会话已切换"), "err={err}");
    assert_eq!(after_b.0, before_b.0, "新账号不得收到旧 PATCH");
    assert_eq!(after_b.1, before_b.1, "新账号不得收到旧 DELETE");
    assert_eq!(after_b.2, before_b.2, "新账号服务端设备不得被旧操作修改");
    assert!(
        server_a
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .patch_requests
            .is_empty(),
        "排队操作也不应在旧账号补发变更"
    );
}

#[test]
fn queued_rename_after_account_switch_is_rejected_without_touching_new_account() {
    run_queued_device_mutation_case(QueuedDeviceMutation::Rename);
}

#[test]
fn queued_remove_after_account_switch_is_rejected_without_touching_new_account() {
    run_queued_device_mutation_case(QueuedDeviceMutation::Remove);
}

#[test]
fn queued_wol_after_account_switch_is_rejected_without_touching_new_account() {
    run_queued_device_mutation_case(QueuedDeviceMutation::ConfigureWol);
}

#[test]
fn queued_standalone_rebind_preserves_new_account_unbound_state_and_sends_no_request() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url_a, server_a, task_a) = rt_handle.block_on(spawn_sync_mock());
    let (url_b, server_b, task_b) = rt_handle.block_on(spawn_sync_mock());
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let bridge = desktop.ui_bridge();
    bridge
        .register_account(&url_a, "alice", "pass-123", None)
        .expect("register A");
    server_a
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .unbound_register = true;
    bridge
        .sync_account_devices()
        .expect("mark account A unbound");
    assert!(desktop.account_sync.local_host_unbound());

    let (entered_rx, release_tx) = gate_next_sync_lock(&desktop.account_sync);
    let bridge_rebind = Arc::clone(&bridge);
    let rebind_handle = std::thread::spawn(move || bridge_rebind.rebind_local_host());
    entered_rx
        .recv_timeout(Duration::from_secs(4))
        .expect("rebind must reach sync-lock gate");

    // 切号并让 B 自身进入 Unbound；随后恢复 B 的注册响应，仅用于区分旧重绑是否误发请求。
    bridge
        .login_account(&url_b, "bob", "pass-b")
        .expect("login B while rebind is queued");
    server_b
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .unbound_register = true;
    bridge
        .sync_account_devices()
        .expect("mark account B unbound");
    assert!(desktop.account_sync.local_host_unbound());
    server_b
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .unbound_register = false;
    let registrations_before = server_b
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .register_requests
        .len();

    release_tx.send(()).expect("release queued rebind");
    let rebind_result = rebind_handle.join().expect("rebind thread join");
    let registrations_after = server_b
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .register_requests
        .clone();
    let unbound_after = desktop.account_sync.local_host_unbound();
    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task_a.abort();
    task_b.abort();

    let err = rebind_result.expect_err("stale standalone rebind must fail");
    assert!(
        err.contains("账号会话已切换") || err.contains("重绑定"),
        "err={err}"
    );
    assert_eq!(
        registrations_after.len(),
        registrations_before,
        "新账号不得收到旧重绑注册"
    );
    assert!(unbound_after, "过期重绑不得清除新账号自身的 Unbound 标记");
}
