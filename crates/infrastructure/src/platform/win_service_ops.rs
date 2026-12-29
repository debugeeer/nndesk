//! Windows SCM 服务运行态只读查询、幂等安装/路径校准、崩溃自动重启配置与机器级数据目录 ACL 保护子模块。
//!
//! 设计约束：
//! - `query_windows_service_status` 仅申请 `SC_MANAGER_CONNECT | SERVICE_QUERY_STATUS`，普通标准用户进程可直接只读探测；
//! - `ensure_service_data_dir_acl` 使用语言无关内置 SID（`*S-1-5-18` `SYSTEM` 与 `*S-1-5-32-544` `Administrators`），
//!   跨中/英/日文 Windows 一致锁定 `%ProgramData%\nnDesk\host`，杜绝非特权本地用户读取服务 Vault 密钥；
//! - `install_or_update_windows_service` 幂等支持“首次安装”与“升级覆盖路径校准”，并自动配置崩溃后 5s 重启策略并等待进入运行态。
//!
//! @author kongweiguang

use std::path::Path;

use crate::error::InfraError;

use super::{WindowsServiceConfig, validate_service_name};

/// Windows 后台系统服务（`NNDeskHostService`）当前运行状态分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostServiceRuntimeState {
    /// 尚未在 Windows SCM 中注册服务。
    NotInstalled,
    /// 已注册服务，但当前处于停止态。
    Stopped,
    /// 服务正在启动过渡中。
    StartPending,
    /// 服务正在稳定运行。
    Running,
    /// 服务正在停止过渡中。
    StopPending,
    /// 非 Windows 平台不支持 Windows SCM 系统服务。
    Unsupported,
}

impl HostServiceRuntimeState {
    /// 判断服务是否已处于运行或正在启动态（桌面端据此进入委派等待而非启动重复内置监听）。
    pub const fn is_active_or_starting(self) -> bool {
        matches!(self, Self::Running | Self::StartPending)
    }
}

/// 只读探测指定 Windows 服务在 SCM 中的当前状态（普通标准用户进程可调用，无副作用）。
#[cfg(windows)]
pub fn query_windows_service_status(
    service_name: &str,
) -> Result<HostServiceRuntimeState, InfraError> {
    use windows::Win32::{
        Foundation::{ERROR_SERVICE_DOES_NOT_EXIST, GetLastError},
        System::Services::{
            OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT,
            SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
            SERVICE_STOP_PENDING, SERVICE_STOPPED,
        },
    };
    use windows::core::PCWSTR;

    use super::{ScHandleGuard, to_wide_null};

    validate_service_name(service_name)?;
    let name_w = to_wide_null(service_name);

    // SAFETY: 仅申请只读连接权限打开本机 SCM，句柄立即交由 RAII 守卫释放。
    let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
        .map_err(|err| InfraError::InvalidInput {
            field: "scm",
            reason: format!("连接 Windows 服务管理器查询状态失败：{err}"),
        })?;
    let _scm_guard = ScHandleGuard(scm);

    // SAFETY: `name_w` 以 NUL 结尾，仅请求只读 `SERVICE_QUERY_STATUS`。
    let service = match unsafe { OpenServiceW(scm, PCWSTR(name_w.as_ptr()), SERVICE_QUERY_STATUS) }
    {
        Ok(handle) => handle,
        Err(err) => {
            let last = unsafe { GetLastError() };
            if err.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult()
                || last == ERROR_SERVICE_DOES_NOT_EXIST
            {
                return Ok(HostServiceRuntimeState::NotInstalled);
            }
            return Err(InfraError::InvalidInput {
                field: "service",
                reason: format!("查询 Windows 服务 {service_name} 失败：{err}"),
            });
        }
    };
    let _svc_guard = ScHandleGuard(service);

    let mut status = SERVICE_STATUS::default();
    // SAFETY: `service` 句柄有效且具备 `SERVICE_QUERY_STATUS` 权限。
    unsafe { QueryServiceStatus(service, &mut status) }.map_err(|err| {
        InfraError::InvalidInput {
            field: "service_status",
            reason: format!("读取 Windows 服务 {service_name} 状态失败：{err}"),
        }
    })?;

    Ok(match status.dwCurrentState {
        SERVICE_RUNNING => HostServiceRuntimeState::Running,
        SERVICE_START_PENDING => HostServiceRuntimeState::StartPending,
        SERVICE_STOP_PENDING => HostServiceRuntimeState::StopPending,
        SERVICE_STOPPED => HostServiceRuntimeState::Stopped,
        _ => HostServiceRuntimeState::Stopped,
    })
}

/// 非 Windows 平台始终返回 `HostServiceRuntimeState::Unsupported`。
#[cfg(not(windows))]
pub fn query_windows_service_status(
    service_name: &str,
) -> Result<HostServiceRuntimeState, InfraError> {
    validate_service_name(service_name)?;
    Ok(HostServiceRuntimeState::Unsupported)
}

/// 等待 Windows 服务进入 `SERVICE_RUNNING` 的最大预算（吸收新装未签名二进制首跑杀软扫描耗时）。
#[cfg(windows)]
const SERVICE_START_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// 启动轮询时连续看到无错误码且未经历 `START_PENDING` 的 `SERVICE_STOPPED` 上限次数。
const SERVICE_STOPPED_POLL_FAILURE_THRESHOLD: usize = 6;

/// Windows 服务启动轮询单次采样判定结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ServiceStartPollOutcome {
    /// 服务已进入 `SERVICE_RUNNING`。
    Running,
    /// 仍处于启动过渡或允许短暂观察的初始停止态。
    Pending,
    /// 启动失败或意外停止，附带可展示的诊断原因。
    Failed { reason: String },
}

/// 纯函数：根据 SCM 返回的当前状态码与退出码判定本次服务启动轮询结果。
///
/// 设计原因：部分主机在 `StartServiceW` 返回成功后前几拍仍短暂汇报 `SERVICE_STOPPED`，
/// 但若带有非零退出码、曾进入 `START_PENDING` 后退回停止态，或连续 6 拍滞留停止态，
/// 则说明服务进程未能正常启动，应尽早失败返回具体退出码而非傻等满 20 秒超时。
pub fn classify_service_start_poll(
    service_name: &str,
    state_code: u32,
    win32_exit: u32,
    service_specific_exit: u32,
    saw_start_pending: bool,
    consecutive_stopped_polls: usize,
) -> ServiceStartPollOutcome {
    const STATE_STOPPED: u32 = 1;
    const STATE_START_PENDING: u32 = 2;
    const STATE_RUNNING: u32 = 4;

    match state_code {
        STATE_RUNNING => ServiceStartPollOutcome::Running,
        STATE_STOPPED => {
            if win32_exit != 0
                || service_specific_exit != 0
                || saw_start_pending
                || consecutive_stopped_polls >= SERVICE_STOPPED_POLL_FAILURE_THRESHOLD
            {
                ServiceStartPollOutcome::Failed {
                    reason: format!(
                        "Windows 服务 {service_name} 启动后意外停止（win32_exit={win32_exit}, service_exit={service_specific_exit}）"
                    ),
                }
            } else {
                ServiceStartPollOutcome::Pending
            }
        }
        STATE_START_PENDING => ServiceStartPollOutcome::Pending,
        _ => ServiceStartPollOutcome::Pending,
    }
}

/// 纯函数：将 SCM 关键操作失败时的 Win32 错误码映射为面向排查的中文错误文案。
///
/// 针对桌面用户最常遇到的 `5`（拒绝访问）、`1072`（待删除挂起）与 `1053`（启动超时）
/// 给出直接可执行的排查建议，其余错误码保留原始编号便于定位。
pub fn format_service_win32_error(
    stage: &str,
    service_name: &str,
    raw_code: u32,
    detail: &str,
) -> String {
    match raw_code {
        5 => format!(
            "{stage} Windows 服务 {service_name} 失败（Win32=5，拒绝访问）：可能被安全软件（如 360/火绒/Defender）拦截，或 LocalSystem 无权访问自定义安装目录（{detail}）"
        ),
        1072 => format!(
            "{stage} Windows 服务 {service_name} 失败（Win32=1072）：服务已被标记为删除，请关闭服务管理器（services.msc）/任务管理器或重启系统后重试（{detail}）"
        ),
        1053 => format!(
            "{stage} Windows 服务 {service_name} 失败（Win32=1053）：服务启动响应超时，可能被安全软件拦截或系统高负载，请稍后重试（{detail}）"
        ),
        _ => format!("{stage} Windows 服务 {service_name} 失败（Win32={raw_code}）：{detail}"),
    }
}

/// 从 `windows::core::Error` 或紧随调用捕获的 `GetLastError()` 中提取真实 Win32 错误码。
#[cfg(windows)]
fn extract_win32_error_code(err: &windows::core::Error, last_error: u32) -> u32 {
    let hr = err.code().0 as u32;
    if (hr & 0xFFFF_0000) == 0x8007_0000 {
        hr & 0xFFFF
    } else if last_error != 0 {
        last_error
    } else {
        hr
    }
}

/// 持有 `ConvertStringSecurityDescriptorToSecurityDescriptorW` 分配的安全描述符并确保释放。
#[cfg(windows)]
struct OwnedSecurityDescriptor(windows::Win32::Security::PSECURITY_DESCRIPTOR);

#[cfg(windows)]
impl Drop for OwnedSecurityDescriptor {
    /// 离开作用域时成对释放本地堆安全描述符，避免任何早退路径内存泄漏。
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: 句柄由 `ConvertStringSecurityDescriptorToSecurityDescriptorW` 分配且仅释放一次。
            let _ = unsafe {
                windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(
                    self.0.0,
                )))
            };
        }
    }
}

/// 临时启用 `SeTakeOwnershipPrivilege` 并在离开作用域时按 `PreviousState` 精准复原的 RAII 守卫。
///
/// 设计约束：
/// - 仅在两步 `SetNamedSecurityInfoW` 的第 1 步（接管 Owner）期间存活，调用后立即 `drop`，
///   确保长驻 `NNDeskHostService` 进程不持有启用态高危特权；
/// - 若令牌未分配该特权或调整失败，调用方仅记录告警并继续尝试（目录已属 `BA` 时仍可成功）。
#[cfg(windows)]
struct SeTakeOwnershipPrivilegeGuard {
    token: windows::Win32::Foundation::HANDLE,
    previous: windows::Win32::Security::TOKEN_PRIVILEGES,
    restore_needed: bool,
}

#[cfg(windows)]
impl SeTakeOwnershipPrivilegeGuard {
    /// 尝试为当前进程令牌启用 `SeTakeOwnershipPrivilege`，保存启用前状态供 `Drop` 复原。
    fn try_enable() -> Result<Self, InfraError> {
        use std::mem::size_of;
        use windows::Win32::{
            Foundation::{
                CloseHandle, ERROR_NOT_ALL_ASSIGNED, ERROR_SUCCESS, GetLastError, HANDLE, LUID,
                SetLastError,
            },
            Security::{
                AdjustTokenPrivileges, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
                TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
            },
            System::Threading::{GetCurrentProcess, OpenProcessToken},
        };
        use windows::core::PCWSTR;

        use super::to_wide_null;

        let mut token = HANDLE::default();
        // SAFETY: 打开当前进程令牌并由 `Self` 或提前返回分支显式关闭。
        unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            )
        }
        .map_err(|err| InfraError::PermissionDenied {
            action: "take_ownership_privilege",
            reason: format!("打开进程令牌失败：{err}"),
        })?;

        let priv_name = to_wide_null("SeTakeOwnershipPrivilege");
        let mut luid = LUID::default();
        // SAFETY: `priv_name` 为以 NUL 结尾的 UTF-16 特权名。
        if let Err(err) =
            unsafe { LookupPrivilegeValueW(PCWSTR::null(), PCWSTR(priv_name.as_ptr()), &mut luid) }
        {
            // SAFETY: 失败分支立即关闭令牌句柄，避免泄漏。
            let _ = unsafe { CloseHandle(token) };
            return Err(InfraError::SystemControl {
                action: "take_ownership_privilege",
                reason: format!("查询 SeTakeOwnershipPrivilege LUID 失败：{err}"),
            });
        }

        let mut desired = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            ..Default::default()
        };
        desired.Privileges[0].Luid = luid;
        desired.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;

        let mut previous = TOKEN_PRIVILEGES::default();
        let mut return_len = 0u32;
        // SAFETY: 先清零线程错误码，以便准确识别 `ERROR_NOT_ALL_ASSIGNED`。
        unsafe { SetLastError(ERROR_SUCCESS) };
        let adjust_res = unsafe {
            AdjustTokenPrivileges(
                token,
                false,
                Some(&desired),
                size_of::<TOKEN_PRIVILEGES>() as u32,
                Some(&mut previous),
                Some(&mut return_len),
            )
        };
        if let Err(err) = adjust_res {
            let _ = unsafe { CloseHandle(token) };
            return Err(InfraError::PermissionDenied {
                action: "take_ownership_privilege",
                reason: format!("启用 SeTakeOwnershipPrivilege 失败：{err}"),
            });
        }
        if unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED {
            let _ = unsafe { CloseHandle(token) };
            return Err(InfraError::PermissionDenied {
                action: "take_ownership_privilege",
                reason: "当前令牌未分配 SeTakeOwnershipPrivilege".to_owned(),
            });
        }

        Ok(Self {
            token,
            previous,
            restore_needed: previous.PrivilegeCount > 0,
        })
    }
}

#[cfg(windows)]
impl Drop for SeTakeOwnershipPrivilegeGuard {
    /// 将 `SeTakeOwnershipPrivilege` 恢复至启用前状态并释放令牌句柄。
    fn drop(&mut self) {
        if self.restore_needed && !self.token.is_invalid() {
            // SAFETY: `self.previous` 来自同一次 `AdjustTokenPrivileges` 返回的有效快照。
            let _ = unsafe {
                windows::Win32::Security::AdjustTokenPrivileges(
                    self.token,
                    false,
                    Some(&self.previous),
                    0,
                    None,
                    None,
                )
            };
        }
        if !self.token.is_invalid() {
            // SAFETY: 句柄由 `OpenProcessToken` 返回且仅关闭一次。
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.token) };
        }
    }
}

/// 将目录安全配置失败时的 Win32 错误码映射为面向排查的中文诊断文案。
#[cfg(windows)]
fn format_dir_security_win32_error(
    stage: &str,
    dir: &Path,
    status: windows::Win32::Foundation::WIN32_ERROR,
) -> String {
    use windows::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_INVALID_FUNCTION, ERROR_INVALID_OWNER, ERROR_NOT_SUPPORTED,
        ERROR_PRIVILEGE_NOT_HELD,
    };

    match status {
        ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED => format!(
            "{stage}目录 {} 失败（Win32={}）：目标路径可能位于非 NTFS 卷或不支持目录 ACL 的文件系统",
            dir.display(),
            status.0
        ),
        ERROR_ACCESS_DENIED => format!(
            "{stage}目录 {} 失败（Win32={}，拒绝访问）：可能存在目录权限/所有权异常或被安全软件拦截",
            dir.display(),
            status.0
        ),
        ERROR_INVALID_OWNER => format!(
            "{stage}目录 {} 失败（Win32={}，所有者无效）：目标所有者 SID 不能分配为当前目录所有者",
            dir.display(),
            status.0
        ),
        ERROR_PRIVILEGE_NOT_HELD => format!(
            "{stage}目录 {} 失败（Win32={}，缺少特权）：当前进程缺少接管目录所有者所需的 SeTakeOwnershipPrivilege",
            dir.display(),
            status.0
        ),
        _ => format!("{stage}目录 {} 失败（Win32={}）", dir.display(), status.0),
    }
}

/// 校验已存在的目录路径并非重解析点（符号链接/联接点）；尚不存在时放行。
#[cfg(windows)]
fn ensure_existing_dir_not_reparse(
    candidate: &Path,
    label: &str,
    action: &'static str,
) -> Result<(), InfraError> {
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
    };
    use windows::core::PCWSTR;

    use super::to_wide_null;

    let wide = to_wide_null(&candidate.to_string_lossy());
    // SAFETY: `wide` 为以 NUL 结尾的 UTF-16 路径。
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    if attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(InfraError::SystemControl {
            action,
            reason: format!(
                "检测到{label} {} 为重解析点（符号链接或联接），已拒绝修改安全描述符",
                candidate.display()
            ),
        });
    }
    Ok(())
}

/// 创建目录并以原生 Win32 安全 API 两步接管 Owner + 受保护 SDDL DACL，避免派生 `icacls.exe` 触发延迟或安全软件拦截。
///
/// 安全约束：
/// - `create_dir_all` 前先校验已存在的父目录与目标目录均非重解析点，创建后再次复核目标目录，
///   防止借由符号链接或目录联接篡改系统目录权限；
/// - 若 SDDL 包含显式 Owner（如 `O:BA`），严格分两步执行：先在 `SeTakeOwnershipPrivilegeGuard`
///   作用域内单独写入 `OWNER_SECURITY_INFORMATION` 并立即释放特权，再单独写入
///   `DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION`；严禁合并为单次调用以免
///   所有权尚未归属 `BA` 时被拒访。
#[cfg(windows)]
pub(crate) fn apply_sddl_dacl_to_directory_win(
    dir: &Path,
    sddl: &str,
    action: &'static str,
) -> Result<(), InfraError> {
    use windows::Win32::{
        Foundation::{ERROR_SUCCESS, GetLastError},
        Security::{
            ACL,
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
                SE_FILE_OBJECT, SetNamedSecurityInfoW,
            },
            DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
            OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            PSID,
        },
        Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
        },
    };
    use windows::core::{BOOL, PCWSTR, PWSTR};

    use super::to_wide_null;

    // 创建前先拦截已存在的重解析点父目录/目标目录。
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_existing_dir_not_reparse(parent, "父目录", action)?;
    }
    ensure_existing_dir_not_reparse(dir, "目录", action)?;

    std::fs::create_dir_all(dir).map_err(|err| InfraError::storage_io("创建目标目录", err))?;

    let mut dir_wide = to_wide_null(&dir.to_string_lossy());
    // SAFETY: `dir_wide` 为以 NUL 结尾的 UTF-16 路径。
    let attrs = unsafe { GetFileAttributesW(PCWSTR(dir_wide.as_ptr())) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        let code = unsafe { GetLastError() }.0;
        return Err(InfraError::SystemControl {
            action,
            reason: format!("读取目录 {} 属性失败（Win32={code}）", dir.display()),
        });
    }
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(InfraError::SystemControl {
            action,
            reason: format!(
                "检测到目录 {} 为重解析点（符号链接或联接），已拒绝修改 ACL",
                dir.display()
            ),
        });
    }

    let sddl_wide = to_wide_null(sddl);
    let mut raw_sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl_wide` 以 NUL 结尾，返回的安全描述符立即交给 RAII 守卫释放。
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_wide.as_ptr()),
            SDDL_REVISION_1,
            &mut raw_sd,
            None,
        )
    }
    .map_err(|err| {
        let last = unsafe { GetLastError() }.0;
        let code = extract_win32_error_code(&err, last);
        InfraError::SystemControl {
            action,
            reason: format!(
                "解析目录 {} 的安全描述符 SDDL 失败（Win32={code}）：{err}",
                dir.display()
            ),
        }
    })?;
    let sd_guard = OwnedSecurityDescriptor(raw_sd);

    let mut p_owner = PSID::default();
    let mut owner_defaulted = BOOL::default();
    // SAFETY: `sd_guard.0` 为有效自相对安全描述符，`p_owner` 指针寿命受 `sd_guard` 覆盖。
    unsafe { GetSecurityDescriptorOwner(sd_guard.0, &mut p_owner, &mut owner_defaulted) }.map_err(
        |err| {
            let last = unsafe { GetLastError() }.0;
            let code = extract_win32_error_code(&err, last);
            InfraError::SystemControl {
                action,
                reason: format!(
                    "提取目录 {} 的所有者 SID 失败（Win32={code}）：{err}",
                    dir.display()
                ),
            }
        },
    )?;

    let mut dacl_present = BOOL::default();
    let mut p_dacl: *mut ACL = std::ptr::null_mut();
    let mut dacl_defaulted = BOOL::default();
    // SAFETY: `sd_guard.0` 为有效自相对安全描述符，`p_dacl` 指针寿命受 `sd_guard` 覆盖。
    unsafe {
        GetSecurityDescriptorDacl(
            sd_guard.0,
            &mut dacl_present,
            &mut p_dacl,
            &mut dacl_defaulted,
        )
    }
    .map_err(|err| {
        let last = unsafe { GetLastError() }.0;
        let code = extract_win32_error_code(&err, last);
        InfraError::SystemControl {
            action,
            reason: format!(
                "提取目录 {} 的 DACL 失败（Win32={code}）：{err}",
                dir.display()
            ),
        }
    })?;
    if !dacl_present.as_bool() || p_dacl.is_null() {
        return Err(InfraError::SystemControl {
            action,
            reason: format!("目录 {} 的 SDDL 安全描述符不包含有效 DACL", dir.display()),
        });
    }

    // 第 1 步：若 SDDL 含显式 Owner，仅在短暂特权守卫内单独写入 `OWNER_SECURITY_INFORMATION`。
    if !p_owner.0.is_null() {
        let priv_guard = match SeTakeOwnershipPrivilegeGuard::try_enable() {
            Ok(guard) => Some(guard),
            Err(err) => {
                tracing::warn!(
                    path = %dir.display(),
                    %err,
                    "启用 SeTakeOwnershipPrivilege 失败，仍尝试直接接管目录所有者"
                );
                None
            }
        };
        // SAFETY: `dir_wide` 为可变 NUL 结尾路径缓冲，`p_owner` 在 `sd_guard` 存活期间有效。
        let owner_status = unsafe {
            SetNamedSecurityInfoW(
                PWSTR(dir_wide.as_mut_ptr()),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                Some(p_owner),
                None,
                None,
                None,
            )
        };
        // 立即释放特权守卫，确保后续逻辑及长驻服务不保留启用态 `SeTakeOwnershipPrivilege`。
        drop(priv_guard);
        if owner_status != ERROR_SUCCESS {
            return Err(InfraError::SystemControl {
                action,
                reason: format_dir_security_win32_error("接管所有者", dir, owner_status),
            });
        }
    }

    // 第 2 步：单独写入受保护 DACL，严禁与 Owner 合并为单次调用。
    // SAFETY: `dir_wide` 为可变 NUL 结尾路径缓冲，`p_dacl` 在 `sd_guard` 存活期间有效。
    let status = unsafe {
        SetNamedSecurityInfoW(
            PWSTR(dir_wide.as_mut_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(p_dacl),
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(InfraError::SystemControl {
            action,
            reason: format_dir_security_win32_error("配置 ACL", dir, status),
        });
    }
    Ok(())
}

/// 创建机器级系统服务数据目录并施加仅限 `SYSTEM` + `Administrators` 访问的 NTFS ACL（防止标准用户读取服务 Vault）。
///
/// 当目标符合标准 `nnDesk\host` 双层布局时，先以 `ELEVATED_DIAG_DIR_SDDL` 接管父目录 `nnDesk`
/// 所有权与受限读权限，避免目录被预创建或锁死时无法创建/写入 `host` 子目录。
#[cfg(windows)]
pub fn ensure_service_data_dir_acl(dir: &Path) -> Result<(), InfraError> {
    use crate::platform::win_driver_setup::{
        ELEVATED_DIAG_DIR_SDDL, SERVICE_DATA_DIR_SDDL, should_harden_service_parent_dir,
    };

    if should_harden_service_parent_dir(dir)
        && let Some(parent) = dir.parent()
    {
        apply_sddl_dacl_to_directory_win(parent, ELEVATED_DIAG_DIR_SDDL, "elevated_diag_dir_acl")?;
    }
    apply_sddl_dacl_to_directory_win(dir, SERVICE_DATA_DIR_SDDL, "service_dir_acl")
}

/// 非 Windows 平台按常规目录创建处理。
#[cfg(not(windows))]
pub fn ensure_service_data_dir_acl(dir: &Path) -> Result<(), InfraError> {
    std::fs::create_dir_all(dir).map_err(|err| InfraError::storage_io("创建系统服务数据目录", err))
}

/// 等待 Windows 服务退出过渡态的轮询步长（250ms）。
#[cfg(windows)]
const SERVICE_STOP_POLL_INTERVAL_MS: u64 = 250;

/// 等待 Windows 服务停止或退出 `STOP_PENDING` 的最大轮询次数（48 × 250ms = 12s）。
#[cfg(windows)]
const SERVICE_STOP_POLL_MAX_ATTEMPTS: usize = 48;

/// `CreateServiceW` 遇到 `ERROR_SERVICE_MARKED_FOR_DELETE` 时的最大退避重试次数（20 × 250ms = 5s）。
#[cfg(windows)]
const CREATE_SERVICE_DELETE_RETRY_LIMIT: usize = 20;

/// 幂等安装或更新 Windows 宿主服务、配置崩溃自动重启策略并立即启动至运行态（需要管理员权限）。
///
/// 关键稳健性处理：
/// - 打开 SCM 显式申请 `SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE`，确保既有服务更新与新建均具合法权限；
/// - `CreateServiceW` / `OpenServiceW` 取得的句柄在循环内立即由 `ScHandleGuard` 接管，避免 `ChangeServiceConfigW` 失败时句柄泄漏；
/// - `CreateServiceW` 若遇 `ERROR_SERVICE_MARKED_FOR_DELETE`（1072），最多退避 20 × 250ms 等待 SCM 清理；
/// - 若现有服务处于 `SERVICE_STOP_PENDING`，等待预算放宽至 12s（48 × 250ms），超时仍未退出停止态直接报错；
/// - `StartServiceW` 若遇 `ERROR_SERVICE_ALREADY_RUNNING`（1056），立即复查 SCM 真实状态：
///   若已运行则直接成功返回，若处于 `SERVICE_STOP_PENDING` 则等待停止后再重试启动，若已为 `SERVICE_STOPPED` 则单次重试启动再等待就绪。
#[cfg(windows)]
pub fn install_or_update_windows_service(config: &WindowsServiceConfig) -> Result<(), InfraError> {
    use std::time::{Duration, Instant};

    use windows::Win32::{
        Foundation::{
            ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_EXISTS, ERROR_SERVICE_MARKED_FOR_DELETE,
            GetLastError,
        },
        System::Services::{
            ChangeServiceConfig2W, ChangeServiceConfigW, CreateServiceW, OpenSCManagerW,
            OpenServiceW, QueryServiceStatus, SC_ACTION, SC_ACTION_RESTART, SC_MANAGER_CONNECT,
            SC_MANAGER_CREATE_SERVICE, SERVICE_ALL_ACCESS, SERVICE_AUTO_START,
            SERVICE_CHANGE_CONFIG, SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_ERROR_NORMAL,
            SERVICE_FAILURE_ACTIONSW, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START,
            SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STOP_PENDING, SERVICE_STOPPED,
            SERVICE_WIN32_OWN_PROCESS, StartServiceW,
        },
    };
    use windows::core::{PCWSTR, PWSTR};

    use super::{ScHandleGuard, to_wide_null};

    if !crate::platform::win_power_win32::is_current_process_elevated()? {
        return Err(InfraError::PermissionDenied {
            action: "install_service",
            reason: "安装或启动后台系统服务需要管理员权限（请确认 UAC 授权或以管理员身份运行）"
                .to_owned(),
        });
    }

    if let Some(root) = &config.config_root {
        ensure_service_data_dir_acl(root)?;
    }

    // 幂等启用 SoftwareSASGeneration（位 0），确保 Windows Server 锁屏下 SendSAS(FALSE) 可直接弹出密码框；
    // 若域组策略只读锁定则仅记录告警，不阻断系统服务安装本身。
    if let Err(err) = crate::platform::win_power_win32::ensure_software_sas_generation_enabled() {
        tracing::warn!(
            %err,
            "安装 Windows 服务时自动启用 SoftwareSASGeneration 策略失败，锁屏 Ctrl+Alt+Del 可能受组策略限制"
        );
    }

    let cmd_line = config.build_service_command_line()?;
    let service_name_w = to_wide_null(&config.service_name);
    let display_name_w = to_wide_null(&config.display_name);
    let cmd_line_w = to_wide_null(&cmd_line);

    // SAFETY: 显式申请 `SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE` 打开本机 SCM（需要管理员权限），立即交由 RAII 守卫释放。
    let scm = unsafe {
        OpenSCManagerW(
            PCWSTR::null(),
            PCWSTR::null(),
            SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE,
        )
    }
    .map_err(|err| {
        let last = unsafe { GetLastError() }.0;
        let code = extract_win32_error_code(&err, last);
        InfraError::InvalidInput {
            field: "scm",
            reason: format_service_win32_error(
                "打开 SCM 管理",
                &config.service_name,
                code,
                &err.to_string(),
            ),
        }
    })?;
    let _scm_guard = ScHandleGuard(scm);

    let mut marked_delete_retries = 0usize;
    let service = loop {
        // SAFETY: 所有宽字符串均以 NUL 结尾且在调用期间存活；返回的句柄立即交由 `ScHandleGuard` 释放。
        match unsafe {
            CreateServiceW(
                scm,
                PCWSTR(service_name_w.as_ptr()),
                PCWSTR(display_name_w.as_ptr()),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                PCWSTR(cmd_line_w.as_ptr()),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
            )
        } {
            Ok(handle) => break ScHandleGuard(handle),
            Err(err) => {
                let last = unsafe { GetLastError() };
                if (err.code() == ERROR_SERVICE_MARKED_FOR_DELETE.to_hresult()
                    || last == ERROR_SERVICE_MARKED_FOR_DELETE)
                    && marked_delete_retries < CREATE_SERVICE_DELETE_RETRY_LIMIT
                {
                    marked_delete_retries += 1;
                    std::thread::sleep(Duration::from_millis(SERVICE_STOP_POLL_INTERVAL_MS));
                    continue;
                }
                if err.code() == ERROR_SERVICE_EXISTS.to_hresult() || last == ERROR_SERVICE_EXISTS {
                    // 已存在同名服务：按最小必需权限打开并立即交由 `ScHandleGuard` 包装，防止配置更新失败时泄漏句柄。
                    let existing = ScHandleGuard(
                        unsafe {
                            OpenServiceW(
                                scm,
                                PCWSTR(service_name_w.as_ptr()),
                                SERVICE_QUERY_STATUS | SERVICE_CHANGE_CONFIG | SERVICE_START,
                            )
                        }
                        .map_err(|open_err| {
                            let open_last = unsafe { GetLastError() }.0;
                            let code = extract_win32_error_code(&open_err, open_last);
                            InfraError::InvalidInput {
                                field: "service",
                                reason: format_service_win32_error(
                                    "打开既有",
                                    &config.service_name,
                                    code,
                                    &open_err.to_string(),
                                ),
                            }
                        })?,
                    );
                    // SAFETY: 所有宽字符串均以 NUL 结尾且在调用期间存活。
                    unsafe {
                        ChangeServiceConfigW(
                            existing.0,
                            SERVICE_WIN32_OWN_PROCESS,
                            SERVICE_AUTO_START,
                            SERVICE_ERROR_NORMAL,
                            PCWSTR(cmd_line_w.as_ptr()),
                            PCWSTR::null(),
                            None,
                            PCWSTR::null(),
                            PCWSTR::null(),
                            PCWSTR::null(),
                            PCWSTR(display_name_w.as_ptr()),
                        )
                    }
                    .map_err(|cfg_err| {
                        let cfg_last = unsafe { GetLastError() }.0;
                        let code = extract_win32_error_code(&cfg_err, cfg_last);
                        InfraError::InvalidInput {
                            field: "service",
                            reason: format_service_win32_error(
                                "更新启动配置",
                                &config.service_name,
                                code,
                                &cfg_err.to_string(),
                            ),
                        }
                    })?;
                    break existing;
                }
                let code = extract_win32_error_code(&err, last.0);
                return Err(InfraError::InvalidInput {
                    field: "service",
                    reason: format_service_win32_error(
                        "注册",
                        &config.service_name,
                        code,
                        &err.to_string(),
                    ),
                });
            }
        }
    };

    // 配置 SCM 崩溃自愈恢复策略：1/2/后续异常退出分别延迟 5s 自动拉起，1 天无崩溃复位计数。
    let mut actions = [
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 5_000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 5_000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 10_000,
        },
    ];
    let failure_actions = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 86_400,
        lpRebootMsg: PWSTR::null(),
        lpCommand: PWSTR::null(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    // SAFETY: `failure_actions` 与 `actions` 栈上存活，长度与指针精确匹配。
    let _ = unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            Some((&failure_actions as *const SERVICE_FAILURE_ACTIONSW).cast()),
        )
    };

    // 若服务恰处于 STOP_PENDING，有界等待至多 12s（48 × 250ms）待其退出停止过渡态后再启动；
    // 若等待结束后仍停留在 STOP_PENDING，则直接返回超时错误，避免盲目调 StartServiceW。
    let mut last_stop_poll_state = None;
    for _ in 0..SERVICE_STOP_POLL_MAX_ATTEMPTS {
        let mut status = SERVICE_STATUS::default();
        if unsafe { QueryServiceStatus(service.0, &mut status) }.is_err() {
            last_stop_poll_state = None;
            break;
        }
        last_stop_poll_state = Some(status.dwCurrentState);
        if status.dwCurrentState == SERVICE_RUNNING {
            return Ok(());
        }
        if status.dwCurrentState != SERVICE_STOP_PENDING {
            break;
        }
        std::thread::sleep(Duration::from_millis(SERVICE_STOP_POLL_INTERVAL_MS));
    }
    if last_stop_poll_state == Some(SERVICE_STOP_PENDING) {
        let mut status = SERVICE_STATUS::default();
        if unsafe { QueryServiceStatus(service.0, &mut status) }.is_ok() {
            if status.dwCurrentState == SERVICE_RUNNING {
                return Ok(());
            }
            if status.dwCurrentState == SERVICE_STOP_PENDING {
                return Err(InfraError::InvalidInput {
                    field: "service_start",
                    reason: "Windows 服务正在停止中，超时未完成停机，请稍后重试".to_owned(),
                });
            }
        }
    }

    // SAFETY: 无额外启动参数；若服务返回 1056（ERROR_SERVICE_ALREADY_RUNNING），
    // 立即查询 SCM 真实状态区分「已在运行」「正在停止过渡」与「刚停止退出」竞态窗口。
    if let Err(err) = unsafe { StartServiceW(service.0, None) } {
        let last = unsafe { GetLastError() };
        if err.code() == ERROR_SERVICE_ALREADY_RUNNING.to_hresult()
            || last == ERROR_SERVICE_ALREADY_RUNNING
        {
            let mut status = SERVICE_STATUS::default();
            if unsafe { QueryServiceStatus(service.0, &mut status) }.is_ok() {
                if status.dwCurrentState == SERVICE_RUNNING {
                    return Ok(());
                }
                let should_retry_start = match status.dwCurrentState {
                    SERVICE_STOP_PENDING => {
                        if !wait_service_stopped_bounded(service.0) {
                            return Err(InfraError::InvalidInput {
                                field: "service_start",
                                reason: "Windows 服务正在停止中，超时未完成停机，请稍后重试"
                                    .to_owned(),
                            });
                        }
                        true
                    }
                    SERVICE_STOPPED => true,
                    _ => false,
                };
                if should_retry_start
                    && let Err(retry_err) = unsafe { StartServiceW(service.0, None) }
                {
                    let retry_last = unsafe { GetLastError() };
                    if retry_err.code() != ERROR_SERVICE_ALREADY_RUNNING.to_hresult()
                        && retry_last != ERROR_SERVICE_ALREADY_RUNNING
                    {
                        let code = extract_win32_error_code(&retry_err, retry_last.0);
                        return Err(InfraError::InvalidInput {
                            field: "service_start",
                            reason: format_service_win32_error(
                                "重试启动",
                                &config.service_name,
                                code,
                                &retry_err.to_string(),
                            ),
                        });
                    }
                }
            }
        } else {
            let code = extract_win32_error_code(&err, last.0);
            return Err(InfraError::InvalidInput {
                field: "service_start",
                reason: format_service_win32_error(
                    "启动",
                    &config.service_name,
                    code,
                    &err.to_string(),
                ),
            });
        }
    }

    // 有界等待至多 20s 确认服务进入 `SERVICE_RUNNING`；若服务带错停止、启动后退回停止态或连续多拍滞留停止态则立即返回诊断错误。
    let start_deadline = Instant::now() + SERVICE_START_WAIT_TIMEOUT;
    let mut saw_start_pending = false;
    let mut consecutive_stopped_polls = 0usize;
    let mut last_state = SERVICE_STOPPED;
    while Instant::now() < start_deadline {
        let mut status = SERVICE_STATUS::default();
        if unsafe { QueryServiceStatus(service.0, &mut status) }.is_ok() {
            last_state = status.dwCurrentState;
            match status.dwCurrentState {
                SERVICE_START_PENDING => {
                    saw_start_pending = true;
                    consecutive_stopped_polls = 0;
                }
                SERVICE_STOPPED => {
                    consecutive_stopped_polls += 1;
                }
                _ => {
                    consecutive_stopped_polls = 0;
                }
            }
            match classify_service_start_poll(
                &config.service_name,
                status.dwCurrentState.0,
                status.dwWin32ExitCode,
                status.dwServiceSpecificExitCode,
                saw_start_pending,
                consecutive_stopped_polls,
            ) {
                ServiceStartPollOutcome::Running => return Ok(()),
                ServiceStartPollOutcome::Failed { reason } => {
                    return Err(InfraError::InvalidInput {
                        field: "service_start",
                        reason,
                    });
                }
                ServiceStartPollOutcome::Pending => {}
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Err(InfraError::InvalidInput {
        field: "service_start",
        reason: format!(
            "等待 Windows 服务 {} 进入运行态超时（20s，最后状态码：{:?}）",
            config.service_name, last_state
        ),
    })
}

/// 非 Windows 平台对 SCM 安装/更新返回明确未支持提示。
#[cfg(not(windows))]
pub fn install_or_update_windows_service(config: &WindowsServiceConfig) -> Result<(), InfraError> {
    let _ = config.build_service_command_line()?;
    Err(InfraError::invalid_input(
        "platform",
        "当前平台非 Windows，不支持 SCM 服务安装",
    ))
}

/// 在卸载服务前轮询等待服务到达 `SERVICE_STOPPED`（上限 12 秒，48 × 250ms），
/// 确认停止返回 `true`，超时或无法查询返回 `false`，防止立刻删除触发挂起标记阻断重装。
#[cfg(windows)]
pub(super) fn wait_service_stopped_bounded(
    service: windows::Win32::System::Services::SC_HANDLE,
) -> bool {
    use std::time::Duration;
    use windows::Win32::System::Services::{QueryServiceStatus, SERVICE_STATUS, SERVICE_STOPPED};

    for _ in 0..SERVICE_STOP_POLL_MAX_ATTEMPTS {
        let mut status = SERVICE_STATUS::default();
        if unsafe { QueryServiceStatus(service, &mut status) }.is_ok()
            && status.dwCurrentState == SERVICE_STOPPED
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(SERVICE_STOP_POLL_INTERVAL_MS));
    }
    let mut status = SERVICE_STATUS::default();
    unsafe { QueryServiceStatus(service, &mut status) }.is_ok()
        && status.dwCurrentState == SERVICE_STOPPED
}
