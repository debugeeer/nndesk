//! 跨平台硬件原始相对鼠标输入与窗口光标围栏引擎（`PointerLockHandle`）：
//! - **模式解耦**：
//!   - `PointerLockMode::ConfineToWindow`（桌面办公防误控本地）：仅在 Windows 使用 `0px` 内缩精确客户区
//!     `ClipCursor`，不注册 `RAWINPUT`、不回中、不隐藏系统光标，保留绝对坐标与四角/顶部悬浮栏可达性；
//!   - `PointerLockMode::RelativeRaw`（游戏 360° 视角）：在会话窗口主线程挂载 `SetWindowSubclass` 拦截 `WM_INPUT`，
//!     读取真实硬件原始增量 `(RAWMOUSE.lLastX, lLastY)` 并辅以 `8px` 内缩 `ClipCursor` + `SetCursorPos` 回中；
//! - **macOS**：`RelativeRaw` 调用 CoreGraphics `CGAssociateMouseAndMouseCursorPosition(false)` 解耦光标与物理鼠标位移，
//!   并在高刷采样线程读取 `CGGetLastMouseDelta` 真实硬件位移；`ConfineToWindow` 诚实返回 `false`；
//! - **Linux X11**：`RelativeRaw` 按需动态加载 `libX11.so.6` 与 `libXi.so.6` 订阅 `XI_RawMotion` 硬件增量并持续回中指针；
//!   `ConfineToWindow` 诚实返回 `false`；
//! - **引用计数分离**：`ACTIVE_RAW_COUNT` 与 `ACTIVE_CLIP_COUNT` 独立管理 RawInput/光标解耦与 `ClipCursor(NULL)`，
//!   确保 `RelativeRaw → ConfineToWindow` 精准卸载 `RAWINPUT` 且不断开窗口围栏；
//! - 停用、最小化、窗口失焦（`WM_ACTIVATE(WA_INACTIVE)` / `WM_KILLFOCUS`）或 `Drop` 时无条件释放约束，确保零泄漏。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU64, AtomicUsize, Ordering},
};

use crate::win_window_ops::SessionWindowTarget;

#[cfg(target_os = "linux")]
#[path = "x11_cursor_lock.rs"]
mod x11_raw;

#[cfg(target_os = "macos")]
#[path = "macos_cursor_lock.rs"]
mod macos_raw;

/// 硬件原始鼠标相对位移回调签名 `(dx, dy)`。
pub type RawMouseDeltaCallback = Arc<dyn Fn(i16, i16) + Send + Sync>;

/// 会话窗口 OS 级指针约束模式；区分桌面绝对坐标围栏与游戏相对位移采集，避免语义混淆。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PointerLockMode {
    /// 不施加任何 OS 级光标围栏或原始相对输入采集。
    #[default]
    Off,
    /// 桌面办公窗口围栏：仅 `ClipCursor` 精确客户区（`0px` 内缩），保留绝对坐标与光标跟手。
    ConfineToWindow,
    /// FPS 游戏相对锁鼠：订阅硬件原始增量并隐藏/回中光标（`8px` 安全内缩）。
    RelativeRaw,
}

impl PointerLockMode {
    /// 将模式编码为紧凑 `u8`，供跨线程原子状态槽无锁读写。
    const fn as_u8(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::ConfineToWindow => 1,
            Self::RelativeRaw => 2,
        }
    }

    /// 从原子槽位解码指针模式；未知值回落为 `Off` 保证安全默认。
    const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::ConfineToWindow,
            2 => Self::RelativeRaw,
            _ => Self::Off,
        }
    }

    /// 当前模式是否占用底层 RawInput / CoreGraphics 解耦 / XInput2 采样资源。
    const fn uses_raw(self) -> bool {
        matches!(self, Self::RelativeRaw)
    }

    /// 当前模式是否占用系统级 `ClipCursor` 围栏资源。
    const fn uses_clip(self) -> bool {
        matches!(self, Self::ConfineToWindow | Self::RelativeRaw)
    }
}

/// 分离维护 RawInput 与 `ClipCursor` 引用计数的纯状态机，便于脱离 Win32 API 做确定性单测。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct LockCounts {
    raw: usize,
    clip: usize,
}

impl LockCounts {
    /// 应用单个句柄从 `prev` 到 `next` 的模式迁移，返回 `(release_raw, release_clip)`。
    /// 仅当对应计数从正数归零时才发出释放信号，防止多窗口并存时误解开其他会话仍持有的系统约束。
    fn transition_mode(&mut self, prev: PointerLockMode, next: PointerLockMode) -> (bool, bool) {
        let release_raw = Self::step(&mut self.raw, prev.uses_raw(), next.uses_raw());
        let release_clip = Self::step(&mut self.clip, prev.uses_clip(), next.uses_clip());
        (release_raw, release_clip)
    }

    /// 对单项资源计数执行幂等步进，仅在 `1 -> 0` 边界返回 `true`。
    fn step(count: &mut usize, was_held: bool, now_held: bool) -> bool {
        match (was_held, now_held) {
            (false, true) => {
                *count = count.saturating_add(1);
                false
            }
            (true, false) => {
                if *count == 0 {
                    false
                } else {
                    *count -= 1;
                    *count == 0
                }
            }
            _ => false,
        }
    }
}

/// 全局活跃原始相对输入锁计数；归零时仅卸载 `RAWINPUT` 或恢复 macOS 光标关联，不动 `ClipCursor`。
static ACTIVE_RAW_COUNT: AtomicUsize = AtomicUsize::new(0);
/// 全局活跃光标围栏计数；归零时仅调用 `ClipCursor(NULL)`，不动 `RAWINPUT`。
static ACTIVE_CLIP_COUNT: AtomicUsize = AtomicUsize::new(0);
/// 保护两项全局引用计数与 `LockCounts` 迁移的轻量互斥锁，避免并发窗口切换产生计数竞态。
static LOCK_COUNT_GUARD: Mutex<()> = Mutex::new(());

/// 在全局计数锁内复用 `LockCounts::transition_mode` 执行原子迁移并同步写回两项全局计数器。
fn transition_global_counts(prev: PointerLockMode, next: PointerLockMode) -> (bool, bool) {
    let _guard = LOCK_COUNT_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    let mut counts = LockCounts {
        raw: ACTIVE_RAW_COUNT.load(Ordering::Relaxed),
        clip: ACTIVE_CLIP_COUNT.load(Ordering::Relaxed),
    };
    let result = counts.transition_mode(prev, next);
    ACTIVE_RAW_COUNT.store(counts.raw, Ordering::Release);
    ACTIVE_CLIP_COUNT.store(counts.clip, Ordering::Release);
    result
}

/// 声明当前平台是否真实支持桌面绝对坐标窗口光标围栏（仅 Windows 实现精确 `ClipCursor`）。
pub fn supports_window_confinement() -> bool {
    cfg!(windows)
}

/// 将任意 `i32` 原始硬件鼠标位移无损拆分为若干个 `i16` 步进投递给回调，防止超高 CPI 甩枪溢出截断。
pub fn emit_split_raw_delta(raw_dx: i32, raw_dy: i32, on_delta: &dyn Fn(i16, i16)) {
    let mut rem_x = raw_dx;
    let mut rem_y = raw_dy;
    while rem_x != 0 || rem_y != 0 {
        let step_x = rem_x.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let step_y = rem_y.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        on_delta(step_x, step_y);
        rem_x -= i32::from(step_x);
        rem_y -= i32::from(step_y);
    }
}

/// 单个远控会话窗口持有的跨平台指针锁句柄；支持三种模式平滑切换并在 `Drop` 时自动解除全部系统约束。
pub struct PointerLockHandle {
    mode: AtomicU8,
    hardware_raw_active: AtomicBool,
    win32_hwnd: AtomicIsize,
    x11_window: AtomicU64,
    on_delta: Option<RawMouseDeltaCallback>,
    worker_stop: Mutex<Option<Arc<AtomicBool>>>,
    /// 串行化同一句柄的模式切换，锁序严格为 `mode_guard -> LOCK_COUNT_GUARD`。
    mode_guard: Mutex<()>,
}

impl PointerLockHandle {
    /// 在 GPUI 主线程绑定精确会话窗口目标；Windows 下无条件挂载子类化过程以支持无回调的 `ConfineToWindow`。
    pub fn attach_window_on_gui_thread(&self, target: &SessionWindowTarget) {
        if let Some(hwnd) = target.win32_hwnd.filter(|h| *h != 0) {
            self.win32_hwnd.store(hwnd, Ordering::Release);
            #[cfg(windows)]
            win32_raw::install_subclass_on_gui_thread(hwnd, self.on_delta.clone());
        }
        if let Some(xid) = target.x11_window.filter(|w| *w != 0) {
            self.x11_window.store(xid, Ordering::Release);
        }
    }

    /// 返回当前是否已由底层 OS RawInput / CoreGraphics / XInput2 直接接管相对位移采集；
    /// 为 `true` 时上层桥接必须忽略普通窗口 `MouseMove` 坐标差分，避免 `SetCursorPos` 回中引发反向抵消或双倍位移。
    pub fn delivers_hardware_deltas(&self) -> bool {
        self.hardware_raw_active.load(Ordering::Acquire)
    }

    /// 读取当前句柄已生效的 OS 级指针约束模式。
    pub fn current_mode(&self) -> PointerLockMode {
        PointerLockMode::from_u8(self.mode.load(Ordering::Acquire))
    }

    /// 兼容旧开关接口：映射为 `RelativeRaw` 或 `Off`。
    pub fn set_active(&self, active: bool) {
        let _ = self.set_mode(if active {
            PointerLockMode::RelativeRaw
        } else {
            PointerLockMode::Off
        });
    }

    /// 切换当前会话窗口的 OS 级指针约束模式，并在平台能力不满足或激活失败时回落到 `Off` 以保持状态诚实。
    ///
    /// 返回是否确实处于目标模式，供上层在异步全屏/前台切换尚未落地时诚实重试而非误以为已锁定。
    pub fn set_mode(&self, next: PointerLockMode) -> bool {
        let _guard = self.mode_guard.lock().unwrap_or_else(|p| p.into_inner());
        let prev = self.current_mode();
        match next {
            PointerLockMode::Off => {
                if prev != PointerLockMode::Off {
                    self.release_to_off(prev);
                }
            }
            PointerLockMode::ConfineToWindow => {
                // 先退出旧的原始相对采样，避免从 `RelativeRaw` 切回办公围栏后继续回中或上报原始增量。
                self.hardware_raw_active.store(false, Ordering::Release);
                self.stop_worker_thread();
                if self.activate_confine_on_platform() {
                    self.mode.store(next.as_u8(), Ordering::Release);
                    let (release_raw, release_clip) = transition_global_counts(prev, next);
                    release_global_platform_lock(release_raw, release_clip);
                } else {
                    self.release_to_off(prev);
                }
            }
            PointerLockMode::RelativeRaw => {
                if self.activate_platform_raw_lock() {
                    self.hardware_raw_active.store(true, Ordering::Release);
                    self.mode.store(next.as_u8(), Ordering::Release);
                    let (release_raw, release_clip) = transition_global_counts(prev, next);
                    release_global_platform_lock(release_raw, release_clip);
                } else {
                    self.release_to_off(prev);
                }
            }
        }
        self.current_mode() == next
    }

    /// 激活当前平台的桌面绝对坐标窗口围栏；非 Windows 平台严格返回 `false`，绝不伪造成功态。
    fn activate_confine_on_platform(&self) -> bool {
        #[cfg(windows)]
        {
            let hwnd = self.win32_hwnd.load(Ordering::Acquire);
            win32_raw::activate_confine_for_hwnd(hwnd)
        }

        #[cfg(not(windows))]
        {
            false
        }
    }

    /// 激活当前平台的底层原始鼠标采集与光标锁定，成功返回 `true`。
    fn activate_platform_raw_lock(&self) -> bool {
        let Some(cb) = &self.on_delta else {
            return false;
        };

        #[cfg(windows)]
        {
            let hwnd = self.win32_hwnd.load(Ordering::Acquire);
            win32_raw::activate_relative_for_hwnd(hwnd, Arc::clone(cb))
        }

        #[cfg(target_os = "macos")]
        {
            self.stop_worker_thread();
            macos_raw::activate(Arc::clone(cb), &self.worker_stop)
        }

        #[cfg(target_os = "linux")]
        {
            self.stop_worker_thread();
            let x11_win = self.x11_window.load(Ordering::Acquire);
            x11_raw::activate(x11_win, Arc::clone(cb), &self.worker_stop)
        }

        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            let _ = cb;
            false
        }
    }

    /// 将当前句柄彻底释放至 `Off`，停用槽位与后台线程并按归零信号分别释放全局 Raw 与 Clip 资源。
    fn release_to_off(&self, prev: PointerLockMode) {
        self.hardware_raw_active.store(false, Ordering::Release);
        self.stop_worker_thread();

        #[cfg(windows)]
        {
            let hwnd = self.win32_hwnd.load(Ordering::Acquire);
            if hwnd != 0 {
                win32_raw::deactivate_for_hwnd(hwnd);
            }
        }

        self.mode
            .store(PointerLockMode::Off.as_u8(), Ordering::Release);
        let (release_raw, release_clip) = transition_global_counts(prev, PointerLockMode::Off);
        release_global_platform_lock(release_raw, release_clip);
    }

    /// 通知非 Windows 平台的锁鼠采样线程立即退出。
    fn stop_worker_thread(&self) {
        if let Some(stop) = self
            .worker_stop
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            stop.store(true, Ordering::Release);
        }
    }
}

impl Drop for PointerLockHandle {
    /// 句柄销毁时无条件解除锁鼠或光标围栏约束并清理窗口槽位映射，防止窗口关闭或异常退出导致系统鼠标被困。
    fn drop(&mut self) {
        let _ = self.set_mode(PointerLockMode::Off);
        #[cfg(windows)]
        {
            let hwnd = self.win32_hwnd.load(Ordering::Acquire);
            if hwnd != 0 {
                win32_raw::unregister_slot(hwnd);
            }
        }
    }
}

/// 创建一个未绑定回调的占位锁鼠句柄（适用于仅需 `ConfineToWindow` 或状态切换的轻量场景）。
pub fn new_pointer_lock_handle() -> PointerLockHandle {
    PointerLockHandle {
        mode: AtomicU8::new(PointerLockMode::Off.as_u8()),
        hardware_raw_active: AtomicBool::new(false),
        win32_hwnd: AtomicIsize::new(0),
        x11_window: AtomicU64::new(0),
        on_delta: None,
        worker_stop: Mutex::new(None),
        mode_guard: Mutex::new(()),
    }
}

/// 创建绑定原始硬件位移回调的锁鼠句柄，供会话桥接将 `(dx, dy)` 零损直推 Plane 1 Datagram 发送队列。
pub fn new_pointer_lock_handle_with_callback(on_delta: RawMouseDeltaCallback) -> PointerLockHandle {
    PointerLockHandle {
        mode: AtomicU8::new(PointerLockMode::Off.as_u8()),
        hardware_raw_active: AtomicBool::new(false),
        win32_hwnd: AtomicIsize::new(0),
        x11_window: AtomicU64::new(0),
        on_delta: Some(on_delta),
        worker_stop: Mutex::new(None),
        mode_guard: Mutex::new(()),
    }
}

/// 按独立引用计数归零结果释放全局平台级 RawInput/关联与 `ClipCursor`，保证两者互不误伤。
fn release_global_platform_lock(release_raw: bool, release_clip: bool) {
    if release_raw {
        #[cfg(windows)]
        win32_raw::release_global_raw_only();

        #[cfg(target_os = "macos")]
        macos_raw::release_association();
    }
    if release_clip {
        #[cfg(windows)]
        win32_raw::release_global_clip_only();
    }
    #[cfg(not(windows))]
    let _ = release_clip;
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = release_raw;
}

#[cfg(windows)]
mod win32_raw {
    use std::{
        collections::HashMap,
        sync::{
            Arc, Mutex, OnceLock,
            atomic::{AtomicBool, AtomicU8, Ordering},
        },
    };

    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::ClientToScreen,
        UI::{
            Input::{
                GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE,
                RAWINPUTHEADER, RID_INPUT, RIDEV_REMOVE, RIM_TYPEMOUSE, RegisterRawInputDevices,
            },
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                ClipCursor, GetClientRect, GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
                IsWindow, SetCursorPos, WA_INACTIVE, WM_ACTIVATE, WM_DISPLAYCHANGE,
                WM_ENTERSIZEMOVE, WM_EXITSIZEMOVE, WM_INPUT, WM_KILLFOCUS, WM_MOVE, WM_NCDESTROY,
                WM_SIZE,
            },
        },
    };

    use super::{ACTIVE_RAW_COUNT, PointerLockMode, RawMouseDeltaCallback, emit_split_raw_delta};

    const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
    const HID_USAGE_GENERIC_MOUSE: u16 = 0x02;
    const CURSOR_LOCK_SUBCLASS_ID: usize = 0x4E4E_444B;
    const SAFE_CLIP_INSET_PX: i32 = 8;

    struct Win32RawSlot {
        mode: AtomicU8,
        /// 窗口正处于系统拖动或缩放循环中；期间必须暂停围栏以免把拖动本身锁死在旧矩形内。
        in_size_move: AtomicBool,
        on_delta: Option<RawMouseDeltaCallback>,
    }

    impl Win32RawSlot {
        /// 读取当前槽位的指针约束模式。
        fn current_mode(&self) -> PointerLockMode {
            PointerLockMode::from_u8(self.mode.load(Ordering::Acquire))
        }
    }

    static SLOTS: OnceLock<Mutex<HashMap<isize, Arc<Win32RawSlot>>>> = OnceLock::new();

    fn slots() -> &'static Mutex<HashMap<isize, Arc<Win32RawSlot>>> {
        SLOTS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// 校验句柄非空、有效且归属当前进程，防止跨进程子类化或误操作外部窗口。
    fn validate_own_hwnd(hwnd_raw: isize) -> Option<HWND> {
        if hwnd_raw == 0 {
            return None;
        }
        let hwnd = hwnd_raw as HWND;
        // SAFETY: 仅查询窗口有效性及所属 PID，不修改外部窗口状态。
        unsafe {
            if IsWindow(hwnd) == 0 {
                return None;
            }
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == 0 || pid != std::process::id() {
                return None;
            }
        }
        Some(hwnd)
    }

    /// 校验窗口归属本进程、未最小化且当前处于前台激活态，防止后台或最小化窗口抢夺用户鼠标。
    fn validate_foreground_own_hwnd(hwnd_raw: isize) -> Option<HWND> {
        let hwnd = validate_own_hwnd(hwnd_raw)?;
        // SAFETY: `hwnd` 已由 `validate_own_hwnd` 确认属于本进程且有效。
        unsafe {
            if IsIconic(hwnd) != 0 || GetForegroundWindow() != hwnd {
                return None;
            }
        }
        Some(hwnd)
    }

    /// 在 GPUI STA 主线程为指定会话 `HWND` 无条件安装幂等子类过程，确保无 raw 回调的窗口也能响应围栏消息。
    pub(super) fn install_subclass_on_gui_thread(
        hwnd_raw: isize,
        on_delta: Option<RawMouseDeltaCallback>,
    ) {
        let Some(hwnd) = validate_own_hwnd(hwnd_raw) else {
            return;
        };
        {
            let mut guard = slots().lock().unwrap_or_else(|p| p.into_inner());
            let prev_mode = guard
                .get(&hwnd_raw)
                .map_or(PointerLockMode::Off.as_u8(), |s| {
                    s.mode.load(Ordering::Acquire)
                });
            let merged_cb =
                on_delta.or_else(|| guard.get(&hwnd_raw).and_then(|s| s.on_delta.clone()));
            guard.insert(
                hwnd_raw,
                Arc::new(Win32RawSlot {
                    mode: AtomicU8::new(prev_mode),
                    in_size_move: AtomicBool::new(false),
                    on_delta: merged_cb,
                }),
            );
        }
        // SAFETY: 仅在窗口所属本进程主线程安装子类化回调，生命周期由 `WM_NCDESTROY` 自动卸载闭合。
        unsafe {
            let _ = SetWindowSubclass(
                hwnd,
                Some(raw_input_subclass_proc),
                CURSOR_LOCK_SUBCLASS_ID,
                0,
            );
        }
    }

    /// 启用桌面绝对坐标窗口围栏：仅施加 `0px` 内缩 `ClipCursor`，不注册 `RAWINPUT` 也不移动鼠标光标。
    pub(super) fn activate_confine_for_hwnd(hwnd_raw: isize) -> bool {
        let Some(hwnd) = validate_foreground_own_hwnd(hwnd_raw) else {
            return false;
        };
        let slot = {
            let mut guard = slots().lock().unwrap_or_else(|p| p.into_inner());
            Arc::clone(guard.entry(hwnd_raw).or_insert_with(|| {
                Arc::new(Win32RawSlot {
                    mode: AtomicU8::new(PointerLockMode::Off.as_u8()),
                    in_size_move: AtomicBool::new(false),
                    on_delta: None,
                })
            }))
        };
        if !clip_hwnd_exact(hwnd) {
            return false;
        }
        slot.mode
            .store(PointerLockMode::ConfineToWindow.as_u8(), Ordering::Release);
        true
    }

    /// 为已绑定会话 `HWND` 启用 `RegisterRawInputDevices` 鼠标原始增量订阅、客户区中心回中与安全内缩 `ClipCursor`。
    pub(super) fn activate_relative_for_hwnd(
        hwnd_raw: isize,
        on_delta: RawMouseDeltaCallback,
    ) -> bool {
        let Some(hwnd) = validate_foreground_own_hwnd(hwnd_raw) else {
            return false;
        };

        let slot = {
            let mut guard = slots().lock().unwrap_or_else(|p| p.into_inner());
            if let Some(existing) = guard.get(&hwnd_raw)
                && existing.on_delta.is_some()
            {
                Arc::clone(existing)
            } else {
                let prev_mode = guard
                    .get(&hwnd_raw)
                    .map_or(PointerLockMode::Off.as_u8(), |s| {
                        s.mode.load(Ordering::Acquire)
                    });
                let created = Arc::new(Win32RawSlot {
                    mode: AtomicU8::new(prev_mode),
                    in_size_move: AtomicBool::new(false),
                    on_delta: Some(on_delta),
                });
                guard.insert(hwnd_raw, Arc::clone(&created));
                created
            }
        };

        let rid = RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: HID_USAGE_GENERIC_MOUSE,
            dwFlags: 0,
            hwndTarget: hwnd,
        };
        // SAFETY: 向当前会话窗口注册标准 HID 鼠标原始输入（`dwFlags = 0` 仅在窗口聚焦时投递 `WM_INPUT`）。
        let registered = unsafe {
            RegisterRawInputDevices(&rid, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32) != 0
        };
        if !registered {
            return false;
        }
        if !recenter_and_clip_hwnd(hwnd) {
            // 部分失败回滚：仅当全局没有其他活跃 RawInput 持有者时立即卸载刚注册的设备，避免泄漏。
            if ACTIVE_RAW_COUNT.load(Ordering::Acquire) == 0 {
                release_global_raw_only();
            }
            return false;
        }
        slot.mode
            .store(PointerLockMode::RelativeRaw.as_u8(), Ordering::Release);
        true
    }

    /// 停用指定会话窗口的锁鼠/围栏模式标记（可跨线程安全调用）。
    pub(super) fn deactivate_for_hwnd(hwnd_raw: isize) {
        if let Some(slot) = slots()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&hwnd_raw)
        {
            slot.mode
                .store(PointerLockMode::Off.as_u8(), Ordering::Release);
        }
    }

    /// 从全局映射表移除已销毁句柄槽位。
    pub(super) fn unregister_slot(hwnd_raw: isize) {
        if let Some(slot) = slots()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&hwnd_raw)
        {
            slot.mode
                .store(PointerLockMode::Off.as_u8(), Ordering::Release);
        }
    }

    /// 仅注销本进程鼠标 RawInput 订阅，保留系统 `ClipCursor` 围栏以便平滑回落至 `ConfineToWindow`。
    pub(super) fn release_global_raw_only() {
        let rid = RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: HID_USAGE_GENERIC_MOUSE,
            dwFlags: RIDEV_REMOVE,
            hwndTarget: std::ptr::null_mut(),
        };
        // SAFETY: `RIDEV_REMOVE` 要求 `hwndTarget == NULL`。
        unsafe {
            let _ = RegisterRawInputDevices(&rid, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32);
        }
    }

    /// 仅调用 `ClipCursor(NULL)` 释放系统光标围栏，不动 `RAWINPUT` 订阅。
    pub(super) fn release_global_clip_only() {
        // SAFETY: `ClipCursor(NULL)` 为 Win32 标准解锁调用。
        unsafe {
            let _ = ClipCursor(std::ptr::null());
        }
    }

    /// 计算精确客户区屏幕坐标（`0px` 内缩），仅调用 `ClipCursor` 围栏而不调用 `SetCursorPos`；
    /// 约束：远端四角及全屏顶部 `4px` 悬浮栏感应区必须可达，因此不能引入内缩边距。
    fn clip_hwnd_exact(hwnd: HWND) -> bool {
        // SAFETY: 校验窗口有效、未最小化且前台聚焦后，通过 `GetClientRect` + `ClientToScreen` 转换边界。
        unsafe {
            if IsWindow(hwnd) == 0 || IsIconic(hwnd) != 0 || GetForegroundWindow() != hwnd {
                return false;
            }
            let mut client: RECT = std::mem::zeroed();
            if GetClientRect(hwnd, &mut client) == 0
                || client.right <= client.left
                || client.bottom <= client.top
            {
                return false;
            }
            let mut top_left = POINT {
                x: client.left,
                y: client.top,
            };
            let mut bottom_right = POINT {
                x: client.right,
                y: client.bottom,
            };
            if ClientToScreen(hwnd, &mut top_left) == 0
                || ClientToScreen(hwnd, &mut bottom_right) == 0
            {
                return false;
            }
            let clip = RECT {
                left: top_left.x,
                top: top_left.y,
                right: bottom_right.x,
                bottom: bottom_right.y,
            };
            if clip.right <= clip.left || clip.bottom <= clip.top {
                return false;
            }
            ClipCursor(&clip) != 0
        }
    }

    /// 计算带 `8px` 安全内缩的客户区屏幕坐标，将隐藏光标回中并刷新 `ClipCursor` 边界，专供 `RelativeRaw`。
    fn recenter_and_clip_hwnd(hwnd: HWND) -> bool {
        // SAFETY: 校验窗口有效、未最小化且前台聚焦；通过 `GetClientRect` + `ClientToScreen` 精确转换坐标。
        unsafe {
            if IsWindow(hwnd) == 0 || IsIconic(hwnd) != 0 || GetForegroundWindow() != hwnd {
                return false;
            }
            let mut client: RECT = std::mem::zeroed();
            if GetClientRect(hwnd, &mut client) == 0 {
                return false;
            }
            let width = client.right - client.left;
            let height = client.bottom - client.top;
            if width <= SAFE_CLIP_INSET_PX * 2 || height <= SAFE_CLIP_INSET_PX * 2 {
                return false;
            }
            let mut top_left = POINT {
                x: client.left,
                y: client.top,
            };
            let mut bottom_right = POINT {
                x: client.right,
                y: client.bottom,
            };
            if ClientToScreen(hwnd, &mut top_left) == 0
                || ClientToScreen(hwnd, &mut bottom_right) == 0
            {
                return false;
            }
            let clip = RECT {
                left: top_left.x + SAFE_CLIP_INSET_PX,
                top: top_left.y + SAFE_CLIP_INSET_PX,
                right: bottom_right.x - SAFE_CLIP_INSET_PX,
                bottom: bottom_right.y - SAFE_CLIP_INSET_PX,
            };
            if clip.right <= clip.left || clip.bottom <= clip.top {
                return false;
            }
            let center_x = (clip.left + clip.right) / 2;
            let center_y = (clip.top + clip.bottom) / 2;
            let _ = ClipCursor(&clip);
            let _ = SetCursorPos(center_x, center_y);
            true
        }
    }

    /// 按槽位当前模式刷新对应光标围栏；若窗口已失焦或最小化导致刷新失败，立即解除 `ClipCursor`。
    fn refresh_clip_for_mode(hwnd: HWND, mode: PointerLockMode) {
        let ok = match mode {
            PointerLockMode::Off => return,
            PointerLockMode::ConfineToWindow => clip_hwnd_exact(hwnd),
            PointerLockMode::RelativeRaw => recenter_and_clip_hwnd(hwnd),
        };
        if !ok {
            unsafe {
                let _ = ClipCursor(std::ptr::null());
            }
        }
    }

    /// 查询指定窗口槽位快照（短临界区拷贝，不在锁内调用 Win32 API 或回调）。
    fn lookup_slot(hwnd_key: isize) -> Option<Arc<Win32RawSlot>> {
        slots()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&hwnd_key)
            .cloned()
    }

    /// 会话窗口子类化回调：按模式隔离处理 `WM_INPUT`、窗口几何变化动态围栏刷新及失焦/销毁无条件解锁。
    unsafe extern "system" fn raw_input_subclass_proc(
        hwnd: HWND,
        umsg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _uidsubclass: usize,
        _dwrefdata: usize,
    ) -> LRESULT {
        let hwnd_key = hwnd as isize;
        match umsg {
            WM_INPUT => {
                if let Some(slot) = lookup_slot(hwnd_key)
                    && slot.current_mode() == PointerLockMode::RelativeRaw
                    && let Some(cb) = &slot.on_delta
                {
                    let mut raw: RAWINPUT = unsafe { std::mem::zeroed() };
                    let mut size = std::mem::size_of::<RAWINPUT>() as u32;
                    let copied = unsafe {
                        GetRawInputData(
                            lparam as HRAWINPUT,
                            RID_INPUT,
                            (&mut raw as *mut RAWINPUT).cast(),
                            &mut size,
                            std::mem::size_of::<RAWINPUTHEADER>() as u32,
                        )
                    };
                    if copied != u32::MAX && raw.header.dwType == RIM_TYPEMOUSE {
                        let mouse = unsafe { raw.data.mouse };
                        if (mouse.usFlags & MOUSE_MOVE_ABSOLUTE) == 0
                            && (mouse.lLastX != 0 || mouse.lLastY != 0)
                        {
                            emit_split_raw_delta(mouse.lLastX, mouse.lLastY, &**cb);
                            let _ = recenter_and_clip_hwnd(hwnd);
                        }
                    }
                }
            }
            WM_ENTERSIZEMOVE => {
                if let Some(slot) = lookup_slot(hwnd_key) {
                    slot.in_size_move.store(true, Ordering::Release);
                }
                unsafe {
                    let _ = ClipCursor(std::ptr::null());
                }
            }
            WM_EXITSIZEMOVE => {
                if let Some(slot) = lookup_slot(hwnd_key) {
                    slot.in_size_move.store(false, Ordering::Release);
                    refresh_clip_for_mode(hwnd, slot.current_mode());
                }
            }
            WM_SIZE | WM_MOVE | WM_DISPLAYCHANGE => {
                if let Some(slot) = lookup_slot(hwnd_key)
                    && !slot.in_size_move.load(Ordering::Acquire)
                {
                    refresh_clip_for_mode(hwnd, slot.current_mode());
                }
            }
            WM_KILLFOCUS => {
                if let Some(slot) = lookup_slot(hwnd_key) {
                    slot.in_size_move.store(false, Ordering::Release);
                }
                unsafe {
                    let _ = ClipCursor(std::ptr::null());
                }
            }
            WM_ACTIVATE => {
                let state = (wparam & 0xFFFF) as u32;
                if state == WA_INACTIVE {
                    if let Some(slot) = lookup_slot(hwnd_key) {
                        slot.in_size_move.store(false, Ordering::Release);
                    }
                    unsafe {
                        let _ = ClipCursor(std::ptr::null());
                    }
                } else if let Some(slot) = lookup_slot(hwnd_key)
                    && !slot.in_size_move.load(Ordering::Acquire)
                {
                    match slot.current_mode() {
                        PointerLockMode::ConfineToWindow => {
                            let _ = clip_hwnd_exact(hwnd);
                        }
                        PointerLockMode::RelativeRaw => {
                            let _ = recenter_and_clip_hwnd(hwnd);
                        }
                        PointerLockMode::Off => {}
                    }
                }
            }
            WM_NCDESTROY => {
                if let Some(slot) = lookup_slot(hwnd_key) {
                    slot.in_size_move.store(false, Ordering::Release);
                }
                unregister_slot(hwnd_key);
                unsafe {
                    let _ = ClipCursor(std::ptr::null());
                    let _ = RemoveWindowSubclass(
                        hwnd,
                        Some(raw_input_subclass_proc),
                        CURSOR_LOCK_SUBCLASS_ID,
                    );
                }
            }
            _ => {}
        }
        unsafe { DefSubclassProc(hwnd, umsg, wparam, lparam) }
    }
}

#[cfg(test)]
mod tests {
    use super::{LockCounts, PointerLockMode};

    #[test]
    fn full_mode_cycle_separates_raw_and_clip_releases() {
        let mut counts = LockCounts::default();

        // Off -> ConfineToWindow: 仅增加 clip 计数，不占用 raw。
        assert_eq!(
            counts.transition_mode(PointerLockMode::Off, PointerLockMode::ConfineToWindow),
            (false, false)
        );
        assert_eq!(counts, LockCounts { raw: 0, clip: 1 });

        // ConfineToWindow -> RelativeRaw: 增加 raw，clip 保持 1。
        assert_eq!(
            counts.transition_mode(
                PointerLockMode::ConfineToWindow,
                PointerLockMode::RelativeRaw
            ),
            (false, false)
        );
        assert_eq!(counts, LockCounts { raw: 1, clip: 1 });

        // RelativeRaw -> ConfineToWindow: 仅释放 raw，必须保留 clip 围栏不断开。
        assert_eq!(
            counts.transition_mode(
                PointerLockMode::RelativeRaw,
                PointerLockMode::ConfineToWindow
            ),
            (true, false)
        );
        assert_eq!(counts, LockCounts { raw: 0, clip: 1 });

        // ConfineToWindow -> Off: 仅释放 clip，不得重复触发 raw 卸载。
        assert_eq!(
            counts.transition_mode(PointerLockMode::ConfineToWindow, PointerLockMode::Off),
            (false, true)
        );
        assert_eq!(counts, LockCounts { raw: 0, clip: 0 });
    }

    #[test]
    fn relative_raw_to_off_releases_both_resources() {
        let mut counts = LockCounts::default();
        assert_eq!(
            counts.transition_mode(PointerLockMode::Off, PointerLockMode::RelativeRaw),
            (false, false)
        );
        assert_eq!(counts, LockCounts { raw: 1, clip: 1 });

        assert_eq!(
            counts.transition_mode(PointerLockMode::RelativeRaw, PointerLockMode::Off),
            (true, true)
        );
        assert_eq!(counts, LockCounts { raw: 0, clip: 0 });
    }

    #[test]
    fn duplicate_transitions_are_idempotent() {
        let mut counts = LockCounts::default();
        assert_eq!(
            counts.transition_mode(PointerLockMode::Off, PointerLockMode::Off),
            (false, false)
        );
        assert_eq!(counts, LockCounts { raw: 0, clip: 0 });

        assert_eq!(
            counts.transition_mode(PointerLockMode::Off, PointerLockMode::ConfineToWindow),
            (false, false)
        );
        assert_eq!(
            counts.transition_mode(
                PointerLockMode::ConfineToWindow,
                PointerLockMode::ConfineToWindow
            ),
            (false, false)
        );
        assert_eq!(counts, LockCounts { raw: 0, clip: 1 });

        assert_eq!(
            counts.transition_mode(
                PointerLockMode::ConfineToWindow,
                PointerLockMode::RelativeRaw
            ),
            (false, false)
        );
        assert_eq!(
            counts.transition_mode(PointerLockMode::RelativeRaw, PointerLockMode::RelativeRaw),
            (false, false)
        );
        assert_eq!(counts, LockCounts { raw: 1, clip: 1 });
    }

    #[test]
    fn multi_window_refcounts_only_release_when_last_holder_exits() {
        let mut counts = LockCounts::default();

        // 窗口 A 开启 ConfineToWindow，窗口 B 开启 RelativeRaw。
        assert_eq!(
            counts.transition_mode(PointerLockMode::Off, PointerLockMode::ConfineToWindow),
            (false, false)
        );
        assert_eq!(
            counts.transition_mode(PointerLockMode::Off, PointerLockMode::RelativeRaw),
            (false, false)
        );
        assert_eq!(counts, LockCounts { raw: 1, clip: 2 });

        // 窗口 B 降级为 ConfineToWindow：raw 归零可释放，但 clip 仍有 2 个持有者。
        assert_eq!(
            counts.transition_mode(
                PointerLockMode::RelativeRaw,
                PointerLockMode::ConfineToWindow
            ),
            (true, false)
        );
        assert_eq!(counts, LockCounts { raw: 0, clip: 2 });

        // 窗口 A 退出：clip 仍为 1，不得释放全局围栏。
        assert_eq!(
            counts.transition_mode(PointerLockMode::ConfineToWindow, PointerLockMode::Off),
            (false, false)
        );
        assert_eq!(counts, LockCounts { raw: 0, clip: 1 });

        // 窗口 B 退出：最后一个围栏持有者归零，才释放 ClipCursor。
        assert_eq!(
            counts.transition_mode(PointerLockMode::ConfineToWindow, PointerLockMode::Off),
            (false, true)
        );
        assert_eq!(counts, LockCounts { raw: 0, clip: 0 });
    }

    #[test]
    fn set_mode_reports_actual_applied_state() {
        let handle = super::new_pointer_lock_handle();
        assert!(handle.set_mode(PointerLockMode::Off));
        // 未绑定真实前台 HWND 且无 raw 回调时，开启围栏或相对锁鼠必须诚实返回 false 并保持 Off。
        assert!(!handle.set_mode(PointerLockMode::ConfineToWindow));
        assert_eq!(handle.current_mode(), PointerLockMode::Off);
        assert!(!handle.set_mode(PointerLockMode::RelativeRaw));
        assert_eq!(handle.current_mode(), PointerLockMode::Off);
    }
}
