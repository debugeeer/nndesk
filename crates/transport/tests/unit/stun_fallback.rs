//! 同一打洞端口上的双阶段 STUN 回归、多厂商海外回退、跨轮证据合并与总预算收敛测试。
//!
//! @author kongweiguang

use std::time::Instant;

use super::*;

/// 构造标准 RFC 5389 `MAPPED-ADDRESS` IPv4 成功响应报文，复用请求中的事务 ID。
fn encode_mapped_response(req: &[u8], ip: [u8; 4], port: u16) -> [u8; 32] {
    let mut packet = [0u8; 32];
    packet[..req.len().min(20)].copy_from_slice(&req[..req.len().min(20)]);
    packet[..4].copy_from_slice(&[0x01, 0x01, 0x00, 0x0c]);
    packet[20..26].copy_from_slice(&[0x00, 0x01, 0x00, 0x08, 0x00, 0x01]);
    packet[26..28].copy_from_slice(&port.to_be_bytes());
    packet[28..32].copy_from_slice(&ip);
    packet
}

/// 绑定指定回环末段 IPv4 UDP 套接字，确保每个模拟 STUN 节点具备独立来源 IP。
async fn bind_loopback_ip(last_octet: u8) -> UdpSocket {
    UdpSocket::bind(SocketAddr::from(([127, 0, 0, last_octet], 0)))
        .await
        .expect("bind distinct loopback IP")
}

/// 验证海外回退池覆盖 3 个独立运营商，且总预算严格低于移动端 2.4s 诊断超时。
#[test]
fn fallback_pool_lists_three_distinct_operators_within_mobile_budget() {
    assert_eq!(FALLBACK_OVERSEAS_STUN_SERVERS.len(), 3);
    assert_eq!(
        FALLBACK_OVERSEAS_STUN_SERVERS,
        [
            "stun.cloudflare.com:3478",
            "stun.l.google.com:19302",
            "global.stun.twilio.com:3478",
        ]
    );
    assert!(OVERALL_STUN_PROBE_BUDGET < Duration::from_millis(2_400));
    assert!(OVERALL_STUN_PROBE_BUDGET <= Duration::from_millis(1_850));
}

/// 主节点返回无效映射时，备用异源节点应收到原端口探测并返回可用候选。
#[tokio::test]
async fn fallback_preserves_punch_socket() {
    let socket = bind_loopback_ip(1).await;
    let client_addr = socket.local_addr().unwrap();
    let primary = bind_loopback_ip(1).await;
    let fallback = bind_loopback_ip(2).await;
    let fallback_host = fallback.local_addr().unwrap().to_string();
    let servers = [fallback_host.as_str()];
    let extras = [primary.local_addr().unwrap()];
    let responder = async {
        for (server, ip) in [(&primary, [0, 0, 0, 0]), (&fallback, [61, 183, 115, 203])] {
            let mut packet = [0u8; 32];
            let (len, source) = server.recv_from(&mut packet).await.unwrap();
            assert_eq!(source, client_addr);
            let resp = encode_mapped_response(&packet[..len], ip, 0x1234);
            server.send_to(&resp, source).await.unwrap();
        }
    };
    let (probe, ()) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(probe_routes(&socket, &[], &extras, &servers), responder)
    })
    .await
    .unwrap();
    assert_eq!(probe.local_port, client_addr.port());
    assert_eq!(
        probe.external_addr,
        Some("61.183.115.203:4660".parse().unwrap())
    );
}

/// 首轮收到私网/发卡地址且另一国内节点超时时，应在同一端口回退到两台海外异源节点并确认 Cone。
#[tokio::test]
async fn hairpin_and_domestic_timeout_falls_back_to_two_overseas_cone() {
    let socket = bind_loopback_ip(1).await;
    let client_addr = socket.local_addr().unwrap();
    let domestic_hairpin = bind_loopback_ip(1).await;
    let domestic_silent = bind_loopback_ip(2).await;
    let overseas_a = bind_loopback_ip(3).await;
    let overseas_b = bind_loopback_ip(4).await;

    let d1 = domestic_hairpin.local_addr().unwrap().to_string();
    let d2 = domestic_silent.local_addr().unwrap().to_string();
    let o1 = overseas_a.local_addr().unwrap().to_string();
    let o2 = overseas_b.local_addr().unwrap().to_string();
    let domestic = [d1.as_str(), d2.as_str()];
    let overseas = [o1.as_str(), o2.as_str()];

    let responder = async {
        let mut buf = [0u8; 64];
        let (len, src) = domestic_hairpin.recv_from(&mut buf).await.unwrap();
        assert_eq!(src, client_addr);
        let resp = encode_mapped_response(&buf[..len], [192, 168, 1, 10], 41234);
        domestic_hairpin.send_to(&resp, src).await.unwrap();

        let ((), ()) = tokio::join!(
            async {
                let mut b = [0u8; 64];
                let (l, s) = overseas_a.recv_from(&mut b).await.unwrap();
                assert_eq!(s, client_addr);
                let r = encode_mapped_response(&b[..l], [203, 0, 113, 10], 51234);
                overseas_a.send_to(&r, s).await.unwrap();
            },
            async {
                let mut b = [0u8; 64];
                let (l, s) = overseas_b.recv_from(&mut b).await.unwrap();
                assert_eq!(s, client_addr);
                let r = encode_mapped_response(&b[..l], [203, 0, 113, 10], 51234);
                overseas_b.send_to(&r, s).await.unwrap();
            }
        );
    };

    let (probe, ()) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(probe_routes(&socket, &domestic, &[], &overseas), responder)
    })
    .await
    .unwrap();

    assert_eq!(probe.local_port, client_addr.port());
    assert_eq!(probe.topology, StunNatTopology::Cone);
    assert!(probe.confirmed_cone);
    assert_eq!(
        probe.external_addr,
        Some("203.0.113.10:51234".parse().unwrap())
    );
    assert_eq!(probe.observations.len(), 2);
}

/// 首轮仅得 1 条有效国内观测时仍须触发海外回退：同映射合并为 Cone，异端口合并为 Symmetric。
#[tokio::test]
async fn single_domestic_plus_overseas_merges_into_cone_and_symmetric() {
    for (overseas_port, expected_topology, expected_confirmed) in [
        (41234_u16, StunNatTopology::Cone, true),
        (41240_u16, StunNatTopology::Symmetric, false),
    ] {
        let socket = bind_loopback_ip(1).await;
        let client_addr = socket.local_addr().unwrap();
        let domestic_ok = bind_loopback_ip(1).await;
        let domestic_silent = bind_loopback_ip(2).await;
        let overseas_ok = bind_loopback_ip(3).await;

        let d1 = domestic_ok.local_addr().unwrap().to_string();
        let d2 = domestic_silent.local_addr().unwrap().to_string();
        let o1 = overseas_ok.local_addr().unwrap().to_string();
        let domestic = [d1.as_str(), d2.as_str()];
        let overseas = [o1.as_str()];

        let responder = async {
            let mut buf = [0u8; 64];
            let (len, src) = domestic_ok.recv_from(&mut buf).await.unwrap();
            assert_eq!(src, client_addr);
            let resp = encode_mapped_response(&buf[..len], [61, 183, 115, 203], 41234);
            domestic_ok.send_to(&resp, src).await.unwrap();

            let (len2, src2) = overseas_ok.recv_from(&mut buf).await.unwrap();
            assert_eq!(src2, client_addr);
            let resp2 = encode_mapped_response(&buf[..len2], [61, 183, 115, 203], overseas_port);
            overseas_ok.send_to(&resp2, src2).await.unwrap();
        };

        let (probe, ()) = tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(probe_routes(&socket, &domestic, &[], &overseas), responder)
        })
        .await
        .unwrap();

        assert_eq!(probe.local_port, client_addr.port());
        assert_eq!(probe.topology, expected_topology);
        assert_eq!(probe.confirmed_cone, expected_confirmed);
        assert_eq!(probe.observations.len(), 2);
    }
}

/// 两个海外条目解析到同一 IP（以及命中首轮已查询 IP）必须去重，绝不伪造 Cone。
#[tokio::test]
async fn duplicate_overseas_server_ip_and_phase1_overlap_stay_unknown() {
    let socket = bind_loopback_ip(1).await;
    let client_addr = socket.local_addr().unwrap();
    let domestic_silent = bind_loopback_ip(1).await;
    let overseas_same_a = bind_loopback_ip(2).await;
    let overseas_same_b = bind_loopback_ip(2).await;
    let overseas_phase1_dup = bind_loopback_ip(1).await;

    let d1 = domestic_silent.local_addr().unwrap().to_string();
    let o1 = overseas_same_a.local_addr().unwrap().to_string();
    let o2 = overseas_same_b.local_addr().unwrap().to_string();
    let o_dup = overseas_phase1_dup.local_addr().unwrap().to_string();
    let domestic = [d1.as_str()];
    let overseas = [o1.as_str(), o2.as_str(), o_dup.as_str()];

    let responder = async {
        let mut buf = [0u8; 64];
        let (len, src) = overseas_same_a.recv_from(&mut buf).await.unwrap();
        assert_eq!(src, client_addr);
        let resp = encode_mapped_response(&buf[..len], [203, 0, 113, 20], 50001);
        overseas_same_a.send_to(&resp, src).await.unwrap();
    };

    let (probe, ()) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(probe_routes(&socket, &domestic, &[], &overseas), responder)
    })
    .await
    .unwrap();

    assert_eq!(probe.local_port, client_addr.port());
    assert_eq!(probe.topology, StunNatTopology::Unknown);
    assert!(!probe.confirmed_cone);
    assert_eq!(probe.observations.len(), 1);
    assert!(
        overseas_same_b.try_recv_from(&mut [0u8; 64]).is_err(),
        "second overseas server sharing IP must be deduplicated"
    );
    assert!(
        overseas_phase1_dup.try_recv_from(&mut [0u8; 64]).is_err(),
        "overseas server sharing Phase 1 IP must be skipped"
    );
}

/// 首轮已收敛为 Cone 时立即返回，绝不向海外回退节点发包。
#[tokio::test]
async fn primary_cone_skips_overseas_fallback() {
    let socket = bind_loopback_ip(1).await;
    let d_a = bind_loopback_ip(1).await;
    let d_b = bind_loopback_ip(2).await;
    let overseas = bind_loopback_ip(3).await;

    let d1 = d_a.local_addr().unwrap().to_string();
    let d2 = d_b.local_addr().unwrap().to_string();
    let o1 = overseas.local_addr().unwrap().to_string();

    let responder = async {
        tokio::join!(
            async {
                let mut b = [0u8; 64];
                let (l, s) = d_a.recv_from(&mut b).await.unwrap();
                let r = encode_mapped_response(&b[..l], [61, 183, 115, 203], 44000);
                d_a.send_to(&r, s).await.unwrap();
            },
            async {
                let mut b = [0u8; 64];
                let (l, s) = d_b.recv_from(&mut b).await.unwrap();
                let r = encode_mapped_response(&b[..l], [61, 183, 115, 203], 44000);
                d_b.send_to(&r, s).await.unwrap();
            }
        )
    };

    let domestic = [d1.as_str(), d2.as_str()];
    let overseas_list = [o1.as_str()];
    let (probe, _) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(
            probe_routes(&socket, &domestic, &[], &overseas_list),
            responder
        )
    })
    .await
    .unwrap();

    assert_eq!(probe.topology, StunNatTopology::Cone);
    assert!(probe.confirmed_cone);
    assert!(
        overseas.try_recv_from(&mut [0u8; 64]).is_err(),
        "conclusive primary round must not query overseas fallback"
    );
}

/// 全超时（主 + 海外）严格受共享总预算约束并安全低于 2.4s，Fake-IP/离线保持 Unknown。
#[tokio::test]
async fn all_timeout_bounded_under_mobile_budget_and_fake_ip_stays_unknown() {
    let socket = bind_loopback_ip(1).await;
    let silent_a = bind_loopback_ip(1).await;
    let silent_b = bind_loopback_ip(2).await;
    let d1 = silent_a.local_addr().unwrap().to_string();
    let o1 = silent_b.local_addr().unwrap().to_string();

    let started = Instant::now();
    let probe = probe_routes(
        &socket,
        &[d1.as_str(), "198.18.0.1:3478"],
        &[],
        &[o1.as_str()],
    )
    .await;
    let elapsed = started.elapsed();

    assert_eq!(probe.topology, StunNatTopology::Unknown);
    assert!(
        elapsed < Duration::from_millis(2_400),
        "total STUN probe elapsed {elapsed:?} exceeded mobile 2.4s budget"
    );
}

/// 验证单次 TCP 确认语义：真实公网发包全超时 + TCP 可达 -> `UdpBlocked`；
/// 存在非公网回包或 TCP 不可达 -> `Unknown`。
#[tokio::test]
async fn finalize_probe_distinguishes_udp_blocked_from_unknown_via_single_tcp_check() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let reachable_addr = listener.local_addr().unwrap();
    let accept_task = tokio::spawn(async move {
        let _ = listener.accept().await;
    });
    let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let unreachable_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);

    let real_public_ips = vec!["203.0.113.10".parse().unwrap()];

    let blocked = finalize_probe(
        45678,
        Vec::new(),
        false,
        &real_public_ips,
        Some(&[reachable_addr]),
        DEFAULT_WAN_TCP_CHECK_BUDGET,
    )
    .await;
    assert_eq!(blocked.topology, StunNatTopology::UdpBlocked);

    let hairpin_unknown = finalize_probe(
        45678,
        Vec::new(),
        true,
        &real_public_ips,
        Some(&[reachable_addr]),
        DEFAULT_WAN_TCP_CHECK_BUDGET,
    )
    .await;
    assert_eq!(hairpin_unknown.topology, StunNatTopology::Unknown);

    let offline_unknown = finalize_probe(
        45678,
        Vec::new(),
        false,
        &real_public_ips,
        Some(&[unreachable_addr]),
        DEFAULT_WAN_TCP_CHECK_BUDGET,
    )
    .await;
    assert_eq!(offline_unknown.topology, StunNatTopology::Unknown);

    accept_task.abort();
}
