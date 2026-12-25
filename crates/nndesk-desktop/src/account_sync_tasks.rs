//! 自建服务器本机设备注册、30s 周期心跳、中继自动切换与本地会话清理（`account_sync` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex, OnceLock, atomic::Ordering};

use nndesk_application::ports::{
    storage::{DeviceRepository, SecretVault, SettingsStore},
    transport::{RelayPolicy, TransportEndpoint},
};
use nndesk_domain::{AccountScope, EndpointIdentity};
use nndesk_infrastructure::cloud::is_device_unbound_error;
use nndesk_transport::CustomRelayHint;
use nndesk_ui::AccountSessionSnapshot;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::{
    ACCOUNT_SESSION_LOGOUT_MARKER_JSON, ACCOUNT_SESSION_VAULT_KEY, AccountSyncManager,
    DiscoveredRelayInfo, HEARTBEAT_INTERVAL, StoredAccountSession, account_scope_from_session,
    relay::hint_from_health,
};
use crate::{
    server_client::{
        HeartbeatDeviceRequest, RegisterDeviceRequest, ServerHealthResponse, device_os_to_api,
        is_controller_device_view,
    },
    shared_peer::{current_device_os, resolve_effective_device_name},
};

/// 中继落盘前的集成测试观察点；回调克隆后再执行，避免测试门控中毒全局登记锁。
type AdvertisedRelaySaveHook = Arc<dyn Fn() + Send + Sync + 'static>;
static ADVERTISED_RELAY_SAVE_HOOK: OnceLock<Mutex<Option<AdvertisedRelaySaveHook>>> =
    OnceLock::new();

/// 获取中继落盘测试观察点，仅供确定性编排并发设置事务。
fn advertised_relay_save_hook() -> &'static Mutex<Option<AdvertisedRelaySaveHook>> {
    ADVERTISED_RELAY_SAVE_HOOK.get_or_init(|| Mutex::new(None))
}

impl AccountSyncManager {
    /// 启动恢复登录态后重新挂载发现提示。
    ///
    /// 设计原因：自建 STUN 站点与中继策略无关，纯 STUN 服务器（无 `relay_url`）也必须生效；
    /// QAD 端口与固定证书只由 `apply_relay_policy_with_hint` 在 `Custom` 下采用。
    pub(super) async fn reapply_matching_custom_relay_hint(&self) {
        let current = match self.settings_store.load().await {
            Ok(settings) => settings,
            Err(_) => self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        };
        if matches!(current.relay_policy, RelayPolicy::Disabled) {
            return;
        }
        let hint = self.nat_discovery_hint_for(&current.relay_policy);
        if hint != CustomRelayHint::default()
            && let Err(err) = self
                .endpoint
                .apply_relay_policy_with_hint(current.relay_policy.clone(), hint)
                .await
        {
            warn!("启动恢复自建 STUN 站点与中继 QAD 提示失败：{err}");
        }
    }

    /// 把最新健康响应中的 STUN 站点与 QAD 提示实时推给端点。
    pub(super) async fn apply_health_hint(&self, health: &ServerHealthResponse) {
        let policy = self.endpoint.relay_policy();
        if matches!(policy, RelayPolicy::Disabled) {
            return;
        }
        let urls = match &policy {
            RelayPolicy::Custom(urls) => urls.clone(),
            RelayPolicy::DefaultN0 | RelayPolicy::Disabled => Vec::new(),
        };
        let hint = hint_from_health(&urls, &policy, health);
        if let Err(err) = self
            .endpoint
            .apply_relay_policy_with_hint(policy, hint)
            .await
        {
            warn!("应用自建 STUN 站点与中继 QAD 提示失败：{err}");
        }
    }

    /// 绑定本机节点并拉取完整账号设备列表；普通入口在调用时捕获上下文，待确认身份会先恢复。
    pub(super) async fn register_local_and_sync_with_rebind(
        &self,
        force_rebind: bool,
    ) -> Result<usize, String> {
        self.register_local_and_sync_with_rebind_inner(force_rebind, None, false)
            .await
    }

    /// 显式重绑定专用入口：将调用方捕获的目标 Scope/代次透传到同步锁内，禁止排队后改投新账号。
    pub(super) async fn register_local_and_sync_with_rebind_for_scope(
        &self,
        force_rebind: bool,
        expected_scope: &AccountScope,
        expected_gen: u64,
    ) -> Result<usize, String> {
        self.register_local_and_sync_with_rebind_inner(
            force_rebind,
            Some((expected_scope.clone(), expected_gen)),
            false,
        )
        .await
    }

    /// 系统服务已确认外部重绑定后仅拉取新清单；清解绑必须与本次 fresh list 对账原子提交。
    pub(super) async fn register_local_and_sync_after_external_rebind_for_scope(
        &self,
        expected_scope: &AccountScope,
        expected_gen: u64,
    ) -> Result<usize, String> {
        self.register_local_and_sync_with_rebind_inner(
            false,
            Some((expected_scope.clone(), expected_gen)),
            true,
        )
        .await
    }

    /// 注册与对账的统一事务；`force_rebind` 的过期路径必须报错，普通同步才允许丢弃为 `Ok(0)`。
    /// 目标 Host 校验仅覆盖独立重绑定与委派外部确认，普通委派 Controller 登录不要求云端已存在 H。
    async fn register_local_and_sync_with_rebind_inner(
        &self,
        force_rebind: bool,
        expected_context: Option<(AccountScope, u64)>,
        external_rebind_confirmed: bool,
    ) -> Result<usize, String> {
        let _sync_guard = self.lock_sync().await;
        // 只有本次注册成功或系统服务已确认重绑定，才允许 fresh list 对账时清解绑。
        let mut rebind_confirmed = external_rebind_confirmed;
        let (sess, scope, expected_gen, local_unbound) = if let Some((expected_scope, generation)) =
            expected_context
        {
            let (sess, scope, generation) = self
                .mutation_context_for_scope(&expected_scope, generation)
                .await?;
            let local_unbound = self
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .local_host_unbound;
            (sess, scope, generation, local_unbound)
        } else {
            let (sess, generation) = {
                let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                let sess = guard.session.clone().ok_or_else(|| {
                    nndesk_ui::i18n::t("desktop.account.sign_in_required_to_sync").to_owned()
                })?;
                (sess, self.session_generation.load(Ordering::SeqCst))
            };
            if account_scope_from_session(&sess).is_none() {
                self.ensure_account_identity(generation).await?;
            }
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != generation {
                if force_rebind {
                    return Err(
                        nndesk_ui::i18n::t("desktop.account.session_switched_cancelled").to_owned(),
                    );
                }
                return Ok(0);
            }
            let sess = guard.session.clone().ok_or_else(|| {
                nndesk_ui::i18n::t("desktop.account.session_switched_cancelled").to_owned()
            })?;
            let scope = account_scope_from_session(&sess).ok_or_else(|| {
                nndesk_ui::i18n::t("desktop.account.identity_unconfirmed").to_owned()
            })?;
            (sess, scope, generation, guard.local_host_unbound)
        };
        if !self.ensure_register_context(&scope, expected_gen, force_rebind)? {
            return Ok(0);
        }

        // P1-A：初始登录与显式重新绑定必须先探测设备列表可读且令牌有效，再执行可能清除服务端解绑墓碑
        // 的 `rebind` 注册；列表失败时立即返回，绝不先清墓碑或改写本地 `settings.toml`。
        if force_rebind {
            if !self.ensure_register_context(&scope, expected_gen, force_rebind)? {
                return Ok(0);
            }
            match self
                .api
                .list_devices_full(&sess.server_url, &sess.token)
                .await
            {
                Ok(_) => {}
                Err(err) => {
                    if err.contains("unauthorized") {
                        drop(_sync_guard);
                        let _ = self.clear_local_session_if_generation(expected_gen).await;
                    }
                    return Err(err);
                }
            }
            if !self.ensure_register_context(&scope, expected_gen, force_rebind)? {
                debug!("账号设备探测响应到达时登录会话已切换，已丢弃旧代次结果");
                return Ok(0);
            }
        }

        let delegated = self.service_host.is_some();
        let mut deferred_host_name: Option<(EndpointIdentity, String)> = None;
        let local_id = self.endpoint.local_endpoint_id();
        let local_addr = self.endpoint.local_peer_address().ok();
        let direct_addrs = local_addr
            .as_ref()
            .map(|a| a.direct_addrs.clone())
            .unwrap_or_default();
        let relay_url = local_addr
            .as_ref()
            .and_then(|a| a.relay_url.clone())
            .or_else(|| sess.relay_url.clone());
        let raw_name = self
            .device_name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let effective_name = resolve_effective_device_name(&raw_name);
        *self.device_name.lock().unwrap_or_else(|p| p.into_inner()) = effective_name.clone();
        self.host_orchestrator.update_host_name(&effective_name);

        // 被解绑后绝不自动重注册；只有显式登录/注册/重新绑定才能恢复上绑。
        if force_rebind || !local_unbound {
            let host_endpoint_id = self
                .service_host
                .as_ref()
                .map(|service| service.endpoint_id().as_str().to_owned());
            let reg_req = RegisterDeviceRequest {
                endpoint_id: local_id.as_str().to_owned(),
                name: effective_name,
                os: device_os_to_api(current_device_os()).to_owned(),
                // 委派桌面端只注册纯主控身份 `V`，真实主机 `H` 由系统服务以 `role = "host"` 注册。
                role: Some(if delegated {
                    "controller".to_owned()
                } else {
                    "host".to_owned()
                }),
                favorite: None,
                wol_mac: None,
                wol_broadcast: None,
                wol_port: None,
                host_endpoint_id,
                client_kind: Some("desktop".to_owned()),
                // 委派模式下显式重绑定通过 `RebindLocalHost` 由系统服务 `H` 完成，桌面 `V` 始终普通注册。
                rebind: if delegated { false } else { force_rebind },
                relay_url,
                direct_addrs,
            };
            if !self.ensure_register_context(&scope, expected_gen, force_rebind)? {
                return Ok(0);
            }
            match self
                .api
                .register_device(&sess.server_url, &sess.token, &reg_req)
                .await
            {
                Ok(view) => {
                    let Ok(view_endpoint) = EndpointIdentity::parse(&view.endpoint_id) else {
                        return Err(nndesk_ui::i18n::t(
                            "desktop.account.register_invalid_endpoint",
                        )
                        .to_owned());
                    };
                    if view_endpoint != local_id {
                        return Err(nndesk_ui::i18n::t(
                            "desktop.account.register_mismatched_endpoint",
                        )
                        .to_owned());
                    }
                    if !self.ensure_register_context(&scope, expected_gen, force_rebind)? {
                        debug!("账号本机注册响应到达时登录会话已切换，已丢弃旧代次结果");
                        return Ok(0);
                    }
                    if force_rebind {
                        // 注册成功只确认服务端接受重绑；旧内存清单仍不得在此恢复动态信任。
                        rebind_confirmed = true;
                    }
                    if !delegated {
                        deferred_host_name = Some((view_endpoint, view.name.clone()));
                    }
                }
                Err(err) if is_device_unbound_error(&err) => {
                    self.set_local_host_unbound_if_generation(expected_gen, true)?;
                    if force_rebind {
                        return Err(nndesk_ui::i18n::tf(
                            "desktop.account.device_still_unbound",
                            &[("error", &err)],
                        ));
                    }
                }
                Err(err) => {
                    if err.contains("unauthorized") {
                        drop(_sync_guard);
                        let _ = self.clear_local_session_if_generation(expected_gen).await;
                    }
                    return Err(err);
                }
            }
        }

        if !self.ensure_register_context(&scope, expected_gen, force_rebind)? {
            return Ok(0);
        }
        // 注册后的列表必须是本次注册之后的 fresh response；失败不得回退注册前清单恢复信任。
        let cloud_resp = match self
            .api
            .list_devices_full(&sess.server_url, &sess.token)
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                if err.contains("unauthorized") {
                    drop(_sync_guard);
                    let _ = self.clear_local_session_if_generation(expected_gen).await;
                }
                return Err(err);
            }
        };
        // 普通委派登录只注册纯主控 V，不能误要求 H；独立重绑定及外部 H 重绑必须验证目标 Host。
        let require_rebind_host = rebind_confirmed && (!delegated || external_rebind_confirmed);
        let merged = if require_rebind_host {
            self.merge_cloud_devices_after_rebind(expected_gen, &cloud_resp)
                .await?
        } else {
            self.merge_cloud_devices(expected_gen, &cloud_resp).await?
        };
        if !merged {
            debug!("账号设备清单响应属于已过期会话代次，已丢弃");
            if force_rebind {
                return Err(nndesk_ui::i18n::t(
                    "desktop.account.session_switched_rebind_unconfirmed",
                )
                .to_owned());
            }
            return Ok(0);
        }
        if let Some((endpoint, name)) = deferred_host_name {
            if !self.ensure_register_context(&scope, expected_gen, force_rebind)? {
                debug!("账号设备清单对账前会话已切换，已丢弃旧代次本机回拉名称");
                return Ok(0);
            }
            let list_has_authoritative_name = cloud_resp.devices.iter().any(|device| {
                EndpointIdentity::parse(&device.endpoint_id).ok().as_ref() == Some(&endpoint)
                    && !device.name.trim().is_empty()
                    && !nndesk_application::is_placeholder_device_name(&device.name)
            });
            if !list_has_authoritative_name {
                let _ = self
                    .apply_server_pulled_host_name(&endpoint, &name, expected_gen)
                    .await;
            }
        }
        if !self.ensure_register_context(&scope, expected_gen, force_rebind)? {
            return Ok(0);
        }
        self.apply_effective_access_policy()?;
        Ok(cloud_resp
            .devices
            .iter()
            .filter(|item| !is_controller_device_view(item))
            .count())
    }

    /// 在每次 HTTP 与本地提交前复核注册上下文；显式重绑定的过期结果必须转为错误。
    fn ensure_register_context(
        &self,
        scope: &AccountScope,
        expected_gen: u64,
        force_rebind: bool,
    ) -> Result<bool, String> {
        match self.ensure_device_mutation_context(Some(scope), expected_gen) {
            Ok(()) => Ok(true),
            Err(err) if force_rebind => Err(err),
            Err(_) => Ok(false),
        }
    }

    /// 仅在会话代次仍匹配且会话存在时写入解绑标记，并立即发布派生权限变化。
    pub(super) fn set_local_host_unbound_if_generation(
        &self,
        expected_gen: u64,
        unbound: bool,
    ) -> Result<(), String> {
        let changed = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen
                || guard.session.is_none()
                || guard.local_host_unbound == unbound
            {
                false
            } else {
                guard.local_host_unbound = unbound;
                true
            }
        };
        if changed {
            self.apply_effective_access_policy()?;
        }
        Ok(())
    }

    /// 重启 30s 周期心跳与设备/主控白名单拉取任务，先取消旧任务防重复并发。
    pub(super) async fn restart_heartbeat_task(self: &Arc<Self>) {
        let next_cancel = CancellationToken::new();
        {
            let mut guard = self.heartbeat_cancel.lock().await;
            if let Some(old) = guard.replace(next_cancel.clone()) {
                old.cancel();
            }
        }

        let mgr = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = next_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let expected_gen = {
                            let guard = mgr
                                .state
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            if guard.session.is_none() {
                                break;
                            }
                            mgr.session_generation.load(Ordering::SeqCst)
                        };
                        // 心跳与手动同步共用身份恢复 helper；已确认时仅读内存，待确认离线则留待下轮重试。
                        if let Err(err) = mgr.ensure_account_identity(expected_gen).await {
                            if mgr.session_generation.load(Ordering::SeqCst) != expected_gen {
                                break;
                            }
                            debug!("心跳身份确认暂未完成，保留会话并下轮重试：{err}");
                            continue;
                        }
                        let (sess, local_unbound) = {
                            let guard = mgr.state.lock().unwrap_or_else(|p| p.into_inner());
                            let Some(sess) = guard.session.clone() else {
                                break;
                            };
                            (sess, guard.local_host_unbound)
                        };
                        let local_id = mgr.endpoint.local_endpoint_id();
                        let local_addr = mgr.endpoint.local_peer_address().ok();
                        // 已解绑主机不得再自动心跳或重注册，但仍拉取设备列表以保留账号可见性。
                        if !local_unbound {
                            let hb_req = HeartbeatDeviceRequest {
                                endpoint_id: local_id.as_str().to_owned(),
                                relay_url: local_addr
                                    .as_ref()
                                    .and_then(|a| a.relay_url.clone())
                                    .or_else(|| sess.relay_url.clone()),
                                direct_addrs: local_addr
                                    .map(|a| a.direct_addrs)
                                    .unwrap_or_default(),
                            };
                            match mgr
                                .api
                                .heartbeat_device(&sess.server_url, &sess.token, &hb_req)
                                .await
                            {
                                Ok(_) => {}
                                Err(err) if err.contains("unauthorized") => {
                                    warn!("30s 心跳检测到账号会话令牌已失效，自动切回未登录态：{err}");
                                    if let Err(clear_err) = mgr
                                        .clear_local_session_if_generation(expected_gen)
                                        .await
                                    {
                                        warn!("心跳失效会话清理本地凭据失败：{clear_err}");
                                    }
                                    break;
                                }
                                Err(err) if is_device_unbound_error(&err) => {
                                    warn!("30s 心跳发现本机主机已被账号解绑，停止自动重绑：{err}");
                                    if let Err(policy_err) =
                                        mgr.set_local_host_unbound_if_generation(expected_gen, true)
                                    {
                                        warn!("解绑后立即撤销动态信任失败：{policy_err}");
                                    }
                                }
                                Err(err) if err.contains("not_found") => {
                                    let _ = mgr.register_local_and_sync_with_rebind(false).await;
                                    continue;
                                }
                                Err(err) => {
                                    debug!("自建服务器 30s 心跳上报失败：{err}");
                                    continue;
                                }
                            }
                        }
                        if mgr.session_generation.load(Ordering::SeqCst) != expected_gen {
                            debug!("心跳成功响应到达时账号会话已切换，停止旧心跳循环");
                            break;
                        }

                        let _sync_guard = mgr.lock_sync().await;
                        if mgr.session_generation.load(Ordering::SeqCst) != expected_gen {
                            break;
                        }
                        match mgr
                            .api
                            .list_devices_full(&sess.server_url, &sess.token)
                            .await
                        {
                            Ok(cloud_resp) => {
                                if matches!(
                                    mgr.merge_cloud_devices(expected_gen, &cloud_resp).await,
                                    Ok(true)
                                ) && let Err(err) = mgr.apply_effective_access_policy()
                                {
                                    warn!("心跳同步后发布有效访问策略失败：{err}");
                                }
                            }
                            Err(err) if err.contains("unauthorized") => {
                                warn!("心跳设备同步检测到账号令牌失效，自动切回未登录态：{err}");
                                drop(_sync_guard);
                                if let Err(clear_err) = mgr
                                    .clear_local_session_if_generation(expected_gen)
                                    .await
                                {
                                    warn!("心跳失效会话清理本地凭据失败：{clear_err}");
                                }
                                break;
                            }
                            Err(err) => {
                                debug!("心跳拉取账号设备清单失败：{err}");
                            }
                        }
                    }
                }
            }
        });
    }

    /// 仅当当前登录会话代次仍等于 `expected_gen` 时执行本地清理，防止延迟 401 误杀新会话。
    pub(super) async fn clear_local_session_if_generation(
        &self,
        expected_gen: u64,
    ) -> Result<bool, String> {
        self.clear_local_session_impl(expected_gen).await
    }

    /// 在 `session_op_lock` 串行保护下原子核验代次、推进代次并清理所有会话状态。
    /// 设计约束：先立即撤销内存会话与动态信任再删除 Vault；删除失败时回写注销墓碑并向调用方传播错误。
    async fn clear_local_session_impl(&self, expected_gen: u64) -> Result<bool, String> {
        let _op_guard = self.session_op_lock.lock().await;
        self.clear_local_session_locked(expected_gen).await
    }

    /// 在调用方已持有 `session_op_lock` 时完成代次撤销与 Vault 清理，身份失配路径不得释放锁后再清理。
    pub(super) async fn clear_local_session_locked(
        &self,
        expected_gen: u64,
    ) -> Result<bool, String> {
        if self.session_generation.load(Ordering::SeqCst) != expected_gen {
            return Ok(false);
        }
        let policy_res = self.revoke_session_memory_locked().await;
        let vault_res = match self.vault.delete_secret(ACCOUNT_SESSION_VAULT_KEY).await {
            Ok(()) => Ok(()),
            Err(delete_err) => {
                // 删除失败时用墓碑覆盖旧凭据，防止下次启动静默恢复已注销账号。
                match self
                    .vault
                    .store_secret(
                        ACCOUNT_SESSION_VAULT_KEY,
                        ACCOUNT_SESSION_LOGOUT_MARKER_JSON,
                    )
                    .await
                {
                    Ok(()) => Err(nndesk_ui::i18n::tf(
                        "desktop.account.clear_vault_tombstone_written",
                        &[("error", &delete_err.to_string())],
                    )),
                    Err(marker_err) => Err(nndesk_ui::i18n::tf(
                        "desktop.account.clear_vault_tombstone_failed",
                        &[
                            ("error", &delete_err.to_string()),
                            ("marker_error", &marker_err.to_string()),
                        ],
                    )),
                }
            }
        };
        match (policy_res, vault_res) {
            (Ok(()), Ok(())) => Ok(true),
            (Err(policy_err), Ok(())) => Err(policy_err),
            (Ok(()), Err(vault_err)) => Err(vault_err),
            (Err(policy_err), Err(vault_err)) => Err(format!("{policy_err}；{vault_err}")),
        }
    }

    /// 在已持有 `session_op_lock` 时立即推进代次、清空内存会话与动态端点并发布重置策略；
    /// 不触碰 Vault，确保后续持久层失败也绝不会保留旧账号的内存访问权限。
    async fn revoke_session_memory_locked(&self) -> Result<(), String> {
        // 在任何 await 前同步清除服务 desired，防止 401/登出期间轮询重新推送旧 Bearer。
        if let Some(ref svc) = self.service_host {
            svc.push_account_session_async(None);
        }
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            // 代次推进与内存会话/动态端点清除必须处于同一把状态锁内，避免并发读取到旧代次配新会话。
            self.session_generation.fetch_add(1, Ordering::SeqCst);
            guard.session = None;
            guard.discovered_relay = DiscoveredRelayInfo::default();
            guard.last_synced_at = None;
            guard.last_synced_instant = None;
            guard.last_sync_count = 0;
            guard.peer_hints.clear();
            guard.synced_endpoints.clear();
            guard.controller_endpoints.clear();
            guard.local_host_unbound = false;
            guard.more_devices.clear();
        }
        let runtime = self.runtime_weak.get().and_then(std::sync::Weak::upgrade);
        let cleared_gen = self.session_generation.load(Ordering::SeqCst);
        // 推进代次后立即同步清空旧账号缓存，绝不等待数据库查询完成再覆盖。
        if let Some(rt) = &runtime {
            rt.reset_cached_devices_for_current_session();
        }
        if let Some(rt) = runtime
            && let Ok(devices) = self.device_repo.list_local_devices().await
            && rt.set_cached_devices_for_current_session(None, cleared_gen, devices)
        {
            let _ = rt
                .window_cmd_tx
                .send(crate::runtime::WindowCommand::RefreshConsoleSnapshots);
        }
        let policy_res = self.apply_effective_access_policy();
        self.shutdown().await;
        policy_res
    }

    /// 登录/注册成功后的原子提交：先核验预认证代次并在 `session_op_lock` 内落盘 Vault/安装内存会话，
    /// 再执行初始注册与同步；同步失败时清理 Vault、内存与本次写入的账号设备关联，避免半登录残留。
    pub(super) async fn finish_auth_session(
        self: &Arc<Self>,
        server_url: String,
        username: String,
        user_id: String,
        token: String,
        attempt_gen: u64,
    ) -> Result<AccountSessionSnapshot, String> {
        let stale_error = || nndesk_ui::i18n::t("desktop.account.login_superseded").to_owned();
        if self.session_generation.load(Ordering::SeqCst) != attempt_gen {
            return Err(stale_error());
        }
        let health_opt = self.api.health(&server_url).await.ok().map(|(h, _)| h);
        if self.session_generation.load(Ordering::SeqCst) != attempt_gen {
            return Err(stale_error());
        }
        let relay_url = health_opt.as_ref().and_then(|h| h.relay_url.clone());
        let relay_quic_port = health_opt.as_ref().and_then(|h| h.relay_quic_port);
        let relay_quic_cert_pem = health_opt
            .as_ref()
            .and_then(|h| h.relay_quic_cert_pem.clone());

        let stored = StoredAccountSession {
            server_url,
            username,
            token,
            user_id: Some(user_id),
            relay_url: relay_url.clone(),
            relay_quic_port,
            relay_stun_ports: health_opt
                .as_ref()
                .and_then(|health| health.relay_stun_ports),
            relay_quic_cert_pem,
            nat_discovery: health_opt.as_ref().and_then(|h| h.nat_discovery.clone()),
        };
        let scope = stored
            .user_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|user_id| AccountScope::new(&stored.server_url, user_id));
        let discovered = health_opt
            .as_ref()
            .map(|health| DiscoveredRelayInfo {
                relay_url: health.relay_url.clone(),
                relay_quic_port: health.relay_quic_port,
                relay_stun_ports: health.relay_stun_ports,
                relay_quic_cert_pem: health.relay_quic_cert_pem.clone(),
                nat_discovery: health.nat_discovery.clone(),
            })
            .unwrap_or_default();
        let encoded = serde_json::to_vec(&stored).map_err(|err| {
            nndesk_ui::i18n::tf(
                "desktop.account.encode_session_failed",
                &[("error", &err.to_string())],
            )
        })?;

        // 候选阶段只做网络认证与健康探测；Vault 与内存会话必须在同一把会话锁内原子提交。
        let (installed_gen, policy_error) = {
            let _op_guard = self.session_op_lock.lock().await;
            if self.session_generation.load(Ordering::SeqCst) != attempt_gen {
                return Err(stale_error());
            }
            self.vault
                .store_secret(ACCOUNT_SESSION_VAULT_KEY, &encoded)
                .await
                .map_err(|err| {
                    nndesk_ui::i18n::tf(
                        "desktop.account.write_vault_failed",
                        &[("error", &err.to_string())],
                    )
                })?;
            let installed_gen = {
                let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                guard.session = Some(stored);
                guard.discovered_relay = discovered;
                guard.last_synced_at = None;
                guard.last_synced_instant = None;
                guard.last_sync_count = 0;
                guard.peer_hints.clear();
                guard.synced_endpoints.clear();
                guard.controller_endpoints.clear();
                guard.local_host_unbound = false;
                guard.more_devices.clear();
                self.session_generation.fetch_add(1, Ordering::SeqCst) + 1
            };
            if let Some(rt) = self.runtime_weak.get().and_then(std::sync::Weak::upgrade) {
                rt.reset_cached_devices_for_current_session();
            }
            let policy_result = self.apply_effective_access_policy();
            if policy_result.is_ok() {
                self.push_current_session_to_service_host();
            }
            (installed_gen, policy_result.err())
        };
        if let Some(err) = policy_error {
            self.rollback_failed_login(installed_gen, &scope).await;
            return Err(err);
        }

        // 首次强制注册必须绑定本次安装的 Scope/代次；缺少身份时不得降级为无上下文注册。
        let scope = match scope {
            Some(scope) => scope,
            None => {
                self.rollback_failed_login(installed_gen, &scope).await;
                return Err(nndesk_ui::i18n::t("desktop.account.login_missing_user_id").to_owned());
            }
        };
        let rollback_scope = Some(scope.clone());
        match self
            .register_local_and_sync_with_rebind_for_scope(true, &scope, installed_gen)
            .await
        {
            Ok(_) => {
                if self.session_generation.load(Ordering::SeqCst) != installed_gen {
                    self.rollback_failed_login(installed_gen, &rollback_scope)
                        .await;
                    return Err(stale_error());
                }
            }
            Err(err) => {
                self.rollback_failed_login(installed_gen, &rollback_scope)
                    .await;
                return Err(err);
            }
        }

        if let Some(url) = &relay_url {
            self.auto_apply_advertised_relay(url).await;
        }
        // 纯 STUN 服务器（无 `relay_url`）也必须把自建 STUN 站点推给端点（审计 P0-02）。
        if let Some(health) = &health_opt {
            self.apply_health_hint(health).await;
        }
        if self.session_generation.load(Ordering::SeqCst) == installed_gen {
            self.restart_heartbeat_task().await;
        }
        Ok(self.snapshot())
    }

    /// 登录初始同步失败时撤销本次提交：仅当当前会话仍是本次安装代次时清空 Vault/内存，
    /// 并在当前活跃范围不属于该账号时清理本次可能写入的账号设备关联，绝不覆盖更新登录。
    async fn rollback_failed_login(&self, installed_gen: u64, scope: &Option<AccountScope>) {
        if self.session_generation.load(Ordering::SeqCst) == installed_gen
            && let Err(err) = self.clear_local_session_if_generation(installed_gen).await
        {
            warn!("登录初始同步失败后清理本地会话失败：{err}");
        }
        if let Some(scope) = scope {
            let (current_scope, _) = self.current_scope_and_generation();
            if current_scope.as_ref() != Some(scope)
                && let Err(err) = self.device_repo.clear_account_scope(scope).await
            {
                warn!("登录初始同步失败后清理账号设备关联失败：{err}");
            }
        }
    }

    /// 缓存健康检查通告的中继地址、QAD 端口与固定证书 PEM。
    pub(super) fn record_discovered_health(&self, health: &ServerHealthResponse) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.discovered_relay = DiscoveredRelayInfo {
            relay_url: health.relay_url.clone(),
            relay_quic_port: health.relay_quic_port,
            relay_stun_ports: health.relay_stun_ports,
            relay_quic_cert_pem: health.relay_quic_cert_pem.clone(),
            nat_discovery: health.nat_discovery.clone(),
        };
    }

    /// 仅当当前登录代次仍匹配且存在会话时写入发现的中继元信息，返回是否采纳；
    /// 防止启动恢复的迟到健康响应污染已切换的新账号会话。
    pub(super) fn record_discovered_health_if_generation(
        &self,
        expected_gen: u64,
        health: &ServerHealthResponse,
    ) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if self.session_generation.load(Ordering::SeqCst) != expected_gen || guard.session.is_none()
        {
            return false;
        }
        guard.discovered_relay = DiscoveredRelayInfo {
            relay_url: health.relay_url.clone(),
            relay_quic_port: health.relay_quic_port,
            relay_stun_ports: health.relay_stun_ports,
            relay_quic_cert_pem: health.relay_quic_cert_pem.clone(),
            nat_discovery: health.nat_discovery.clone(),
        };
        true
    }

    /// 刷新已登录会话内存快照中的中继元信息；当 `relay_url`、`relay_quic_port` 或 `relay_quic_cert_pem`
    /// 较本地 Vault 缓存发生变化时同步加密写回 `EncryptedSecretVault`，确保下次冷启动直接使用最新 QAD 证书与端口。
    /// 设计约束：写回全程持有 `session_op_lock` 并在写入前核验 `expected_gen`，
    /// 保证过期启动恢复流程永远不能覆盖新登录账号所写入的 Vault 会话。
    pub(super) async fn update_session_relay_metadata_and_persist(
        &self,
        expected_gen: u64,
        health: &ServerHealthResponse,
    ) {
        let _op_guard = self.session_op_lock.lock().await;
        if self.session_generation.load(Ordering::SeqCst) != expected_gen {
            return;
        }
        let updated_to_persist = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                return;
            }
            let Some(sess) = guard.session.as_mut() else {
                return;
            };
            let changed = sess.relay_url != health.relay_url
                || sess.relay_quic_port != health.relay_quic_port
                || sess.relay_stun_ports != health.relay_stun_ports
                || sess.relay_quic_cert_pem != health.relay_quic_cert_pem
                || sess.nat_discovery != health.nat_discovery;
            if !changed {
                return;
            }
            sess.relay_url = health.relay_url.clone();
            sess.relay_quic_port = health.relay_quic_port;
            sess.relay_stun_ports = health.relay_stun_ports;
            sess.relay_quic_cert_pem = health.relay_quic_cert_pem.clone();
            sess.nat_discovery = health.nat_discovery.clone();
            sess.clone()
        };
        if self.session_generation.load(Ordering::SeqCst) != expected_gen {
            return;
        }
        match serde_json::to_vec(&updated_to_persist) {
            Ok(encoded) => {
                if let Err(err) = self
                    .vault
                    .store_secret(ACCOUNT_SESSION_VAULT_KEY, &encoded)
                    .await
                {
                    warn!("持久化刷新后的自建中继 QAD 元信息至加密 Vault 失败：{err}");
                }
            }
            Err(err) => {
                warn!("编码刷新后的账号会话 JSON 失败：{err}");
            }
        }
    }

    /// 安装或清除中继落盘前的测试观察点；生产路径不安装时仅检查空观察点。
    #[doc(hidden)]
    pub fn set_advertised_relay_save_hook_for_test(
        &self,
        hook: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        *advertised_relay_save_hook()
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = hook;
    }

    /// 在中继写盘前执行测试观察点，回调期间不持有登记表锁，避免门控与测试清理形成死锁。
    fn run_advertised_relay_save_hook_for_test(&self) {
        let hook = advertised_relay_save_hook()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// 登录/注册发现自建中继后自动应用或挂载 QAD 提示（尊重用户显式自定义或禁用中继策略）。
    ///
    /// 设计原因（Codex M09 / P2-01）：若已注入 `settings_save_lock`，持锁后若可取得 `DesktopRuntime` 弱引用，
    /// 必须先调用 `drain_settings_save_queue_locked` 排空待落盘 GUI 设置队列，再读取最新磁盘设置与修订号，
    /// 避免并发 GUI 保存队列中的修订因 CAS 冲突而丢失，同时保留内存中已与 OS 对账的 `launch_on_startup`。
    /// 已落盘后的提交流程必须同步维护缓存修订与 `last_confirmed`，且不得把并发 GUI 自启草稿写入确认基线。
    pub(super) async fn auto_apply_advertised_relay(&self, relay_url: &str) {
        let _save_guard = match self.settings_save_lock.get() {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        let runtime = self.runtime_weak.get().and_then(std::sync::Weak::upgrade);
        if let Some(rt) = &runtime {
            rt.drain_settings_save_queue_locked().await;
        }
        let current = match self.settings_store.load().await {
            Ok(settings) => settings,
            Err(_) => self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        };
        let urls = vec![relay_url.to_owned()];
        let hint = self.custom_relay_hint_for(&urls);

        match &current.relay_policy {
            RelayPolicy::DefaultN0 => {
                let mut next = current.clone();
                next.device_name = resolve_effective_device_name(&next.device_name);
                next.relay_policy = RelayPolicy::Custom(urls);
                // 测试可在此暂停已排空队列、尚未写盘的中继保存，确定性插入 GUI 乐观事务。
                self.run_advertised_relay_save_hook_for_test();
                if let Ok(saved) = self
                    .settings_store
                    .save_if_revision_matches(&next, current.revision)
                    .await
                {
                    *self.device_name.lock().unwrap_or_else(|p| p.into_inner()) =
                        saved.device_name.clone();
                    self.host_orchestrator.update_host_name(&saved.device_name);
                    if let Some(rt) = &runtime {
                        // 专用提交流程以已确认自启值更新基线，并避让队列中的 GUI 乐观草稿。
                        rt.commit_advertised_relay_settings(saved.clone());
                    } else {
                        // 独立管理器或运行时已销毁时保留原有原始锁回退路径（一并保留静默自启标志）。
                        let cached = self
                            .cached_settings
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        let mut updated = saved.clone();
                        updated.launch_on_startup = cached.launch_on_startup;
                        updated.launch_minimized_on_startup = cached.launch_minimized_on_startup;
                        updated.language = cached.language;
                        drop(cached);
                        *self
                            .cached_settings
                            .lock()
                            .unwrap_or_else(|p| p.into_inner()) = updated;
                    }
                    let _ = self
                        .endpoint
                        .apply_relay_policy_with_hint(saved.relay_policy.clone(), hint)
                        .await;
                    if let Some(ref svc) = self.service_host {
                        svc.push_config_async(nndesk_infrastructure::HostServiceConfigPatch {
                            relay_policy: Some(saved.relay_policy),
                            ..nndesk_infrastructure::HostServiceConfigPatch::default()
                        });
                    }
                    info!(%relay_url, "已从默认 N0 自动切换并持久化为自建中继");
                }
            }
            RelayPolicy::Custom(existing) if urls_contain_relay(existing, relay_url) => {
                let _ = self
                    .endpoint
                    .apply_relay_policy_with_hint(current.relay_policy.clone(), hint)
                    .await;
            }
            RelayPolicy::Disabled | RelayPolicy::Custom(_) => {}
        }
    }
}

/// 忽略首尾空白与尾部斜杠，判断自定义中继 URL 列表是否指向指定通告中继地址。
pub(super) fn urls_contain_relay(urls: &[String], advertised: &str) -> bool {
    let target = advertised.trim().trim_end_matches('/');
    if target.is_empty() {
        return false;
    }
    urls.iter().any(|entry| {
        entry
            .trim()
            .trim_end_matches('/')
            .eq_ignore_ascii_case(target)
    })
}
