//! RFC 5389 国内优先的 STUN 公网映射与 NAT 拓扑异步探测引擎。
//!
//! 设计原因与关键约束：
//! - 自建双端口与国内节点优先；首轮拓扑仍为 `Unknown`（零有效观测或仅单条有效观测）时，
//!   在**同一存活 UDP 套接字**上向多厂商海外任播节点池发起回退并合并异源证据，国内已收敛时零额外延迟。
//! - 主探测、海外回退与可选单次 TCP 确认共享总时长预算（`OVERALL_STUN_PROBE_BUDGET = 1_850ms`），
//!   保证总耗时安全低于移动端 `2_400ms` 诊断超时。
//! - **严防离线/沙箱/Fake-IP 误报 `UdpBlocked`**：DNS 超时、解析结果全为 Fake-IP、`send_to` 无路由失败或合并后仍无公网观测且存在非公网回包时
//!   一律返回 `StunNatTopology::Unknown`；仅当确已向真实公网 IP 发出 STUN 包全超时、且末尾单次 TCP 公网连通性探针证实外网可达时，
//!   才判定为防火墙封禁 UDP 出站（`StunNatTopology::UdpBlocked`）；
//! - **消除 `drop` 再 `bind` 端口抢占竞态**：核心引擎 `probe_stun_on_socket` 与 `probe_preferred_routes`
//!   直接在调用方持有的存活 `UdpSocket` 上原位完成探测；端点启动路径持续持有端口所有权至 `iroh::Endpoint::bind` 前一刻。
//!
//! @author kongweiguang

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};

use tokio::net::{TcpStream, UdpSocket, lookup_host};
use tracing::{debug, info};
use uuid::Uuid;

use crate::{
    net_env::is_unusable_direct_ip,
    stun_wire::{classify_distinct_stun_observations, is_valid_public_ipv4_mapping},
    udp_socket::{bind_resilient_udp_socket, is_transient_udp_recv_error},
};

pub use crate::stun_wire::{
    StunNatProbeResult, StunNatTopology, StunServerObservation, StunTopologyProbe,
    build_stun_binding_request, classify_stun_topology, classify_stun_topology_with_reachability,
    parse_stun_binding_response, select_cone_external_addr,
};

/// 国内节点用于采集同一路由策略下的映射。
pub const DEFAULT_DOMESTIC_STUN_SERVERS: [&str; 2] =
    ["stun.miwifi.com:3478", "stun.chat.bilibili.com:3478"];
/// 海外多厂商独立任播 STUN 节点池（Cloudflare / Google / Twilio），用于首轮国内/自建节点未得出确定拓扑时
/// 在同一套接字上补足异源证据，规避单运营商不可达或同 IP 去重导致的 `Unknown`。
pub const FALLBACK_OVERSEAS_STUN_SERVERS: [&str; 3] = [
    "stun.cloudflare.com:3478",
    "stun.l.google.com:19302",
    "global.stun.twilio.com:3478",
];
/// 主探测、海外回退与可选单次 TCP 确认共享的总预算，保证整体耗时安全低于移动端 `2_400ms` 诊断超时。
pub const OVERALL_STUN_PROBE_BUDGET: Duration = Duration::from_millis(1_850);

const DEFAULT_STUN_DNS_BUDGET: Duration = Duration::from_millis(260);
const DEFAULT_STUN_PROBE_BUDGET: Duration = Duration::from_millis(520);
const SECOND_OBSERVATION_SETTLE_BUDGET: Duration = Duration::from_millis(110);
const DEFAULT_WAN_TCP_CHECK_BUDGET: Duration = Duration::from_millis(300);

/// 单轮 STUN 探测采集到的原始证据，供跨轮合并后再统一判定拓扑与执行至多一次 TCP 确认。
struct RoundOutcome {
    observations: Vec<StunServerObservation>,
    queried_ips: Vec<IpAddr>,
    real_public_ips: Vec<IpAddr>,
    had_non_public_response: bool,
}

/// 直接在调用方已绑定且持续持有的 `UdpSocket` 上向异源 STUN 节点并发发起探测：
/// 全程**零 `drop`、零重绑**，且自动结合公网 TCP 连通性区分离线 `Unknown` 与真实 `UdpBlocked`。
pub async fn probe_stun_on_socket(socket: &UdpSocket, servers: &[&str]) -> StunTopologyProbe {
    probe_stun_on_socket_with_extra(socket, servers, &[]).await
}

/// 在存活 `UdpSocket` 上执行异源 STUN 探测，并允许调用方/测试显式注入用于二次确认外网可达性的 TCP 探测端点。
pub async fn probe_stun_on_socket_with_tcp_targets(
    socket: &UdpSocket,
    servers: &[&str],
    custom_tcp_targets: Option<&[SocketAddr]>,
) -> StunTopologyProbe {
    probe_round(socket, servers, &[], custom_tcp_targets).await
}

/// 在指定套接字上优先发送自建端口探测，域名解析与这些事务并发执行。
pub async fn probe_stun_on_socket_with_extra(
    socket: &UdpSocket,
    servers: &[&str],
    extra_stun_addrs: &[SocketAddr],
) -> StunTopologyProbe {
    probe_round(socket, servers, extra_stun_addrs, None).await
}

/// 两阶段共用同一源端口：首轮已收敛（`Cone`/`Symmetric`）立即返回；
/// 首轮仍为 `Unknown`（零观测或单观测）时向多厂商海外池回退并合并异源证据，末尾至多执行一次 TCP 确认。
pub(crate) async fn probe_preferred_routes(
    socket: &UdpSocket,
    extra_stun_addrs: &[SocketAddr],
) -> StunTopologyProbe {
    probe_routes(
        socket,
        &DEFAULT_DOMESTIC_STUN_SERVERS,
        extra_stun_addrs,
        &FALLBACK_OVERSEAS_STUN_SERVERS,
    )
    .await
}

/// 注入两组 STUN 路由，以便在同一个真实套接字上验证海外回退、跨轮合并与总预算收敛。
async fn probe_routes(
    socket: &UdpSocket,
    domestic: &[&str],
    extra_stun_addrs: &[SocketAddr],
    overseas: &[&str],
) -> StunTopologyProbe {
    probe_routes_with_budget(
        socket,
        domestic,
        extra_stun_addrs,
        overseas,
        OVERALL_STUN_PROBE_BUDGET,
        None,
    )
    .await
}

/// 在共享总截止时间内执行主探测 + 条件海外回退 + 至多一次 TCP 可达性确认，全程复用同一 UDP 套接字。
///
/// 取舍：仅在 `!primary.had_non_public_response` 时为末尾 TCP 确认预留 `DEFAULT_WAN_TCP_CHECK_BUDGET`，
/// 确保真实 UDP 封禁场景下海外回退耗尽后仍有足够预算完成 TCP 判别，而存在非公网回包时把剩余时间全给海外回退。
async fn probe_routes_with_budget(
    socket: &UdpSocket,
    domestic: &[&str],
    extra_stun_addrs: &[SocketAddr],
    overseas: &[&str],
    overall_budget: Duration,
    custom_tcp_targets: Option<&[SocketAddr]>,
) -> StunTopologyProbe {
    let local_port = socket.local_addr().map(|a| a.port()).unwrap_or(0);
    if local_port == 0 {
        return StunTopologyProbe::default();
    }

    let overall_deadline = tokio::time::Instant::now() + overall_budget;
    let primary =
        collect_round_on_socket(socket, domestic, extra_stun_addrs, &[], 0, overall_deadline).await;

    let primary_report =
        classify_distinct_stun_observations(local_port, primary.observations.clone());
    if primary_report.topology != StunNatTopology::Unknown {
        debug!(
            local_port,
            topology = primary_report.topology.as_code(),
            external_addr = ?primary_report.external_addr,
            observation_count = primary_report.observations.len(),
            "STUN 首轮探测已收敛，跳过海外回退"
        );
        return primary_report;
    }

    let (merged_observations, had_non_public_response, all_real_public_ips) = if overseas.is_empty()
    {
        (
            primary.observations,
            primary.had_non_public_response,
            primary.real_public_ips,
        )
    } else {
        let now = tokio::time::Instant::now();
        let tcp_reserve = if primary.had_non_public_response {
            Duration::ZERO
        } else {
            DEFAULT_WAN_TCP_CHECK_BUDGET.min(overall_budget)
        };
        let phase2_deadline = overall_deadline
            .checked_sub(tcp_reserve)
            .unwrap_or(now)
            .max(now);
        if phase2_deadline > now {
            let fallback = collect_round_on_socket(
                socket,
                overseas,
                &[],
                &primary.queried_ips,
                primary.observations.len(),
                phase2_deadline,
            )
            .await;
            (
                merge_stun_observations(primary.observations, fallback.observations),
                primary.had_non_public_response || fallback.had_non_public_response,
                merge_unique_ips(primary.real_public_ips, fallback.real_public_ips),
            )
        } else {
            (
                primary.observations,
                primary.had_non_public_response,
                primary.real_public_ips,
            )
        }
    };

    let tcp_budget = overall_deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .min(DEFAULT_WAN_TCP_CHECK_BUDGET);
    let report = finalize_probe(
        local_port,
        merged_observations,
        had_non_public_response,
        &all_real_public_ips,
        custom_tcp_targets,
        tcp_budget,
    )
    .await;

    debug!(
        local_port,
        topology = report.topology.as_code(),
        external_addr = ?report.external_addr,
        observation_count = report.observations.len(),
        "STUN 两阶段拓扑探测完成"
    );
    report
}

/// 合并两轮有效公网观测：保留发包先后顺序，去除完全重复项，同时保留同 IP 不同端口以供对称 NAT 检测。
fn merge_stun_observations(
    mut primary: Vec<StunServerObservation>,
    fallback: Vec<StunServerObservation>,
) -> Vec<StunServerObservation> {
    for obs in fallback {
        if !primary.contains(&obs) {
            primary.push(obs);
        }
    }
    primary
}

/// 合并两轮已发包的真实公网 STUN IP 列表并保持去重。
fn merge_unique_ips(mut primary: Vec<IpAddr>, fallback: Vec<IpAddr>) -> Vec<IpAddr> {
    for ip in fallback {
        if !primary.contains(&ip) {
            primary.push(ip);
        }
    }
    primary
}

/// 基于合并后的观测与非公网回包标记得出最终报告；仅在零公网观测且无非公网回包且确实向真实公网发包时发起单次 TCP 确认。
async fn finalize_probe(
    local_port: u16,
    observations: Vec<StunServerObservation>,
    had_non_public_response: bool,
    real_public_ips: &[IpAddr],
    custom_tcp_targets: Option<&[SocketAddr]>,
    tcp_budget: Duration,
) -> StunTopologyProbe {
    if !observations.is_empty() {
        return classify_distinct_stun_observations(local_port, observations);
    }
    if had_non_public_response || real_public_ips.is_empty() {
        return unknown_probe(local_port);
    }
    let wan_tcp_ok = match custom_tcp_targets {
        Some(targets) => confirm_wan_tcp_reachable(targets, tcp_budget).await,
        None => {
            let default_targets = build_default_wan_tcp_targets(real_public_ips);
            confirm_wan_tcp_reachable(&default_targets, tcp_budget).await
        }
    };
    classify_stun_topology_with_reachability(
        local_port,
        &observations,
        real_public_ips.len(),
        wan_tcp_ok,
    )
}

#[cfg(test)]
#[path = "../tests/unit/stun_fallback.rs"]
mod tests;

/// 一次成功发送对应一条独立事务；受截止时间约束，避免阻塞发送突破阶段总预算。
async fn send_probe(
    socket: &UdpSocket,
    target: SocketAddr,
    deadline: tokio::time::Instant,
    sent: &mut Vec<(SocketAddr, [u8; 12])>,
) {
    if tokio::time::Instant::now() >= deadline {
        return;
    }
    let mut tx_id = [0u8; 12];
    tx_id.copy_from_slice(&Uuid::new_v4().as_bytes()[..12]);
    if matches!(
        tokio::time::timeout_at(
            deadline,
            socket.send_to(&build_stun_binding_request(tx_id), target),
        )
        .await,
        Ok(Ok(_))
    ) {
        sent.push((target, tx_id));
    }
}

/// 单轮显式服务器列表探测：采集原始证据并按需执行末尾 TCP 确认。
async fn probe_round(
    socket: &UdpSocket,
    servers: &[&str],
    extra_stun_addrs: &[SocketAddr],
    custom_tcp_targets: Option<&[SocketAddr]>,
) -> StunTopologyProbe {
    let local_port = socket.local_addr().map(|a| a.port()).unwrap_or(0);
    if local_port == 0 {
        return StunTopologyProbe::default();
    }

    let phase_deadline =
        tokio::time::Instant::now() + DEFAULT_STUN_DNS_BUDGET + DEFAULT_STUN_PROBE_BUDGET;
    let outcome =
        collect_round_on_socket(socket, servers, extra_stun_addrs, &[], 0, phase_deadline).await;
    let report = finalize_probe(
        local_port,
        outcome.observations,
        outcome.had_non_public_response,
        &outcome.real_public_ips,
        custom_tcp_targets,
        DEFAULT_WAN_TCP_CHECK_BUDGET,
    )
    .await;

    debug!(
        local_port,
        topology = report.topology.as_code(),
        external_addr = ?report.external_addr,
        observation_count = report.observations.len(),
        "STUN 拓扑探测完成"
    );
    report
}

/// 在给定套接字与截止时间内执行单轮 DNS 解析、发包与回包采集。
///
/// 约束：
/// - `extra_stun_addrs` 按完整 `SocketAddr` 去重（允许自建双端口复用同一 IP）；
/// - 域名解析结果同时跳过 `skip_ips` 与本轮已发包 IP，避免跨轮或双域名同 IP 伪造异源共识；
/// - `existing_valid_count` 用于跨轮衔接 `SECOND_OBSERVATION_SETTLE_BUDGET`，首轮已有 1 条有效观测时
///   海外回退只需再收 1 条即进入短收尾等待。
async fn collect_round_on_socket(
    socket: &UdpSocket,
    servers: &[&str],
    extra_stun_addrs: &[SocketAddr],
    skip_ips: &[IpAddr],
    existing_valid_count: usize,
    phase_deadline: tokio::time::Instant,
) -> RoundOutcome {
    let mut dns_tasks = tokio::task::JoinSet::new();
    for &host in servers {
        let owned = host.to_owned();
        dns_tasks.spawn(async move {
            lookup_host(owned).await.ok().and_then(|addrs| {
                addrs
                    .into_iter()
                    .find(|sa| sa.is_ipv4() && !is_unusable_direct_ip(sa.ip()))
            })
        });
    }

    let dns_deadline = (tokio::time::Instant::now() + DEFAULT_STUN_DNS_BUDGET).min(phase_deadline);
    let mut sent_targets: Vec<(SocketAddr, [u8; 12])> =
        Vec::with_capacity(servers.len() + extra_stun_addrs.len());
    for &target in extra_stun_addrs {
        if tokio::time::Instant::now() >= dns_deadline {
            break;
        }
        if target.is_ipv4()
            && target.port() != 0
            && !is_unusable_direct_ip(target.ip())
            && !sent_targets.iter().any(|(addr, _)| *addr == target)
        {
            send_probe(socket, target, dns_deadline, &mut sent_targets).await;
        }
    }
    while !dns_tasks.is_empty() {
        let remaining = dns_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, dns_tasks.join_next()).await {
            Ok(Some(Ok(Some(target)))) => {
                if skip_ips.contains(&target.ip())
                    || sent_targets
                        .iter()
                        .any(|(existing, _)| existing.ip() == target.ip())
                {
                    continue;
                }
                send_probe(socket, target, dns_deadline, &mut sent_targets).await;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    dns_tasks.abort_all();

    if sent_targets.is_empty() {
        return RoundOutcome {
            observations: Vec::new(),
            queried_ips: Vec::new(),
            real_public_ips: Vec::new(),
            had_non_public_response: false,
        };
    }

    let mut queried_ips = Vec::with_capacity(sent_targets.len());
    let mut real_public_ips = Vec::with_capacity(sent_targets.len());
    for &(sa, _) in &sent_targets {
        let ip = sa.ip();
        if !queried_ips.contains(&ip) {
            queried_ips.push(ip);
        }
        if is_valid_public_ipv4_mapping(SocketAddr::new(ip, 3478)) && !real_public_ips.contains(&ip)
        {
            real_public_ips.push(ip);
        }
    }

    let mut ordered = vec![None; sent_targets.len()];
    let mut seen_tx_ids: Vec<[u8; 12]> = Vec::with_capacity(sent_targets.len());
    let mut had_non_public_response = false;
    let recv_deadline =
        (tokio::time::Instant::now() + DEFAULT_STUN_PROBE_BUDGET).min(phase_deadline);
    let mut settle_deadline: Option<tokio::time::Instant> = None;
    let mut buf = [0u8; 256];

    while seen_tx_ids.len() < sent_targets.len() {
        let active_deadline = match settle_deadline {
            Some(d) if d < recv_deadline => d,
            _ => recv_deadline,
        };
        if tokio::time::Instant::now() >= active_deadline {
            break;
        }
        let (len, source) =
            match tokio::time::timeout_at(active_deadline, socket.recv_from(&mut buf)).await {
                Ok(Ok(packet)) => packet,
                Ok(Err(err)) if is_transient_udp_recv_error(&err) => continue,
                _ => break,
            };
        let packet = &buf[..len];
        for (index, (server_addr, tx_id)) in sent_targets.iter().enumerate() {
            if *server_addr != source || seen_tx_ids.contains(tx_id) {
                continue;
            }
            if let Some(mapped) = parse_stun_binding_response(packet, tx_id) {
                seen_tx_ids.push(*tx_id);
                if is_valid_public_ipv4_mapping(mapped) {
                    ordered[index] = Some(StunServerObservation {
                        server_ip: server_addr.ip(),
                        mapped_addr: mapped,
                    });
                    if existing_valid_count + ordered.iter().flatten().count() >= 2
                        && settle_deadline.is_none()
                    {
                        settle_deadline =
                            Some(tokio::time::Instant::now() + SECOND_OBSERVATION_SETTLE_BUDGET);
                    }
                } else {
                    had_non_public_response = true;
                }
                break;
            }
        }
    }

    RoundOutcome {
        observations: ordered.into_iter().flatten().collect(),
        queried_ips,
        real_public_ips,
        had_non_public_response,
    }
}

/// 构造 `Unknown` 拓扑报告辅助函数。
fn unknown_probe(local_port: u16) -> StunTopologyProbe {
    StunTopologyProbe {
        local_port,
        ..Default::default()
    }
}

/// 组装公网 TCP 二次确认目标：结合本次实际发包的公网 STUN 节点 443 端口与国内外双高可用公共任播 HTTPS 端口。
fn build_default_wan_tcp_targets(public_stun_ips: &[IpAddr]) -> Vec<SocketAddr> {
    let mut targets = Vec::with_capacity(public_stun_ips.len() + 2);
    for &ip in public_stun_ips.iter().take(2) {
        targets.push(SocketAddr::new(ip, 443));
    }
    targets.push(SocketAddr::from((Ipv4Addr::new(223, 5, 5, 5), 443)));
    targets.push(SocketAddr::from((Ipv4Addr::new(1, 1, 1, 1), 443)));
    targets
}

/// 并发发起轻量 TCP 三次握手探测，任一目标在预算内连通即证实本机具备基础外网出站路由（立即中止其余探测）。
async fn confirm_wan_tcp_reachable(targets: &[SocketAddr], budget: Duration) -> bool {
    if targets.is_empty() || budget.is_zero() {
        return false;
    }
    let mut set = tokio::task::JoinSet::new();
    for &addr in targets {
        set.spawn(async move { TcpStream::connect(addr).await.is_ok() });
    }
    let deadline = tokio::time::Instant::now() + budget;
    let mut reachable = false;
    while !set.is_empty() {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            break;
        }
        match tokio::time::timeout(rem, set.join_next()).await {
            Ok(Some(Ok(true))) => {
                reachable = true;
                break;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    set.abort_all();
    reachable
}

/// 使用独立临时 UDP 套接字向给定异源 STUN 列表探测本机 NAT 拓扑（不涉任何端口重绑）。
pub async fn probe_stun_topology_with_servers(servers: &[&str]) -> StunTopologyProbe {
    let Ok(socket) =
        bind_resilient_udp_socket(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into()).await
    else {
        return StunTopologyProbe::default();
    };
    probe_stun_on_socket(&socket, servers).await
}

/// 诊断与端点绑定共用国内优先策略，避免二者报告不同出口。
pub async fn probe_stun_topology() -> StunTopologyProbe {
    probe_stun_holding_socket_with_custom(&[])
        .await
        .map(|(_, probe)| probe)
        .unwrap_or_default()
}

/// 绑定 IPv4 UDP 套接字执行国内优先探测并连同存活套接字一并返回，
/// 使调用方在完成全部端点配置前持续持有端口所有权，消除构造窗口内的端口抢占。
pub async fn probe_stun_holding_socket_with_custom(
    extra_stun_addrs: &[SocketAddr],
) -> Option<(UdpSocket, StunTopologyProbe)> {
    let socket = bind_resilient_udp_socket(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())
        .await
        .ok()?;
    let probe = probe_preferred_routes(&socket, extra_stun_addrs).await;
    if probe.local_port == 0 {
        return None;
    }
    Some((socket, probe))
}

/// 复用国内优先策略，向旧调用方提供可在原端口使用的锥形映射。
pub async fn probe_domestic_stun_mapping() -> Option<StunNatProbeResult> {
    let report = probe_stun_topology().await;
    let result = report.to_cone_probe_result();
    if let Some(ref res) = result {
        info!(
            local_port = res.local_port,
            external_addr = %res.external_addr,
            confirmed_cone = res.confirmed_cone,
            "STUN 获得锥形 NAT 公网直连候选"
        );
    }
    result
}
