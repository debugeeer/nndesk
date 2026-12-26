//! 桌面内嵌被控端 `host_control_topology` 注入器重置与切屏确认先后顺序回归测试（外置）。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use crossbeam_channel::bounded;
use nndesk_application::{
    AppError, CodecCapabilities, ControlMessage, DefaultHostAuthVerifier, FileTransferService,
    HostPlatformCapabilities, HostSessionConfig, HostSessionOrchestrator, ReliableInputEvent,
    RemotePowerAction, ShutdownDeadline, SystemControlKind, ViewerConnectRequest,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, EncodedPacketMeta, EncoderConfig,
            InputInjector, PixelFormat, ScreenCapturer, VideoEncoder, VirtualDisplayHandle,
            VirtualDisplayPort, VirtualDisplaySpec,
        },
        system::HostPowerControlPort,
        transport::PeerAddress,
    },
    tools::VirtualClipboardShelf,
    viewer::handshake::execute_viewer_auth,
};
use nndesk_domain::{
    AccessMode, AccessPolicy, DeviceOs, StreamProfile, VideoCodecKind, VirtualDisplayMode,
};
use nndesk_infrastructure::{
    ClipboardOutboundGuard, FileSessionTrust, HostFileAccessGuard, HostFileAccessPolicy,
};
use nndesk_media::{
    HostMediaConfig, HostMediaRunner,
    input::{DesktopRect, DisplayInputTopologyCache, VirtualDesktopBounds},
};
use nndesk_transport::{AbrConfig, AbrController, EndpointConfig, IrohTransportEndpoint};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio_util::sync::CancellationToken;

use super::apply_runner_and_broadcast_topology;
use crate::{
    host_control::{ControlRxArgs, ControlRxContext, HostPowerSessionGuard},
    host_ext_handlers::WebRtcSessionSlot,
    host_pumps::{clip_bulk::ClipGate, subordinate::SubordinateDisplayMap},
    host_service::HostRuntimeDeps,
    shared_peer::SharedPeerTransport,
    virtual_clip_bridge::DesktopVirtualClipboardMount,
};

/// 记录 `update_displays` / `reset_display_topology` 调用顺序并驱动真实拓扑缓存的可观测输入注入器。
struct RecordingInjector {
    events: Arc<Mutex<Vec<String>>>,
    topology: Arc<Mutex<DisplayInputTopologyCache>>,
}

impl InputInjector for RecordingInjector {
    fn inject_reliable(&mut self, _: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_move(&mut self, _: u16, _: u16, _: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_relative(&mut self, _: i16, _: i16) -> Result<(), AppError> {
        Ok(())
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push("update_displays".to_owned());
        self.topology
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .update_displays(displays);
    }

    fn reset_display_topology(&mut self, displays: Vec<DisplayInfo>) {
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push("reset_display_topology".to_owned());
        self.topology
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reset_and_update_displays(displays);
    }
}

/// 不产生系统副作用的电源端口替身，仅满足 `ControlRxContext` 装配。
struct NoopPowerControl;

impl HostPowerControlPort for NoopPowerControl {
    fn capabilities(&self) -> HostPlatformCapabilities {
        HostPlatformCapabilities::default()
    }

    fn execute_power_action(&self, _: RemotePowerAction) -> Result<(), AppError> {
        Ok(())
    }

    fn set_privacy_screen(&self, _: bool) -> Result<(), AppError> {
        Ok(())
    }

    fn set_input_locked(&self, _: bool) -> Result<(), AppError> {
        Ok(())
    }

    fn set_host_audio_muted(&self, _: bool) -> Result<(), AppError> {
        Ok(())
    }
}

/// 可记录切屏顺序并按开关注入 `select_display` 失败的轻量采屏器。
struct OrderTrackingCapturer {
    display_id: u16,
    events: Arc<Mutex<Vec<String>>>,
    fail_select: Arc<AtomicBool>,
}

impl ScreenCapturer for OrderTrackingCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![physical_display_info()])
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(format!("select_display:{display_id}"));
        if self.fail_select.load(Ordering::SeqCst) {
            return Err(AppError::NotFound(format!(
                "simulated switch fail #{display_id}"
            )));
        }
        self.display_id = display_id;
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let width = 160u32;
        let height = 90u32;
        let stride = width * 4;
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: self.display_id,
            width,
            height,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 1_000,
            dirty_rects: Vec::new(),
            data: vec![0x44; (stride * height) as usize],
            cursor: None,
        }))
    }
}

/// 零外部依赖的最小 H.264 编码器替身，满足 `HostMediaRunner` 切屏确认闭环。
struct TinyEncoder {
    keyframe: bool,
}

impl VideoEncoder for TinyEncoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        false
    }

    fn reconfigure(&mut self, _cfg: &EncoderConfig) -> Result<(), AppError> {
        Ok(())
    }

    fn request_keyframe(&mut self) {
        self.keyframe = true;
    }

    fn encode(
        &mut self,
        _frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let is_keyframe = self.keyframe;
        self.keyframe = false;
        out.clear();
        if is_keyframe {
            out.extend_from_slice(&[
                0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0xce, 0, 0, 0, 1, 0x65, 0x88,
            ]);
        } else {
            out.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9a]);
        }
        Ok(EncodedPacketMeta {
            is_keyframe,
            encode_time_us: 1,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

/// 记录活跃虚拟屏规格的内存端口替身。
struct MemoryVddPort {
    handles: Mutex<BTreeMap<u16, VirtualDisplaySpec>>,
}

impl MemoryVddPort {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            handles: Mutex::new(BTreeMap::new()),
        })
    }
}

impl VirtualDisplayPort for MemoryVddPort {
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let id = 0;
        self.handles.lock().expect("vdd lock").insert(id, spec);
        Ok(VirtualDisplayHandle::with_slot_mode(
            id,
            spec.slot,
            spec.mode,
            format!(r"slot={};device=\\.\DISPLAY5", spec.slot),
        ))
    }

    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        self.handles
            .lock()
            .expect("vdd lock")
            .remove(&handle.display_id)
            .map(|_| ())
            .ok_or_else(|| AppError::NotFound("missing vdd".to_owned()))
    }

    fn restore_all(&self) -> Result<(), AppError> {
        self.handles.lock().expect("vdd lock").clear();
        Ok(())
    }
}

fn physical_display_info() -> DisplayInfo {
    DisplayInfo {
        id: 0,
        name: r"\\.\DISPLAY1".to_owned(),
        model_name: Some("Panel".to_owned()),
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

fn virtual_display_info(name: &str, width: u32, height: u32) -> DisplayInfo {
    DisplayInfo {
        id: 0,
        name: name.to_owned(),
        model_name: Some("MttVDD".to_owned()),
        width,
        height,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

struct TestHarness {
    ctx: ControlRxContext,
    events: Arc<Mutex<Vec<String>>>,
    topology: Arc<Mutex<DisplayInputTopologyCache>>,
    fail_select: Arc<AtomicBool>,
    _viewer_peer: Arc<nndesk_transport::IrohPeerTransport>,
    _host_ep: Arc<IrohTransportEndpoint>,
    _viewer_ep: Arc<IrohTransportEndpoint>,
}

async fn build_harness() -> TestHarness {
    let events = Arc::new(Mutex::new(Vec::new()));
    let topology = Arc::new(Mutex::new(DisplayInputTopologyCache::default()));
    let fail_select = Arc::new(AtomicBool::new(false));
    let host_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind host ep"),
    );
    let viewer_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind viewer ep"),
    );
    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs = vec![VideoCodecKind::H264];
    caps.supports_virtual_display = true;
    let orchestrator = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "desktop-parity".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: caps.clone(),
                displays: vec![physical_display_info().to_descriptor()],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(MemoryVddPort::new()),
        )
        .expect("build orchestrator")
        .with_interactive_desktop(|| true),
    );
    let pin = orchestrator
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], Utc::now(), 600, false)
        .expect("pin")
        .code()
        .to_owned();
    let host_addr = host_ep.local_peer_address().expect("host addr");
    let orch_accept = Arc::clone(&orchestrator);
    let host_ep_accept = Arc::clone(&host_ep);
    let accept_task = tokio::spawn(async move {
        let peer = host_ep_accept.accept_peer().await.expect("accept peer");
        let peer_arc = Arc::new(peer);
        let transport: Box<dyn nndesk_application::ports::transport::PeerTransport> =
            Box::new(SharedPeerTransport::new(Arc::clone(&peer_arc)));
        let record = orch_accept
            .handle_incoming_peer(
                transport,
                Utc::now(),
                ShutdownDeadline::from_timeout(Duration::from_secs(5)),
            )
            .await
            .expect("handle incoming peer");
        (peer_arc, record)
    });
    let viewer_peer = Arc::new(
        viewer_ep
            .connect_peer(host_addr.clone(), Instant::now() + Duration::from_secs(5))
            .await
            .expect("connect peer"),
    );
    let viewer_transport: Arc<dyn nndesk_application::ports::transport::PeerTransport> =
        Arc::clone(&viewer_peer) as _;
    let req = ViewerConnectRequest {
        target: PeerAddress::from_endpoint(host_addr.endpoint_id),
        device_id: None,
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::balanced(),
        auth_method: nndesk_application::AuthMethod::TemporaryPin,
        credential: pin.into_bytes(),
        capabilities: caps.clone(),
        client_name: "parity-viewer".to_owned(),
        client_os: DeviceOs::Windows,
    };
    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(5));
    execute_viewer_auth(&viewer_transport, &req, deadline)
        .await
        .expect("viewer auth");
    viewer_transport
        .send_control(&ControlMessage::UpdateProfile(req.profile))
        .await
        .expect("send initial profile");
    let (host_peer, record) = accept_task.await.expect("join accept");

    let runner = HostMediaRunner::spawn(
        Box::new(OrderTrackingCapturer {
            display_id: 0,
            events: Arc::clone(&events),
            fail_select: Arc::clone(&fail_select),
        }),
        Box::new(TinyEncoder { keyframe: true }),
        HostMediaConfig {
            initial_display_id: 0,
            target_fps: 30,
            capture_timeout_ms: 16,
            encoded_queue_depth: 4,
            cursor_queue_depth: 4,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("spawn runner");
    let runner_slot = Arc::new(Mutex::new(Some(runner)));
    let enc_cfg = Arc::new(Mutex::new(EncoderConfig {
        width: 160,
        height: 90,
        target_fps: 30,
        bitrate_kbps: 500,
        chroma: nndesk_domain::ChromaSubsampling::Yuv420,
        color_depth: nndesk_domain::ColorDepth::Bit8,
        intra_refresh: true,
    }));
    let subordinate_runners =
        SubordinateDisplayMap::new(Arc::clone(&runner_slot), Arc::clone(&enc_cfg));
    subordinate_runners.configure_primary_cursor(
        crate::host_pumps::host_cursor::PrimaryCursorConfig {
            display_id: 0,
            binding_generation: record.session_generation,
            requested_mode: record.current_profile.cursor_mode,
            backend_label: "DXGI",
            view_only: false,
            peer_supported: false,
            privacy_active: false,
        },
    );
    {
        let guard = runner_slot.lock().unwrap_or_else(|p| p.into_inner());
        let r = guard.as_ref().expect("runner present");
        subordinate_runners
            .attach_primary_runner(r, 0)
            .expect("attach primary runner");
    }

    let power: Arc<dyn HostPowerControlPort> = Arc::new(NoopPowerControl);
    let deps = HostRuntimeDeps::production_with_power_control(
        Arc::clone(&host_ep),
        Arc::clone(&orchestrator),
        Arc::new(FileTransferService::new()),
        None,
        vec![physical_display_info()],
        std::env::temp_dir().join("nndesk-parity-test"),
        Arc::clone(&power),
    );
    let (webrtc_slot, webrtc_ctrl_rx, _) = WebRtcSessionSlot::new();
    let (_, encoded_rx) = bounded(1);
    let injector: Arc<Mutex<Box<dyn InputInjector>>> =
        Arc::new(Mutex::new(Box::new(RecordingInjector {
            events: Arc::clone(&events),
            topology: Arc::clone(&topology),
        })));
    let ctx = ControlRxContext::from(ControlRxArgs {
        app: None,
        deps,
        peer_ctrl: host_peer,
        webrtc_slot,
        webrtc_ctrl_rx,
        drop_target_resolver: None,
        file_guard: Arc::new(HostFileAccessGuard::with_policy(HostFileAccessPolicy {
            forbidden_roots: Vec::new(),
            allowed_roots: None,
            session_trust: FileSessionTrust::AssistPin,
            allow_assist_file_transfer: false,
        })),
        local_clip_shelf: Arc::new(VirtualClipboardShelf::new()),
        vclip_mount: Arc::new(DesktopVirtualClipboardMount::new()),
        ext_replied: AtomicBool::new(true),
        orchestrator,
        clipboard: None,
        system_clipboard: None,
        system_control: Arc::clone(&power),
        power_guard: HostPowerSessionGuard::new(power),
        runner_for_ctrl: runner_slot,
        subordinate_runners,
        encoded_rx_slot: Arc::new(Mutex::new((encoded_rx, 1))),
        injector_for_ctrl: injector,
        abr_for_ctrl: Arc::new(Mutex::new(AbrController::new(AbrConfig::from_profile(
            &StreamProfile::balanced(),
        )))),
        relay_cap_policy_provider: Arc::new(nndesk_transport::RelayCapPolicy::default),
        cfg_for_ctrl: enc_cfg,
        active_codec: Arc::new(Mutex::new(VideoCodecKind::H264)),
        active_hw_encode: Arc::new(AtomicBool::new(false)),
        active_runner_hw_allowed: Arc::new(AtomicBool::new(false)),
        capture_backend: "DXGI",
        audio_enabled: Arc::new(AtomicBool::new(false)),
        selected_output_device: Arc::new(Mutex::new(None)),
        selected_input_device: Arc::new(Mutex::new(None)),
        preferred_virtual_mic: Arc::new(std::sync::RwLock::new(None)),
        audio_rebind_notify: Arc::new(Notify::new()),
        clipboard_sync: Arc::new(AtomicBool::new(false)),
        clipboard_outbound: ClipboardOutboundGuard::new(),
        clip_gate: Arc::new(ClipGate::new(false)),
        mic_passthrough_enabled: Arc::new(AtomicBool::new(false)),
        voice_intercom_enabled: Arc::new(AtomicBool::new(false)),
        mic_player: Arc::new(Mutex::new(None)),
        peer_capabilities: caps,
        session_id: record.session_id,
        granted_mode: AccessMode::FullControl,
        video_free: false,
        cancel_ctrl: CancellationToken::new(),
        reclaim_notify: CancellationToken::new(),
        voice_op_lock: Arc::new(AsyncMutex::new(())),
        input_uipi_blocked: Arc::new(AtomicBool::new(false)),
        elevation_in_progress: Arc::new(AtomicBool::new(false)),
        window_cmd_tx: None,
        service_adopt_patch_builder: None,
        primary_recovery_rx: None,
    });
    TestHarness {
        ctx,
        events,
        topology,
        fail_select,
        _viewer_peer: viewer_peer,
        _host_ep: host_ep,
        _viewer_ep: viewer_ep,
    }
}

/// 验证桌面端 `apply_runner_and_broadcast_topology` 与无头宿主完全对称：
/// 1. 显式虚拟屏/独占模式与还原在确认切屏成功后才调用 `reset_display_topology`，并原子推进 `topology_reset_generation`；
/// 2. 普通 `DisplayMode`（无 attachment）仅调用 `update_displays` 且不推进 `topology_reset_generation`；
/// 3. 切屏确认失败时不得提前更新或重置输入注入器。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_apply_topology_resets_only_explicit_transitions_after_switch_confirm() {
    let harness = build_harness().await;
    let sid = harness.ctx.session_id;

    let bounds = VirtualDesktopBounds {
        left: 0,
        top: 0,
        width: 1920,
        height: 1080,
    };

    // 1. 普通 DisplayMode 更新（无 attachment）：只调用 update_displays，不推进 reset_gen，保留冲突隔离。
    let base_gen = harness.ctx.orchestrator.displays_with_generation().0;
    let res_normal = apply_runner_and_broadcast_topology(
        &harness.ctx,
        base_gen,
        SystemControlKind::DisplayMode,
        vec![physical_display_info()],
        None,
    )
    .await;
    assert!(res_normal.committed);
    assert_eq!(
        harness
            .ctx
            .orchestrator
            .displays_with_generation_and_reset()
            .1,
        0
    );
    assert_eq!(
        *harness.events.lock().unwrap_or_else(|p| p.into_inner()),
        vec!["update_displays".to_owned()]
    );
    // 普通更新遇到同 ID 不同设备名（如漂移/异常复用）必须保持冲突隔离。
    let base_gen_drift = harness.ctx.orchestrator.displays_with_generation().0;
    let res_normal_swap = apply_runner_and_broadcast_topology(
        &harness.ctx,
        base_gen_drift,
        SystemControlKind::DisplayMode,
        vec![virtual_display_info(r"\\.\DISPLAY9", 1920, 1080)],
        None,
    )
    .await;
    assert!(res_normal_swap.committed);
    assert_eq!(
        harness
            .ctx
            .orchestrator
            .displays_with_generation_and_reset()
            .1,
        0
    );
    assert_eq!(
        harness
            .topology
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .resolve_input_target(0, bounds),
        None,
        "普通 DisplayMode 更新不得清除设备名冲突隔离"
    );

    // 2. 显式 DisplayMode 回退独占虚拟屏（带 attachment）：先 confirm_primary_display_switch，再 reset_display_topology。
    harness
        .events
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
    {
        let mut inj = harness
            .ctx
            .injector_for_ctrl
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        harness
            .ctx
            .orchestrator
            .handle_control_message(
                sid,
                &ControlMessage::AttachVirtualDisplay {
                    slot: 0,
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    mode: VirtualDisplayMode::SuperScreenExclusive,
                },
                &mut **inj,
            )
            .expect("attach exclusive virtual display");
    }
    let (attach_gen, handle) = harness
        .ctx
        .orchestrator
        .active_display_attachment(sid)
        .expect("active attachment");
    let res_exclusive = apply_runner_and_broadcast_topology(
        &harness.ctx,
        attach_gen,
        SystemControlKind::DisplayMode,
        vec![virtual_display_info(r"\\.\DISPLAY5", 1920, 1080)],
        Some((&handle, 0)),
    )
    .await;
    assert!(res_exclusive.committed);
    let (cur_gen, reset_gen, _) = harness
        .ctx
        .orchestrator
        .displays_with_generation_and_reset();
    assert_eq!(reset_gen, cur_gen);
    assert_eq!(
        harness
            .topology
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .resolve_input_target(0, bounds),
        Some(DesktopRect {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        }),
        "显式独占切换后新虚拟屏必须恢复合法输入坐标解析"
    );
    let exclusive_events = harness
        .events
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    assert_eq!(
        exclusive_events,
        vec![
            "select_display:0".to_owned(),
            "reset_display_topology".to_owned()
        ],
        "必须先确认主屏切屏成功再重置输入注入器"
    );

    // 3. 切屏确认失败时严禁提前调用 injector.reset_display_topology 或 update_displays。
    harness
        .events
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
    harness.fail_select.store(true, Ordering::SeqCst);
    let restore_base = harness.ctx.orchestrator.displays_with_generation().0;
    let res_failed_switch = apply_runner_and_broadcast_topology(
        &harness.ctx,
        restore_base,
        SystemControlKind::RestoreDisplays,
        vec![physical_display_info()],
        None,
    )
    .await;
    assert!(res_failed_switch.committed);
    assert!(!res_failed_switch.delivered);
    let failed_events = harness
        .events
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    assert_eq!(
        failed_events,
        vec!["select_display:0".to_owned()],
        "切屏确认失败时不得更新或重置输入注入器"
    );

    // 4. 恢复切屏成功后，RestoreDisplays 重置拓扑并让物理屏合法重新接管 display_id = 0。
    harness
        .events
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
    harness.fail_select.store(false, Ordering::SeqCst);
    let restore_ok_base = harness.ctx.orchestrator.displays_with_generation().0;
    let res_restore_ok = apply_runner_and_broadcast_topology(
        &harness.ctx,
        restore_ok_base,
        SystemControlKind::RestoreDisplays,
        vec![physical_display_info()],
        None,
    )
    .await;
    assert!(res_restore_ok.committed);
    let (restore_gen, restore_reset_gen, _) = harness
        .ctx
        .orchestrator
        .displays_with_generation_and_reset();
    assert_eq!(restore_reset_gen, restore_gen);
    assert_eq!(
        harness
            .topology
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .resolve_input_target(0, bounds),
        Some(DesktopRect {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        })
    );
    assert_eq!(
        *harness.events.lock().unwrap_or_else(|p| p.into_inner()),
        vec![
            "select_display:0".to_owned(),
            "reset_display_topology".to_owned()
        ]
    );
}
