//! 剪贴板后端契约、进程内确定性内存剪贴板模拟与系统文件列表（Windows `CF_HDROP` / RFC 8089 `text/uri-list`）实现。
//!
//! 设计说明：
//! - Windows 资源管理器复制文件（`Ctrl+C`）时写入 `CF_HDROP (15)` 格式（`DROPFILES` 20 字节头 + UTF-16 双 NUL 结尾路径列表），
//!   `arboard` 的纯文本/图像接口不会读取该格式；本模块补齐原生 `CF_HDROP` 双向读写能力；
//! - 同时提供 `ClipboardBackend` 统一抽象、`MemoryClipboardBackend` 无副作用内存模拟以及 `file://` URI 编解码。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use nndesk_application::ports::system::ClipboardPayload;

use crate::{
    error::InfraError,
    platform::{
        clipboard_codec::{decode_png_to_rgba, encode_rgba_to_png},
        win_virtual_file_drop::system_clipboard_has_virtual_origin_marker,
    },
};

const FILES_DIGEST_DOMAIN: &[u8] = b"nndesk:clipboard:files:v1:";
const MAX_CLIPBOARD_FILES_COUNT: usize = 4096;

/// `EnumClipboardFormats` 探测的格式遍历预算上限，防止异常/恶意剪贴板格式表无限遍历或引发卡顿。
#[doc(hidden)]
pub const MAX_CLIPBOARD_ENUM_FORMATS: usize = 4096;
/// Win32 `CF_UNICODETEXT` 标准格式 ID。
#[doc(hidden)]
pub const CF_UNICODETEXT_FORMAT_ID: u32 = 13;
/// Win32 `CF_HDROP` 标准格式 ID。
#[doc(hidden)]
pub const CF_HDROP_FORMAT_ID: u32 = 15;
/// Win32 `ERROR_SUCCESS` 零错误码。
#[doc(hidden)]
pub const WIN32_ERROR_SUCCESS: u32 = 0;

/// 剪贴板文件探针专用命名管道前缀（完整契约为 `<前缀><32 位 ASCII 十六进制字符>`）。
#[doc(hidden)]
pub const PROBE_PIPE_PREFIX: &str = r"\\.\pipe\nndesk-vclip-probe-";
/// 剪贴板文件探针单次 JSON 响应硬上限（256 KiB）。
#[doc(hidden)]
pub const MAX_PROBE_RESPONSE_BYTES: usize = 256 * 1024;

// 以下跨平台 HRESULT 常量与 Win32 SDK / `windows::Win32::Foundation::*` 逐位一致；
// Windows 编译目标上由 `clipboard_files_win.rs` 的编译期断言保证零漂移。
#[doc(hidden)]
pub const HRESULT_DV_E_FORMATETC: i32 = 0x8004_0064_u32 as i32;
#[doc(hidden)]
pub const HRESULT_DV_E_LINDEX: i32 = 0x8004_0068_u32 as i32;
#[doc(hidden)]
pub const HRESULT_DV_E_TYMED: i32 = 0x8004_0069_u32 as i32;
#[doc(hidden)]
pub const HRESULT_DV_E_DVASPECT: i32 = 0x8004_006B_u32 as i32;
#[doc(hidden)]
pub const HRESULT_CLIPBRD_E_CANT_OPEN: i32 = 0x8004_01D0_u32 as i32;
#[doc(hidden)]
pub const HRESULT_CLIPBRD_E_BAD_DATA: i32 = 0x8004_01D3_u32 as i32;
#[doc(hidden)]
pub const HRESULT_RPC_E_CHANGED_MODE: i32 = 0x8001_0106_u32 as i32;

/// `IDataObject::GetData(CF_HDROP)` 失败后的精确分类结果。
///
/// 设计原因：仅当系统未宣告 `CF_HDROP` 且 OLE 明确返回格式/介质/切面/索引不支持 HRESULT 时，
/// 才能确认为空列表；剪贴板占用、数据损坏、COM 单元模式冲突或系统已宣告 `CF_HDROP` 却读取失败时，
/// 必须保留原始 HRESULT 上抛错误，触发上层 `RetryLater` 而非静默吞空推进轮询游标。
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OleGetDataDisposition {
    /// 已确认当前剪贴板不含 `CF_HDROP` 文件列表，可安全返回空结果。
    EmptyConfirmed,
    /// 瞬时故障、COM 状态异常或格式宣告与读取矛盾，必须向上传播错误以触发重试。
    RetryableError { hr_code: i32 },
}

/// 根据 `IDataObject::GetData(CF_HDROP)` 的 HRESULT 与 `IsClipboardFormatAvailable(CF_HDROP)` 结果裁决分类。
///
/// 约束：采用跨平台 `i32` 表示 HRESULT，便于非 Windows CI 直接单测全部错误分支；
/// Windows 端由编译期断言确保常量与 `windows::Win32::Foundation::*` 精确相等。
#[doc(hidden)]
pub fn classify_ole_getdata_hresult(hr_code: i32, hdrop_available: bool) -> OleGetDataDisposition {
    let format_unsupported = matches!(
        hr_code,
        HRESULT_DV_E_FORMATETC | HRESULT_DV_E_TYMED | HRESULT_DV_E_DVASPECT | HRESULT_DV_E_LINDEX
    );
    if format_unsupported && !hdrop_available {
        OleGetDataDisposition::EmptyConfirmed
    } else {
        OleGetDataDisposition::RetryableError { hr_code }
    }
}

/// 当直接 `GetClipboardData(CF_HDROP)` 未返回句柄时的兜底路径裁决。
///
/// 设计原因：文件与文本混合剪贴板一旦由系统宣告 `CF_HDROP`，必须无视 `CF_UNICODETEXT` 继续走
/// 用户令牌探针或本地 OLE 读取；仅当系统未宣告 `CF_HDROP` 时，才以 `!has_unicode_text` 保护纯文本高频路径。
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClipboardFileFallback {
    /// 无需进一步探针或 OLE 读取，直接返回空列表。
    Skip,
    /// 需要走用户令牌探针或本地 `OleGetClipboard` 兜底读取。
    ProbeOrOle { hdrop_available: bool },
}

/// 计算直接读取 `CF_HDROP` 未命中后的兜底决策（纯函数，便于跨平台验证混合格式边界）。
#[doc(hidden)]
pub fn decide_clipboard_file_fallback(
    hdrop_available: bool,
    has_data_object: bool,
    has_unicode_text: bool,
) -> ClipboardFileFallback {
    if hdrop_available {
        ClipboardFileFallback::ProbeOrOle {
            hdrop_available: true,
        }
    } else if has_data_object && !has_unicode_text {
        ClipboardFileFallback::ProbeOrOle {
            hdrop_available: false,
        }
    } else {
        ClipboardFileFallback::Skip
    }
}

/// 零堆分配判断 UTF-16 剪贴板注册格式名是否为 `"DataObject"`（遵循 Windows 原子表 ASCII 大小写不敏感契约）。
#[doc(hidden)]
pub fn is_ole_data_object_format_name_utf16(units: &[u16]) -> bool {
    const TARGET: &[u8] = b"DataObject";
    if units.len() != TARGET.len() {
        return false;
    }
    units
        .iter()
        .zip(TARGET.iter())
        .all(|(&unit, &expected)| unit <= 0x7F && (unit as u8).eq_ignore_ascii_case(&expected))
}

/// 单步 `EnumClipboardFormats` 调用结果（格式 ID 与配对 `GetLastError` 错误码）。
///
/// 设计原因：将 Win32 枚举返回的 `(cur, last_error)` 显式建模为三态，杜绝把非零错误码与正常枚举结束混淆。
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClipboardFormatEnumStep {
    /// 返回了下一个非零剪贴板格式 ID。
    Format(u32),
    /// 返回 `0` 且 `GetLastError() == ERROR_SUCCESS`，表示枚举正常结束。
    End,
    /// 返回 `0` 且 `GetLastError() != ERROR_SUCCESS`，表示底层枚举失败。
    Error { win32_err: u32 },
}

impl ClipboardFormatEnumStep {
    /// 将 Win32 `(format_id, last_error)` 分类为下一格式、正常结束或枚举错误。
    ///
    /// 约束：仅当 `format_id == 0` 时错误码才有效；非零格式 ID 一律忽略遗留线程错误码。
    pub fn from_raw(format_id: u32, last_error: u32) -> Self {
        if format_id != 0 {
            Self::Format(format_id)
        } else if last_error == WIN32_ERROR_SUCCESS {
            Self::End
        } else {
            Self::Error {
                win32_err: last_error,
            }
        }
    }
}

/// `EnumClipboardFormats` 探测循环的终止原因，供诊断日志与跨平台边界测试区分三种终止状态。
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClipboardFormatEnumStop {
    /// 命中快路径短路（已有 `CF_HDROP`/`CF_UNICODETEXT`、`DataObject` 快查命中，或枚举命中 `CF_HDROP`）。
    ShortCircuit,
    /// 枚举正常返回 `cur == 0 && err == ERROR_SUCCESS`。
    Exhausted,
    /// 达到 `max_formats` 遍历预算上限仍未耗尽格式表。
    BudgetReached { scanned: usize },
}

/// 单次剪贴板格式探测的状态归约结果（与 Win32 API 解耦）。
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClipboardFormatProbeOutcome {
    /// 是否确认存在 `CF_HDROP`（含快路径已知值与枚举命中结果）。
    pub hdrop_available: bool,
    /// 是否确认存在 `CF_UNICODETEXT`（含快路径已知值与枚举命中结果）。
    pub has_unicode_text: bool,
    /// 是否确认存在 OLE `DataObject`（注册 ID 快查/枚举命中或名称精确匹配）。
    pub has_data_object: bool,
    /// 探测循环的终止原因，用于区分短路、正常耗尽与预算上限。
    pub stop: ClipboardFormatEnumStop,
}

/// 按快路径短路 → 注册 ID 快查 → 有界枚举的统一契约探测剪贴板格式。
///
/// 设计原因与取舍：
/// - 若调用方已确认 `hdrop_available || has_unicode_text`，零注册、零快查、零枚举直接短路，
///   保证纯文本与常规 `CF_HDROP` 高频路径零额外开销；
/// - 仅当 `register_data_object_fmt()` 返回 `0` 或 `is_format_available` 未命中时才进入至多 `max_formats` 项的枚举；
/// - 枚举命中 `CF_HDROP` 立即提前结束（确定性文件优先）；命中 `DataObject` 或 `CF_UNICODETEXT` 时必须继续扫描，
///   确保 `DataObject`/`CF_UNICODETEXT` 与 `CF_HDROP`/`CF_UNICODETEXT` 在任意枚举顺序下分流结果一致；
/// - 遇到 Win32 枚举错误（且此前未命中 `CF_HDROP`）时返回 `Err(win32_err)`，由 Win32 层转为 `InfraError::Clipboard`
///   向上传播并触发上层重试，绝不静默返回无文件导致轮询游标误推进并永久漏报该剪贴板序列；
/// - 达到 `max_formats` 预算上限时记录 `tracing::warn!` 诊断：若已有确定性证据（已见 `DataObject` 或 `CF_UNICODETEXT`）
///   则按既有证据判定；若无任何确定性证据则返回 `has_data_object = false` 的安全受限结果，取舍是避免异常/恶意超大格式表
///   引发无限死循环重试风暴（有界退避优先于无尽重读）；
/// - 单个注册格式 `(0xC000..=0xFFFF)` 读取名称失败仅记 `debug` 诊断并继续扫描后续格式，绝不中断整体枚举。
#[doc(hidden)]
pub fn probe_clipboard_formats_with<FReg, FAvail, FEnum, FName>(
    hdrop_available: bool,
    has_unicode_text: bool,
    max_formats: usize,
    mut register_data_object_fmt: FReg,
    mut is_format_available: FAvail,
    mut enum_next_format: FEnum,
    mut read_format_name: FName,
) -> Result<ClipboardFormatProbeOutcome, u32>
where
    FReg: FnMut() -> u32,
    FAvail: FnMut(u32) -> bool,
    FEnum: FnMut(u32) -> ClipboardFormatEnumStep,
    FName: FnMut(u32, &mut [u16]) -> Option<usize>,
{
    if hdrop_available || has_unicode_text {
        return Ok(ClipboardFormatProbeOutcome {
            hdrop_available,
            has_unicode_text,
            has_data_object: false,
            stop: ClipboardFormatEnumStop::ShortCircuit,
        });
    }

    let data_object_fmt = register_data_object_fmt();
    if data_object_fmt != 0 && is_format_available(data_object_fmt) {
        return Ok(ClipboardFormatProbeOutcome {
            hdrop_available: false,
            has_unicode_text: false,
            has_data_object: true,
            stop: ClipboardFormatEnumStop::ShortCircuit,
        });
    }

    let mut found_unicode_text = false;
    let mut found_data_object = false;
    let mut name_buf = [0u16; 64];
    let mut cur = 0u32;
    let mut scanned = 0usize;

    for _ in 0..max_formats {
        match enum_next_format(cur) {
            ClipboardFormatEnumStep::End => {
                return Ok(ClipboardFormatProbeOutcome {
                    hdrop_available: false,
                    has_unicode_text: found_unicode_text,
                    has_data_object: found_data_object,
                    stop: ClipboardFormatEnumStop::Exhausted,
                });
            }
            ClipboardFormatEnumStep::Error { win32_err } => {
                return Err(win32_err);
            }
            ClipboardFormatEnumStep::Format(next_fmt) => {
                cur = next_fmt;
                scanned += 1;
                if cur == CF_HDROP_FORMAT_ID {
                    return Ok(ClipboardFormatProbeOutcome {
                        hdrop_available: true,
                        has_unicode_text: found_unicode_text,
                        has_data_object: found_data_object,
                        stop: ClipboardFormatEnumStop::ShortCircuit,
                    });
                } else if cur == CF_UNICODETEXT_FORMAT_ID {
                    found_unicode_text = true;
                } else if data_object_fmt != 0 && cur == data_object_fmt {
                    found_data_object = true;
                } else if !found_data_object && (0xC000..=0xFFFF).contains(&cur) {
                    match read_format_name(cur, &mut name_buf) {
                        Some(len) if len > 0 => {
                            let bounded = len.min(name_buf.len());
                            if is_ole_data_object_format_name_utf16(&name_buf[..bounded]) {
                                found_data_object = true;
                            }
                        }
                        _ => {
                            tracing::debug!(
                                format_id = cur,
                                "GetClipboardFormatNameW 未能读取注册剪贴板格式名，继续扫描后续格式"
                            );
                        }
                    }
                }
            }
        }
    }

    if found_data_object || found_unicode_text {
        tracing::warn!(
            scanned,
            max_formats,
            has_data_object = found_data_object,
            has_unicode_text = found_unicode_text,
            "EnumClipboardFormats 达到预算上限，按已收集的确定性证据完成判定"
        );
    } else {
        tracing::warn!(
            scanned,
            max_formats,
            "EnumClipboardFormats 达到预算上限且未发现确定性格式证据，按安全受限结果结束探测以避免重试风暴"
        );
    }

    Ok(ClipboardFormatProbeOutcome {
        hdrop_available: false,
        has_unicode_text: found_unicode_text,
        has_data_object: found_data_object,
        stop: ClipboardFormatEnumStop::BudgetReached { scanned },
    })
}

/// 校验探针子进程接收的命名管道路径是否严格符合本机独占探针契约。
///
/// 安全约束：仅允许 `\\.\pipe\nndesk-vclip-probe-<32 位 ASCII 十六进制字符>`（匹配 `Uuid::new_v4().simple()`），
/// 彻底阻断任意本地文件写入、路径穿越、额外路径段或非法字符注入。
#[doc(hidden)]
pub fn validate_probe_pipe_name(pipe_name: &str) -> bool {
    let Some(suffix) = pipe_name.strip_prefix(PROBE_PIPE_PREFIX) else {
        return false;
    };
    suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 将文件路径列表逐项序列化为严格不超过 `max_bytes` 字节的合法 JSON 数组字节流。
///
/// 设计原因：单次 `serde_json::to_vec(&paths)` 在 4096 条长路径下可能突破 256 KiB 响应上限，
/// 导致父进程硬拒收并在下一轮询反复拉起探针形成无限重试风暴；逐项预留逗号与收尾 `]` 后
/// 在安全边界处有界截断并保持前缀顺序，可确保父进程始终拿到合法 JSON 数组。
#[doc(hidden)]
pub fn encode_probe_paths_bounded(paths: &[PathBuf], max_bytes: usize) -> Vec<u8> {
    if max_bytes < 2 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(max_bytes.min(4096));
    out.push(b'[');
    let mut included = 0usize;
    for path in paths {
        let encoded = match serde_json::to_vec(path) {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::warn!(error = %err, "跳过无法序列化为 UTF-8 JSON 的剪贴板文件路径");
                continue;
            }
        };
        let comma = usize::from(included > 0);
        // 预留逗号（若非首项）与数组闭合符 `]` 的空间，避免追加后突破上限。
        let needed = comma.saturating_add(encoded.len()).saturating_add(1);
        if out.len().saturating_add(needed) > max_bytes {
            tracing::warn!(
                included,
                total = paths.len(),
                max_bytes,
                "剪贴板探针文件路径 JSON 超出字节上限，已在合法数组边界截断以防重试风暴"
            );
            break;
        }
        if comma == 1 {
            out.push(b',');
        }
        out.extend_from_slice(&encoded);
        included += 1;
    }
    out.push(b']');
    out
}

/// 剪贴板底层平台读写抽象（支持文本、PNG 图像与可选的文件路径列表）。
pub trait ClipboardBackend: Send + Sync {
    /// 读取底层剪贴板原始内容（文本或 PNG 图像）；为空时返回 `Ok(None)`。
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError>;

    /// 将文本或 PNG 图像写入底层剪贴板。
    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError>;

    /// 查询底层操作系统剪贴板单调变更序列号（Windows `GetClipboardSequenceNumber` /
    /// macOS `NSPasteboard.generalPasteboard.changeCount`）；
    /// 返回 `None` 表示当前平台或测试后端不提供序列号，轮询将回退至常规读取。
    fn change_sequence(&self) -> Option<u64> {
        None
    }

    /// 读取底层剪贴板中的文件路径列表（默认返回空列表）。
    fn read_files_raw(&self) -> Result<Vec<PathBuf>, InfraError> {
        Ok(Vec::new())
    }

    /// 将文件路径列表写入底层剪贴板。
    fn write_files_raw(&self, _paths: &[PathBuf]) -> Result<(), InfraError> {
        Err(InfraError::Unsupported {
            feature: "clipboard_file_list",
            reason: "当前剪贴板后端未启用文件列表写入".to_owned(),
        })
    }

    /// 探测当前剪贴板内容是否带密码管理器/隐私豁免标记（Windows
    /// `ExcludeClipboardContentFromMonitorProcessing` / `Clipboard Viewer Ignore`，macOS
    /// `org.nspasteboard.{Concealed,Transient,AutoGenerated}Type`）；命中时同步层必须跳过，绝不外泄。
    /// 默认 `false`：不支持探测的后端维持原行为。
    fn is_privacy_marked(&self) -> bool {
        false
    }

    /// 探测系统剪贴板是否包含非文本/非图像的自定义格式（如 OLE 虚拟文件 `IDataObject`、`CF_HDROP` 等），
    /// 用于在 `read_raw()` 返回 `None` 时保留 32 条防回环历史指纹池。
    fn has_non_empty_non_payload_format(&self) -> bool {
        false
    }

    /// 探测当前剪贴板是否由本机挂载的远端虚拟文件占位（Windows `NNDeskVirtualClipboardOrigin` / 自有序号）；
    /// 命中时本地轮询必须直接跳过，绝不把远端挂载的虚拟文件当成本地新复制文件回传对端。
    fn is_virtual_clipboard_origin(&self) -> bool {
        false
    }

    /// 判断给定序列号是否属于当前 OS 剪贴板后端自己写入的虚拟文件提供序列；
    /// 默认返回 `false`，避免内存态/Mock 后端被进程全局真实 OS 剪贴板历史污染。
    fn is_own_virtual_sequence(&self, _seq: u64) -> bool {
        false
    }
}

/// 专用剪贴板后台单线程内持有的单实例驱动抽象。
pub trait SingleThreadClipboardDriver {
    /// 读取当前底层剪贴板内容。
    fn read(&mut self) -> Result<Option<ClipboardPayload>, InfraError>;

    /// 将载荷写入当前底层剪贴板。
    fn write(&mut self, payload: &ClipboardPayload) -> Result<(), InfraError>;

    /// 在持有剪贴板的同一线程/桌面上探测隐私豁免标记；默认 `false`。
    fn is_privacy_marked(&mut self) -> bool {
        false
    }

    /// 在持有剪贴板的同一线程/桌面上读取本地文件列表；默认返回空。
    fn read_files(&mut self) -> Result<Vec<PathBuf>, InfraError> {
        Ok(Vec::new())
    }

    /// 在持有剪贴板的同一线程/桌面上写入本地文件列表；默认返回不支持。
    fn write_files(&mut self, _paths: &[PathBuf]) -> Result<(), InfraError> {
        Err(InfraError::Unsupported {
            feature: "clipboard_file_list",
            reason: "当前剪贴板驱动未启用文件列表写入".to_owned(),
        })
    }
}

/// 进程内确定性内存剪贴板后端（支持文本、图像、文件列表、序列号与虚拟文件自回环标记模拟）。
#[derive(Default)]
pub struct MemoryClipboardBackend {
    slot: Mutex<Option<ClipboardPayload>>,
    files_slot: Mutex<Vec<PathBuf>>,
    reencode_png_on_write: bool,
    privacy_marked: AtomicBool,
    non_payload_format: AtomicBool,
    virtual_origin_marked: AtomicBool,
    simulated_sequence: AtomicU64,
}

impl MemoryClipboardBackend {
    /// 构造空白内存剪贴板后端。
    pub fn new() -> Self {
        Self::default()
    }

    /// 构造开启 PNG 解码再重编码模拟的内存后端。
    pub fn with_png_reencode_simulation() -> Self {
        Self {
            reencode_png_on_write: true,
            ..Self::default()
        }
    }

    /// 模拟密码管理器写入带隐私豁免标记（`true`）或普通（`false`）的剪贴板内容。
    pub fn simulate_privacy_marker(&self, marked: bool) {
        self.privacy_marked.store(marked, Ordering::SeqCst);
    }

    /// 模拟系统剪贴板被非文本/非图像格式占位（如 `OleSetClipboard` 虚拟文件对象），用于测试不误清防回环池。
    pub fn simulate_non_payload_format(&self, active: bool) {
        self.non_payload_format.store(active, Ordering::SeqCst);
    }

    /// 模拟系统剪贴板携带 `NNDeskVirtualClipboardOrigin` 私有虚拟文件自回环标记。
    pub fn simulate_virtual_origin_marker(&self, active: bool) {
        self.virtual_origin_marked.store(active, Ordering::SeqCst);
    }

    /// 模拟系统剪贴板单调变更序列号（`0` 表示未提供序列号）。
    pub fn simulate_change_sequence(&self, seq: u64) {
        self.simulated_sequence.store(seq, Ordering::SeqCst);
    }

    /// 模拟本地用户在宿主机复制文本或图像。
    pub fn simulate_local_copy(&self, payload: Option<ClipboardPayload>) -> Result<(), InfraError> {
        let mut guard = self.slot.lock().map_err(|_| InfraError::Clipboard {
            reason: "内存剪贴板锁已中毒".to_owned(),
        })?;
        *guard = payload;
        Ok(())
    }

    /// 模拟本地用户在资源管理器复制文件列表。
    pub fn simulate_local_file_copy(&self, files: Vec<PathBuf>) -> Result<(), InfraError> {
        let mut guard = self.files_slot.lock().map_err(|_| InfraError::Clipboard {
            reason: "内存剪贴板文件锁已中毒".to_owned(),
        })?;
        *guard = files;
        Ok(())
    }
}

impl ClipboardBackend for MemoryClipboardBackend {
    /// 从内存测试后端读取当前文本或图像载荷。
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        Ok(self
            .slot
            .lock()
            .map_err(|_| InfraError::Clipboard {
                reason: "内存剪贴板锁已中毒".to_owned(),
            })?
            .clone())
    }

    /// 向内存测试后端写入文本或图像载荷（按配置模拟 OS PNG 重编码）。
    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        let stored = match payload {
            ClipboardPayload::Text(text) => ClipboardPayload::Text(text.clone()),
            ClipboardPayload::ImagePng(png) => {
                let (w, h, rgba) = decode_png_to_rgba(png)?;
                if self.reencode_png_on_write {
                    ClipboardPayload::ImagePng(encode_rgba_to_png(w, h, &rgba)?)
                } else {
                    ClipboardPayload::ImagePng(png.clone())
                }
            }
        };
        *self.slot.lock().map_err(|_| InfraError::Clipboard {
            reason: "内存剪贴板锁已中毒".to_owned(),
        })? = Some(stored);
        Ok(())
    }

    /// 读取内存测试后端中的模拟本地文件列表。
    fn read_files_raw(&self) -> Result<Vec<PathBuf>, InfraError> {
        Ok(self
            .files_slot
            .lock()
            .map_err(|_| InfraError::Clipboard {
                reason: "内存剪贴板文件锁已中毒".to_owned(),
            })?
            .clone())
    }

    /// 向内存测试后端写入模拟本地文件列表。
    fn write_files_raw(&self, paths: &[PathBuf]) -> Result<(), InfraError> {
        *self.files_slot.lock().map_err(|_| InfraError::Clipboard {
            reason: "内存剪贴板文件锁已中毒".to_owned(),
        })? = paths.to_vec();
        Ok(())
    }

    /// 返回是否处于模拟密码管理器隐私标记状态。
    fn is_privacy_marked(&self) -> bool {
        self.privacy_marked.load(Ordering::SeqCst)
    }

    /// 返回当前模拟的系统剪贴板变更序列号（`0` 表示未启用）。
    fn change_sequence(&self) -> Option<u64> {
        let seq = self.simulated_sequence.load(Ordering::SeqCst);
        (seq != 0).then_some(seq)
    }

    /// 返回是否处于非空非文本/图像格式占用状态。
    fn has_non_empty_non_payload_format(&self) -> bool {
        self.non_payload_format.load(Ordering::SeqCst)
            || self.virtual_origin_marked.load(Ordering::SeqCst)
    }

    /// 返回当前模拟剪贴板是否由本机远端虚拟文件挂载产生。
    fn is_virtual_clipboard_origin(&self) -> bool {
        self.virtual_origin_marked.load(Ordering::SeqCst)
    }
}

/// 文件列表增量轮询结果：显式区分“新文件列表”“当前文件仍活跃且未变化”与“剪贴板已无文件”。
///
/// 设计原因：无序列号平台（如 Linux X11/Wayland）在 Tick 2 必须区分“仍持有同一批文件”与
/// “剪贴板已切回纯文本/清空”；仅 `Absent` 才允许调用方清货架并继续文本/图像轮询，
/// `UnchangedActive` 必须跳过后续文本/图像轮询，防止文件管理器同时提供的路径文本覆写文件供给。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClipboardFilesPoll {
    /// 检测到需要向对端下发的新文件列表。
    Changed(Vec<PathBuf>),
    /// 剪贴板仍处于同一文件批次、回声/虚源抑制态或隐私跳过态；不得落入文本/图像轮询或清货架。
    UnchangedActive,
    /// 剪贴板确认不含文件列表；调用方可继续文本/图像轮询。
    Absent,
}

/// 面向单消费者的文件列表轮询游标（按会话隔离 OS 序列号与无序列号平台内容摘要）。
///
/// 设计约束：Linux X11/Wayland 不提供全局序列号，仅靠 `seq` 无法同时实现多消费者隔离与
/// Tick 2 去重；将 `last_digest` 随消费者游标独立持有，Desktop 与 RemoteApp 才都会各收到一次
/// `Changed(files)`，并在下一拍各自收敛至 `UnchangedActive`。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ClipboardFilesCursor {
    pub seq: Option<u64>,
    pub last_digest: Option<blake3::Hash>,
}

/// 规范化 `arboard` 在 Linux 上从 `text/uri-list` 解析出的文件路径列表。
///
/// 设计原因与跨平台约束：
/// - `arboard 3.7.0` 的 `paths_from_uri_list` 仅剥离 `file://` 前缀，未处理 RFC 8089 的
///   `file://localhost/...`，导致返回相对形状的 `localhost/home/...`；此处剥离 `localhost/` 还原为 `/...`；
/// - 过滤空项、远端主机 URI（如 `remotehost/share/...`）、非绝对路径、根目录 `/` 及含 NUL 的异常项，
///   按首次出现顺序去重并截断至 `MAX_CLIPBOARD_FILES_COUNT`；
/// - 显式按 Unix `'/'` 前缀判定绝对性而非宿主 `Path::is_absolute()`，确保 Windows CI 单测与 Linux 运行期语义一致。
pub fn normalize_linux_clipboard_file_paths(raw: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for path in raw {
        if out.len() >= MAX_CLIPBOARD_FILES_COUNT {
            break;
        }
        let Some(text) = path.to_str() else {
            continue;
        };
        if text.is_empty() {
            continue;
        }
        let normalized = if text.starts_with('/') {
            text.to_owned()
        } else if let Some((host, rest)) = text.split_once('/') {
            if host.eq_ignore_ascii_case("localhost") && !rest.is_empty() {
                format!("/{rest}")
            } else {
                continue;
            }
        } else {
            continue;
        };
        if normalized == "/" || normalized.contains('\0') {
            continue;
        }
        if seen.insert(normalized.clone()) {
            out.push(PathBuf::from(normalized));
        }
    }
    out
}

/// 计算文件列表的规范 `blake3` 摘要（统一正斜杠路径分隔符后参与哈希，防止跨平台斜杠差异破坏防回环）。
pub fn canonical_file_list_digest(paths: &[PathBuf]) -> Result<blake3::Hash, InfraError> {
    if paths.is_empty() || paths.len() > MAX_CLIPBOARD_FILES_COUNT {
        return Err(InfraError::Clipboard {
            reason: format!(
                "剪贴板文件列表数量非法（{} 项，允许 1..={MAX_CLIPBOARD_FILES_COUNT}）",
                paths.len()
            ),
        });
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(FILES_DIGEST_DOMAIN);
    hasher.update(&(paths.len() as u32).to_le_bytes());
    for p in paths {
        let normalized = p.to_string_lossy().replace('\\', "/");
        hasher.update(&(normalized.len() as u32).to_le_bytes());
        hasher.update(normalized.as_bytes());
    }
    Ok(hasher.finalize())
}

/// 将本地文件路径列表编码为符合 RFC 8089 / `text/uri-list` 规范的 `file://` 行列表文本。
pub fn encode_file_uri_list(paths: &[PathBuf]) -> Result<String, InfraError> {
    if paths.is_empty() || paths.len() > MAX_CLIPBOARD_FILES_COUNT {
        return Err(InfraError::Clipboard {
            reason: "待编码剪贴板文件列表为空或超出数量上限".to_owned(),
        });
    }
    let mut out = String::new();
    for path in paths {
        let raw = path.to_string_lossy().replace('\\', "/");
        if raw.trim().is_empty() {
            continue;
        }
        out.push_str("file://");
        if !raw.starts_with('/') {
            out.push('/');
        }
        for byte in raw.as_bytes() {
            match *byte {
                b'A'..=b'Z'
                | b'a'..=b'z'
                | b'0'..=b'9'
                | b'-'
                | b'_'
                | b'.'
                | b'~'
                | b'/'
                | b':' => out.push(*byte as char),
                other => out.push_str(&format!("%{other:02X}")),
            }
        }
        out.push('\n');
    }
    Ok(out)
}

/// 将 `text/uri-list` 文本解析还原为本地 `PathBuf` 列表（忽略 `#` 注释行与空行）。
pub fn decode_file_uri_list(uri_list: &str) -> Result<Vec<PathBuf>, InfraError> {
    let mut result = Vec::new();
    for line in uri_list.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("file://") else {
            continue;
        };
        let decoded = percent_decode_utf8(rest)?;
        // Windows 盘符 URI 形如 `/C:/Users/...`，剥离前导 `/` 还原为 `C:/Users/...`。
        let normalized = if decoded.len() >= 3
            && decoded.as_bytes()[0] == b'/'
            && decoded.as_bytes()[1].is_ascii_alphabetic()
            && decoded.as_bytes()[2] == b':'
        {
            &decoded[1..]
        } else {
            decoded.as_str()
        };
        result.push(PathBuf::from(normalized));
        if result.len() > MAX_CLIPBOARD_FILES_COUNT {
            return Err(InfraError::Clipboard {
                reason: "剪贴板文件列表超出最大条目限制".to_owned(),
            });
        }
    }
    Ok(result)
}

/// 解码 `file://` URI 中的百分号编码字节并验证为合法 UTF-8 字符串。
fn percent_decode_utf8(input: &str) -> Result<String, InfraError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).map_err(|err| InfraError::Clipboard {
        reason: format!("剪贴板文件 URI 含非法 UTF-8 序列：{err}"),
    })
}

/// 仅由 Windows 系统服务 `--worker` 在启动时显式开启跨会话用户令牌剪贴板文件探针；
/// 普通桌面客户端绝不调用，防止普通用户进程误自派生探针子进程。
pub fn enable_windows_service_clipboard_probe() {
    #[cfg(windows)]
    {
        win_hdrop::enable_windows_service_clipboard_probe();
    }
}

/// 若当前进程以 `--read-clipboard-files` 探针参数启动，在用户主令牌下读取 `CF_HDROP` 并经独占命名管道输出 JSON 后立即退出。
///
/// 设计约束：改用 `args_os()` 检查首参数，避免非法非 UTF-8 命令行参数触发 panic，
/// 参数数量与管道名契约校验统一交由 `run_clipboard_files_probe_child` 执行。
pub fn maybe_run_clipboard_files_probe_from_args() -> Option<std::process::ExitCode> {
    #[cfg(windows)]
    {
        if std::env::args_os().nth(1).as_deref()
            == Some(std::ffi::OsStr::new(win_hdrop::CLIPBOARD_FILES_PROBE_ARG))
        {
            return Some(win_hdrop::run_clipboard_files_probe_child());
        }
    }
    None
}

/// 仅供外置回归测试检查当前进程是否具备自派生用户令牌探针的资格。
#[cfg(windows)]
#[doc(hidden)]
pub fn is_clipboard_probe_eligible_for_test() -> bool {
    win_hdrop::is_eligible_for_user_token_probe()
}

/// 仅供外置回归测试复用生产级独占命名管道、`WaitForMultipleObjects`、PID 校验与分块读取逻辑。
#[cfg(windows)]
#[doc(hidden)]
pub fn run_probe_pipe_exchange_for_test<F>(
    sddl: &str,
    timeout: std::time::Duration,
    launcher: F,
) -> Result<Vec<PathBuf>, InfraError>
where
    F: FnOnce(&str) -> Result<std::process::Child, InfraError>,
{
    win_hdrop::run_probe_pipe_exchange_for_test(sddl, timeout, launcher)
}

/// 读取当前宿主系统剪贴板中的本地文件列表；若检测到 `NNDeskVirtualClipboardOrigin` 或自有序号则直接跳过防回环。
pub fn read_system_clipboard_files() -> Result<Vec<PathBuf>, InfraError> {
    if system_clipboard_has_virtual_origin_marker() {
        return Ok(Vec::new());
    }
    #[cfg(windows)]
    {
        win_hdrop::read_cf_hdrop()
    }
    #[cfg(not(windows))]
    {
        Ok(Vec::new())
    }
}

/// 将本地文件路径列表写入宿主系统剪贴板（Windows 写入原生 `CF_HDROP` 供资源管理器直接 `Ctrl+V` 粘贴）。
pub fn write_system_clipboard_files(paths: &[PathBuf]) -> Result<(), InfraError> {
    if paths.is_empty() {
        return Err(InfraError::Clipboard {
            reason: "写入系统剪贴板的文件列表不能为空".to_owned(),
        });
    }
    #[cfg(windows)]
    {
        win_hdrop::write_cf_hdrop(paths)
    }
    #[cfg(not(windows))]
    {
        let _ = paths;
        Err(InfraError::Unsupported {
            feature: "clipboard_file_list",
            reason: "当前平台暂未绑定原生桌面文件剪贴板格式".to_owned(),
        })
    }
}

#[cfg(windows)]
#[path = "clipboard_files_win.rs"]
mod win_hdrop;
