//! Host 重绑定与 fresh list 原子提交回归。
//!
//! @author kongweiguang

use super::*;

/// Host 重绑定必须等注册后的权威清单对账，才能清解绑并恢复动态信任。
#[tokio::test]
async fn host_rebind_waits_for_fresh_list_before_restoring_dynamic_trust() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    use nndesk_domain::{AccessPolicy, EndpointIdentity};
    use nndesk_host::cloud_sync::{HostCloudSyncManager, StoredHostAccountSession};
    use nndesk_infrastructure::HostCloudBindingStateDto;
    use std::sync::Arc;

    let removed_ep = EndpointIdentity::parse("b".repeat(64)).expect("removed endpoint");
    let (url, state, server_task) = spawn_host_cloud_mock(HostCloudMockState {
        register_name: "Fresh-List-Host".to_string(),
        devices: vec![serde_json::json!({
            "endpoint_id": removed_ep.as_str(),
            "name": "Removed-During-Rebind",
            "os": "windows",
            "role": "host",
            "favorite": false,
            "wol_mac": null,
            "wol_broadcast": null,
            "wol_port": null,
            "relay_url": null,
            "direct_addrs": [],
            "last_seen_at": "2026-01-01T00:00:00Z",
            "online": true
        })],
        ..HostCloudMockState::default()
    })
    .await;
    let (_dir, host) = start_cloud_test_host().await;
    let mgr = HostCloudSyncManager::new(
        tokio::runtime::Handle::current(),
        Arc::clone(host.vault()),
        Arc::clone(host.endpoint()),
        Arc::clone(host.orchestrator()),
        AccessPolicy::default(),
        true,
        "Initial-Host".to_string(),
    )
    .expect("create manager");
    let session = StoredHostAccountSession {
        server_url: url.clone(),
        username: "alice".to_string(),
        token: "token-alice".to_string(),
        user_id: Some("user-1".to_string()),
        relay_url: None,
        relay_quic_port: None,
        relay_stun_ports: None,
        relay_quic_cert_pem: None,
        nat_discovery: None,
    };
    let has_trust = |endpoint: &EndpointIdentity| {
        host.orchestrator()
            .access_policy()
            .trusted_peers
            .iter()
            .any(|record| &record.peer_endpoint == endpoint && !record.revoked)
    };

    mgr.store_session_without_sync(session)
        .await
        .expect("store session");
    mgr.sync_and_restart_heartbeat().await;
    assert!(has_trust(&removed_ep), "初始清单应建立动态信任");
    state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .unbound_register = true;
    mgr.sync_and_restart_heartbeat().await;
    assert_eq!(mgr.binding_state(), HostCloudBindingStateDto::Unbound);
    assert!(!has_trust(&removed_ep), "409 后必须立即撤销动态信任");

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let release = Arc::new(tokio::sync::Notify::new());
    {
        let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
        guard.unbound_register = false;
        guard.list_gate = Some((entered_tx, Arc::clone(&release)));
    }
    let mgr_rebind = Arc::clone(&mgr);
    let rebind_task = tokio::spawn(async move {
        mgr_rebind
            .rebind_local_host_and_restart_heartbeat("op-fresh-list")
            .await
    });
    tokio::time::timeout(Duration::from_secs(4), entered_rx)
        .await
        .expect("wait post-register list gate")
        .expect("post-register list signal");

    // 注册响应已成功、权威列表仍挂起；移除对端后放行的响应就是本次 fresh list。
    state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .devices
        .clear();
    let binding_while_list_pending = mgr.binding_state();
    let trust_while_list_pending = has_trust(&removed_ep);
    release.notify_one();
    let rebind_result = tokio::time::timeout(Duration::from_secs(4), rebind_task)
        .await
        .expect("rebind join timeout")
        .expect("rebind task panicked");
    let binding_after_rebind = mgr.binding_state();
    let trust_after_rebind = has_trust(&removed_ep);

    mgr.shutdown().await;
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
    server_task.abort();

    rebind_result.expect("fresh list rebind should succeed");
    assert_eq!(
        binding_while_list_pending,
        HostCloudBindingStateDto::Unbound,
        "注册成功但 fresh list 未对账前必须保持 Unbound"
    );
    assert!(
        !trust_while_list_pending,
        "Host 旧清单不得在列表挂起期间恢复动态信任"
    );
    assert_eq!(binding_after_rebind, HostCloudBindingStateDto::Bound);
    assert!(!trust_after_rebind, "新清单已移除的对端不得恢复信任");
}
