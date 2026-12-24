//! Wave 2 桌面端服务端权威设备同步回归：服务端优先变更、名称回拉、原子对账、账号隔离与委派折叠。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use crossbeam_channel::unbounded;
use nndesk_application::{
    ShutdownDeadline,
    ports::{storage::DeviceRepository, transport::TransportEndpoint},
};
use nndesk_desktop::{runtime::DesktopRuntime, service_host_client::ServiceHostClient};
use nndesk_domain::{
    AccessMode, EndpointIdentity, MacAddress, QuickAppLaunchMode, QuickLaunchApp,
    QuickLaunchPreset, StreamProfile, WakeOnLanConfig,
};
use nndesk_infrastructure::{DataDirLayout, HostServiceSnapshot};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use uuid::Uuid;

#[derive(Default)]
struct SyncMockState {
    users: HashMap<String, String>,
    tokens: HashMap<String, String>,
    devices: HashMap<String, Value>,
    register_requests: Vec<Value>,
    patch_requests: Vec<(String, Value)>,
    deleted_endpoints: Vec<String>,
    fail_patch: bool,
    malformed_get: bool,
    unbound_register: bool,
    devices_override: Option<Vec<Value>>,
}

async fn spawn_sync_mock() -> (
    String,
    Arc<Mutex<SyncMockState>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let state = Arc::new(Mutex::new(SyncMockState::default()));
    let state_loop = Arc::clone(&state);
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let st = Arc::clone(&state_loop);
            tokio::spawn(async move {
                handle_conn(stream, st).await;
            });
        }
    });
    (url, state, task)
}

async fn handle_conn(mut stream: TcpStream, state: Arc<Mutex<SyncMockState>>) {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        let Ok(n) = stream.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let mut parts = lines.next().unwrap_or_default().split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut content_len = 0usize;
    let mut bearer = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.trim().eq_ignore_ascii_case("authorization")
                && let Some(tok) = v.trim().strip_prefix("Bearer ")
            {
                bearer = Some(tok.trim().to_owned());
            }
        }
    }
    let body_start = header_end + 4;
    while buf.len() < body_start + content_len {
        let Ok(n) = stream.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body: Value =
        serde_json::from_slice(&buf[body_start..(body_start + content_len).min(buf.len())])
            .unwrap_or(Value::Null);
    let (status, resp) = route(&method, &path, bearer.as_deref(), &body, &state);
    let payload = serde_json::to_vec(&resp).unwrap_or_default();
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(&payload).await;
    let _ = stream.shutdown().await;
}

fn route(
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: &Value,
    state: &Arc<Mutex<SyncMockState>>,
) -> (&'static str, Value) {
    let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
    match (method, path) {
        ("GET", "/api/v1/health") => (
            "200 OK",
            json!({
                "status": "ok",
                "version": "0.2.0-test",
                "relay_url": null,
                "embedded_relay_enabled": false,
                "registration_mode": "open"
            }),
        ),
        ("POST", "/api/v1/auth/register") | ("POST", "/api/v1/auth/login") => {
            let username = body["username"].as_str().unwrap_or_default().to_owned();
            let password = body["password"].as_str().unwrap_or_default().to_owned();
            if method.ends_with("login")
                && guard.users.get(&username).map(String::as_str) != Some(password.as_str())
            {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "密码错误" } }),
                );
            }
            guard.users.insert(username.clone(), password);
            let token = format!("tok-{}", Uuid::new_v4());
            guard.tokens.insert(token.clone(), username.clone());
            let user_id = format!("u-{username}");
            (
                if method.ends_with("register") {
                    "201 Created"
                } else {
                    "200 OK"
                },
                json!({
                    "token": token,
                    "expires_at": "2030-01-01T00:00:00Z",
                    "user": { "id": user_id, "username": username }
                }),
            )
        }
        ("GET", "/api/v1/auth/me") => {
            let Some(username) = bearer.and_then(|t| guard.tokens.get(t)).cloned() else {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            };
            (
                "200 OK",
                json!({
                    "id": format!("u-{username}"),
                    "username": username,
                    "device_count": guard.devices.len() as u64
                }),
            )
        }
        ("POST", "/api/v1/devices/register") => {
            if bearer.and_then(|t| guard.tokens.get(t)).is_none() {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            }
            guard.register_requests.push(body.clone());
            if guard.unbound_register {
                return (
                    "409 Conflict",
                    json!({ "error": { "code": "device_unbound", "message": "设备已被账号解绑" } }),
                );
            }
            let ep = body["endpoint_id"].as_str().unwrap_or_default().to_owned();
            let role = body["role"].as_str().unwrap_or("host").to_owned();
            let incoming_name = body["name"].as_str().unwrap_or("Node").to_owned();
            let existing_name = guard
                .devices
                .get(&ep)
                .and_then(|view| view["name"].as_str())
                .map(str::to_owned)
                .filter(|name| !nndesk_application::is_placeholder_device_name(name));
            let name = if body["rebind"].as_bool().unwrap_or(false) {
                incoming_name
            } else {
                existing_name.unwrap_or(incoming_name)
            };
            let view = json!({
                "endpoint_id": ep,
                "name": name,
                "os": body["os"].as_str().unwrap_or("windows"),
                "role": role,
                "favorite": guard
                    .devices
                    .get(&ep)
                    .and_then(|v| v["favorite"].as_bool())
                    .unwrap_or(false),
                "wol_mac": guard.devices.get(&ep).map(|v| v["wol_mac"].clone()).unwrap_or(Value::Null),
                "wol_broadcast": guard.devices.get(&ep).map(|v| v["wol_broadcast"].clone()).unwrap_or(Value::Null),
                "wol_port": guard.devices.get(&ep).map(|v| v["wol_port"].clone()).unwrap_or(Value::Null),
                "host_endpoint_id": body["host_endpoint_id"],
                "client_kind": body["client_kind"],
                "relay_url": body["relay_url"],
                "direct_addrs": body["direct_addrs"],
                "last_seen_at": "2026-12-05T00:00:00Z",
                "online": true
            });
            guard.devices.insert(ep, view.clone());
            ("200 OK", view)
        }
        ("POST", "/api/v1/devices/heartbeat") => {
            let ep = body["endpoint_id"].as_str().unwrap_or_default();
            if let Some(view) = guard.devices.get_mut(ep) {
                view["online"] = json!(true);
                return ("200 OK", view.clone());
            }
            (
                "404 Not Found",
                json!({ "error": { "code": "not_found", "message": "未注册" } }),
            )
        }
        ("GET", p) if p.starts_with("/api/v1/devices") => {
            if bearer.and_then(|t| guard.tokens.get(t)).is_none() {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            }
            if guard.malformed_get {
                return ("200 OK", json!({ "controller_endpoint_ids": [] }));
            }
            let devices = guard
                .devices_override
                .clone()
                .unwrap_or_else(|| guard.devices.values().cloned().collect());
            let controllers: Vec<String> = guard
                .devices
                .iter()
                .filter(|(_, v)| v["role"].as_str() == Some("controller"))
                .map(|(ep, _)| ep.clone())
                .collect();
            (
                "200 OK",
                json!({ "devices": devices, "controller_endpoint_ids": controllers }),
            )
        }
        ("PATCH", p) if p.starts_with("/api/v1/devices/") => {
            if bearer.and_then(|t| guard.tokens.get(t)).is_none() {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            }
            let ep = p.trim_start_matches("/api/v1/devices/").to_owned();
            guard.patch_requests.push((ep.clone(), body.clone()));
            if guard.fail_patch {
                return (
                    "500 Internal Server Error",
                    json!({ "error": { "code": "internal", "message": "模拟补丁失败" } }),
                );
            }
            if let Some(entry) = guard.devices.get_mut(&ep) {
                if let Some(name) = body["name"].as_str() {
                    entry["name"] = json!(name);
                }
                if let Some(fav) = body["favorite"].as_bool() {
                    entry["favorite"] = json!(fav);
                }
                if body.get("wol_mac").is_some() {
                    entry["wol_mac"] = body["wol_mac"].clone();
                    entry["wol_broadcast"] = body["wol_broadcast"].clone();
                    entry["wol_port"] = body["wol_port"].clone();
                }
                return ("200 OK", entry.clone());
            }
            (
                "404 Not Found",
                json!({ "error": { "code": "not_found", "message": "设备不存在" } }),
            )
        }
        ("DELETE", p) if p.starts_with("/api/v1/devices/") => {
            let ep = p.trim_start_matches("/api/v1/devices/").to_owned();
            guard.deleted_endpoints.push(ep.clone());
            guard.devices.remove(&ep);
            ("200 OK", json!({ "ok": true }))
        }
        ("POST", "/api/v1/auth/logout") => ("200 OK", json!({ "ok": true })),
        _ => (
            "404 Not Found",
            json!({ "error": { "code": "not_found", "message": "未知接口" } }),
        ),
    }
}

fn insert_host(state: &Arc<Mutex<SyncMockState>>, ep: &EndpointIdentity, name: &str) {
    state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .devices
        .insert(
            ep.as_str().to_owned(),
            json!({
                "endpoint_id": ep.as_str(),
                "name": name,
                "os": "windows",
                "role": "host",
                "favorite": true,
                "wol_mac": "AA:BB:CC:DD:EE:FF",
                "wol_broadcast": "255.255.255.255",
                "wol_port": 7,
                "relay_url": null,
                "direct_addrs": [],
                "last_seen_at": "2026-12-05T00:00:00Z",
                "online": false
            }),
        );
}

#[test]
fn server_first_mutations_pullback_prune_malformed_and_logout() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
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
    let remote_ep = EndpointIdentity::parse("b".repeat(64)).expect("remote ep");
    insert_host(&server, &remote_ep, "Remote-Initial");
    bridge
        .register_account(&url, "alice", "pass-123", None)
        .expect("register");
    assert!(desktop.account_sync.active_account_scope().is_some());
    bridge.sync_account_devices().expect("sync");
    let remote = bridge
        .devices()
        .into_iter()
        .find(|d| d.endpoint_id == remote_ep)
        .expect("remote visible");
    assert!(remote.favorite);
    assert_eq!(remote.wol.as_ref().map(|w| w.port), Some(7));

    bridge
        .rename_device(remote.id, "Studio".to_owned())
        .expect("server-first rename");
    let last_patch = server
        .lock()
        .unwrap()
        .patch_requests
        .last()
        .cloned()
        .unwrap();
    assert_eq!(last_patch.0, remote_ep.as_str());
    assert_eq!(last_patch.1, json!({ "name": "Studio" }));
    assert_eq!(
        bridge
            .devices()
            .into_iter()
            .find(|d| d.id == remote.id)
            .unwrap()
            .name,
        "Studio"
    );

    let updated = bridge.toggle_favorite(remote.id).expect("unfavorite");
    assert!(!updated.favorite);
    let last_patch = server
        .lock()
        .unwrap()
        .patch_requests
        .last()
        .cloned()
        .unwrap();
    assert_eq!(last_patch.1, json!({ "favorite": false }));

    let mut wol = WakeOnLanConfig::new(MacAddress::parse("AA:BB:CC:DD:EE:FF").expect("mac"));
    wol.broadcast_addr = "255.255.255.255".to_owned();
    wol.port = 7;
    rt_handle
        .block_on(
            desktop
                .account_sync
                .configure_synced_device_wol(&remote_ep, Some(wol)),
        )
        .expect("set wol");
    let last_patch = server
        .lock()
        .unwrap()
        .patch_requests
        .last()
        .cloned()
        .unwrap();
    assert_eq!(last_patch.1["wol_port"], json!(7));
    assert_eq!(last_patch.1["wol_mac"], json!("AA:BB:CC:DD:EE:FF"));
    assert!(
        bridge
            .devices()
            .into_iter()
            .find(|d| d.id == remote.id)
            .unwrap()
            .wol
            .is_some()
    );
    rt_handle
        .block_on(
            desktop
                .account_sync
                .configure_synced_device_wol(&remote_ep, None),
        )
        .expect("clear wol");
    let last_patch = server
        .lock()
        .unwrap()
        .patch_requests
        .last()
        .cloned()
        .unwrap();
    assert_eq!(
        last_patch.1,
        json!({ "wol_mac": null, "wol_broadcast": null, "wol_port": null })
    );
    assert!(
        bridge
            .devices()
            .into_iter()
            .find(|d| d.id == remote.id)
            .unwrap()
            .wol
            .is_none()
    );

    // 服务端失败时本地缓存与 SQLite 均保持不变并返回真实错误。
    server.lock().unwrap().fail_patch = true;
    let before_name = bridge
        .devices()
        .into_iter()
        .find(|d| d.id == remote.id)
        .unwrap()
        .name;
    let err = bridge
        .rename_device(remote.id, "Should-Fail".to_owned())
        .expect_err("failed patch must error");
    assert!(err.contains("模拟补丁失败"), "err={err}");
    assert_eq!(
        bridge
            .devices()
            .into_iter()
            .find(|d| d.id == remote.id)
            .unwrap()
            .name,
        before_name
    );
    server.lock().unwrap().fail_patch = false;

    // 服务端权威名称回拉更新本地设置与编排器，不触发额外 PATCH 写回。
    let self_ep = desktop.endpoint.local_endpoint_id();
    server
        .lock()
        .unwrap()
        .devices
        .get_mut(self_ep.as_str())
        .unwrap()["name"] = json!("Server-Canonical");
    let patches_before = server.lock().unwrap().patch_requests.len();
    let regs_before = server.lock().unwrap().register_requests.len();
    bridge.sync_account_devices().expect("sync pullback");
    assert_eq!(bridge.settings().device_name, "Server-Canonical");
    assert_eq!(desktop.host_orchestrator.host_name(), "Server-Canonical");
    assert_eq!(
        server.lock().unwrap().patch_requests.len(),
        patches_before,
        "回拉不得触发 PATCH 写回循环"
    );
    assert_eq!(
        server.lock().unwrap().register_requests.len(),
        regs_before + 1
    );
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(server.lock().unwrap().patch_requests.len(), patches_before);

    // 空列表原子剪除账号关联但保留设备行里的预设与快速应用。
    bridge
        .upsert_preset(
            remote.id,
            QuickLaunchPreset {
                id: Uuid::new_v4(),
                name: "Preset-A".to_owned(),
                description: "desc".to_owned(),
                profile: StreamProfile::balanced(),
                preferred_display_id: Some(0),
                access_mode: AccessMode::FullControl,
            },
        )
        .expect("upsert preset");
    rt_handle
        .block_on(desktop.device_repo.upsert_quick_app_atomic(
            remote.id,
            QuickLaunchApp {
                id: Uuid::new_v4(),
                launch_mode: QuickAppLaunchMode::DesktopQuick,
                app_id: Some("app-a".to_owned()),
                name: "App-A".to_owned(),
                executable_path: "C:\\AppA.exe".to_owned(),
                args: Vec::new(),
                icon_key: None,
            },
        ))
        .expect("upsert quick app");
    server.lock().unwrap().devices_override = Some(Vec::new());
    bridge.sync_account_devices().expect("prune sync");
    assert!(!bridge.devices().iter().any(|d| d.id == remote.id));
    let retained = rt_handle
        .block_on(desktop.device_repo.get_device(remote.id))
        .expect("query retained")
        .expect("row retained");
    assert_eq!(retained.presets.len(), 1);
    assert_eq!(retained.quick_apps.len(), 1);

    // 恢复有效快照（含一台主控端）后再返回缺少 devices 的畸形 JSON，保留上次有效快照。
    server.lock().unwrap().devices_override = None;
    insert_host(&server, &remote_ep, "Remote-Back");
    let mobile_ep = EndpointIdentity::parse("e".repeat(64)).expect("mobile ep");
    server.lock().unwrap().devices.insert(
        mobile_ep.as_str().to_owned(),
        json!({
            "endpoint_id": mobile_ep.as_str(),
            "name": "Pixel",
            "os": "android",
            "role": "controller",
            "favorite": false,
            "wol_mac": null,
            "wol_broadcast": null,
            "relay_url": null,
            "direct_addrs": [],
            "last_seen_at": "2026-12-05T00:00:00Z",
            "online": true
        }),
    );
    bridge.sync_account_devices().expect("restore sync");
    assert!(bridge.devices().iter().any(|d| d.endpoint_id == remote_ep));
    assert!(
        bridge
            .more_devices()
            .iter()
            .any(|d| d.endpoint_id == mobile_ep)
    );
    server.lock().unwrap().malformed_get = true;
    let malformed_err = bridge
        .sync_account_devices()
        .expect_err("malformed must fail");
    assert!(!malformed_err.is_empty());
    assert!(bridge.devices().iter().any(|d| d.endpoint_id == remote_ep));
    assert!(
        bridge
            .more_devices()
            .iter()
            .any(|d| d.endpoint_id == mobile_ep),
        "畸形响应不得清空上次有效的「更多」投影"
    );

    // 登出后立即只展示本地来源，并清空「更多」与动态信任。
    bridge.logout_account().expect("logout");
    assert!(
        bridge.devices().is_empty(),
        "after logout: {:?}",
        bridge.devices()
    );
    let more = bridge.more_devices();
    assert_eq!(more.len(), 1);
    assert!(more[0].is_local);
    assert!(desktop.account_sync.controller_endpoints().is_empty());

    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();
}

#[test]
fn delegated_desktop_controller_association_fold_and_account_switch_isolation() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url_a, server_a, task_a) = rt_handle.block_on(spawn_sync_mock());
    let (url_b, server_b, task_b) = rt_handle.block_on(spawn_sync_mock());
    let host_ep = EndpointIdentity::parse("c".repeat(64)).expect("host ep");
    let remote_a = EndpointIdentity::parse("a".repeat(64)).expect("remote a");
    let remote_b = EndpointIdentity::parse("d".repeat(64)).expect("remote b");
    insert_host(&server_a, &host_ep, "Service-Host");
    insert_host(&server_a, &remote_a, "Account-A-Remote");
    insert_host(&server_b, &remote_b, "Account-B-Host");
    let snap = HostServiceSnapshot {
        config_revision: None,
        endpoint_id: host_ep.clone(),
        direct_addrs: Vec::new(),
        relay_url: None,
        relay_connected: false,
        observed_public_addrs: 0,
        relay_last_error: None,
        host_name: "Service-Host".to_owned(),
        current_pin: "123456".to_owned(),
        allow_incoming: true,
        allow_file_transfer: true,
        identity_adopted: true,
        incoming_controllers: Vec::new(),
        hardware_codec: None,
        assist_auth_mode: None,
        allow_same_account: None,
        unattended_password_configured: None,
    };
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        r"\\.\pipe\nndesk-unused-wave2-pipe".to_owned(),
        rt_handle.handle().clone(),
        snap,
        tx,
    );
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start_with_service_host(
            rt_handle.handle().clone(),
            layout,
            true,
            Some(client),
        ))
        .expect("desktop delegated");
    let bridge = desktop.ui_bridge();
    let desktop_ep = desktop.endpoint.local_endpoint_id();

    bridge
        .register_account(&url_a, "alice", "pass-a", None)
        .expect("register A");
    let reg = server_a
        .lock()
        .unwrap()
        .register_requests
        .last()
        .cloned()
        .expect("register req");
    assert_eq!(reg["endpoint_id"], json!(desktop_ep.as_str()));
    assert_eq!(reg["role"], json!("controller"));
    assert_eq!(reg["host_endpoint_id"], json!(host_ep.as_str()));
    assert_eq!(reg["client_kind"], json!("desktop"));
    assert!(!reg["rebind"].as_bool().unwrap_or(false));

    let more = bridge.more_devices();
    assert_eq!(more.len(), 1, "V 必须折叠且仅展示本机 H：{more:?}");
    assert_eq!(more[0].endpoint_id, host_ep);
    assert!(bridge.devices().iter().any(|d| d.endpoint_id == remote_a));
    assert!(
        desktop
            .account_sync
            .controller_endpoints()
            .contains(&desktop_ep)
    );
    assert!(
        desktop
            .host_orchestrator
            .access_policy()
            .trusted_peers
            .iter()
            .any(|tp| tp.peer_endpoint == desktop_ep && !tp.revoked),
        "折叠展示不得移除同账号主控免密白名单中的 V"
    );
    assert_eq!(
        desktop.account_sync.active_account_scope().unwrap().user_id,
        "u-alice"
    );

    // 切换账号 B：列表、更多与信任都只来自 B 的账号范围。
    bridge
        .login_account(&url_b, "bob", "pass-b")
        .expect("login B");
    bridge.sync_account_devices().expect("sync B");
    let devices_b = bridge.devices();
    assert!(
        devices_b.iter().all(|d| d.endpoint_id != remote_a),
        "账号 A 主机不得残留到 B 的列表：{devices_b:?}"
    );
    assert!(
        devices_b
            .iter()
            .any(|d| d.endpoint_id == remote_b && d.name == "Account-B-Host")
    );
    let more_b = bridge.more_devices();
    assert_eq!(more_b.len(), 1, "账号 B 仅展示本机服务 H：{more_b:?}");
    assert!(more_b[0].is_local && more_b[0].endpoint_id == host_ep);
    assert!(more_b.iter().all(
        |item| item.is_local || (item.endpoint_id != host_ep && item.endpoint_id != desktop_ep)
    ));
    assert!(
        desktop
            .host_orchestrator
            .access_policy()
            .trusted_peers
            .iter()
            .all(|tp| tp.peer_endpoint != remote_a)
    );
    assert!(
        rt_handle
            .block_on(
                desktop
                    .device_repo
                    .list_account_devices(&nndesk_domain::AccountScope::new(&url_a, "u-alice"))
            )
            .expect("list A scope")
            .iter()
            .any(|d| d.endpoint_id == remote_a)
    );
    assert!(
        rt_handle
            .block_on(
                desktop
                    .device_repo
                    .list_account_devices(&nndesk_domain::AccountScope::new(&url_b, "u-bob"))
            )
            .expect("list B scope")
            .iter()
            .all(|d| d.endpoint_id != remote_a && d.endpoint_id != host_ep)
    );

    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task_a.abort();
    task_b.abort();
}

#[test]
fn unbound_409_stops_auto_register_and_explicit_rebind_clears_state() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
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
        .register_account(&url, "carol", "pass-c", None)
        .expect("register");
    assert_eq!(
        server.lock().unwrap().register_requests.last().unwrap()["rebind"],
        json!(true)
    );

    // 服务端返回 409 device_unbound 后，后续普通同步不得再 POST register。
    server.lock().unwrap().unbound_register = true;
    bridge
        .sync_account_devices()
        .expect("unbound sync still lists");
    assert!(desktop.account_sync.local_host_unbound());
    let regs_unbound = server.lock().unwrap().register_requests.len();
    bridge.sync_account_devices().expect("second sync");
    assert_eq!(
        server.lock().unwrap().register_requests.len(),
        regs_unbound,
        "被解绑后不得自动重注册"
    );
    assert!(desktop.account_sync.local_host_unbound());

    // 服务端恢复允许绑定后，仅显式 rebind 携带 rebind=true 并清除未绑定状态。
    server.lock().unwrap().unbound_register = false;
    bridge.rebind_local_host().expect("explicit rebind");
    let last_reg = server
        .lock()
        .unwrap()
        .register_requests
        .last()
        .cloned()
        .expect("rebind reg");
    assert_eq!(last_reg["rebind"], json!(true));
    assert!(!desktop.account_sync.local_host_unbound());
    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();
}
