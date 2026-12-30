//! 单应用连接只持有一套剪贴板资源。
//! @author kongweiguang

use crate::{
    runtime::DesktopRuntime, viewer_pumps::LatestClipboardWriter,
    virtual_clip_bridge::DesktopVirtualClipboardMount,
};
use nndesk_application::{
    ControlMessage,
    ports::{system::ClipboardPort, transport::PeerTransport},
    tools::VirtualClipboardShelf,
};
use nndesk_protocol::{FEAT_BIDIR_VIRTUAL_FILE_TREE, PeerCapabilitiesExtInfo};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

struct ActiveClipboard {
    cancel: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
    writer: LatestClipboardWriter,
    shelf: Arc<VirtualClipboardShelf>,
    /// 出站去重代次：远端覆写本机剪贴板后作废旧摘要，否则 `A → B → A` 的第二次 `A` 会被静默丢弃。
    outbound: nndesk_infrastructure::ClipboardOutboundGuard,
}

pub(crate) struct StandaloneClipboard {
    runtime: Arc<DesktopRuntime>,
    transport: Arc<dyn PeerTransport>,
    enabled: AtomicBool,
    features: Arc<AtomicU64>,
    /// 当前会话最近一次成功向对端供给文件时的剪贴板序列号（`0` 表示无活跃文件供给序列）。
    /// 用于拦截混合格式剪贴板（`CF_HDROP + CF_UNICODETEXT`）在粘贴前抢同步时重发同序列文本。
    last_offered_file_seq: Arc<AtomicU64>,
    /// 粘贴前抢同步与剪贴板文件供给发送的会话级异步仲裁锁，防止读取期间并发发出的文件挂载被误撤销。
    clipboard_send_arbiter: Arc<tokio::sync::Mutex<()>>,
    cancel: CancellationToken,
    active: Mutex<Option<ActiveClipboard>>,
    retired: Mutex<Vec<JoinHandle<()>>>,
    mount: DesktopVirtualClipboardMount,
}

impl StandaloneClipboard {
    /// 按连接隔离资源，避免撤销其他会话的文件挂载。
    pub(crate) fn start(
        runtime: Arc<DesktopRuntime>,
        transport: Arc<dyn PeerTransport>,
        enabled: bool,
        cancel: CancellationToken,
    ) -> Self {
        let this = Self {
            runtime,
            transport,
            enabled: AtomicBool::new(false),
            features: Arc::new(AtomicU64::new(0)),
            last_offered_file_seq: Arc::new(AtomicU64::new(0)),
            clipboard_send_arbiter: Arc::new(tokio::sync::Mutex::new(())),
            cancel,
            active: Mutex::new(None),
            retired: Mutex::new(Vec::new()),
            mount: DesktopVirtualClipboardMount::new(),
        };
        this.set_enabled(enabled);
        this
    }

    /// 控制消息由会话泵独占读取，此处只消费已分发的剪贴板消息。
    pub(crate) fn handle_control(&self, message: &ControlMessage) {
        if let ControlMessage::PeerCapabilitiesExt { feature_bits, .. } = message {
            self.features.store(*feature_bits, Ordering::Release);
            return;
        }
        let active = self
            .active
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !self.enabled.load(Ordering::Acquire) || self.cancel.is_cancelled() {
            return;
        }
        match message {
            ControlMessage::ClipboardUpdate(payload) => {
                self.mount.withdraw();
                if let Some(ActiveClipboard {
                    writer, outbound, ..
                }) = active.as_ref()
                {
                    outbound.invalidate();
                    writer.submit(payload.clone());
                }
            }
            ControlMessage::ClipboardVirtualFilesOffer {
                withdrawn, entries, ..
            } if self.features.load(Ordering::Acquire) & FEAT_BIDIR_VIRTUAL_FILE_TREE != 0 => {
                if *withdrawn || entries.is_empty() {
                    self.mount.withdraw();
                } else {
                    let weak = Arc::downgrade(&self.transport);
                    self.mount.mount_tree(
                        self.runtime.runtime_handle.clone(),
                        Arc::new(move || weak.upgrade()),
                        entries,
                        Some(self.runtime.clipboard.clone()),
                    );
                }
            }
            _ => {}
        }
    }

    /// 每次启用使用新的取消令牌，旧请求不能继续读取已撤回的文件。
    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.retired
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .retain(|task| !task.is_finished());
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if enabled == self.enabled.load(Ordering::Acquire) {
            return;
        }
        self.enabled.store(enabled, Ordering::Release);
        if let Some(ActiveClipboard {
            cancel,
            tasks,
            shelf,
            ..
        }) = active.take()
        {
            cancel.cancel();
            shelf.clear_and_withdraw();
            self.retired
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .extend(tasks);
        }
        self.last_offered_file_seq.store(0, Ordering::Release);
        self.mount.withdraw();
        if !enabled || self.cancel.is_cancelled() {
            return;
        }
        let token = self.cancel.child_token();
        let shelf = Arc::new(VirtualClipboardShelf::new());
        let _entered = self.runtime.runtime_handle.enter();
        let writer = LatestClipboardWriter::default();
        let clip: Arc<dyn ClipboardPort> = self.runtime.clipboard.clone();
        let write = writer.spawn_worker(clip, token.clone());
        let bulk = crate::virtual_clip_bridge::spawn_viewer_virtual_file_bulk_rx_task(
            self.transport.clone(),
            self.runtime.file_transfer.clone(),
            shelf.clone(),
            token.clone(),
        );
        let outbound = nndesk_infrastructure::ClipboardOutboundGuard::new();
        let poll = spawn_poll(ClipboardPollArgs {
            clipboard: self.runtime.clipboard.clone(),
            transport: self.transport.clone(),
            shelf: shelf.clone(),
            features: self.features.clone(),
            last_offered_file_seq: self.last_offered_file_seq.clone(),
            clipboard_send_arbiter: self.clipboard_send_arbiter.clone(),
            outbound: outbound.clone(),
            cancel: token.clone(),
        });
        *active = Some(ActiveClipboard {
            cancel: token,
            tasks: vec![write, bulk, poll],
            writer,
            shelf,
            outbound,
        });
    }

    /// 粘贴前抢同步：远程应用路径必须先把最新剪贴板送入控制流，再发送 `AppWindowInput`。
    ///
    /// 设计原因：宿主只能在“已经收到 `ClipboardUpdate`”时等待写入落盘；按键先到的语序里宿主
    /// 无任何待写内容可等，于是必然粘贴旧内容。这里在串行写者（actor）内直接完成抢同步，
    /// 保证两条消息在同一条控制流上严格先后。
    pub(crate) async fn paste_sync(&self, cancel: &CancellationToken) {
        if !self.enabled.load(Ordering::Acquire)
            || self.cancel.is_cancelled()
            || cancel.is_cancelled()
        {
            return;
        }
        paste_sync_with_clipboard(
            &self.runtime.clipboard,
            &self.transport,
            &self.last_offered_file_seq,
            &self.clipboard_send_arbiter,
            cancel,
        )
        .await;
    }

    /// 先撤销权限和系统挂载，再在统一期限内回收任务，避免末窗关闭被单个任务拖住。
    pub(crate) async fn shutdown(&mut self) {
        self.set_enabled(false);
        let tasks = std::mem::take(
            &mut *self
                .retired
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        for mut task in tasks {
            match tokio::time::timeout_at(deadline, &mut task).await {
                Ok(Err(error)) => tracing::warn!(%error, "剪贴板任务退出异常"),
                Err(_) => {
                    task.abort();
                    tracing::warn!("剪贴板任务退出超时，已取消");
                }
                Ok(Ok(())) => {}
            }
        }
    }
}

impl Drop for StandaloneClipboard {
    /// 异常退出同样撤销本连接的授权，不能依赖调用者总能完成异步回收。
    fn drop(&mut self) {
        self.set_enabled(false);
    }
}
/// 执行单应用粘贴前抢同步：异步读取后持发送仲裁锁复核序列号与 `last_offered_file_seq`，
/// 避免读取期间并发完成的文件供给被同序列混合文本撤回对端挂载。
async fn paste_sync_with_clipboard(
    clipboard: &Arc<nndesk_infrastructure::SystemClipboardPort>,
    transport: &Arc<dyn PeerTransport>,
    last_offered_file_seq: &AtomicU64,
    clipboard_send_arbiter: &tokio::sync::Mutex<()>,
    cancel: &CancellationToken,
) {
    use nndesk_infrastructure::platform::clipboard_privacy::PRE_PASTE_SYNC_BUDGET;

    let seq_before_read = clipboard.change_sequence();
    let offered_file_seq = last_offered_file_seq.load(Ordering::Acquire);
    if crate::host_net_diag::should_skip_pre_paste_for_offered_files(
        seq_before_read,
        offered_file_seq,
    ) {
        return;
    }
    let deadline = tokio::time::Instant::now() + PRE_PASTE_SYNC_BUDGET;
    if seq_before_read.is_none() {
        let sc_bg = Arc::clone(clipboard);
        let has_active_files = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            result = tokio::time::timeout_at(
                deadline,
                tokio::task::spawn_blocking(move || sc_bg.has_active_local_files_for_pre_paste()),
            ) => result.map_or(true, |joined| joined.unwrap_or(true)),
        };
        if has_active_files {
            return;
        }
    }
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return;
    }
    // 不传历史游标：本会话可能因非剪贴板归属被宿主丢弃，粘贴时必须重新读取并重发。
    let read = clipboard.sync_before_paste(None, remaining);
    let payload = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        result = read => result.ok().flatten(),
    };
    let Some(payload) = payload else {
        return;
    };
    if !nndesk_infrastructure::clipboard_payload_fits_control_frame(&payload) {
        tracing::warn!(
            bytes = nndesk_application::clipboard_payload_len(&payload),
            "单应用粘贴前剪贴板载荷超过单帧预算，本轮不同步"
        );
        return;
    }
    let _send_guard = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        result = tokio::time::timeout_at(deadline, clipboard_send_arbiter.lock()) => match result {
            Ok(guard) => guard,
            Err(_) => {
                tracing::warn!("单应用粘贴前剪贴板同步等待发送仲裁超时，本轮按键继续转发");
                return;
            }
        },
    };
    let current_seq = clipboard.change_sequence();
    let current_offered_file_seq = last_offered_file_seq.load(Ordering::Acquire);
    if current_seq != seq_before_read
        || crate::host_net_diag::should_skip_pre_paste_for_offered_files(
            current_seq,
            current_offered_file_seq,
        )
    {
        return;
    }
    let message = ControlMessage::ClipboardUpdate(payload);
    let sent = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        result = tokio::time::timeout_at(
            deadline,
            super::send_control(transport, &message),
        ) => result,
    };
    match sent {
        Ok(Ok(())) => {
            if let Some(seq) = current_seq
                && current_offered_file_seq != 0
                && current_offered_file_seq != seq
            {
                let _ = last_offered_file_seq.compare_exchange(
                    current_offered_file_seq,
                    0,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, "单应用粘贴前剪贴板同步发送失败，本轮按键继续转发");
        }
        Err(_) => tracing::warn!("单应用粘贴前剪贴板同步超时，本轮按键继续转发"),
    }
}

/// 单应用剪贴板轮询任务启动参数，收敛依赖字段以避免长参数列表。
struct ClipboardPollArgs {
    clipboard: Arc<nndesk_infrastructure::SystemClipboardPort>,
    transport: Arc<dyn PeerTransport>,
    shelf: Arc<VirtualClipboardShelf>,
    features: Arc<AtomicU64>,
    last_offered_file_seq: Arc<AtomicU64>,
    clipboard_send_arbiter: Arc<tokio::sync::Mutex<()>>,
    outbound: nndesk_infrastructure::ClipboardOutboundGuard,
    cancel: CancellationToken,
}

/// 文件读取或发送失败只停用本轮剪贴板同步，绝不取消共享 RemoteApp 会话；用户切回可重建启用周期。
fn spawn_poll(args: ClipboardPollArgs) -> JoinHandle<()> {
    let ClipboardPollArgs {
        clipboard,
        transport,
        shelf,
        features,
        last_offered_file_seq,
        clipboard_send_arbiter,
        outbound,
        cancel,
    } = args;
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        // 文件游标与轮询序列号按会话独立：防止共享端口互相吞文件（含无序列号平台），并阻断混合格式同序列文本覆写货架。
        let mut files_cursor = nndesk_infrastructure::ClipboardFilesCursor::default();
        let mut last_polled_seq: Option<u64> = None;
        let mut last_sent: Option<(u64, blake3::Hash)> = None;
        loop {
            tokio::select! { biased; _ = cancel.cancelled() => break, _ = interval.tick() => {} }
            if features.load(Ordering::Acquire) & FEAT_BIDIR_VIRTUAL_FILE_TREE != 0 {
                let clipboard_bg = clipboard.clone();
                let shelf_bg = shelf.clone();
                let cancelled = cancel.clone();
                let features_bg = features.clone();
                let bits = features.load(Ordering::Acquire);
                let seq_before = clipboard.change_sequence();
                let prev_cursor = files_cursor;
                let result = tokio::task::spawn_blocking(move || {
                    use crate::host_net_diag::{
                        ClipboardPostReadGate, evaluate_clipboard_slow_read_gate,
                    };
                    let mut cursor = prev_cursor;
                    let paths = match clipboard_bg.poll_changed_files_state_since(&mut cursor) {
                        Ok(nndesk_infrastructure::ClipboardFilesPoll::Changed(paths))
                            if !paths.is_empty() =>
                        {
                            paths
                        }
                        Ok(nndesk_infrastructure::ClipboardFilesPoll::UnchangedActive) => {
                            let live_ok = !cancelled.is_cancelled()
                                && features_bg.load(Ordering::Acquire)
                                    & FEAT_BIDIR_VIRTUAL_FILE_TREE
                                    != 0;
                            return if evaluate_clipboard_slow_read_gate(
                                live_ok,
                                seq_before,
                                clipboard_bg.change_sequence(),
                            ) == ClipboardPostReadGate::Proceed
                            {
                                StandaloneFilePollStep::UnchangedActive(cursor)
                            } else {
                                StandaloneFilePollStep::Skip
                            };
                        }
                        Ok(nndesk_infrastructure::ClipboardFilesPoll::Changed(_))
                        | Ok(nndesk_infrastructure::ClipboardFilesPoll::Absent) => {
                            let live_ok = !cancelled.is_cancelled()
                                && features_bg.load(Ordering::Acquire)
                                    & FEAT_BIDIR_VIRTUAL_FILE_TREE
                                    != 0;
                            return if evaluate_clipboard_slow_read_gate(
                                live_ok,
                                seq_before,
                                clipboard_bg.change_sequence(),
                            ) == ClipboardPostReadGate::Proceed
                            {
                                StandaloneFilePollStep::Absent(cursor)
                            } else {
                                StandaloneFilePollStep::Skip
                            };
                        }
                        Err(error) => {
                            tracing::warn!(%error, "读取单应用剪贴板文件失败，等待下一拍重试");
                            return StandaloneFilePollStep::Skip;
                        }
                    };
                    // 锁外枚举目录树；复核取消令牌、对端能力位与序列号通过后再提交货架。
                    let prepared = shelf_bg.prepare_offer_paths(&paths);
                    let live_ok = !cancelled.is_cancelled()
                        && features_bg.load(Ordering::Acquire) & FEAT_BIDIR_VIRTUAL_FILE_TREE != 0;
                    if evaluate_clipboard_slow_read_gate(
                        live_ok,
                        seq_before,
                        clipboard_bg.change_sequence(),
                    ) != ClipboardPostReadGate::Proceed
                    {
                        return StandaloneFilePollStep::Skip;
                    }
                    let snapshot = shelf_bg.commit_prepared_offer(prepared);
                    let offer_id = snapshot.offer_id;
                    match snapshot.to_control_message_for_peer(
                        &PeerCapabilitiesExtInfo {
                            feature_bits: bits,
                            ..Default::default()
                        },
                        false,
                    ) {
                        Some(msg) => StandaloneFilePollStep::Offer(cursor, offer_id, msg),
                        None => {
                            shelf_bg.revoke_offer(offer_id);
                            shelf_bg.clear_and_withdraw();
                            StandaloneFilePollStep::UnchangedActive(cursor)
                        }
                    }
                })
                .await;
                match result {
                    Ok(StandaloneFilePollStep::Skip) => continue,
                    Ok(StandaloneFilePollStep::Offer(cursor, offer_id, message)) => {
                        let offer_guard = shelf.guard_pending_offer(offer_id);
                        let _send_guard = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                offer_guard.revoke();
                                break;
                            }
                            guard = clipboard_send_arbiter.lock() => guard,
                        };
                        if cancel.is_cancelled()
                            || features.load(Ordering::Acquire) & FEAT_BIDIR_VIRTUAL_FILE_TREE == 0
                        {
                            offer_guard.disarm();
                            shelf.clear_and_withdraw();
                            last_offered_file_seq.store(0, Ordering::Release);
                            continue;
                        }
                        if clipboard.change_sequence() != seq_before {
                            offer_guard.revoke();
                            continue;
                        }
                        // 仅在真正发送成功且候选仍未被撤回时才确认货架快照、提交文件游标、同序列防重放游标并重置旧文本/图像去重缓存。
                        if !send_clipboard_control(&transport, &message, &cancel).await {
                            offer_guard.revoke();
                            continue;
                        }
                        if !offer_guard.confirm() {
                            continue;
                        }
                        files_cursor = cursor;
                        last_polled_seq = seq_before;
                        last_offered_file_seq.store(
                            seq_before.filter(|&seq| seq != 0).unwrap_or(0),
                            Ordering::Release,
                        );
                        last_sent = None;
                        continue;
                    }
                    Ok(StandaloneFilePollStep::UnchangedActive(cursor)) => {
                        if !cancel.is_cancelled()
                            && features.load(Ordering::Acquire) & FEAT_BIDIR_VIRTUAL_FILE_TREE != 0
                            && clipboard.change_sequence() == seq_before
                        {
                            files_cursor = cursor;
                        }
                        continue;
                    }
                    Ok(StandaloneFilePollStep::Absent(cursor)) => {
                        if cancel.is_cancelled()
                            || features.load(Ordering::Acquire) & FEAT_BIDIR_VIRTUAL_FILE_TREE == 0
                            || clipboard.change_sequence() != seq_before
                        {
                            continue;
                        }
                        files_cursor = cursor;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "单应用剪贴板文件读取任务异常退出，跳过本轮");
                        continue;
                    }
                }
            }
            let text_seq_before = clipboard.change_sequence();
            if crate::host_net_diag::should_skip_poll_for_same_seq(text_seq_before, last_polled_seq)
            {
                continue;
            }
            match clipboard.poll_changed().await {
                Ok(Some(payload)) => {
                    if cancel.is_cancelled() || clipboard.change_sequence() != text_seq_before {
                        continue;
                    }
                    shelf.clear_and_withdraw();
                    last_offered_file_seq.store(0, Ordering::Release);
                    if !nndesk_infrastructure::clipboard_payload_fits_control_frame(&payload) {
                        tracing::warn!(
                            bytes = nndesk_application::clipboard_payload_len(&payload),
                            "单应用剪贴板载荷超过单帧预算，本轮跳过同步"
                        );
                        if text_seq_before.is_some_and(|seq| seq != 0) {
                            last_polled_seq = text_seq_before;
                        }
                        continue;
                    }
                    let digest = fast_payload_hash(&payload);
                    if outbound.is_duplicate(last_sent, digest) {
                        if text_seq_before.is_some_and(|seq| seq != 0) {
                            last_polled_seq = text_seq_before;
                        }
                        continue;
                    }
                    if !send_clipboard_control(
                        &transport,
                        &ControlMessage::ClipboardUpdate(payload),
                        &cancel,
                    )
                    .await
                    {
                        continue;
                    }
                    last_sent = Some((outbound.generation(), digest));
                    if text_seq_before.is_some_and(|seq| seq != 0) {
                        last_polled_seq = text_seq_before;
                    }
                }
                Ok(None) => {
                    if cancel.is_cancelled() || clipboard.change_sequence() != text_seq_before {
                        continue;
                    }
                    if let Some(seq) = text_seq_before.filter(|&seq| seq != 0) {
                        last_polled_seq = Some(seq);
                        let offered = last_offered_file_seq.load(Ordering::Acquire);
                        if offered != 0 && offered != seq {
                            let _ = last_offered_file_seq.compare_exchange(
                                offered,
                                0,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            );
                        }
                    }
                }
                Err(error) => tracing::warn!(%error, "读取单应用剪贴板失败"),
            }
        }
    })
}

/// 单应用剪贴板文件轮询单步裁决，显式区分仍活跃跳过与真正无文件回落文本通道。
enum StandaloneFilePollStep {
    Offer(
        nndesk_infrastructure::ClipboardFilesCursor,
        u64,
        ControlMessage,
    ),
    UnchangedActive(nndesk_infrastructure::ClipboardFilesCursor),
    Absent(nndesk_infrastructure::ClipboardFilesCursor),
    Skip,
}

/// 计算剪贴板载荷快速原始字节摘要，与 Desktop 轮询保持同一去重口径。
fn fast_payload_hash(
    payload: &nndesk_application::ports::system::ClipboardPayload,
) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    match payload {
        nndesk_application::ports::system::ClipboardPayload::Text(text) => {
            hasher.update(b"T:");
            hasher.update(text.as_bytes());
        }
        nndesk_application::ports::system::ClipboardPayload::ImagePng(png) => {
            hasher.update(b"I:");
            hasher.update(png);
        }
    }
    hasher.finalize()
}

/// 同时限制写入时间并响应启用周期取消；单次可恢复失败只记录告警并让调用方继续轮询。
async fn send_clipboard_control(
    transport: &Arc<dyn PeerTransport>,
    message: &ControlMessage,
    cancel: &CancellationToken,
) -> bool {
    let (outcome, error) =
        nndesk_application::deliver_clipboard_control(transport.as_ref(), cancel, message).await;
    if let Some(error) = error {
        tracing::warn!(%error, "单应用剪贴板发送失败，保留轮询等待下一拍重试");
    }
    outcome == nndesk_application::ClipboardDelivery::Sent
}

#[cfg(test)]
#[path = "../../tests/suites/standalone_clipboard.rs"]
mod tests;
