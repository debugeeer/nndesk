//! 服务端权威设备名回拉与本机显式改名 `PATCH` 协调（`account_sync` 子模块）。
//!
//! 设计约束：回拉只更新本地设置、被控编排器与服务/mDNS 展示，绝不反向触发注册或 `PATCH`
//! 写回循环；显式改名先在 `sync_lock` 下等待服务端确认，再应用服务端规范化名称。

use std::sync::atomic::Ordering;

use nndesk_application::ports::storage::SettingsStore;
use tracing::warn;

use super::AccountSyncManager;
use crate::{
    runtime::WindowCommand, server_client::PatchDeviceRequest,
    shared_peer::resolve_effective_device_name,
};

impl AccountSyncManager {
    /// 将服务端返回的本机权威名称应用到本地设置与运行态，绝不发起任何服务端写回。
    pub(super) async fn apply_server_pulled_host_name(
        &self,
        endpoint: &nndesk_domain::EndpointIdentity,
        server_name: &str,
        expected_gen: Option<u64>,
    ) -> Result<bool, String> {
        if *endpoint != self.effective_host_endpoint_id() {
            return Ok(false);
        }
        if let Some(generation) = expected_gen
            && self.session_generation.load(Ordering::SeqCst) != generation
        {
            return Ok(false);
        }
        let trimmed = server_name.trim();
        if trimmed.is_empty() || nndesk_application::is_placeholder_device_name(trimmed) {
            return Ok(false);
        }
        let clean: String = trimmed.chars().take(64).collect();
        let current = self
            .device_name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if clean == current {
            return Ok(false);
        }

        let _save_guard = match self.settings_save_lock.get() {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        if let Some(generation) = expected_gen
            && self.session_generation.load(Ordering::SeqCst) != generation
        {
            return Ok(false);
        }
        let runtime = self.runtime_weak.get().and_then(std::sync::Weak::upgrade);
        if let Some(rt) = &runtime {
            rt.drain_settings_save_queue_locked().await;
        }
        let current_settings = match self.settings_store.load().await {
            Ok(settings) => settings,
            Err(_) => self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        };
        if current_settings.device_name == clean {
            *self.device_name.lock().unwrap_or_else(|p| p.into_inner()) = clean;
            return Ok(false);
        }
        let mut next = current_settings.clone();
        next.device_name = clean;
        let saved = self
            .settings_store
            .save_if_revision_matches(&next, current_settings.revision)
            .await
            .map_err(|err| format!("持久化服务端回拉设备名失败：{err}"))?;
        *self.device_name.lock().unwrap_or_else(|p| p.into_inner()) = saved.device_name.clone();
        self.host_orchestrator.update_host_name(&saved.device_name);
        if let Some(rt) = &runtime {
            rt.commit_advertised_relay_settings(saved.clone());
            if let Some(ref svc) = self.service_host {
                svc.push_config_async(nndesk_infrastructure::HostServiceConfigPatch {
                    device_name: Some(saved.device_name.clone()),
                    ..nndesk_infrastructure::HostServiceConfigPatch::default()
                });
            } else if let Some(mdns) = &rt.lan_discovery
                && let Err(err) = crate::runtime::sync_lan_advertising(
                    mdns.as_ref(),
                    &saved.device_name,
                    saved.enable_lan_discovery,
                    saved.access_policy.allow_incoming,
                    false,
                )
                .await
            {
                warn!("回拉设备名后更新 mDNS 广播失败：{err}");
            }
            let _ = rt
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        } else if let Some(ref svc) = self.service_host {
            svc.push_config_async(nndesk_infrastructure::HostServiceConfigPatch {
                device_name: Some(saved.device_name.clone()),
                ..nndesk_infrastructure::HostServiceConfigPatch::default()
            });
        }
        Ok(true)
    }

    /// 用户显式修改本机名称时，在 `sync_lock` 下仅 `PATCH` 有效主机名称并应用服务端规范值。
    pub(super) async fn patch_local_host_name_to_server(&self) -> Result<(), String> {
        let _guard = self.sync_lock.lock().await;
        let (sess, expected_gen) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let Some(sess) = guard.session.clone() else {
                return Ok(());
            };
            (sess, self.session_generation.load(Ordering::SeqCst))
        };
        if self.active_account_scope().is_none() {
            return Ok(());
        }
        let endpoint = self.effective_host_endpoint_id();
        let local_name = self
            .device_name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let name = resolve_effective_device_name(&local_name);
        let req = PatchDeviceRequest {
            name: Some(name),
            ..PatchDeviceRequest::default()
        };
        let view = self
            .api
            .patch_device(&sess.server_url, &sess.token, endpoint.as_str(), &req)
            .await?;
        if self.session_generation.load(Ordering::SeqCst) != expected_gen {
            return Err("账号会话已切换，服务端已接受本机名称更新".to_owned());
        }
        let returned_ep = nndesk_domain::EndpointIdentity::parse(&view.endpoint_id)
            .unwrap_or_else(|_| endpoint.clone());
        let _ = self
            .apply_server_pulled_host_name(&returned_ep, &view.name, Some(expected_gen))
            .await;
        if let Some(rt) = self.runtime_weak.get().and_then(std::sync::Weak::upgrade) {
            let _ = rt
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        }
        Ok(())
    }
}
