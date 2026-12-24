//! 桌面端账号设备服务端优先串行变更与账号来源投影（`account_sync` 子模块）。
//!
//! 设计约束：所有账号设备的改名、收藏、WoL 与删除必须先等待服务端成功，再提交本地 SQLite 与缓存；
//! 服务端失败时本地保持不变。动作与同步共用 `sync_lock` 并在提交前后校验会话代次。

use std::sync::{Arc, atomic::Ordering};

use chrono::Utc;
use nndesk_application::ports::{storage::DeviceRepository, transport::LanDiscovery};
use nndesk_domain::{
    AccountScope, Device, DeviceDiscoverySource, DeviceStatus, EndpointIdentity, WakeOnLanConfig,
};
use tracing::warn;
use uuid::Uuid;

use super::{AccountSyncManager, StoredAccountSession};
use crate::{
    runtime::WindowCommand,
    server_client::{PatchDeviceRequest, ServerDeviceView, server_device_to_host_snapshot},
};

impl AccountSyncManager {
    /// 获取当前账号会话、范围与代次，缺少用户 ID 时拒绝服务端优先变更以避免跨账号误写。
    async fn mutation_context(&self) -> Result<(StoredAccountSession, AccountScope, u64), String> {
        let (sess, scope, generation) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let sess = guard
                .session
                .clone()
                .ok_or_else(|| "请先登录自建服务器账号后再修改账号设备".to_owned())?;
            let user_id = sess
                .user_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "当前账号会话缺少账号范围信息，请重新同步后再试".to_owned())?;
            let scope = AccountScope::new(&sess.server_url, user_id);
            (sess, scope, self.session_generation.load(Ordering::SeqCst))
        };
        if !self.session_generation_matches_for_mutation(generation) {
            return Err("账号会话已切换，请重试".to_owned());
        }
        Ok((sess, scope, generation))
    }

    /// 账号代次与登录态校验；与信任合并共享同一判定语义。
    fn session_generation_matches_for_mutation(&self, expected_gen: u64) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        self.session_generation.load(Ordering::SeqCst) == expected_gen && guard.session.is_some()
    }

    /// 确认目标端点确在当前账号范围中，否则拒绝向服务端发起跨账号 PATCH/DELETE。
    async fn ensure_device_in_scope(
        &self,
        scope: &AccountScope,
        endpoint_id: &EndpointIdentity,
    ) -> Result<(), String> {
        let in_scope = self
            .device_repo
            .is_device_in_account_scope(scope, endpoint_id)
            .await
            .map_err(|err| format!("核对账号设备归属失败：{err}"))?;
        if !in_scope {
            return Err("目标设备不在当前账号的设备范围内".to_owned());
        }
        Ok(())
    }

    /// 将服务端接受的单台主机视图提交到 SQLite；失败时安排后台对账并返回明确说明。
    async fn commit_server_host_view(
        self: &Arc<Self>,
        scope: &AccountScope,
        endpoint_id: &EndpointIdentity,
        view: &ServerDeviceView,
        expected_gen: u64,
    ) -> Result<Device, String> {
        let Some(snapshot) = server_device_to_host_snapshot(view) else {
            self.schedule_background_reconcile();
            return Err(
                "服务器已接受变更，但返回的设备记录无法解析；已安排后台重新同步".to_owned(),
            );
        };
        if snapshot.endpoint_id != *endpoint_id {
            self.schedule_background_reconcile();
            return Err("服务器返回的设备端点与请求不一致；已安排后台重新同步".to_owned());
        }
        if self.session_generation.load(Ordering::SeqCst) != expected_gen
            || !self.session_generation_matches_for_mutation(expected_gen)
        {
            return Err(
                "账号会话已切换，服务器已接受变更但未写入本地；请刷新当前账号设备".to_owned(),
            );
        }
        match self
            .device_repo
            .upsert_single_account_host(scope, &snapshot, Utc::now())
            .await
        {
            Ok(device) => {
                self.refresh_account_cache(scope, device.clone(), expected_gen)
                    .await;
                Ok(device)
            }
            Err(err) => {
                self.schedule_background_reconcile();
                Err(format!(
                    "服务器已接受变更，但写入本地设备簿失败：{err}；已安排后台重新同步"
                ))
            }
        }
    }

    /// 立即从账号范围重读并以代次门禁刷新运行期缓存，同时唤醒主控制台快照。
    async fn refresh_account_cache(
        &self,
        scope: &AccountScope,
        fallback: Device,
        expected_gen: u64,
    ) {
        if let Some(rt) = self.runtime_weak.get().and_then(std::sync::Weak::upgrade) {
            let devices = self
                .device_repo
                .list_account_devices(scope)
                .await
                .unwrap_or_else(|_| vec![fallback]);
            if rt.set_cached_devices_for_current_session(Some(scope.clone()), expected_gen, devices)
            {
                let _ = rt
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
            }
        }
    }

    /// 后台调度一次非重绑定账号对账，修复“服务端已成功、本地写入失败”的短时分歧。
    fn schedule_background_reconcile(self: &Arc<Self>) {
        let mgr = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            if let Err(err) = mgr.register_local_and_sync_with_rebind(false).await {
                warn!("设备变更本地提交失败后的后台对账未完成：{err}");
            }
        });
    }

    /// 服务端优先重命名账号主机：仅发送 `name`，成功后以服务端规范记录更新本地。
    pub async fn rename_synced_device(
        self: &Arc<Self>,
        endpoint_id: &EndpointIdentity,
        new_name: String,
    ) -> Result<Device, String> {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return Err("设备名称不能为空".to_owned());
        }
        let name: String = trimmed.chars().take(64).collect();
        let _guard = self.sync_lock.lock().await;
        let (sess, scope, expected_gen) = self.mutation_context().await?;
        self.ensure_device_in_scope(&scope, endpoint_id).await?;
        let req = PatchDeviceRequest {
            name: Some(name),
            ..PatchDeviceRequest::default()
        };
        let view = self
            .api
            .patch_device(&sess.server_url, &sess.token, endpoint_id.as_str(), &req)
            .await?;
        self.commit_server_host_view(&scope, endpoint_id, &view, expected_gen)
            .await
    }

    /// 服务端优先切换收藏状态：仅发送 `favorite`，绝不携带设备名。
    pub async fn set_synced_device_favorite(
        self: &Arc<Self>,
        endpoint_id: &EndpointIdentity,
        favorite: bool,
    ) -> Result<Device, String> {
        let _guard = self.sync_lock.lock().await;
        let (sess, scope, expected_gen) = self.mutation_context().await?;
        self.ensure_device_in_scope(&scope, endpoint_id).await?;
        let req = PatchDeviceRequest {
            favorite: Some(favorite),
            ..PatchDeviceRequest::default()
        };
        let view = self
            .api
            .patch_device(&sess.server_url, &sess.token, endpoint_id.as_str(), &req)
            .await?;
        self.commit_server_host_view(&scope, endpoint_id, &view, expected_gen)
            .await
    }

    /// 在 `sync_lock` 内先核验账号范围与代次，再读取服务端权威收藏值并反转提交。
    /// 设计约束：收藏值不能在排队等待 `sync_lock` 前预读，避免账号切换后把旧账号计算值发往新账号。
    pub async fn toggle_synced_device_favorite_for_scope(
        self: &Arc<Self>,
        endpoint_id: &EndpointIdentity,
        expected_scope: &AccountScope,
        expected_gen: u64,
    ) -> Result<Device, String> {
        let _guard = self.sync_lock.lock().await;
        let (sess, scope, expected_gen) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                return Err("账号会话已切换，请重试".to_owned());
            }
            let sess = guard
                .session
                .clone()
                .ok_or_else(|| "请先登录自建服务器账号后再修改账号设备".to_owned())?;
            let user_id = sess
                .user_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "当前账号会话缺少账号范围信息，请重新同步后再试".to_owned())?;
            let scope = AccountScope::new(&sess.server_url, user_id);
            if &scope != expected_scope {
                return Err("账号会话已切换，请重试".to_owned());
            }
            (sess, scope, self.session_generation.load(Ordering::SeqCst))
        };
        let current = self
            .device_repo
            .list_account_devices(expected_scope)
            .await
            .map_err(|err| format!("读取账号设备列表失败：{err}"))?
            .into_iter()
            .find(|device| device.endpoint_id == *endpoint_id)
            .ok_or_else(|| "目标设备不在当前账号的设备范围内，无法切换收藏".to_owned())?;
        let next_favorite = !current.favorite;
        let req = PatchDeviceRequest {
            favorite: Some(next_favorite),
            ..PatchDeviceRequest::default()
        };
        let view = self
            .api
            .patch_device(&sess.server_url, &sess.token, endpoint_id.as_str(), &req)
            .await?;
        if self.session_generation.load(Ordering::SeqCst) != expected_gen
            || !self.session_generation_matches_for_mutation(expected_gen)
        {
            return Err(
                "账号会话已切换，服务器已接受变更但未写入本地；请刷新当前账号设备".to_owned(),
            );
        }
        self.commit_server_host_view(&scope, endpoint_id, &view, expected_gen)
            .await
    }

    /// 服务端优先设置或清除 WoL：显式三态发送 MAC、广播与端口，避免清除时保留旧端口。
    pub async fn configure_synced_device_wol(
        self: &Arc<Self>,
        endpoint_id: &EndpointIdentity,
        wol: Option<WakeOnLanConfig>,
    ) -> Result<Device, String> {
        let req = match &wol {
            Some(config) => {
                config.validate().map_err(|err| err.to_string())?;
                PatchDeviceRequest {
                    wol_mac: Some(Some(config.mac_address.to_string())),
                    wol_broadcast: Some(Some(config.broadcast_addr.clone())),
                    wol_port: Some(Some(config.port)),
                    ..PatchDeviceRequest::default()
                }
            }
            None => PatchDeviceRequest {
                wol_mac: Some(None),
                wol_broadcast: Some(None),
                wol_port: Some(None),
                ..PatchDeviceRequest::default()
            },
        };
        let _guard = self.sync_lock.lock().await;
        let (sess, scope, expected_gen) = self.mutation_context().await?;
        self.ensure_device_in_scope(&scope, endpoint_id).await?;
        let view = self
            .api
            .patch_device(&sess.server_url, &sess.token, endpoint_id.as_str(), &req)
            .await?;
        self.commit_server_host_view(&scope, endpoint_id, &view, expected_gen)
            .await
    }

    /// 服务端优先解绑删除账号主机：成功后移除账号关联并立即撤销动态同账号信任。
    pub async fn delete_synced_device(
        self: &Arc<Self>,
        endpoint_id: &EndpointIdentity,
    ) -> Result<(), String> {
        let _guard = self.sync_lock.lock().await;
        let (sess, scope, expected_gen) = self.mutation_context().await?;
        self.ensure_device_in_scope(&scope, endpoint_id).await?;
        self.api
            .delete_device(&sess.server_url, &sess.token, endpoint_id.as_str())
            .await?;
        if self.session_generation.load(Ordering::SeqCst) != expected_gen
            || !self.session_generation_matches_for_mutation(expected_gen)
        {
            return Err("账号会话已切换，服务器已接受删除但未修改当前设备簿".to_owned());
        }
        if let Err(err) = self
            .device_repo
            .remove_single_account_host(&scope, endpoint_id)
            .await
        {
            self.schedule_background_reconcile();
            return Err(format!(
                "服务器已接受删除，但移除本地关联失败：{err}；已安排后台重新同步"
            ));
        }
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.synced_endpoints.retain(|ep| ep != endpoint_id);
            guard.peer_hints.remove(endpoint_id.as_str());
        }
        let _ = self.apply_effective_access_policy();
        if let Some(rt) = self.runtime_weak.get().and_then(std::sync::Weak::upgrade) {
            let devices = self
                .device_repo
                .list_account_devices(&scope)
                .await
                .unwrap_or_default();
            if rt.set_cached_devices_for_current_session(Some(scope.clone()), expected_gen, devices)
            {
                let _ = rt
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
            }
        }
        Ok(())
    }

    /// 用户显式触发本机主机重新绑定：独立桌面直接 `rebind: true` 注册；
    /// 委派桌面通过显式 `RebindLocalHost` IPC 由系统服务 `H` 完成并等待真实确认快照。
    pub async fn rebind_local_host(self: &Arc<Self>) -> Result<(), String> {
        let expected_gen = self.session_generation.load(Ordering::SeqCst);
        let sess = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard
                .session
                .clone()
                .ok_or_else(|| "请先登录自建服务器账号后再重新绑定本机".to_owned())?
        };
        if let Some(svc) = &self.service_host {
            let fresh_result = svc
                .rebind_local_host(&sess.server_url, sess.user_id.as_deref())
                .await;
            if self.session_generation.load(Ordering::SeqCst) != expected_gen
                || !self.session_generation_matches_for_mutation(expected_gen)
            {
                return Err("账号会话已切换，重绑定已取消".to_owned());
            }
            let fresh_snapshot = fresh_result?;
            if fresh_snapshot.local_host_binding_state
                != Some(nndesk_infrastructure::HostCloudBindingStateDto::Bound)
            {
                return Err("系统服务尚未确认本机已恢复账号绑定状态，请稍后重试".to_owned());
            }
            self.set_local_host_unbound(false);
            let _ = self.register_local_and_sync_with_rebind(false).await;
            if let Some(rt) = self.runtime_weak.get().and_then(std::sync::Weak::upgrade) {
                let _ = rt.refresh_devices_cache_from_source().await;
            }
            return Ok(());
        }
        self.register_local_and_sync_with_rebind(true).await?;
        self.set_local_host_unbound(false);
        if let Some(rt) = self.runtime_weak.get().and_then(std::sync::Weak::upgrade) {
            let _ = rt.refresh_devices_cache_from_source().await;
        }
        Ok(())
    }

    /// 读取当前账号（已登录且有账号范围）或本地来源的可操作设备投影；
    /// 账号态仅以 mDNS 补全匹配端点的在线与直连地址，不改写服务端名称/收藏/WoL，也不注入无关局域网节点。
    pub(crate) async fn load_actionable_devices(&self) -> Result<Vec<Device>, String> {
        let runtime = self.runtime_weak.get().and_then(std::sync::Weak::upgrade);
        if let Some(scope) = self.active_account_scope() {
            let mut devices = self
                .device_repo
                .list_account_devices(&scope)
                .await
                .map_err(|err| format!("读取账号设备列表失败：{err}"))?;
            if let Some(rt) = &runtime
                && let Some(mdns) = &rt.lan_discovery
            {
                let discovery: &dyn LanDiscovery = mdns.as_ref();
                if let Ok(peers) = discovery.discovered_peers().await {
                    for peer in peers {
                        if let Some(dev) = devices
                            .iter_mut()
                            .find(|dev| dev.endpoint_id == peer.endpoint_id)
                        {
                            dev.mark_online(peer.addresses, peer.discovered_at);
                        }
                    }
                }
            }
            sort_actionable_devices(&mut devices);
            return Ok(devices);
        }

        // 未登录时只读取显式本地/旧版本地来源，再与实时 mDNS 局域网节点合并；
        // 绝不把账号隔离的 `account_only` 设备泄漏到离线列表。
        let mut devices = self
            .device_repo
            .list_local_devices()
            .await
            .map_err(|err| format!("读取本地设备列表失败：{err}"))?;
        if let Some(rt) = &runtime
            && let Some(mdns) = &rt.lan_discovery
        {
            let discovery: &dyn LanDiscovery = mdns.as_ref();
            if let Ok(peers) = discovery.discovered_peers().await {
                for peer in peers {
                    let clean_lan_name = nndesk_application::clean_peer_display_name_for_os(
                        &peer.device_name,
                        peer.os,
                    );
                    if let Some(existing) = devices
                        .iter_mut()
                        .find(|dev| dev.endpoint_id == peer.endpoint_id)
                    {
                        existing.mark_online(peer.addresses, peer.discovered_at);
                        if nndesk_application::is_placeholder_device_name(&existing.name)
                            && !nndesk_application::is_placeholder_device_name(&peer.device_name)
                            && existing.name != clean_lan_name
                        {
                            existing.name = clean_lan_name;
                        }
                    } else if let Ok(mut discovered) = Device::new(
                        clean_lan_name,
                        peer.endpoint_id.clone(),
                        peer.os,
                        peer.discovered_at,
                    ) {
                        let identity = blake3::hash(peer.endpoint_id.as_str().as_bytes());
                        discovered.id = nndesk_domain::DeviceId(Uuid::from_bytes(
                            *identity
                                .as_bytes()
                                .first_chunk::<16>()
                                .expect("BLAKE3 固定 32 字节"),
                        ));
                        discovered.discovery_source = DeviceDiscoverySource::LanMdns;
                        discovered.status = DeviceStatus::Online;
                        discovered.lan_addresses = peer.addresses;
                        discovered.last_seen_at = Some(peer.discovered_at);
                        devices.push(discovered);
                    }
                }
            }
        }
        sort_actionable_devices(&mut devices);
        Ok(devices)
    }
}

/// 设备列表统一排序：收藏置顶、在线优先、名称不区分大小写。
fn sort_actionable_devices(devices: &mut [Device]) {
    devices.sort_by(|lhs, rhs| {
        rhs.favorite
            .cmp(&lhs.favorite)
            .then_with(|| {
                (rhs.status == DeviceStatus::Online).cmp(&(lhs.status == DeviceStatus::Online))
            })
            .then_with(|| lhs.name.to_lowercase().cmp(&rhs.name.to_lowercase()))
    });
}
