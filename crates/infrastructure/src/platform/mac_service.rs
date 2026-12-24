//! macOS 开机自启（LaunchAgent `.plist`）与 TCC 系统权限探针（录屏/辅助功能三态防重弹状态机）。
//!
//! 设计取舍：
//! - LaunchAgent 路径计算、XML 转义、plist 渲染、TCC 三态防重弹状态机与系统设置 URL 映射全部抽离为无 `cfg`
//!   门控的纯函数/纯状态机，可在 Windows/Linux 宿主机 100% 离线单测；
//! - `check_permissions()` 仅调用非阻塞的 `CGPreflightScreenCaptureAccess()` 与 `AXIsProcessTrusted()`，绝不私自弹窗；
//! - `request_missing_permissions()` 严格受三态状态机约束，单次生命周期内每项缺失权限最多主动触发一次系统授权弹窗，
//!   防止反复打扰用户，后续引导其通过 `open_permission_settings()` 跳转至对应 macOS 系统设置页。
//!
//! @author kongweiguang

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Mutex,
};

use nndesk_application::{
    AppError,
    ports::system::{
        AutoStartMode, AutoStartPort, PermissionStatus, PlatformPermissionPort,
        PlatformPermissionState,
    },
};

use crate::{
    error::InfraError,
    platform::{autostart_args_request_minimized, normalize_autostart_args_for_mode},
    storage::atomic::atomic_write_file,
};

/// macOS LaunchAgent 唯一服务标签（与桌面端 Bundle ID 对齐）。
pub const MAC_LAUNCH_AGENT_LABEL: &str = "com.kongweiguang.nndesk.desktop";

/// macOS LaunchAgent 配置文件名。
pub const MAC_LAUNCH_AGENT_FILENAME: &str = "com.kongweiguang.nndesk.desktop.plist";

/// macOS 系统设置 - 屏幕录制权限面板深链接。
pub const MAC_SETTINGS_SCREEN_CAPTURE_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";

/// macOS 系统设置 - 辅助功能（键鼠注入）权限面板深链接。
pub const MAC_SETTINGS_ACCESSIBILITY_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

/// macOS 系统设置 - 系统音频录制（macOS 14.2+ CoreAudio Process Tap）权限面板深链接。
pub const MAC_SETTINGS_AUDIO_CAPTURE_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_AudioCapture";

/// macOS 系统设置 - 麦克风权限面板深链接。
pub const MAC_SETTINGS_AUDIO_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone";

/// macOS 系统设置 - 隐私与安全性总览面板深链接。
pub const MAC_SETTINGS_PRIVACY_ROOT_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy";

/// 计算指定用户主目录下的 LaunchAgent `.plist` 完整路径（`~/Library/LaunchAgents/com.kongweiguang.nndesk.desktop.plist`）。
pub fn launch_agent_plist_path(home_dir: &Path) -> PathBuf {
    home_dir
        .join("Library")
        .join("LaunchAgents")
        .join(MAC_LAUNCH_AGENT_FILENAME)
}

/// 对 XML 文本节点中的 5 个保留字符执行严格实体转义，避免含空格或特殊字符的路径破坏 `.plist` 结构。
pub fn escape_plist_xml(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// 生成标准 Apple Property List 1.0 格式的 LaunchAgent 配置文件内容。
pub fn render_launch_agent_plist(
    label: &str,
    executable_path: &Path,
    args: &[String],
) -> Result<String, InfraError> {
    let trimmed_label = label.trim();
    if trimmed_label.is_empty() {
        return Err(InfraError::invalid_input(
            "label",
            "macOS LaunchAgent Label 不能为空",
        ));
    }
    let exe_str = executable_path.to_str().ok_or_else(|| {
        InfraError::invalid_input("executable_path", "可执行文件路径包含非 UTF-8 字符")
    })?;
    if exe_str.trim().is_empty() {
        return Err(InfraError::invalid_input(
            "executable_path",
            "可执行文件路径不能为空",
        ));
    }

    let mut program_arguments = String::new();
    program_arguments.push_str(&format!(
        "        <string>{}</string>\n",
        escape_plist_xml(exe_str)
    ));
    for arg in args {
        program_arguments.push_str(&format!(
            "        <string>{}</string>\n",
            escape_plist_xml(arg)
        ));
    }

    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{program_arguments}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#,
        label = escape_plist_xml(trimmed_label),
    ))
}

/// 反转义 XML 文本节点中的标准实体引用（按单遍扫描避免二次解码 `&amp;lt;`）。
fn unescape_plist_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        let after_amp = &rest[amp_idx + 1..];
        if let Some(semi_idx) = after_amp.find(';') {
            let entity = &after_amp[..semi_idx];
            match entity {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ => {
                    out.push('&');
                    out.push_str(entity);
                    out.push(';');
                }
            }
            rest = &after_amp[semi_idx + 1..];
        } else {
            out.push('&');
            rest = after_amp;
        }
    }
    out.push_str(rest);
    out
}

/// 从 LaunchAgent `.plist` XML 中提取 `ProgramArguments` 字符串数组（纯函数，可跨平台离线测试）。
pub fn parse_launch_agent_program_arguments(xml: &str) -> Option<Vec<String>> {
    let key_pos = xml.find("<key>ProgramArguments</key>")?;
    let after_key = &xml[key_pos + "<key>ProgramArguments</key>".len()..];
    let array_start = after_key.find("<array>")?;
    let after_array = &after_key[array_start + "<array>".len()..];
    let array_end = after_array.find("</array>")?;
    let body = &after_array[..array_end];

    let mut args = Vec::new();
    let mut rest = body;
    while let Some(start) = rest.find("<string>") {
        let after_open = &rest[start + "<string>".len()..];
        let end = after_open.find("</string>")?;
        args.push(unescape_plist_xml(&after_open[..end]));
        rest = &after_open[end + "</string>".len()..];
    }
    (!args.is_empty()).then_some(args)
}

/// 根据 LaunchAgent `.plist` 内容判定当前登记的自启模式（纯函数，可跨平台离线测试）。
pub fn classify_launch_agent_mode(xml: &str) -> AutoStartMode {
    let Some(argv) = parse_launch_agent_program_arguments(xml) else {
        return AutoStartMode::Disabled;
    };
    if autostart_args_request_minimized(&argv[1..]) {
        AutoStartMode::MinimizedToTray
    } else {
        AutoStartMode::Interactive
    }
}

/// 判断 macOS LaunchAgent `.plist` 是否需要按期望可执行文件与自启模式重写对账。
pub fn mac_launch_agent_needs_reconcile(
    xml: Option<&str>,
    expected_exe: &Path,
    desired: AutoStartMode,
) -> bool {
    mac_launch_agent_needs_reconcile_with_args(xml, expected_exe, &[], desired)
}

/// 带基础自定义参数的 macOS LaunchAgent 对账判定。
fn mac_launch_agent_needs_reconcile_with_args(
    xml: Option<&str>,
    expected_exe: &Path,
    base_args: &[String],
    desired: AutoStartMode,
) -> bool {
    if !desired.is_enabled() {
        return xml.is_some();
    }
    let Some(xml) = xml else {
        return true;
    };
    let Some(expected_exe_str) = expected_exe.to_str() else {
        return true;
    };
    let Some(argv) = parse_launch_agent_program_arguments(xml) else {
        return true;
    };
    let expected_args = normalize_autostart_args_for_mode(base_args, desired);
    !(argv[0] == expected_exe_str && argv[1..] == expected_args[..])
}

/// 根据权限标识返回对应的 macOS 系统设置 URL（支持标准键名与常见别名）。
pub fn mac_permission_settings_url(permission: &str) -> &'static str {
    match permission.trim().to_ascii_lowercase().as_str() {
        "screen_capture" | "screen_recording" | "screen" | "screencapture" => {
            MAC_SETTINGS_SCREEN_CAPTURE_URL
        }
        "input_injection" | "accessibility" | "input" | "ax" => MAC_SETTINGS_ACCESSIBILITY_URL,
        "audio_capture" | "system_audio" | "audio" => MAC_SETTINGS_AUDIO_CAPTURE_URL,
        "microphone" | "mic" => MAC_SETTINGS_AUDIO_URL,
        _ => MAC_SETTINGS_PRIVACY_ROOT_URL,
    }
}

/// macOS TCC 权限三态防重弹状态：防止未授权时重复触发系统弹窗。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum TccPromptState {
    /// 尚未检测通过且未曾在本进程生命周期内主动弹窗申请。
    #[default]
    NotPrompted,
    /// 已主动触发过系统弹窗（或权限在运行期间被用户撤销），等待用户到系统设置手动授权，不再重复弹窗。
    PromptedAwaitingUser,
    /// 系统 TCC 已明确放行授权。
    Granted,
}

impl TccPromptState {
    /// 将内部三态映射为应用层统一的 `PermissionStatus`。
    pub fn as_permission_status(self) -> PermissionStatus {
        match self {
            Self::Granted => PermissionStatus::Granted,
            Self::NotPrompted => PermissionStatus::NotDetermined,
            Self::PromptedAwaitingUser => PermissionStatus::Denied,
        }
    }
}

/// macOS TCC（屏幕录制 + 辅助功能）三态防重弹状态机，纯内存实现以便跨平台单测全覆盖。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TccPromptTracker {
    screen_capture: TccPromptState,
    accessibility: TccPromptState,
}

impl TccPromptTracker {
    /// 创建初始为 `NotPrompted` 的 TCC 状态机。
    pub fn new() -> Self {
        Self::default()
    }

    /// 用最新非阻塞探针结果同步状态机：
    /// - 探针返回已授权时推进到 `Granted`；
    /// - 探针返回未授权且此前已授权（运行期被撤销）时切至 `PromptedAwaitingUser`，避免反复弹窗。
    pub fn reconcile(&mut self, screen_granted: bool, accessibility_granted: bool) {
        self.screen_capture = reconcile_single_tcc_state(self.screen_capture, screen_granted);
        self.accessibility = reconcile_single_tcc_state(self.accessibility, accessibility_granted);
    }

    /// 返回当前屏幕录制权限三态。
    pub fn screen_capture_state(&self) -> TccPromptState {
        self.screen_capture
    }

    /// 返回当前辅助功能权限三态。
    pub fn accessibility_state(&self) -> TccPromptState {
        self.accessibility
    }

    /// 判断当前是否允许触发一次屏幕录制系统授权弹窗（仅 `NotPrompted` 允许）。
    pub fn should_prompt_screen_capture(&self) -> bool {
        self.screen_capture == TccPromptState::NotPrompted
    }

    /// 判断当前是否允许触发一次辅助功能系统授权弹窗（仅 `NotPrompted` 允许）。
    pub fn should_prompt_accessibility(&self) -> bool {
        self.accessibility == TccPromptState::NotPrompted
    }

    /// 标记屏幕录制已执行过系统授权申请；若尚未被系统立即放行则进入 `PromptedAwaitingUser`。
    pub fn mark_screen_capture_prompted(&mut self, granted_immediately: bool) {
        self.screen_capture = if granted_immediately {
            TccPromptState::Granted
        } else {
            TccPromptState::PromptedAwaitingUser
        };
    }

    /// 标记辅助功能已执行过系统授权申请；若尚未被系统立即放行则进入 `PromptedAwaitingUser`。
    pub fn mark_accessibility_prompted(&mut self, granted_immediately: bool) {
        self.accessibility = if granted_immediately {
            TccPromptState::Granted
        } else {
            TccPromptState::PromptedAwaitingUser
        };
    }

    /// 将当前三态快照转换为应用层 `PlatformPermissionState`（附带缺失项列表与中文引导文案）。
    pub fn to_permission_state(&self) -> PlatformPermissionState {
        let screen_status = self.screen_capture.as_permission_status();
        let input_status = self.accessibility.as_permission_status();
        // macOS ScreenCaptureKit 系统音频复用屏幕录制授权，不再额外阻断被控端就绪态。
        let audio_status = screen_status;

        let mut missing_permissions = Vec::new();
        let mut hints = Vec::new();
        if screen_status != PermissionStatus::Granted {
            missing_permissions.push("screen_capture".to_owned());
            hints.push("屏幕录制（隐私与安全性 -> 屏幕录制）");
        }
        if input_status != PermissionStatus::Granted {
            missing_permissions.push("input_injection".to_owned());
            hints.push("辅助功能（隐私与安全性 -> 辅助功能）");
        }

        let guidance = if hints.is_empty() {
            None
        } else {
            Some(format!(
                "请在 macOS「系统设置」中为 NNDesk 开启{}权限，勾选后若未立即生效请重新启动应用。若覆盖或应用内更新后仍显示已勾选却无法生效，请先在列表中移除旧的 nnDesk 条目，重新添加当前版本并重启应用。",
                hints.join("、")
            ))
        };

        PlatformPermissionState {
            screen_capture: screen_status,
            input_injection: input_status,
            audio_capture: audio_status,
            missing_permissions,
            guidance,
        }
    }
}

/// 单项 TCC 状态同步规则：授权即转 `Granted`；未授权时保留 `NotPrompted` 或将已被撤销的 `Granted` 降为 `PromptedAwaitingUser`。
fn reconcile_single_tcc_state(current: TccPromptState, granted: bool) -> TccPromptState {
    if granted {
        TccPromptState::Granted
    } else {
        match current {
            TccPromptState::NotPrompted => TccPromptState::NotPrompted,
            TccPromptState::PromptedAwaitingUser | TccPromptState::Granted => {
                TccPromptState::PromptedAwaitingUser
            }
        }
    }
}

/// macOS LaunchAgent 开机自启适配器，通过原子读写 `~/Library/LaunchAgents/com.kongweiguang.nndesk.desktop.plist` 生效。
#[derive(Clone, Debug, Default)]
pub struct MacAutoStart {
    plist_path_override: Option<PathBuf>,
    executable_path_override: Option<PathBuf>,
    args: Vec<String>,
}

impl MacAutoStart {
    /// 构造默认 macOS LaunchAgent 适配器（自动解析当前用户主目录与当前可执行文件路径）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 使用显式路径与启动参数构造适配器（供跨平台临时目录集成测试使用，绝不触碰真实 `~/Library/LaunchAgents`）。
    pub fn with_paths(
        plist_path: impl Into<PathBuf>,
        executable_path: impl Into<PathBuf>,
        args: Vec<String>,
    ) -> Self {
        Self {
            plist_path_override: Some(plist_path.into()),
            executable_path_override: Some(executable_path.into()),
            args,
        }
    }

    /// 解析目标 `.plist` 文件路径。
    fn resolve_plist_path(&self) -> Result<PathBuf, InfraError> {
        if let Some(path) = &self.plist_path_override {
            return Ok(path.clone());
        }
        let home = dirs::home_dir().ok_or_else(|| {
            InfraError::invalid_input("home_dir", "无法定位当前用户主目录以配置 macOS LaunchAgent")
        })?;
        Ok(launch_agent_plist_path(&home))
    }

    /// 解析写入 `.plist` 的可执行文件路径。
    fn resolve_executable_path(&self) -> Result<PathBuf, InfraError> {
        if let Some(path) = &self.executable_path_override {
            return Ok(path.clone());
        }
        std::env::current_exe().map_err(|err| InfraError::storage_io("获取当前可执行文件路径", err))
    }
}

impl MacAutoStart {
    /// 读取目标 LaunchAgent `.plist` 文件文本；文件不存在时返回 `Ok(None)`。
    fn read_plist_optional(&self) -> Result<Option<String>, AppError> {
        let path = self.resolve_plist_path().map_err(AppError::from)?;
        match fs::read_to_string(&path) {
            Ok(content) => Ok(Some(content)),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(AppError::from(InfraError::storage_io(
                "读取 macOS LaunchAgent 配置",
                err,
            ))),
        }
    }

    /// 以指定参数列表原子写入 LaunchAgent `.plist`，或幂等删除并在真实 macOS 上通知 launchd 卸载。
    fn write_or_remove_plist(&self, args: Option<&[String]>) -> Result<(), AppError> {
        let plist_path = self.resolve_plist_path().map_err(AppError::from)?;
        if let Some(args) = args {
            let exe = self.resolve_executable_path().map_err(AppError::from)?;
            let xml = render_launch_agent_plist(MAC_LAUNCH_AGENT_LABEL, &exe, args)
                .map_err(AppError::from)?;
            atomic_write_file(&plist_path, xml.as_bytes()).map_err(AppError::from)?;
        } else {
            match fs::remove_file(&plist_path) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(AppError::from(InfraError::storage_io(
                        "移除 macOS LaunchAgent 配置文件",
                        err,
                    )));
                }
            }
            // 仅在操作真实用户 LaunchAgents 目录时同步通知 launchd 卸载，避免临时目录集成测试触碰系统服务。
            #[cfg(target_os = "macos")]
            if self.plist_path_override.is_none() {
                let uid = unsafe { libc::geteuid() };
                let domain_target = format!("gui/{uid}/{MAC_LAUNCH_AGENT_LABEL}");
                let _ = std::process::Command::new("launchctl")
                    .args(["bootout", &domain_target])
                    .status();
            }
        }
        Ok(())
    }
}

impl AutoStartPort for MacAutoStart {
    /// 检查 LaunchAgent `.plist` 文件是否已存在且为常规文件。
    fn is_enabled(&self) -> Result<bool, AppError> {
        let path = self.resolve_plist_path().map_err(AppError::from)?;
        match fs::symlink_metadata(&path) {
            Ok(meta) => Ok(meta.is_file()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
            Err(err) => Err(AppError::from(InfraError::storage_io(
                "读取 macOS LaunchAgent 状态",
                err,
            ))),
        }
    }

    /// 开启时保留 `self.args` 原样原子写入 LaunchAgent `.plist`；关闭时幂等删除目标 `.plist` 文件。
    fn set_enabled(&self, enabled: bool) -> Result<(), AppError> {
        if enabled {
            self.write_or_remove_plist(Some(&self.args))
        } else {
            self.write_or_remove_plist(None)
        }
    }

    /// 读取并解析 LaunchAgent `.plist` 的 `ProgramArguments` 以判定当前自启模式。
    fn current_mode(&self) -> Result<AutoStartMode, AppError> {
        let Some(xml) = self.read_plist_optional()? else {
            return Ok(AutoStartMode::Disabled);
        };
        Ok(classify_launch_agent_mode(&xml))
    }

    /// 按目标模式规范化静默启动参数并原子写入或移除 LaunchAgent `.plist`。
    fn set_mode(&self, mode: AutoStartMode) -> Result<(), AppError> {
        if mode.is_enabled() {
            let args = normalize_autostart_args_for_mode(&self.args, mode);
            self.write_or_remove_plist(Some(&args))
        } else {
            self.write_or_remove_plist(None)
        }
    }

    /// 校验 LaunchAgent `.plist` 的可执行文件路径与参数是否与期望模式完全一致。
    fn needs_reconcile(&self, desired: AutoStartMode) -> Result<bool, AppError> {
        let xml = self.read_plist_optional()?;
        let exe = self.resolve_executable_path().map_err(AppError::from)?;
        Ok(mac_launch_agent_needs_reconcile_with_args(
            xml.as_deref(),
            &exe,
            &self.args,
            desired,
        ))
    }
}

/// macOS TCC 权限探针适配器：结合原生 CoreGraphics/ApplicationServices API 与三态防重弹状态机。
#[derive(Default)]
pub struct MacPermissionChecker {
    tracker: Mutex<TccPromptTracker>,
}

impl MacPermissionChecker {
    /// 构造默认 macOS 权限检测器。
    pub fn new() -> Self {
        Self::default()
    }
}

impl PlatformPermissionPort for MacPermissionChecker {
    /// 非阻塞检测当前进程在 macOS TCC 下的屏幕录制与辅助功能授权状态。
    fn check_permissions(&self) -> PlatformPermissionState {
        #[cfg(target_os = "macos")]
        {
            let screen_ok = mac_tcc::preflight_screen_capture();
            let ax_ok = mac_tcc::is_accessibility_trusted();
            if let Ok(mut tracker) = self.tracker.lock() {
                tracker.reconcile(screen_ok, ax_ok);
                tracker.to_permission_state()
            } else {
                let mut fallback = TccPromptTracker::new();
                fallback.reconcile(screen_ok, ax_ok);
                fallback.to_permission_state()
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = &self.tracker;
            PlatformPermissionState {
                screen_capture: PermissionStatus::Unsupported,
                input_injection: PermissionStatus::Unsupported,
                audio_capture: PermissionStatus::Unsupported,
                missing_permissions: Vec::new(),
                guidance: Some("当前非 macOS 平台，macOS TCC 权限探针不适用".to_owned()),
            }
        }
    }

    /// 依据三态状态机按需申请缺失权限：每项权限最多触发一次系统弹窗，避免重复弹窗骚扰。
    fn request_missing_permissions(&self) -> Result<PlatformPermissionState, AppError> {
        #[cfg(target_os = "macos")]
        {
            let mut tracker = self.tracker.lock().map_err(|_| {
                AppError::from(InfraError::SystemControl {
                    action: "mac_permission_request",
                    reason: "macOS TCC 权限状态锁已中毒".to_owned(),
                })
            })?;
            tracker.reconcile(
                mac_tcc::preflight_screen_capture(),
                mac_tcc::is_accessibility_trusted(),
            );
            if tracker.should_prompt_screen_capture() {
                let granted = mac_tcc::request_screen_capture();
                tracker.mark_screen_capture_prompted(granted);
            }
            if tracker.should_prompt_accessibility() {
                let granted = mac_tcc::request_accessibility_with_prompt();
                tracker.mark_accessibility_prompted(granted);
            }
            Ok(tracker.to_permission_state())
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(AppError::from(InfraError::Unsupported {
                feature: "mac_tcc_permissions",
                reason: "当前非 macOS 平台，无法触发 macOS TCC 权限申请".to_owned(),
            }))
        }
    }

    /// 打开对应权限的 macOS「系统设置」隐私子面板。
    fn open_permission_settings(&self, permission: &str) -> Result<(), AppError> {
        #[cfg(target_os = "macos")]
        {
            let url = mac_permission_settings_url(permission);
            let status = std::process::Command::new("open")
                .arg(url)
                .status()
                .map_err(|err| {
                    AppError::from(InfraError::SystemControl {
                        action: "open_permission_settings",
                        reason: format!("启动 macOS 系统设置（{url}）失败：{err}"),
                    })
                })?;
            if status.success() {
                Ok(())
            } else {
                Err(AppError::from(InfraError::SystemControl {
                    action: "open_permission_settings",
                    reason: format!("打开 macOS 系统设置（{url}）返回非零退出码：{status}"),
                }))
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = mac_permission_settings_url(permission);
            Err(AppError::from(InfraError::Unsupported {
                feature: "open_permission_settings",
                reason: "当前非 macOS 平台，无法打开 macOS 系统设置".to_owned(),
            }))
        }
    }
}

#[cfg(target_os = "macos")]
mod mac_tcc {
    use std::{ffi::c_void, ptr};

    type CFAllocatorRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFBooleanRef = *const c_void;
    type CFTypeRef = *const c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        static kAXTrustedCheckOptionPrompt: CFStringRef;
        fn AXIsProcessTrusted() -> bool;
        fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: CFBooleanRef;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        fn CFDictionaryCreate(
            allocator: CFAllocatorRef,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFDictionaryRef;
        fn CFRelease(cf: CFTypeRef);
    }

    /// 非阻塞检查 macOS 屏幕录制权限，不会触发系统弹窗。
    pub(super) fn preflight_screen_capture() -> bool {
        // SAFETY: `CGPreflightScreenCaptureAccess` 为无参数 CoreGraphics 只读探针函数。
        unsafe { CGPreflightScreenCaptureAccess() }
    }

    /// 触发一次 macOS 屏幕录制系统授权请求。
    pub(super) fn request_screen_capture() -> bool {
        // SAFETY: `CGRequestScreenCaptureAccess` 为无参数 CoreGraphics 标准 API。
        unsafe { CGRequestScreenCaptureAccess() }
    }

    /// 非阻塞检查 macOS 辅助功能（键鼠注入）权限，不会触发系统弹窗。
    pub(super) fn is_accessibility_trusted() -> bool {
        // SAFETY: `AXIsProcessTrusted` 为无参数 ApplicationServices 只读探针函数。
        unsafe { AXIsProcessTrusted() }
    }

    /// 通过 `AXIsProcessTrustedWithOptions({ kAXTrustedCheckOptionPrompt: kCFBooleanTrue })` 触发一次辅助功能授权引导。
    pub(super) fn request_accessibility_with_prompt() -> bool {
        // SAFETY: 构造单键值对 CFDictionary 并在函数返回前配对调用 `CFRelease`。
        unsafe {
            let keys = [kAXTrustedCheckOptionPrompt];
            let values = [kCFBooleanTrue];
            let options = CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
                ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
            );
            if options.is_null() {
                return AXIsProcessTrusted();
            }
            let trusted = AXIsProcessTrustedWithOptions(options);
            CFRelease(options);
            trusted
        }
    }
}
