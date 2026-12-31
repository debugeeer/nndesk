//! Windows 管理员 Inno Setup 自更新 UAC 提权协调脚本生成、后台执行与单次失败回显消费。
//!
//! 根因治本说明：
//! - **PS 5.1 UAC 取消（1223）精准捕获**：Windows PowerShell 5.1 的 `Start-Process` 会在内部吞掉
//!   `Win32Exception` 的 `InnerException`，导致真实环境永远无法识别 `NativeErrorCode == 1223`；
//!   因此改用 `[System.Diagnostics.ProcessStartInfo]` + `[System.Diagnostics.Process]::Start($psi)`（`$psi.UseShellExecute = $true; $psi.Verb = 'runas'`），
//!   并沿完整 `InnerException` 链提取 `Win32Exception`；
//! - **彻底杜绝路径解析崩溃与脚本注入**：所有路径均在 Rust 侧进行 UTF-8 Base64 编码，脚本内通过
//!   `Decode-Utf8Base64` 还原，天然免疫单引号 `'`、PS 5.1 识别为定界符的 Unicode 弯引号（`‘`/`’`/`‚`/`‛`）、`$`、空格与中文；
//! - **杜绝旧每用户安装目录被锁**：协调 `powershell.exe` 显式设置 `.current_dir(updates_root)` 且重启客户端时传 `-WorkingDirectory`。
//!
//! @author kongweiguang

#[cfg(windows)]
use std::path::PathBuf;
use std::{fs, path::Path};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};

use crate::updater::install::WINDOWS_INNO_UNINSTALL_SUBKEY;
#[cfg(windows)]
use crate::{
    error::InfraError,
    platform::win_elevation::{
        WindowsProcessElevationState, current_process_elevation_state, launch_via_explorer_shell,
        resolve_windows_powershell_exe,
    },
};

/// Windows 升级协调脚本在 UAC 取消或安装器异常退出时写出的单次失败提示文件名。
pub const LAST_UPDATE_ERROR_FILE_NAME: &str = "last-update-error.txt";

/// Windows 安装日志最大回读字节数（256 KiB），避免异常膨胀日志文件拖慢启动。
const MAX_INSTALL_LOG_READ_BYTES: u64 = 256 * 1024;
/// Inno Setup 安装日志失败摘要字符上限（按 Unicode 字符边界截断）。
const MAX_INSTALL_LOG_DETAIL_CHARS: usize = 240;
/// 通用安装器非零退出提示前缀；仅对此类笼统提示附加 `last-install.log` 的具体诊断。
const GENERIC_INSTALL_ABORT_PREFIX: &str = "升级安装程序未完成（退出码 ";

/// 读取并一次性消费（删除）上一次自更新留下的失败提示文本（如 UAC 被取消或安装器非零退出码）。
///
/// 设计原因、约束与取舍：
/// - 跳过符号链接与 >64 KiB 异常文件，剥离 PowerShell 5.1 UTF-8 BOM（`\u{FEFF}`），读取一次后删除防重复提示；
/// - 若提示仅为笼统的「升级安装程序未完成（退出码 N）」，则只读解析同目录 `last-install.log` 透出真实原因，
///   且保留 `last-install.log` 原文件便于人工排查。
pub fn take_last_update_failure_notice(updates_root: &Path) -> Option<String> {
    let notice_path = updates_root.join(LAST_UPDATE_ERROR_FILE_NAME);
    let meta = fs::symlink_metadata(&notice_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    if meta.len() > 64 * 1024 {
        let _ = fs::remove_file(&notice_path);
        return None;
    }
    let raw = fs::read_to_string(&notice_path).ok();
    let _ = fs::remove_file(&notice_path);
    let cleaned = raw.as_deref()?.trim_start_matches('\u{feff}').trim();
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.starts_with(GENERIC_INSTALL_ABORT_PREFIX)
        && let Some(detail) =
            read_inno_install_log_failure_detail(&updates_root.join("last-install.log"))
    {
        return Some(format!("{cleaned}：{detail}"));
    }
    Some(cleaned.to_owned())
}

/// 读取 `last-install.log` 并提取 Inno Setup 失败原因（跳过符号链接与超大文件，绝不删除原日志）。
fn read_inno_install_log_failure_detail(log_path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(log_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_INSTALL_LOG_READ_BYTES {
        return None;
    }
    let bytes = fs::read(log_path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    extract_inno_install_log_failure_detail(&text)
}

/// 纯函数：从 Inno Setup `/LOG` 文本中提取面向用户的失败诊断摘要。
///
/// 解析优先级：
/// 1. 最后一个被静默吞掉或显式弹出的 MessageBox 正文（如缺少管理员权限），避免前序非致命提示掩盖真实中止原因；
/// 2. 最后一条 `Exception message:` / `Installation process failed` / `Aborting installation` 明确异常行。
///
/// 刻意忽略孤立的 `Got EAbort exception.`，避免掩盖上游真正原因或破坏既有测试契约。
pub fn extract_inno_install_log_failure_detail(log_content: &str) -> Option<String> {
    let lines: Vec<&str> = log_content.trim_start_matches('\u{feff}').lines().collect();
    let mut last_msgbox_detail: Option<String> = None;
    let mut last_exception_detail: Option<String> = None;

    for (idx, line) in lines.iter().enumerate() {
        let is_msgbox = (line.contains("Defaulting to ")
            && line.contains("for suppressed message box"))
            || line.contains("Message box (");
        if is_msgbox {
            let mut msg_parts = Vec::new();
            for cont in &lines[idx + 1..] {
                let trimmed = cont.trim();
                if trimmed.is_empty() {
                    if !msg_parts.is_empty() {
                        break;
                    }
                    continue;
                }
                let starts_with_ws = cont.starts_with([' ', '\t']);
                if !starts_with_ws || is_inno_timestamp_line(cont) {
                    break;
                }
                msg_parts.push(trimmed);
            }
            if !msg_parts.is_empty() {
                let joined = msg_parts.join(" ");
                let detail = if joined.to_ascii_lowercase().contains(
                    "you must be logged in as an administrator when installing this program",
                ) {
                    "安装程序未获得管理员权限，请彻底退出 nnDesk 后从开始菜单或桌面重新打开再重试更新"
                        .to_owned()
                } else {
                    truncate_chars(&joined, MAX_INSTALL_LOG_DETAIL_CHARS)
                };
                last_msgbox_detail = Some(detail);
            }
            continue;
        }

        for marker in [
            "Exception message:",
            "Installation process failed",
            "Aborting installation",
        ] {
            if let Some(pos) = line.find(marker) {
                let tail = line[pos..].trim();
                if !tail.is_empty() {
                    last_exception_detail =
                        Some(truncate_chars(tail, MAX_INSTALL_LOG_DETAIL_CHARS));
                    break;
                }
            }
        }
    }

    last_msgbox_detail.or(last_exception_detail)
}

/// 判断一行是否以 Inno Setup 日志时间戳（`YYYY-MM-DD HH:MM:SS.`）开头。
fn is_inno_timestamp_line(line: &str) -> bool {
    let b = line.as_bytes();
    if b.len() < 20 {
        return false;
    }
    b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
        && b[10] == b' '
        && b[11..13].iter().all(u8::is_ascii_digit)
        && b[13] == b':'
        && b[14..16].iter().all(u8::is_ascii_digit)
        && b[16] == b':'
        && b[17..19].iter().all(u8::is_ascii_digit)
        && b[19] == b'.'
}

/// 按 Unicode 字符边界安全截断文本，避免在多字节 UTF-8 字符中间切开。
fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        text.chars().take(max_chars).collect()
    }
}

/// Windows 平台写出并拉起后台非提权 PowerShell 协调脚本，待当前进程退出后以 `runas` 提权执行 Inno 安装程序，
/// 并在升级完成后由协调脚本自身以原普通用户令牌重启新版 `nnDesk.exe`。
///
/// 令牌逃逸策略：
/// - `StandardUnelevated`：直接拉起隐藏协调脚本，零额外开销；
/// - `RestrictedElevatedToken`：必须经 Explorer 桌面外壳 COM 切回干净非提权令牌启动并等待启动确认文件，
///   严禁回退直接拉起（否则 `runas` 会再次被系统跳过导致死循环失败）；
/// - `RealAdmin`：优先经 Explorer 桌面外壳启动以使升级后重启的 GUI 恢复普通用户权级（防 UIPI 破坏拖放），
///   无桌面外壳（如 CI 无头环境）时安全回退直启。
#[cfg(windows)]
pub(in crate::updater) fn spawn_windows_installer_helper(
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    target_install_dir: Option<&Path>,
    updates_root: &Path,
) -> Result<(), InfraError> {
    let target_pid = std::process::id();
    let elevation_state = match current_process_elevation_state() {
        Ok(state) => state,
        Err(err) => {
            tracing::warn!("查询当前进程真实管理员权级失败，回退常规协调启动路径：{err}");
            WindowsProcessElevationState::StandardUnelevated
        }
    };

    match elevation_state {
        WindowsProcessElevationState::StandardUnelevated => spawn_windows_installer_helper_for_pid(
            target_pid,
            installer_path,
            staging_dir,
            current_exe,
            target_install_dir,
            updates_root,
        )
        .map(|_| ()),
        WindowsProcessElevationState::RestrictedElevatedToken => {
            try_spawn_windows_installer_via_explorer(
                target_pid,
                installer_path,
                staging_dir,
                current_exe,
                target_install_dir,
                updates_root,
            )
            .map_err(|err| {
                tracing::warn!(
                    "受限降权令牌下通过 Explorer 桌面外壳启动更新协调脚本失败：{err}"
                );
                InfraError::Update {
                    reason: "当前应用运行在受限权限环境中，无法直接唤起管理员安装程序；请彻底退出 nnDesk 后从开始菜单或桌面重新打开再试，或前往发布页手动安装".to_owned(),
                }
            })
        }
        WindowsProcessElevationState::RealAdmin => {
            if let Err(err) = try_spawn_windows_installer_via_explorer(
                target_pid,
                installer_path,
                staging_dir,
                current_exe,
                target_install_dir,
                updates_root,
            ) {
                tracing::warn!(
                    "管理员态通过 Explorer 桌面外壳启动更新协调脚本失败，回退直启：{err}"
                );
                return spawn_windows_installer_helper_for_pid(
                    target_pid,
                    installer_path,
                    staging_dir,
                    current_exe,
                    target_install_dir,
                    updates_root,
                )
                .map(|_| ());
            }
            Ok(())
        }
    }
}

/// 生成带启动确认与超时取消守卫的升级协调脚本并经 Explorer 桌面外壳启动。
#[cfg(windows)]
fn try_spawn_windows_installer_via_explorer(
    target_pid: u32,
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    target_install_dir: Option<&Path>,
    updates_root: &Path,
) -> Result<(), InfraError> {
    let install_log_path = updates_root.join("last-install.log");
    let ack_path = updates_root
        .join("apply")
        .join(format!("ack-{target_pid}-{}.txt", uuid::Uuid::new_v4()));
    let script = render_windows_installer_script_with_ack(
        target_pid,
        installer_path,
        staging_dir,
        current_exe,
        target_install_dir,
        Some(&install_log_path),
        Some(&ack_path),
    );
    spawn_windows_powershell_via_explorer_with_ack(updates_root, target_pid, &script, &ack_path)
}

/// 按指定待退出 `target_pid` 生成升级协调脚本并以隐藏控制台拉起 `powershell.exe`。
#[cfg(windows)]
pub fn spawn_windows_installer_helper_for_pid(
    target_pid: u32,
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    target_install_dir: Option<&Path>,
    updates_root: &Path,
) -> Result<std::process::Child, InfraError> {
    let install_log_path = updates_root.join("last-install.log");
    let script = render_windows_installer_script(
        target_pid,
        installer_path,
        staging_dir,
        current_exe,
        target_install_dir,
        Some(&install_log_path),
    );
    spawn_windows_powershell_apply_script(updates_root, target_pid, &script)
}

/// 在 `updates_root/apply/` 下写出带 UTF-8 BOM 的 `.ps1` 协调脚本并返回其路径。
#[cfg(windows)]
fn write_windows_powershell_apply_script(
    updates_root: &Path,
    target_pid: u32,
    script: &str,
) -> Result<PathBuf, InfraError> {
    use uuid::Uuid;

    const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

    let apply_dir = updates_root.join("apply");
    fs::create_dir_all(&apply_dir)
        .map_err(|error| InfraError::storage_io("create_update_apply_dir", error))?;
    let script_path = apply_dir.join(format!(
        "apply-installer-{target_pid}-{}.ps1",
        Uuid::new_v4()
    ));

    let mut script_bytes = Vec::with_capacity(UTF8_BOM.len() + script.len());
    script_bytes.extend_from_slice(UTF8_BOM);
    script_bytes.extend_from_slice(script.as_bytes());
    fs::write(&script_path, &script_bytes)
        .map_err(|error| InfraError::storage_io("write_windows_installer_script", error))?;
    Ok(script_path)
}

/// 在 `updates_root/apply/` 下写出带 UTF-8 BOM 的 `.ps1` 脚本并以 `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP`
/// 启动隐藏 `powershell.exe`；显式将子进程工作目录切至 `updates_root` 避免锁死待清理的旧安装目录。
#[cfg(windows)]
pub fn spawn_windows_powershell_apply_script(
    updates_root: &Path,
    target_pid: u32,
    script: &str,
) -> Result<std::process::Child, InfraError> {
    use std::{
        os::windows::process::CommandExt,
        process::{Command, Stdio},
    };

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    let script_path = write_windows_powershell_apply_script(updates_root, target_pid, script)?;

    Command::new(resolve_windows_powershell_exe())
        .current_dir(updates_root)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .map_err(|error| InfraError::Update {
            reason: format!("启动 Windows 安装升级协调进程失败：{error}"),
        })
}

/// 经由 Explorer 桌面外壳代理启动隐藏协调脚本，并等待脚本首行写出启动确认标记后才允许主进程退出。
///
/// 设计约束：`IShellDispatch2::ShellExecute` 为异步投递且不返回子进程句柄，通过 12 秒启动确认握手
/// 兼容 PowerShell 5.1 冷启动与安全软件扫描；超时时会先落盘同级 `.cancel` 取消哨兵再清理脚本，
/// 杜绝晚到的协调实例在 `nnDesk` 未退出时误触发安装或删除暂存目录。
#[cfg(windows)]
fn spawn_windows_powershell_via_explorer_with_ack(
    updates_root: &Path,
    target_pid: u32,
    script: &str,
    startup_ack_path: &Path,
) -> Result<(), InfraError> {
    use std::time::{Duration, Instant};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    const ACK_WAIT_TIMEOUT: Duration = Duration::from_secs(12);
    const ACK_POLL_INTERVAL: Duration = Duration::from_millis(50);

    let cancel_path = startup_ack_path.with_extension("cancel");
    let script_path = write_windows_powershell_apply_script(updates_root, target_pid, script)?;
    let _ = fs::remove_file(startup_ack_path);
    let _ = fs::remove_file(&cancel_path);

    let script_arg = crate::platform::win_session::quote_windows_command_arg(
        &script_path.to_string_lossy(),
        true,
    )
    .map_err(|err| {
        let _ = fs::remove_file(&script_path);
        InfraError::Update {
            reason: format!("构造协调脚本参数失败：{err}"),
        }
    })?;
    let ps_exe = resolve_windows_powershell_exe();
    let ps_args = format!(
        "-NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File {script_arg}"
    );

    if let Err(err) =
        launch_via_explorer_shell(&ps_exe, &ps_args, Some(updates_root), "open", SW_HIDE.0)
    {
        let _ = fs::remove_file(&script_path);
        let _ = fs::remove_file(startup_ack_path);
        let _ = fs::remove_file(&cancel_path);
        return Err(InfraError::Update {
            reason: format!("通过 Explorer 桌面外壳启动更新协调脚本失败：{err}"),
        });
    }

    let deadline = Instant::now() + ACK_WAIT_TIMEOUT;
    while Instant::now() < deadline {
        if startup_ack_path.is_file() {
            return Ok(());
        }
        std::thread::sleep(ACK_POLL_INTERVAL);
    }

    // 先写入取消哨兵再删除脚本，确保已加载到内存但尚未写出确认标记的晚到 PS 进程安全中止。
    let _ = fs::write(&cancel_path, b"canceled");
    let _ = fs::remove_file(&script_path);
    let _ = fs::remove_file(startup_ack_path);
    Err(InfraError::Update {
        reason: "等待 Explorer 代理启动的更新协调脚本就绪超时（12 秒）".to_owned(),
    })
}

/// 生成 Windows 管理员 Inno Setup 提权升级协调 PowerShell 脚本（纯函数，便于跨平台单测校验参数与状态流转）。
///
/// 设计原因、约束与取舍：
/// - 使用 `[System.Diagnostics.ProcessStartInfo]`（`UseShellExecute = $true` + `Verb = 'runas'`）直接由系统 `appinfo`
///   唤起真实 UAC 并保留完整 `Win32Exception(1223)` 异常链，彻底移除 `/RELAUNCH`；
/// - `$exitCode -eq 0` 时由本非提权脚本按 4 级优先级定位并以原普通用户令牌及对应工作目录重启客户端；
/// - UAC 被取消（Win32 `1223`）或 `$exitCode -ne 0` 时写出 `last-update-error.txt` 并拉起 `$fallbackExe`；
/// - `try { ... } finally { ... }` 保证无论中途何种异常都能回收暂存目录与协调脚本自身。
pub fn render_windows_installer_script(
    target_pid: u32,
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    target_install_dir: Option<&Path>,
    install_log_path: Option<&Path>,
) -> String {
    render_windows_installer_script_with_ack(
        target_pid,
        installer_path,
        staging_dir,
        current_exe,
        target_install_dir,
        install_log_path,
        None,
    )
}

/// 生成带可选启动确认握手标记的 Windows 提权升级协调 PowerShell 脚本。
///
/// 当通过 Explorer COM 异步启动时传入 `startup_ack_path`，脚本在定义完解码函数后立即落盘确认标记，
/// 并在 `finally` 中一并清理该标记文件，确保无残留且避免主进程盲目退出。
pub fn render_windows_installer_script_with_ack(
    target_pid: u32,
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    target_install_dir: Option<&Path>,
    install_log_path: Option<&Path>,
    startup_ack_path: Option<&Path>,
) -> String {
    let setup_exe_b64 = encode_utf8_b64(&installer_path.to_string_lossy());
    let staging_b64 = encode_utf8_b64(&staging_dir.to_string_lossy());
    let fallback_exe_b64 = encode_utf8_b64(&current_exe.to_string_lossy());
    let uninstall_reg_b64 = encode_utf8_b64(&format!(r"HKLM:\{WINDOWS_INNO_UNINSTALL_SUBKEY}"));

    let (startup_ack_write, startup_cancel_check, staging_cleanup, startup_ack_cleanup) =
        if let Some(ack_path) = startup_ack_path {
            let cancel_path = ack_path.with_extension("cancel");
            let ack_b64 = encode_utf8_b64(&ack_path.to_string_lossy());
            let cancel_b64 = encode_utf8_b64(&cancel_path.to_string_lossy());
            (
                format!(
                    "$startupAckFile = Decode-Utf8Base64 '{ack_b64}'\n$startupCancelFile = Decode-Utf8Base64 '{cancel_b64}'\n$abortedByCancel = $false\nif (Test-Path -LiteralPath $startupCancelFile -ErrorAction SilentlyContinue) {{ $abortedByCancel = $true; Remove-Item -LiteralPath $startupCancelFile, $PSCommandPath -Force -ErrorAction SilentlyContinue; return }}\nSet-Content -LiteralPath $startupAckFile -Value 'started' -Encoding UTF8 -ErrorAction SilentlyContinue\n"
                ),
                "if (Test-Path -LiteralPath $startupCancelFile -ErrorAction SilentlyContinue) { $abortedByCancel = $true; return }\n    ",
                "if (-not $abortedByCancel) { Remove-Item -LiteralPath $stagingDir -Recurse -Force -ErrorAction SilentlyContinue }",
                "    Remove-Item -LiteralPath $startupAckFile, $startupCancelFile -Force -ErrorAction SilentlyContinue\n",
            )
        } else {
            (
                String::new(),
                "",
                "Remove-Item -LiteralPath $stagingDir -Recurse -Force -ErrorAction SilentlyContinue",
                "",
            )
        };

    let mut arg_parts = vec![
        "    '/SILENT'".to_owned(),
        "    '/SUPPRESSMSGBOXES'".to_owned(),
        "    '/NORESTART'".to_owned(),
        "    '/SP-'".to_owned(),
        "    '/CLOSEAPPLICATIONS'".to_owned(),
    ];
    let install_dir_b64 = if let Some(install_dir) = target_install_dir {
        let normalized = normalize_windows_dir_for_inno(install_dir);
        let dir_arg = format_inno_quoted_switch("/DIR", &normalized);
        arg_parts.push(format!(
            "    (Decode-Utf8Base64 '{}')",
            encode_utf8_b64(&dir_arg)
        ));
        encode_utf8_b64(&normalized)
    } else {
        String::new()
    };

    let mut extra_vars = String::new();
    let (pre_log_cleanup, post_success_cleanup, post_failure_logging) = if let Some(log_path) =
        install_log_path
    {
        let log_str = log_path.to_string_lossy();
        let err_file = log_path
            .parent()
            .unwrap_or(Path::new("."))
            .join(LAST_UPDATE_ERROR_FILE_NAME);
        let log_b64 = encode_utf8_b64(&log_str);
        let err_b64 = encode_utf8_b64(&err_file.to_string_lossy());
        extra_vars.push_str(&format!(
            "$installLog = Decode-Utf8Base64 '{log_b64}'\n$updateErrorFile = Decode-Utf8Base64 '{err_b64}'\n"
        ));
        let log_arg = format_inno_quoted_switch("/LOG", &log_str);
        arg_parts.push(format!(
            "    (Decode-Utf8Base64 '{}')",
            encode_utf8_b64(&log_arg)
        ));
        (
            "Remove-Item -LiteralPath $installLog, $updateErrorFile -Force -ErrorAction SilentlyContinue\n",
            "        Remove-Item -LiteralPath $installLog, $updateErrorFile -Force -ErrorAction SilentlyContinue\n",
            "        if (-not (Test-Path -LiteralPath $installLog -ErrorAction SilentlyContinue)) { Set-Content -LiteralPath $installLog -Value \"Installer exited with code $exitCode ($failureReason)\" -Encoding UTF8 -ErrorAction SilentlyContinue }\n        Set-Content -LiteralPath $updateErrorFile -Value $failureReason -Encoding UTF8 -ErrorAction SilentlyContinue\n",
        )
    } else {
        ("", "", "")
    };
    let arg_array_body = arg_parts.join(",\n");
    let install_dir_expr = if install_dir_b64.is_empty() {
        "''".to_owned()
    } else {
        format!("Decode-Utf8Base64 '{install_dir_b64}'")
    };

    format!(
        r#"$ErrorActionPreference = 'Stop'
function Decode-Utf8Base64 {{
    param([string]$Encoded)
    if ([string]::IsNullOrEmpty($Encoded)) {{ return '' }}
    return [System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String($Encoded))
}}
{startup_ack_write}if (-not (Get-Command Invoke-NnDeskElevatedSetup -ErrorAction SilentlyContinue)) {{
    function Invoke-NnDeskElevatedSetup {{
        param([string]$FilePath, [string]$Arguments)
        $psi = New-Object System.Diagnostics.ProcessStartInfo
        $psi.FileName = $FilePath
        $psi.Arguments = $Arguments
        $psi.UseShellExecute = $true
        $psi.Verb = 'runas'
        $proc = [System.Diagnostics.Process]::Start($psi)
        if ($null -eq $proc) {{ return 1 }}
        try {{
            $proc.WaitForExit()
            return $proc.ExitCode
        }} finally {{
            $proc.Dispose()
        }}
    }}
}}
$targetPid = {target_pid}
$setupExe = Decode-Utf8Base64 '{setup_exe_b64}'
$installDir = {install_dir_expr}
{extra_vars}$fallbackExe = Decode-Utf8Base64 '{fallback_exe_b64}'
$stagingDir = Decode-Utf8Base64 '{staging_b64}'
$uninstallRegPath = Decode-Utf8Base64 '{uninstall_reg_b64}'
$setupArgs = (@(
{arg_array_body}
)) -join ' '
try {{
    for ($i = 0; $i -lt 150; $i++) {{
        if (-not (Get-Process -Id $targetPid -ErrorAction SilentlyContinue)) {{ break }}
        Start-Sleep -Milliseconds 200
    }}
    {startup_cancel_check}{pre_log_cleanup}$exitCode = 1
    $failureReason = ''
    try {{
        $code = Invoke-NnDeskElevatedSetup -FilePath $setupExe -Arguments $setupArgs
        if ($null -ne $code) {{ $exitCode = [int]$code }}
    }} catch {{
        $win32Ex = $null
        $curEx = $_.Exception
        while ($null -ne $curEx) {{
            if ($curEx -is [System.ComponentModel.Win32Exception]) {{
                $win32Ex = $curEx
                break
            }}
            $curEx = $curEx.InnerException
        }}
        if ($null -ne $win32Ex -and $win32Ex.NativeErrorCode -eq 1223) {{
            $exitCode = 1223
            $failureReason = '用户取消了 UAC 管理员提权确认（退出码 1223）'
        }} else {{
            $exitCode = if ($null -ne $win32Ex -and $win32Ex.NativeErrorCode -ne 0) {{ $win32Ex.NativeErrorCode }} else {{ 1 }}
            $failureReason = "启动升级安装程序失败（退出码 $exitCode）：$($_.Exception.Message)"
        }}
    }}
    if ($exitCode -eq 0) {{
{post_success_cleanup}        $candidates = @()
        if ($installDir -ne '') {{ $candidates += (Join-Path $installDir 'nnDesk.exe') }}
        try {{
            $regItem = Get-ItemProperty -LiteralPath $uninstallRegPath -Name 'InstallLocation' -ErrorAction SilentlyContinue
            if ($null -ne $regItem -and -not [string]::IsNullOrWhiteSpace($regItem.InstallLocation)) {{
                $candidates += (Join-Path ($regItem.InstallLocation.Trim().Trim('"')) 'nnDesk.exe')
            }}
        }} catch {{}}
        if (-not [string]::IsNullOrWhiteSpace($env:ProgramFiles)) {{ $candidates += (Join-Path $env:ProgramFiles 'nnDesk\nnDesk.exe') }}
        $candidates += $fallbackExe
        foreach ($relaunchExe in $candidates) {{
            try {{
                if (-not [string]::IsNullOrWhiteSpace($relaunchExe) -and (Test-Path -LiteralPath $relaunchExe -PathType Leaf -ErrorAction SilentlyContinue)) {{
                    $workDir = Split-Path -Parent $relaunchExe
                    Start-Process -FilePath $relaunchExe -WorkingDirectory $workDir
                    break
                }}
            }} catch {{}}
        }}
    }} else {{
        if ([string]::IsNullOrWhiteSpace($failureReason)) {{ $failureReason = "升级安装程序未完成（退出码 $exitCode）" }}
{post_failure_logging}        try {{
            if (-not [string]::IsNullOrWhiteSpace($fallbackExe) -and (Test-Path -LiteralPath $fallbackExe -PathType Leaf -ErrorAction SilentlyContinue)) {{
                $fallbackDir = Split-Path -Parent $fallbackExe
                Start-Process -FilePath $fallbackExe -WorkingDirectory $fallbackDir
            }}
        }} catch {{}}
    }}
}} finally {{
    {staging_cleanup}
{startup_ack_cleanup}    Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
}}
"#
    )
}

/// 规范化 Windows 目录供 Inno `/DIR="..."` 使用：去除尾部多余 `\`，避免与闭合引号组成 `\"` 转义。
fn normalize_windows_dir_for_inno(dir: &Path) -> String {
    let raw = dir.to_string_lossy();
    let trimmed = raw.trim_end_matches(['\\', '/']);
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        format!("{trimmed}\\")
    } else if trimmed.is_empty() {
        raw.into_owned()
    } else {
        trimmed.to_owned()
    }
}

/// 生成 Inno Setup 带路径开关（如 `/DIR="..."`、`/LOG="..."`），并对盘符根目录尾部反斜杠做双写防止 `\"` 吞掉闭合引号。
fn format_inno_quoted_switch(switch_name: &str, value: &str) -> String {
    let sanitized = value.replace('"', "");
    if sanitized.ends_with('\\') {
        format!("{switch_name}=\"{sanitized}\\\"")
    } else {
        format!("{switch_name}=\"{sanitized}\"")
    }
}

/// 将任意 UTF-8 字符串编码为标准 Base64，供 PowerShell 脚本免转义安全还原。
fn encode_utf8_b64(raw: &str) -> String {
    BASE64_STANDARD.encode(raw.as_bytes())
}
