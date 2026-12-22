// @author kongweiguang

use super::*;

/// 构造用于被动发现状态机测试的确定性节点记录。
fn make_item(seed: u8, port: u16, last_updated: Option<u64>) -> (PublicKey, AddressLookupItem) {
    let id = iroh_base::SecretKey::from_bytes(&[seed; 32]).public();
    let data = EndpointData::from_iter([iroh_base::TransportAddr::Ip(
        ([192, 168, 1, seed], port).into(),
    )]);
    (
        id,
        AddressLookupItem::new(EndpointInfo::from_parts(id, data), NAME, last_updated),
    )
}

/// 构造与节点记录对应的发现事件，减少断言处的重复样板代码。
fn discovered_event(item: &AddressLookupItem) -> DiscoveryEvent {
    DiscoveryEvent::Discovered {
        endpoint_info: item.endpoint_info().clone(),
        last_updated: item.last_updated(),
    }
}

/// 验证变更优先与未变更节点的周期性保活节流边界。
#[test]
fn subscriber_discovery_heartbeat_is_throttled_and_refreshes_stable_peers() {
    let t0 = std::time::Instant::now();
    let interval = Duration::from_secs(5);

    // 内容变化时即使紧接上次广播也必须立即通知。
    assert!(should_emit_subscriber_discovery(true, None, t0, interval));
    assert!(should_emit_subscriber_discovery(
        true,
        Some(t0),
        t0 + Duration::from_millis(700),
        interval
    ));

    // 首次未变化事件无历史时间戳，应立即放行。
    assert!(should_emit_subscriber_discovery(false, None, t0, interval));

    // 刷新周期内的重复事件必须被节流（覆盖常规 700ms 与边界 4999ms）。
    assert!(!should_emit_subscriber_discovery(
        false,
        Some(t0),
        t0 + Duration::from_millis(700),
        interval
    ));
    assert!(!should_emit_subscriber_discovery(
        false,
        Some(t0),
        t0 + Duration::from_millis(4999),
        interval
    ));

    // 达到刷新周期后应放行一次保活广播。
    assert!(should_emit_subscriber_discovery(
        false,
        Some(t0),
        t0 + Duration::from_secs(5),
        interval
    ));
}

/// 验证真实状态机下新订阅快照回放不会饿死既有订阅者的周期保活广播，并覆盖满/关通道。
#[test]
fn subscribe_snapshot_replay_does_not_starve_existing_subscriber_heartbeat() {
    let (id_a, item_a) = make_item(11, 1234, Some(42));
    let (_, item_b) = make_item(12, 5678, Some(42));
    let expected_a = discovered_event(&item_a);
    let t0 = std::time::Instant::now();

    let mut state = MdnsPassiveState::new();

    // t0：注册 sub_a 并完成首次被动发现广播。
    let (sub_a_tx, mut sub_a_rx) = mpsc::channel(4);
    assert!(state.on_subscribe(sub_a_tx));
    assert!(sub_a_rx.try_recv().is_err());

    assert!(state.cache_discovered(item_a.clone()));
    assert!(state.emit_passive_discovered(id_a, &item_a, true, t0, SUBSCRIBER_REFRESH_INTERVAL));
    assert_eq!(sub_a_rx.try_recv().unwrap(), expected_a);
    assert!(sub_a_rx.try_recv().is_err());

    // 模拟 t0 + 2s：sub_b 接入，仅 sub_b 收到单播快照，sub_a 不应收到多余事件。
    let (sub_b_tx, mut sub_b_rx) = mpsc::channel(4);
    assert!(state.on_subscribe(sub_b_tx));
    assert_eq!(sub_b_rx.try_recv().unwrap(), expected_a);
    assert!(sub_b_rx.try_recv().is_err());
    assert!(sub_a_rx.try_recv().is_err());
    assert_eq!(state.last_subscriber_emit.get(&id_a).copied(), Some(t0));

    // 模拟 t0 + 4s：sub_c 接入，仅 sub_c 收到单播快照，既有订阅者保持安静且节流时间戳不被推进。
    let (sub_c_tx, mut sub_c_rx) = mpsc::channel(4);
    assert!(state.on_subscribe(sub_c_tx));
    assert_eq!(sub_c_rx.try_recv().unwrap(), expected_a);
    assert!(sub_c_rx.try_recv().is_err());
    assert!(sub_a_rx.try_recv().is_err());
    assert!(sub_b_rx.try_recv().is_err());
    assert_eq!(state.last_subscriber_emit.get(&id_a).copied(), Some(t0));

    // t0 + 4.9s：未变化节点仍处于节流窗口内，不应广播。
    let changed = state.cache_discovered(item_a.clone());
    assert!(!changed);
    assert!(!state.emit_passive_discovered(
        id_a,
        &item_a,
        changed,
        t0 + Duration::from_millis(4900),
        SUBSCRIBER_REFRESH_INTERVAL
    ));
    assert!(sub_a_rx.try_recv().is_err());
    assert!(sub_b_rx.try_recv().is_err());
    assert!(sub_c_rx.try_recv().is_err());

    // t0 + 5s：节流窗口到期，所有既有订阅者必须同时收到保活广播。
    let changed = state.cache_discovered(item_a.clone());
    assert!(!changed);
    assert!(state.emit_passive_discovered(
        id_a,
        &item_a,
        changed,
        t0 + SUBSCRIBER_REFRESH_INTERVAL,
        SUBSCRIBER_REFRESH_INTERVAL
    ));
    assert_eq!(sub_a_rx.try_recv().unwrap(), expected_a);
    assert_eq!(sub_b_rx.try_recv().unwrap(), expected_a);
    assert_eq!(sub_c_rx.try_recv().unwrap(), expected_a);
    assert!(sub_a_rx.try_recv().is_err());
    assert!(sub_b_rx.try_recv().is_err());
    assert!(sub_c_rx.try_recv().is_err());

    // 通道满时仅丢弃溢出的初始回放事件，仍登记并保留该订阅者。
    assert!(state.cache_discovered(item_b));
    let (full_tx, mut full_rx) = mpsc::channel(1);
    assert!(state.on_subscribe(full_tx));
    assert!(full_rx.try_recv().is_ok());
    assert!(full_rx.try_recv().is_err());
    assert!(state.emit_passive_discovered(
        id_a,
        &item_a,
        false,
        t0 + SUBSCRIBER_REFRESH_INTERVAL * 2,
        SUBSCRIBER_REFRESH_INTERVAL
    ));
    assert_eq!(full_rx.try_recv().unwrap(), expected_a);

    // 通道关闭时应返回 false 且不登记订阅者。
    let (closed_tx, closed_rx) = mpsc::channel(4);
    drop(closed_rx);
    let subscribers_before = state.subscribers.0.len();
    assert!(!state.on_subscribe(closed_tx));
    assert_eq!(state.subscribers.0.len(), subscribers_before);
}

/// 验证过期事件同步清理缓存与节流记录，使节点短时间内重新发现不被误节流。
#[test]
fn expiry_clears_throttle_state_and_allows_immediate_rediscovery() {
    let (id, item) = make_item(13, 2345, None);
    let expected = discovered_event(&item);
    let t0 = std::time::Instant::now();

    let mut state = MdnsPassiveState::new();
    let (sub_tx, mut sub_rx) = mpsc::channel(4);
    assert!(state.on_subscribe(sub_tx));

    assert!(state.cache_discovered(item.clone()));
    assert!(state.emit_passive_discovered(id, &item, true, t0, SUBSCRIBER_REFRESH_INTERVAL));
    assert_eq!(sub_rx.try_recv().unwrap(), expected);

    state.on_expire(&id);
    assert!(!state.endpoint_addrs.contains_key(&id));
    assert!(!state.last_subscriber_emit.contains_key(&id));
    assert_eq!(
        sub_rx.try_recv().unwrap(),
        DiscoveryEvent::Expired { endpoint_id: id }
    );
    assert!(sub_rx.try_recv().is_err());

    // 过期后 100ms 即使以 changed = false 路径触发，也不应被旧时间戳误节流。
    assert!(state.cache_discovered(item.clone()));
    assert!(state.emit_passive_discovered(
        id,
        &item,
        false,
        t0 + Duration::from_millis(100),
        SUBSCRIBER_REFRESH_INTERVAL
    ));
    assert_eq!(sub_rx.try_recv().unwrap(), expected);
    assert!(sub_rx.try_recv().is_err());
}
