//! Windows 登录自启动（`HKCU\...\Run`）、线程安全防休眠抑制器与系统权限探针模块。
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use nndesk_application::{
    AppError,
    ports::system::{
        AutoStartMode, AutoStartPort, PermissionStatus, PlatformPermissionPort,
        PlatformPermissionState, SleepInhibitPort,
    },
};

use crate::{
    error::InfraError,
    platform::{
        autostart_args_request_minimized, normalize_autostart_args_for_mode,
        win_session::quote_windows_command_arg,
    },
};

/// Windows 当前用户登录自启动注册表子键（`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`）。
pub const WINDOWS_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Windows 登录自启动注册表值名称。
pub const WINDOWS_AUTOSTART_VALUE_NAME: &str = "NNDesk";

/// 评估 Windows 宿主机权限状态：普通交互桌面即可采屏、键鼠注入与系统音频回环，未提权时给出 UAC/SAS 提示文案。
pub fn evaluate_windows_permissions(is_elevated: bool) -> PlatformPermissionState {
    let guidance = if is_elevated {
        None
    } else {
        Some(
            "当前以标准用户运行：支持常规远程协助；如需操作 UAC 提权窗口、发送 Ctrl+Alt+Del 或锁定物理键鼠，请以管理员或系统服务运行。"
                .to_owned(),
        )
    };
    PlatformPermissionState {
        screen_capture: PermissionStatus::Granted,
        input_injection: PermissionStatus::Granted,
        audio_capture: PermissionStatus::Granted,
        missing_permissions: Vec::new(),
        guidance,
    }
}

/// 构造写入 Windows `HKCU\...\Run` 的启动命令行（遵循 `CommandLineToArgvW` 精确引号转义）。
pub fn build_windows_autostart_command(
    executable_path: &Path,
    args: &[String],
) -> Result<String, InfraError> {
    let exe_str = executable_path.to_str().ok_or_else(|| {
        InfraError::invalid_input("executable_path", "可执行文件路径包含非 UTF-8 字符")
    })?;
    if exe_str.trim().is_empty() {
        return Err(InfraError::invalid_input(
            "executable_path",
            "可执行文件路径不能为空",
        ));
    }

    let mut parts = Vec::with_capacity(1 + args.len());
    parts.push(quote_windows_command_arg(exe_str, true)?);
    for arg in args {
        parts.push(quote_windows_command_arg(arg, false)?);
    }
    Ok(parts.join(" "))
}

/// 按 `CommandLineToArgvW` 规则解析 Windows 命令行字符串，与 `quote_windows_command_arg` 严格互逆。
pub fn parse_windows_command_line(cmd_line: &str) -> Vec<String> {
    let mut chars = cmd_line.chars().peekable();
    let mut args = Vec::new();

    loop {
        while matches!(chars.peek(), Some(' ' | '\t' | '\n' | '\r')) {
            let _ = chars.next();
        }
        if chars.peek().is_none() {
            break;
        }

        let mut token = String::new();
        let mut in_quotes = false;
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => {
                    let mut backslashes = 1usize;
                    while matches!(chars.peek(), Some('\\')) {
                        let _ = chars.next();
                        backslashes += 1;
                    }
                    if matches!(chars.peek(), Some('"')) {
                        for _ in 0..(backslashes / 2) {
                            token.push('\\');
                        }
                        if backslashes % 2 == 1 {
                            let _ = chars.next();
                            token.push('"');
                        } else {
                            let _ = chars.next();
                            in_quotes = !in_quotes;
                        }
                    } else {
                        for _ in 0..backslashes {
                            token.push('\\');
                        }
                    }
                }
                '"' => {
                    in_quotes = !in_quotes;
                }
                ' ' | '\t' | '\n' | '\r' if !in_quotes => {
                    break;
                }
                other => {
                    token.push(other);
                }
            }
        }
        args.push(token);
    }

    args
}

/// 从 Windows 自启命令行中拆解 `(可执行文件路径, 参数列表)`；兼容未加引号且含空格的 `.exe` 路径。
pub fn parse_windows_autostart_parts(cmd_line: &str) -> Option<(String, Vec<String>)> {
    let trimmed = cmd_line.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (exe, args) = if trimmed.starts_with('"') {
        let mut parts = parse_windows_command_line(trimmed);
        if parts.is_empty() {
            return None;
        }
        let exe = parts.remove(0);
        (exe, parts)
    } else {
        // 兼容历史未加引号且目录含空格的 `.exe` 启动项（截取至首个边界 `.exe` 结尾）。
        let lower = trimmed.to_ascii_lowercase();
        let exe_boundary = lower.match_indices(".exe").find_map(|(idx, _)| {
            let end = idx + 4;
            let next = trimmed.as_bytes().get(end).copied();
            (next.is_none() || next.is_some_and(|b| b.is_ascii_whitespace())).then_some(end)
        });
        match exe_boundary {
            Some(end) => {
                let exe = trimmed[..end].trim().to_owned();
                let rest = parse_windows_command_line(&trimmed[end..]);
                (exe, rest)
            }
            None => {
                let mut parts = parse_windows_command_line(trimmed);
                if parts.is_empty() {
                    return None;
                }
                let exe = parts.remove(0);
                (exe, parts)
            }
        }
    };

    let exe = exe.trim().to_owned();
    (!exe.is_empty()).then_some((exe, args))
}

/// 按目标 `AutoStartMode` 构造 Windows `HKCU\...\Run` 命令行（`Disabled` 返回 `Ok(None)`）。
pub fn windows_autostart_command_for_mode(
    executable_path: &Path,
    mode: AutoStartMode,
) -> Result<Option<String>, InfraError> {
    if !mode.is_enabled() {
        return Ok(None);
    }
    let args = normalize_autostart_args_for_mode(&[], mode);
    build_windows_autostart_command(executable_path, &args).map(Some)
}

/// 根据 Windows 注册表自启命令行识别其当前登记的自启模式（纯函数，可跨平台离线测试）。
pub fn classify_windows_autostart_command(cmd_line: &str) -> AutoStartMode {
    let Some((_, args)) = parse_windows_autostart_parts(cmd_line) else {
        return AutoStartMode::Disabled;
    };
    if autostart_args_request_minimized(&args) {
        AutoStartMode::MinimizedToTray
    } else {
        AutoStartMode::Interactive
    }
}

/// 比较 Windows 路径文本与目标 `Path` 是否指向同一可执行文件（忽略大小写、斜杠方向与 `\\?\` 前缀）。
fn windows_exe_paths_match(parsed_exe: &str, expected_exe: &Path) -> bool {
    let Some(expected_str) = expected_exe.to_str() else {
        return false;
    };
    let normalize = |raw: &str| -> String {
        let mut s = raw.trim().to_owned();
        if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
            s = format!(r"\\{stripped}");
        } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
            s = stripped.to_owned();
        }
        s.replace('/', "\\")
    };
    normalize(parsed_exe).eq_ignore_ascii_case(&normalize(expected_str))
}

/// 判断 Windows 注册表当前值是否需要按期望可执行文件与模式重新写入对账（纯函数，可跨平台离线测试）。
pub fn windows_autostart_needs_reconcile(
    existing_cmd: Option<&str>,
    expected_exe: &Path,
    desired: AutoStartMode,
) -> bool {
    windows_autostart_needs_reconcile_with_args(existing_cmd, expected_exe, &[], desired)
}

/// 带基础自定义参数的 Windows 注册表自启对账判定：精确核验可执行文件路径与规范化参数列表。
fn windows_autostart_needs_reconcile_with_args(
    existing_cmd: Option<&str>,
    expected_exe: &Path,
    base_args: &[String],
    desired: AutoStartMode,
) -> bool {
    if !desired.is_enabled() {
        return existing_cmd.is_some();
    }
    let Some(raw) = existing_cmd else {
        return true;
    };
    let Some((parsed_exe, parsed_args)) = parse_windows_autostart_parts(raw) else {
        return true;
    };
    let expected_args = normalize_autostart_args_for_mode(base_args, desired);
    !(windows_exe_paths_match(&parsed_exe, expected_exe) && parsed_args == expected_args)
}

/// Windows `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 开机自启适配器。
#[derive(Clone, Debug)]
pub struct WindowsAutoStart {
    value_name: String,
    executable_path_override: Option<PathBuf>,
    args: Vec<String>,
}

impl Default for WindowsAutoStart {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsAutoStart {
    /// 构造默认 Windows 登录自启适配器（注册表值名 `NNDesk`，指向当前可执行文件）。
    pub fn new() -> Self {
        Self {
            value_name: WINDOWS_AUTOSTART_VALUE_NAME.to_owned(),
            executable_path_override: None,
            args: Vec::new(),
        }
    }

    /// 构造自定义值名与启动参数的 Windows 自启适配器。
    pub fn with_config(
        value_name: impl Into<String>,
        executable_path: impl Into<PathBuf>,
        args: Vec<String>,
    ) -> Self {
        Self {
            value_name: value_name.into(),
            executable_path_override: Some(executable_path.into()),
            args,
        }
    }

    /// 解析当前适配器使用的可执行文件路径。
    fn resolve_executable_path(&self) -> Result<PathBuf, InfraError> {
        match &self.executable_path_override {
            Some(path) => Ok(path.clone()),
            None => std::env::current_exe()
                .map_err(|err| InfraError::storage_io("获取当前可执行文件路径", err)),
        }
    }

    /// 构造拟写入注册表的启动命令行。
    pub fn resolve_command_line(&self) -> Result<String, InfraError> {
        let exe = self.resolve_executable_path()?;
        build_windows_autostart_command(&exe, &self.args)
    }

    /// 构造指定自启模式对应的注册表启动命令行（保留自定义额外参数并规范化静默标志）。
    pub fn resolve_command_line_for_mode(
        &self,
        mode: AutoStartMode,
    ) -> Result<Option<String>, InfraError> {
        if !mode.is_enabled() {
            return Ok(None);
        }
        let exe = self.resolve_executable_path()?;
        let args = normalize_autostart_args_for_mode(&self.args, mode);
        build_windows_autostart_command(&exe, &args).map(Some)
    }
}

impl AutoStartPort for WindowsAutoStart {
    fn is_enabled(&self) -> Result<bool, AppError> {
        Ok(self.current_mode()?.is_enabled())
    }

    fn set_enabled(&self, enabled: bool) -> Result<(), AppError> {
        #[cfg(windows)]
        {
            if enabled {
                let command_line = self.resolve_command_line().map_err(AppError::from)?;
                win_reg::hkcu_run_set_enabled(&self.value_name, Some(&command_line))
                    .map_err(AppError::from)
            } else {
                win_reg::hkcu_run_set_enabled(&self.value_name, None).map_err(AppError::from)
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (enabled, &self.value_name);
            Err(AppError::from(InfraError::Unsupported {
                feature: "windows_autostart",
                reason: "当前非 Windows 平台，不支持 HKCU Run 注册表开机自启".to_owned(),
            }))
        }
    }

    fn current_mode(&self) -> Result<AutoStartMode, AppError> {
        #[cfg(windows)]
        {
            let Some(raw) =
                win_reg::hkcu_run_read_raw_value(&self.value_name).map_err(AppError::from)?
            else {
                return Ok(AutoStartMode::Disabled);
            };
            if !win_reg::is_valid_autostart_command_line(&raw) {
                return Ok(AutoStartMode::Disabled);
            }
            Ok(classify_windows_autostart_command(&raw))
        }
        #[cfg(not(windows))]
        {
            let _ = &self.value_name;
            Err(AppError::from(InfraError::Unsupported {
                feature: "windows_autostart",
                reason: "当前非 Windows 平台，不支持 HKCU Run 注册表开机自启".to_owned(),
            }))
        }
    }

    fn set_mode(&self, mode: AutoStartMode) -> Result<(), AppError> {
        #[cfg(windows)]
        {
            let command_line = self
                .resolve_command_line_for_mode(mode)
                .map_err(AppError::from)?;
            win_reg::hkcu_run_set_enabled(&self.value_name, command_line.as_deref())
                .map_err(AppError::from)
        }
        #[cfg(not(windows))]
        {
            let _ = (mode, &self.value_name);
            Err(AppError::from(InfraError::Unsupported {
                feature: "windows_autostart",
                reason: "当前非 Windows 平台，不支持 HKCU Run 注册表开机自启".to_owned(),
            }))
        }
    }

    fn needs_reconcile(&self, desired: AutoStartMode) -> Result<bool, AppError> {
        #[cfg(windows)]
        {
            let raw = win_reg::hkcu_run_read_raw_value(&self.value_name).map_err(AppError::from)?;
            let expected_exe = self.resolve_executable_path().map_err(AppError::from)?;
            Ok(windows_autostart_needs_reconcile_with_args(
                raw.as_deref(),
                &expected_exe,
                &self.args,
                desired,
            ))
        }
        #[cfg(not(windows))]
        {
            let _ = (desired, &self.value_name);
            Err(AppError::from(InfraError::Unsupported {
                feature: "windows_autostart",
                reason: "当前非 Windows 平台，不支持 HKCU Run 注册表开机自启".to_owned(),
            }))
        }
    }
}

/// 专用持锁线程维护 `SetThreadExecutionState`（因其为 per-thread 状态，必须在同一线程释放）。
#[cfg(windows)]
struct ExecutionStateHolder {
    release_tx: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl ExecutionStateHolder {
    fn acquire() -> Result<Self, InfraError> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), InfraError>>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        let thread = std::thread::Builder::new()
            .name("nndesk-win-sleep-inhibit".to_owned())
            .spawn(move || {
                let acquired = crate::platform::win_power_win32::set_thread_execution_state(true);
                let is_ok = acquired.is_ok();
                let _ = ready_tx.send(acquired);
                if !is_ok {
                    return;
                }
                let _ = release_rx.recv();
                let _ = crate::platform::win_power_win32::set_thread_execution_state(false);
            })
            .map_err(|err| InfraError::SystemControl {
                action: "windows_sleep_inhibit",
                reason: format!("启动 Windows 防休眠持锁线程失败：{err}"),
            })?;

        ready_rx.recv().map_err(|_| InfraError::SystemControl {
            action: "windows_sleep_inhibit",
            reason: "Windows 防休眠持锁线程初始化前异常退出".to_owned(),
        })??;

        Ok(Self {
            release_tx: Some(release_tx),
            thread: Some(thread),
        })
    }

    fn release(&mut self) {
        if let Some(tx) = self.release_tx.take() {
            let _ = tx.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// 基于 Win32 `SetThreadExecutionState` 的 Windows 防息屏/防休眠抑制器。
#[derive(Default)]
pub struct WindowsSleepInhibitor {
    #[cfg(windows)]
    holder: Mutex<Option<ExecutionStateHolder>>,
    #[cfg(not(windows))]
    inhibited: Mutex<bool>,
}

impl WindowsSleepInhibitor {
    /// 构造默认 Windows 防休眠抑制器。
    pub fn new() -> Self {
        Self::default()
    }
}

impl SleepInhibitPort for WindowsSleepInhibitor {
    fn set_inhibited(&self, inhibited: bool, _reason: &str) -> Result<(), AppError> {
        #[cfg(windows)]
        {
            let mut guard = self.holder.lock().map_err(|_| {
                AppError::from(InfraError::SystemControl {
                    action: "windows_sleep_inhibit",
                    reason: "Windows 防休眠状态锁已中毒".to_owned(),
                })
            })?;
            if inhibited {
                if guard.is_some() {
                    return Ok(());
                }
                *guard = Some(ExecutionStateHolder::acquire().map_err(AppError::from)?);
            } else if let Some(mut holder) = guard.take() {
                holder.release();
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = (&self.inhibited, inhibited);
            Err(AppError::from(InfraError::Unsupported {
                feature: "windows_sleep_inhibit",
                reason: "当前非 Windows 平台，不支持 SetThreadExecutionState 防休眠".to_owned(),
            }))
        }
    }

    fn is_inhibited(&self) -> bool {
        #[cfg(windows)]
        {
            self.holder
                .lock()
                .map(|guard| guard.is_some())
                .unwrap_or(false)
        }
        #[cfg(not(windows))]
        {
            self.inhibited.lock().map(|guard| *guard).unwrap_or(false)
        }
    }
}

impl Drop for WindowsSleepInhibitor {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            if let Ok(mut guard) = self.holder.lock()
                && let Some(mut holder) = guard.take()
            {
                holder.release();
            }
        }
    }
}

/// Windows 平台权限探针适配器。
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsPermissionChecker;

impl WindowsPermissionChecker {
    /// 构造默认 Windows 权限探针。
    pub fn new() -> Self {
        Self
    }
}

impl PlatformPermissionPort for WindowsPermissionChecker {
    fn check_permissions(&self) -> PlatformPermissionState {
        #[cfg(windows)]
        {
            let elevated =
                crate::platform::win_power_win32::is_current_process_elevated().unwrap_or(false);
            evaluate_windows_permissions(elevated)
        }
        #[cfg(not(windows))]
        {
            PlatformPermissionState {
                screen_capture: PermissionStatus::Unsupported,
                input_injection: PermissionStatus::Unsupported,
                audio_capture: PermissionStatus::Unsupported,
                missing_permissions: Vec::new(),
                guidance: Some("当前非 Windows 平台，Windows 权限探针不适用".to_owned()),
            }
        }
    }

    fn request_missing_permissions(&self) -> Result<PlatformPermissionState, AppError> {
        Ok(self.check_permissions())
    }
}

#[cfg(windows)]
mod win_reg {
    use std::{ffi::c_void, mem::size_of, ptr};

    use super::WINDOWS_RUN_SUBKEY;
    use crate::{error::InfraError, platform::win_power_win32::to_wide_null};

    type Hkey = isize;
    const HKEY_CURRENT_USER: Hkey = 0x8000_0001_u32 as i32 as isize;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const ERROR_FILE_NOT_FOUND_CODE: u32 = 2;
    const ERROR_MORE_DATA_CODE: u32 = 234;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            h_key: Hkey,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut Hkey,
        ) -> i32;
        fn RegCreateKeyExW(
            h_key: Hkey,
            lp_sub_key: *const u16,
            reserved: u32,
            lp_class: *const u16,
            dw_options: u32,
            sam_desired: u32,
            lp_security_attributes: *const c_void,
            phk_result: *mut Hkey,
            lpdw_disposition: *mut u32,
        ) -> i32;
        fn RegQueryValueExW(
            h_key: Hkey,
            lp_value_name: *const u16,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            h_key: Hkey,
            lp_value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            lp_data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegDeleteValueW(h_key: Hkey, lp_value_name: *const u16) -> i32;
        fn RegCloseKey(h_key: Hkey) -> i32;
    }

    struct OwnedHkey(Hkey);
    impl Drop for OwnedHkey {
        fn drop(&mut self) {
            if self.0 != 0 {
                let _ = unsafe { RegCloseKey(self.0) };
            }
        }
    }

    /// 校验自启命令行解析出的可执行路径是否指向 nnDesk / 当前宿主程序或本机真实存在的可执行文件。
    pub(super) fn is_valid_autostart_command_line(cmd_line: &str) -> bool {
        let Some((exe_path, _)) = super::parse_windows_autostart_parts(cmd_line) else {
            return false;
        };
        let path = std::path::Path::new(&exe_path);
        let current_exe = std::env::current_exe().ok();
        let current_name = current_exe
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str());
        let current_stem = current_exe
            .as_ref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str());

        let matches_target = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| {
                name.eq_ignore_ascii_case("nnDesk.exe")
                    || current_name.is_some_and(|cur| name.eq_ignore_ascii_case(cur))
            })
            || path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|stem| {
                    stem.eq_ignore_ascii_case("nnDesk")
                        || current_stem.is_some_and(|cur| stem.eq_ignore_ascii_case(cur))
                });
        matches_target || path.is_file()
    }

    /// 读取 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 下指定值的原始字符串内容：
    /// - 键或值不存在返回 `Ok(None)`；
    /// - 值存在但类型非字符串或长度异常返回 `Ok(Some(""))`，便于识别为失效并触发对账修复/清理。
    pub(super) fn hkcu_run_read_raw_value(value_name: &str) -> Result<Option<String>, InfraError> {
        let subkey_w = to_wide_null(WINDOWS_RUN_SUBKEY);
        let value_w = to_wide_null(value_name);
        let mut hkey: Hkey = 0;
        let open_rc = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut hkey,
            )
        };
        if open_rc == ERROR_FILE_NOT_FOUND_CODE as i32 {
            return Ok(None);
        }
        if open_rc != 0 {
            return Err(InfraError::SystemControl {
                action: "windows_autostart",
                reason: format!("打开 HKCU\\{WINDOWS_RUN_SUBKEY} 失败（错误码 {open_rc}）"),
            });
        }
        let _key_guard = OwnedHkey(hkey);
        let mut value_type = 0u32;
        let mut data_len = 0u32;
        let query_rc = unsafe {
            RegQueryValueExW(
                hkey,
                value_w.as_ptr(),
                ptr::null_mut(),
                &mut value_type,
                ptr::null_mut(),
                &mut data_len,
            )
        };
        if query_rc == ERROR_FILE_NOT_FOUND_CODE as i32 {
            return Ok(None);
        }
        if query_rc != 0 {
            return Err(InfraError::SystemControl {
                action: "windows_autostart",
                reason: format!("查询注册表值 {value_name} 失败（错误码 {query_rc}）"),
            });
        }
        if !matches!(value_type, REG_SZ | REG_EXPAND_SZ) || data_len < size_of::<u16>() as u32 {
            return Ok(Some(String::new()));
        }

        let mut buf: Vec<u16> = Vec::new();
        let mut read_rc = ERROR_MORE_DATA_CODE as i32;
        for _ in 0..2 {
            let word_len = (data_len as usize).div_ceil(size_of::<u16>()).max(1);
            buf.resize(word_len, 0);
            let mut cap_bytes = u32::try_from(buf.len() * size_of::<u16>()).map_err(|_| {
                InfraError::SystemControl {
                    action: "windows_autostart",
                    reason: format!("注册表值 {value_name} 长度超出上限"),
                }
            })?;
            // SAFETY: `hkey` 有效且 `buf` 已按字节容量对齐分配。
            read_rc = unsafe {
                RegQueryValueExW(
                    hkey,
                    value_w.as_ptr(),
                    ptr::null_mut(),
                    &mut value_type,
                    buf.as_mut_ptr().cast::<u8>(),
                    &mut cap_bytes,
                )
            };
            data_len = cap_bytes;
            if read_rc != ERROR_MORE_DATA_CODE as i32 {
                break;
            }
        }
        if read_rc == ERROR_FILE_NOT_FOUND_CODE as i32 {
            return Ok(None);
        }
        if read_rc != 0 {
            return Err(InfraError::SystemControl {
                action: "windows_autostart",
                reason: format!("读取注册表值 {value_name} 内容失败（错误码 {read_rc}）"),
            });
        }
        if !matches!(value_type, REG_SZ | REG_EXPAND_SZ) {
            return Ok(Some(String::new()));
        }

        let word_count = (data_len as usize / size_of::<u16>()).min(buf.len());
        let raw_units = &buf[..word_count];
        let nul_pos = raw_units
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(raw_units.len());
        Ok(Some(String::from_utf16_lossy(&raw_units[..nul_pos])))
    }

    /// 在 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 写入或幂等删除开机自启条目。
    ///
    /// 设计原因：全新 Windows 用户账号可能尚未生成 `Run` 子键，开启自启写入路径改用 `RegCreateKeyExW`
    /// 自动创建并打开子键；关闭自启删除路径仍沿用 `RegOpenKeyExW`，避免无谓创建空 `Run` 子键。
    pub(super) fn hkcu_run_set_enabled(
        value_name: &str,
        command_line: Option<&str>,
    ) -> Result<(), InfraError> {
        let subkey_w = to_wide_null(WINDOWS_RUN_SUBKEY);
        let value_w = to_wide_null(value_name);
        let mut hkey: Hkey = 0;
        if let Some(cmd) = command_line {
            let mut disposition = 0u32;
            // SAFETY: `subkey_w` 以 NUL 结尾，`hkey` 与 `disposition` 为栈上有效可写指针，返回句柄立即交由 `OwnedHkey` 释放。
            let create_rc = unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    subkey_w.as_ptr(),
                    0,
                    ptr::null(),
                    0,
                    KEY_SET_VALUE,
                    ptr::null(),
                    &mut hkey,
                    &mut disposition,
                )
            };
            if create_rc != 0 {
                return Err(InfraError::SystemControl {
                    action: "windows_autostart",
                    reason: format!(
                        "创建或打开 HKCU\\{WINDOWS_RUN_SUBKEY} 失败（错误码 {create_rc}）"
                    ),
                });
            }
            let _key_guard = OwnedHkey(hkey);
            let cmd_w = to_wide_null(cmd);
            let byte_len = u32::try_from(cmd_w.len() * size_of::<u16>()).map_err(|_| {
                InfraError::invalid_input("command_line", "开机自启命令行长度超出上限")
            })?;
            // SAFETY: `hkey` 为有效注册表键句柄，`value_w` 与 `cmd_w` 均以 NUL 结尾且 `byte_len` 已校验不溢出 `u32`。
            let set_rc = unsafe {
                RegSetValueExW(
                    hkey,
                    value_w.as_ptr(),
                    0,
                    REG_SZ,
                    cmd_w.as_ptr().cast::<u8>(),
                    byte_len,
                )
            };
            if set_rc != 0 {
                return Err(InfraError::SystemControl {
                    action: "windows_autostart",
                    reason: format!("写入注册表值 {value_name} 失败（错误码 {set_rc}）"),
                });
            }
        } else {
            // SAFETY: `subkey_w` 以 NUL 结尾，`hkey` 为栈上有效可写指针；删除分支仅在键已存在时打开。
            let open_rc = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    subkey_w.as_ptr(),
                    0,
                    KEY_SET_VALUE,
                    &mut hkey,
                )
            };
            if open_rc == ERROR_FILE_NOT_FOUND_CODE as i32 {
                return Ok(());
            }
            if open_rc != 0 {
                return Err(InfraError::SystemControl {
                    action: "windows_autostart",
                    reason: format!("打开 HKCU\\{WINDOWS_RUN_SUBKEY} 失败（错误码 {open_rc}）"),
                });
            }
            let _key_guard = OwnedHkey(hkey);
            // SAFETY: `hkey` 有效且具备 `KEY_SET_VALUE`，`value_w` 以 NUL 结尾。
            let del_rc = unsafe { RegDeleteValueW(hkey, value_w.as_ptr()) };
            if del_rc != 0 && del_rc != ERROR_FILE_NOT_FOUND_CODE as i32 {
                return Err(InfraError::SystemControl {
                    action: "windows_autostart",
                    reason: format!("删除注册表值 {value_name} 失败（错误码 {del_rc}）"),
                });
            }
        }
        Ok(())
    }
}
