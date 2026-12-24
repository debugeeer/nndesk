//! Issue #55 被控端硬件编码能力门控回归测试：
//! 覆盖纯函数裁决全矩阵、无硬编/仅硬解初始会话无虚假降级提示、真实硬编失败保留降级文案、
//! `SetHardwareCodec(true)` 诚实拒绝且不改会话状态，以及重测恢复后新会话重新获得硬编偏好。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, DefaultHostAuthVerifier, DisplayDescriptor, FileTransferService,
    HostSessionConfig, HostSessionOrchestrator, ReliableInputEvent, ShutdownDeadline,
    SystemControlKind, ViewerConnectRequest,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
        },
        transport::TransportEndpoint,
    },
};
use nndesk_desktop::{
    host_service::{
        HostRuntimeDeps, HostRuntimeService, deps_with_effective_hardware_encoder,
        resolve_effective_hardware_encoder_preference,
    },
    session_bridge::DesktopSessionBridge,
    shared_peer::{current_device_os, now_unix_us},
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{
    AccessMode, AccessPolicy, ChromaSubsampling, ColorDepth, SessionPhase, StreamProfile,
    VideoCodecKind,
};
use nndesk_infrastructure::create_host_power_control;
use nndesk_media::{
    EncoderBackendChoice, EncoderFactory, EncoderSelectionOverride, HardwareCodecFaultRecord,
    HardwareCodecGuardState, clear_hardware_codec_probe_unavailable,
    current_gpu_driver_fingerprint, hardware_codec_block_reason, platform_supports_hardware_codecs,
    set_guard_state_snapshot, set_hardware_codec_disabled_by_cli, set_hardware_codec_driver_fault,
    set_hardware_codec_user_enabled,
};
use nndesk_protocol::CodecCapabilities;
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use nndesk_ui::{SessionCommandBridge, SystemControlAck};
use tempfile::TempDir;

const TEST_WIDTH: u32 = 640;
const TEST_HEIGHT: u32 = 360;
const EXPECTED_NO_HW_ENCODER_REASON: &str =
    "被控端未检测到可用 GPU 硬件编码器，当前使用 OpenH264 软件编码";
const EXPECTED_PLATFORM_UNSUPPORTED_REASON: &str =
    "被控端当前平台暂不支持 GPU 硬件编解码，当前使用 OpenH264 软件编解码";

/// 按当前编译目标是否支持 GPU 硬件编解码返回预期的拒绝原因，确保 Linux 与 Windows/macOS 断言均确定性成立。
fn expected_hw_reject_reason() -> &'static str {
    if platform_supports_hardware_codecs() {
        EXPECTED_NO_HW_ENCODER_REASON
    } else {
        EXPECTED_PLATFORM_UNSUPPORTED_REASON
    }
}

static HW_GATE_TEST_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// 确保每个修改全局硬件护盾状态的用例在返回或 panic 时完整复位，避免跨用例污染。
struct GuardResetOnDrop;

impl Drop for GuardResetOnDrop {
    /// 复位驱动熔断、CLI/用户开关与底层护盾快照为默认无硬编态。
    fn drop(&mut self) {
        set_hardware_codec_driver_fault(None);
        set_hardware_codec_disabled_by_cli(false);
        set_hardware_codec_user_enabled(true);
        clear_hardware_codec_probe_unavailable();
        set_guard_state_snapshot(HardwareCodecGuardState::SoftwareOnlyNoHardware);
    }
}

/// 空副作用输入注入器，避免测试期间向宿主机注入真实键鼠事件。
struct NoopInjector;

impl InputInjector for NoopInjector {
    /// 忽略可靠键鼠事件，避免测试污染宿主机真实输入。
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }
    /// 忽略绝对鼠标移动事件，避免测试移动真实光标。
    fn inject_mouse_move(&mut self, _: u16, _: u16, _: u16) -> Result<(), AppError> {
        Ok(())
    }
    /// 忽略相对鼠标位移事件，保持测试完全无桌面副作用。
    fn inject_mouse_relative(&mut self, _: i16, _: i16) -> Result<(), AppError> {
        Ok(())
    }
    /// 忽略修饰键兜底释放请求，测试不触碰系统键盘状态。
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 确定性双屏合成采集器，供桌面回环会话验证主屏与从属副屏编码输出。
struct DualSyntheticCapturer {
    display_id: u16,
    seq: u32,
}

impl ScreenCapturer for DualSyntheticCapturer {
    /// 返回固定的双屏测试拓扑，确保主屏与副屏订阅使用相同分辨率边界。
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(test_displays())
    }
    /// 切换当前合成帧携带的显示器 ID，隔离主屏与副屏画面色彩。
    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.display_id = display_id;
        Ok(())
    }
    /// 生成确定性变化 BGRA 合成帧，避免测试依赖真实物理显示器或静止画面。
    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let stride = TEST_WIDTH * 4;
        let mut data = vec![0u8; (stride * TEST_HEIGHT) as usize];
        let v = ((self.seq * 17) & 0x7F) as u8;
        let tint = if self.display_id == 0 { 40u8 } else { 180u8 };
        for px in data.as_chunks_mut::<4>().0 {
            px[0] = tint.wrapping_add(v);
            px[1] = 110;
            px[2] = 160;
            px[3] = 255;
        }
        self.seq = self.seq.wrapping_add(1);
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: self.display_id,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: now_unix_us(),
            dirty_rects: Vec::new(),
            data,
            cursor: None,
        }))
    }
}

/// 构造确定性双屏拓扑，保证主屏与副屏订阅用例共用一致分辨率。
fn test_displays() -> Vec<DisplayInfo> {
    vec![
        DisplayInfo {
            id: 0,
            name: "Primary".to_owned(),
            model_name: None,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: true,
            scale_percent: 100,
            dpi_scale_percent: 100,
        },
        DisplayInfo {
            id: 1,
            name: "Secondary".to_owned(),
            model_name: None,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 60,
            x: TEST_WIDTH as i32,
            y: 0,
            is_primary: false,
            is_virtual: true,
            scale_percent: 100,
            dpi_scale_percent: 100,
        },
    ]
}

/// 构造包含 H.264 能力的默认编解码能力集，覆盖常规 Linux/无硬编桌面协商路径。
fn h264_caps() -> CodecCapabilities {
    CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264],
        supports_yuv444: false,
        supports_hdr10: false,
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
        prefers_constrained_baseline: true,
        ..CodecCapabilities::default()
    }
}

/// 封装真实回环桌面测试夹具，统一完成启动、回执等待与优雅释放。
struct LoopbackHarness {
    _temp: TempDir,
    host_ep: Arc<IrohTransportEndpoint>,
    viewer_ep: Arc<IrohTransportEndpoint>,
    host_orch: Arc<HostSessionOrchestrator>,
    host_svc: Arc<HostRuntimeService>,
    host_addr: nndesk_transport::PeerAddress,
    host_caps: CodecCapabilities,
    pin: String,
    viewer: Arc<LiveViewerSession>,
    bridge: Arc<DesktopSessionBridge>,
    torndown: bool,
}

impl LoopbackHarness {
    /// 启动保持原始 `prefer_hardware_encoder: true` 的回环桌面宿主与主控端，
    /// 验证准入发生在会话启动边界而非在构造期写死 `false`。
    async fn start(
        encoder_override: Option<EncoderSelectionOverride>,
        host_caps: CodecCapabilities,
    ) -> Self {
        let temp = TempDir::new().expect("temp");
        let host_ep = Arc::new(
            IrohTransportEndpoint::bind(EndpointConfig::loopback())
                .await
                .expect("host ep"),
        );
        let viewer_ep = Arc::new(
            IrohTransportEndpoint::bind(EndpointConfig::loopback())
                .await
                .expect("viewer ep"),
        );
        let host_addr = host_ep.local_peer_address().expect("host addr");
        let displays = test_displays();
        let descriptors = displays
            .iter()
            .map(|d| DisplayDescriptor {
                id: d.id,
                name: d.name.clone(),
                model_name: d.model_name.clone(),
                width: d.width,
                height: d.height,
                refresh_hz: d.refresh_hz,
                x: d.x,
                y: d.y,
                is_primary: d.is_primary,
                is_virtual: d.is_virtual,
                scale_percent: d.scale_percent,
                dpi_scale_percent: d.dpi_scale_percent,
            })
            .collect();
        let host_cfg = HostSessionConfig {
            host_name: "issue55-host".to_owned(),
            host_os: current_device_os(),
            capabilities: host_caps.clone(),
            displays: descriptors,
            default_profile: StreamProfile::balanced(),
        };
        let host_orch = Arc::new(
            HostSessionOrchestrator::new(
                AccessPolicy::default(),
                host_cfg,
                Arc::new(DefaultHostAuthVerifier),
                None,
            )
            .expect("orch"),
        );
        let pin_str = host_orch
            .rotate_temporary_pin([4, 5, 6, 7, 8, 9, 1, 2], Utc::now(), 600, false)
            .expect("pin")
            .code()
            .to_owned();
        let dl = temp.path().join("dl");
        let dl_r = dl.clone();
        let deps = HostRuntimeDeps {
            endpoint: Arc::clone(&host_ep),
            orchestrator: Arc::clone(&host_orch),
            file_transfer: Arc::new(FileTransferService::new()),
            clipboard: None,
            system_control: create_host_power_control(),
            audio_endpoint: None,
            terminal_port: None,
            sleep_inhibitor: None,
            displays,
            download_dir: dl,
            download_dir_resolver: Arc::new(move || dl_r.clone()),
            allow_file_transfer: Arc::new(AtomicBool::new(true)),
            prefer_hardware_encoder: true,
            prefer_vram_zero_copy: cfg!(any(windows, target_os = "macos")),
            enable_audio_capture: false,
            use_paired_capture_and_input: false,
            capturer_builder: Arc::new(|id, _| {
                Ok(Box::new(DualSyntheticCapturer {
                    display_id: id,
                    seq: 0,
                }))
            }),
            injector_builder: Arc::new(|_| Ok(Box::new(NoopInjector))),
            on_sessions_changed: None,
            encoder_override,
        };
        let host_svc = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);

        let (viewer, bridge) = Self::connect_viewer(
            temp.path(),
            Arc::clone(&viewer_ep),
            host_addr.clone(),
            &pin_str,
            host_caps.clone(),
        )
        .await;
        Self {
            _temp: temp,
            host_ep,
            viewer_ep,
            host_orch,
            host_svc,
            host_addr,
            host_caps,
            pin: pin_str,
            viewer,
            bridge,
            torndown: false,
        }
    }

    /// 在指定 `HostRuntimeService` 上建立新主控端会话，供同宿主重测恢复场景复用同一宿主实例。
    async fn connect_viewer(
        diag_dir: &std::path::Path,
        viewer_ep: Arc<IrohTransportEndpoint>,
        host_addr: nndesk_transport::PeerAddress,
        pin: &str,
        host_caps: CodecCapabilities,
    ) -> (Arc<LiveViewerSession>, Arc<DesktopSessionBridge>) {
        let mut profile = StreamProfile::balanced();
        profile.preferred_codec = VideoCodecKind::H264;
        profile.chroma = ChromaSubsampling::Yuv420;
        profile.color_depth = ColorDepth::Bit8;
        let viewer = LiveViewerSession::create(ViewerSessionInit {
            device_name: "issue55-host".to_owned(),
            runtime: tokio::runtime::Handle::current(),
            endpoint: viewer_ep as Arc<dyn TransportEndpoint>,
            request: ViewerConnectRequest {
                target: host_addr,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile,
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.as_bytes().to_vec(),
                capabilities: host_caps,
                client_name: "issue55-viewer".to_owned(),
                client_os: current_device_os(),
            },
            file_transfer: Arc::new(FileTransferService::new()),
            clipboard: None,
            diagnostics_dir: diag_dir.to_path_buf(),
            prefer_hardware_decoder: false,
            enable_audio_playback: false,
        })
        .expect("viewer");
        viewer
            .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
            .await
            .expect("connect");
        let bridge = DesktopSessionBridge::new(Arc::clone(&viewer));
        (viewer, bridge)
    }

    /// 在超时窗口内轮询等待指定动作的 `SystemControlAck` 回执。
    async fn wait_for_ack(&self, kind: SystemControlKind) -> SystemControlAck {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(ack) = self
                .bridge
                .poll_system_control_acks()
                .into_iter()
                .find(|ack| ack.action == kind)
            {
                return ack;
            }
            assert!(Instant::now() < deadline, "等待 {kind:?} 回执超时");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// 在超时窗口内等待主控端真正解码出一帧，确认软编链路健康运行。
    async fn wait_for_primary_frame(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.viewer.take_latest_decoded_frame_for_render().is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("主屏首帧解码超时");
    }

    /// 在超时窗口内轮询等待遥测回报预期的 `host_hw_encode` 状态，避免固定 sleep 竞态。
    async fn wait_for_host_hw_encode(&self, expected: bool) {
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let actual = self.viewer.snapshot().telemetry.host_hw_encode;
            if actual == Some(expected) {
                return;
            }
            if Instant::now() >= deadline {
                panic!("等待遥测 host_hw_encode={expected} 超时，最后观测={actual:?}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// 优雅停止会话与双端传输端点，防止后台媒体线程泄漏。
    async fn teardown(mut self) {
        self.torndown = true;
        let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
        let _ = self.viewer.disconnect_and_stop("done", sd).await;
        let _ = self.host_svc.shutdown(sd).await;
        let _ = self.viewer_ep.shutdown(sd.as_instant()).await;
        let _ = self.host_ep.shutdown(sd.as_instant()).await;
    }
}

impl Drop for LoopbackHarness {
    /// 断言中途 panic 跳过显式 `teardown` 时兜底停止会话与宿主服务，防止采集线程拖住 Tokio 运行时退出。
    fn drop(&mut self) {
        if self.torndown {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current()
            && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        {
            let sd = ShutdownDeadline::from_timeout(Duration::from_secs(2));
            tokio::task::block_in_place(|| {
                handle.block_on(async {
                    let _ = self.viewer.disconnect_and_stop("panic_cleanup", sd).await;
                    let _ = self.host_svc.shutdown(sd).await;
                    let _ = self.viewer_ep.shutdown(sd.as_instant()).await;
                    let _ = self.host_ep.shutdown(sd.as_instant()).await;
                });
            });
        }
    }
}

/// 穷举 `resolve_effective_hardware_encoder_preference` 的平台、护盾快照、策略与 override 组合矩阵，
/// 确保无硬编/仅硬解/策略禁用绝不误放行，而 `has_encoder_override` 仍受 `policy_allowed` 严格约束。
#[test]
fn effective_hardware_encoder_preference_matrix() {
    let fault = HardwareCodecGuardState::TrippedByDriverFault(HardwareCodecFaultRecord {
        exit_code: Some(0xC000_0094u32 as i32),
        exit_code_hex: Some("0xC0000094".to_owned()),
        stage: "probe".to_owned(),
        reason: "fault".to_owned(),
        gpu_fingerprint: current_gpu_driver_fingerprint(),
        recorded_at_unix: 1,
    });
    let unavailable = HardwareCodecGuardState::ProbeUnavailable {
        stage: "spawn".to_owned(),
        reason: "timeout".to_owned(),
    };
    let active_enc_only = HardwareCodecGuardState::Active {
        hw_encoder: true,
        hw_decoder: false,
    };
    let active_both = HardwareCodecGuardState::Active {
        hw_encoder: true,
        hw_decoder: true,
    };
    let active_dec_only = HardwareCodecGuardState::Active {
        hw_encoder: false,
        hw_decoder: true,
    };

    // Linux（platform_supported = false）即使偏好开且策略允许也必须返回 false。
    assert!(!resolve_effective_hardware_encoder_preference(
        true,
        true,
        false,
        &active_both,
        false
    ));
    // 无硬编或仅硬解快照必须返回 false，避免虚假降级。
    for state in [
        &HardwareCodecGuardState::SoftwareOnlyNoHardware,
        &HardwareCodecGuardState::PlatformUnsupported,
        &active_dec_only,
        &fault,
        &unavailable,
    ] {
        assert!(
            !resolve_effective_hardware_encoder_preference(true, true, true, state, false),
            "无硬编状态 {state:?} 下不得启用硬件编码器"
        );
    }
    // 平台支持且探测确认具备硬件编码器时放行（无论是否具备硬解）。
    assert!(resolve_effective_hardware_encoder_preference(
        true,
        true,
        true,
        &active_enc_only,
        false
    ));
    assert!(resolve_effective_hardware_encoder_preference(
        true,
        true,
        true,
        &active_both,
        false
    ));
    // 策略拒绝（用户关闭/CLI/ENV/驱动熔断）时即便带 encoder_override 也必须返回 false。
    for has_override in [false, true] {
        assert!(!resolve_effective_hardware_encoder_preference(
            true,
            false,
            true,
            &active_both,
            has_override
        ));
        assert!(!resolve_effective_hardware_encoder_preference(
            false,
            true,
            true,
            &active_both,
            has_override
        ));
    }
    // 策略允许且偏好开启时，跨平台 override 允许进入合成候选链（用于真实降级与回滚测试）。
    for platform_supported in [false, true] {
        assert!(resolve_effective_hardware_encoder_preference(
            true,
            true,
            platform_supported,
            &HardwareCodecGuardState::SoftwareOnlyNoHardware,
            true
        ));
    }
}

/// 验证无硬编（`SoftwareOnlyNoHardware`）与仅硬解（`Active { hw_encoder: false, hw_decoder: true }`）下，
/// 初始 H.264 会话不产生虚假 `"硬件编码暂不可用"` 调整原因，副屏订阅正常工作，
/// 且远端 `SetHardwareCodec(true)` 被诚实拒绝且不破坏现有流。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_hw_encoder_session_has_no_false_fallback_and_rejects_enable_request() {
    let _lock = HW_GATE_TEST_LOCK.lock().await;
    let _reset = GuardResetOnDrop;

    for state in [
        HardwareCodecGuardState::SoftwareOnlyNoHardware,
        HardwareCodecGuardState::Active {
            hw_encoder: false,
            hw_decoder: true,
        },
    ] {
        set_hardware_codec_driver_fault(None);
        set_hardware_codec_disabled_by_cli(false);
        set_hardware_codec_user_enabled(true);
        clear_hardware_codec_probe_unavailable();
        set_guard_state_snapshot(state.clone());

        if platform_supports_hardware_codecs() {
            assert_eq!(
                hardware_codec_block_reason(),
                None,
                "支持平台且无策略拦截时必须进入能力准入分支"
            );
        } else {
            assert_eq!(
                hardware_codec_block_reason().as_deref(),
                Some(EXPECTED_PLATFORM_UNSUPPORTED_REASON),
                "不支持平台（Linux）必须命中 PlatformUnsupported 原因"
            );
        }

        let h = LoopbackHarness::start(None, h264_caps()).await;
        h.wait_for_primary_frame().await;
        h.wait_for_host_hw_encode(false).await;

        let snap = h.viewer.snapshot();
        assert_eq!(snap.phase, SessionPhase::Streaming);
        let neg = snap.negotiated.expect("initial negotiation");
        assert_eq!(neg.selected_codec, VideoCodecKind::H264);
        assert!(
            neg.adjustment_reasons.is_empty(),
            "状态 {state:?} 下常规 H.264 不得产生虚假调整原因：{:?}",
            neg.adjustment_reasons
        );
        assert_eq!(snap.telemetry.host_hw_encode, Some(false));

        // 副屏订阅在无硬编模式下同样应与主屏一致正常出帧且无虚假降级原因。
        h.viewer
            .subscribe_detached_display(1)
            .await
            .expect("subscribe secondary");
        let sec_deadline = Instant::now() + Duration::from_secs(4);
        let mut got_secondary = false;
        while Instant::now() < sec_deadline && !got_secondary {
            got_secondary = h.viewer.take_latest_decoded_frame_for_display(1).is_some();
            if !got_secondary {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        assert!(got_secondary, "状态 {state:?} 下副屏必须持续软编出帧");

        // 先将应用层权威会话偏好设为 false，确保能真实捕获 `SetHardwareCodec(true)` 被拒前是否误改权威状态（B1）。
        let host_record_before = h
            .host_orch
            .active_sessions()
            .into_iter()
            .next()
            .expect("active host session");
        let sid = host_record_before.session_id;
        h.host_orch
            .set_session_hardware_codec(sid, false)
            .expect("set session hw pref false");
        let before_pref = h.host_orch.session_prefers_hardware_codec(sid);
        let before_fallback = h.host_orch.session_effective_fallback(sid);
        let before_neg = h
            .host_orch
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == sid)
            .expect("session before reject")
            .negotiated;
        assert_eq!(before_pref, Some(false));

        // 开启硬件编码必须被诚实拒绝，并返回准确中文提示且绝不篡改应用层或流状态。
        h.bridge
            .set_hardware_codec(true)
            .expect("send SetHardwareCodec(true)");
        let ack = h.wait_for_ack(SystemControlKind::HardwareCodec).await;
        assert!(!ack.accepted);
        assert_eq!(
            ack.detail.as_deref(),
            Some(expected_hw_reject_reason()),
            "状态 {state:?} 下拒绝原因必须准确"
        );
        assert_eq!(
            h.host_orch.session_prefers_hardware_codec(sid),
            before_pref,
            "拒绝 SetHardwareCodec(true) 后不得篡改权威 prefer_hardware_codec"
        );
        assert_eq!(
            h.host_orch.session_effective_fallback(sid),
            before_fallback,
            "拒绝 SetHardwareCodec(true) 后不得清空权威 effective_fallback"
        );
        let after_neg = h
            .host_orch
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == sid)
            .expect("session after reject")
            .negotiated;
        assert_eq!(
            after_neg, before_neg,
            "拒绝 SetHardwareCodec(true) 后不得重算或修改权威 negotiated"
        );
        let after_snap = h.viewer.snapshot();
        assert_eq!(after_snap.phase, SessionPhase::Streaming);
        assert_eq!(after_snap.telemetry.host_hw_encode, Some(false));

        h.teardown().await;
    }
}

/// 保证带 `encoder_override` 的真实硬编构造失败仍正常走软编回退并保留 `"硬件编码暂不可用"` 降级文案，
/// 同时不会误入真实 VRAM 零拷贝路径。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_hardware_encoder_failure_keeps_fallback_reason() {
    let _lock = HW_GATE_TEST_LOCK.lock().await;
    let _reset = GuardResetOnDrop;
    set_guard_state_snapshot(HardwareCodecGuardState::SoftwareOnlyNoHardware);

    let hw_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hw_attempts_ctor = Arc::clone(&hw_attempts);
    let encoder_override: EncoderSelectionOverride =
        Arc::new(move |candidate| match candidate.backend {
            EncoderBackendChoice::Hardware => {
                hw_attempts_ctor.fetch_add(1, Ordering::SeqCst);
                Err(AppError::Media("simulated hw init failure".to_owned()))
            }
            EncoderBackendChoice::OpenH264Software => {
                EncoderFactory::create_software_h264(candidate.config.clone())
            }
        });

    let h = LoopbackHarness::start(Some(encoder_override), h264_caps()).await;
    h.wait_for_primary_frame().await;
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let neg = h.viewer.snapshot().negotiated.expect("negotiated");
        if neg
            .adjustment_reasons
            .iter()
            .any(|reason| reason.contains("硬件编码暂不可用"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "真实硬编失败必须保留降级提示，实际={:?}",
            neg.adjustment_reasons
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        hw_attempts.load(Ordering::SeqCst) > 0,
        "带 encoder_override 的硬编候选应被尝试而非被无硬编门控短路"
    );
    h.teardown().await;
}

/// 验证同一 `HostRuntimeService` 上首次会话在无硬编快照下软启动不会锁死原始请求偏好或 VRAM 零拷贝，
/// 快照重测恢复为 `Active { hw_encoder: true, .. }` 后既有活跃会话与同宿主新会话均可恢复硬编，
/// 且用户显式发送 `SetHardwareCodec(false)` 后重测恢复仍严格保持软编。
#[cfg(any(windows, target_os = "macos"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reprobe_recovery_restores_hardware_encoder_preference() {
    let _lock = HW_GATE_TEST_LOCK.lock().await;
    let _reset = GuardResetOnDrop;

    set_guard_state_snapshot(HardwareCodecGuardState::SoftwareOnlyNoHardware);
    let mut h = LoopbackHarness::start(None, h264_caps()).await;
    h.wait_for_primary_frame().await;
    h.wait_for_host_hw_encode(false).await;
    let sid_a = h
        .host_orch
        .active_sessions()
        .into_iter()
        .next()
        .expect("session A")
        .session_id;
    assert_eq!(
        h.host_orch.session_prefers_hardware_codec(sid_a),
        Some(true),
        "因启动时无硬编而软启动，不得抹除会话原始硬编请求偏好"
    );

    // 不销毁同一 HostRuntimeService，模拟隔离重测恢复为具备硬件编码器。
    set_guard_state_snapshot(HardwareCodecGuardState::Active {
        hw_encoder: true,
        hw_decoder: true,
    });

    // 活跃会话 A 显式开启硬编不再命中无硬编拒绝分支，且原始 VRAM 零拷贝偏好未被抹除。
    h.bridge
        .set_hardware_codec(true)
        .expect("enable hw on active session A");
    let ack_a = h.wait_for_ack(SystemControlKind::HardwareCodec).await;
    assert_ne!(
        ack_a.detail.as_deref(),
        Some(EXPECTED_NO_HW_ENCODER_REASON),
        "重测恢复后既有活跃会话不得再因启动期软启动被误拒"
    );
    assert_eq!(
        h.host_orch.session_prefers_hardware_codec(sid_a),
        Some(true)
    );

    // 验证依赖派生函数在恢复后保留原始 `prefer_vram_zero_copy`（无 override 时）。
    let raw_deps = HostRuntimeDeps {
        endpoint: Arc::clone(&h.host_ep),
        orchestrator: Arc::clone(&h.host_orch),
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        system_control: create_host_power_control(),
        audio_endpoint: None,
        terminal_port: None,
        sleep_inhibitor: None,
        displays: test_displays(),
        download_dir: h._temp.path().join("dl2"),
        download_dir_resolver: {
            let p = h._temp.path().join("dl2");
            Arc::new(move || p.clone())
        },
        allow_file_transfer: Arc::new(AtomicBool::new(true)),
        prefer_hardware_encoder: true,
        prefer_vram_zero_copy: true,
        enable_audio_capture: false,
        use_paired_capture_and_input: false,
        capturer_builder: Arc::new(|id, _| {
            Ok(Box::new(DualSyntheticCapturer {
                display_id: id,
                seq: 0,
            }))
        }),
        injector_builder: Arc::new(|_| Ok(Box::new(NoopInjector))),
        on_sessions_changed: None,
        encoder_override: None,
    };
    let restored_eff = deps_with_effective_hardware_encoder(
        &raw_deps,
        resolve_effective_hardware_encoder_preference(
            raw_deps.prefer_hardware_encoder,
            nndesk_media::is_hardware_codec_allowed(),
            nndesk_media::platform_supports_hardware_codecs(),
            &nndesk_media::current_guard_state_snapshot(),
            false,
        ),
    );
    assert!(restored_eff.prefer_hardware_encoder);
    assert!(restored_eff.prefer_vram_zero_copy);

    // 断开会话 A 并在同一 HostRuntimeService 上重连会话 B，确认未被会话 A 首次软启动锁死。
    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = h.viewer.disconnect_and_stop("switch-to-b", sd).await;
    let (viewer_b, bridge_b) = LoopbackHarness::connect_viewer(
        h._temp.path(),
        Arc::clone(&h.viewer_ep),
        h.host_addr.clone(),
        &h.pin,
        h.host_caps.clone(),
    )
    .await;
    h.viewer = viewer_b;
    h.bridge = bridge_b;
    h.wait_for_primary_frame().await;
    let sid_b = h
        .host_orch
        .active_sessions()
        .into_iter()
        .next()
        .expect("session B")
        .session_id;
    assert_eq!(
        h.host_orch.session_prefers_hardware_codec(sid_b),
        Some(true)
    );

    // 用户主动关闭硬编后，即使护盾快照仍为 Active，也必须尊重用户关闭意图保持软编。
    h.bridge
        .set_hardware_codec(false)
        .expect("user disables hw codec");
    let ack_off = h.wait_for_ack(SystemControlKind::HardwareCodec).await;
    assert!(ack_off.accepted);
    assert_eq!(
        h.host_orch.session_prefers_hardware_codec(sid_b),
        Some(false)
    );
    h.wait_for_host_hw_encode(false).await;
    h.bridge
        .update_profile(StreamProfile::balanced())
        .expect("update profile after user disabled hw");
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        h.host_orch.session_prefers_hardware_codec(sid_b),
        Some(false)
    );
    assert_eq!(h.viewer.snapshot().telemetry.host_hw_encode, Some(false));

    h.teardown().await;
}
