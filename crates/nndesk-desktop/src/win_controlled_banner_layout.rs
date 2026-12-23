//! Windows 被控悬浮胶囊的工作区定位、生命周期表与原生窗口配置辅助：
//! 负责多屏 `rcWork` 物理像素定位/锚点恢复、重复配置幂等、HWND 复用代次隔离、
//! 会话内安全自动避让执行，以及置顶/`WDA_NONE`/subclass 安装/无焦点显示等原生窗口操作。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};

use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
        MonitorFromPoint, MonitorFromWindow,
    },
    UI::{
        HiDpi::{GetDpiForSystem, GetDpiForWindow},
        Input::KeyboardAndMouse::GetCapture,
        WindowsAndMessaging::{
            GWL_EXSTYLE, GetCursorPos, GetWindowLongPtrW, GetWindowRect, HWND_TOPMOST,
            IsWindowVisible, SPI_GETWORKAREA, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE, SWP_NOZORDER, SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos,
            ShowWindow, SystemParametersInfoW, WDA_NONE, WS_EX_NOACTIVATE,
        },
    },
};

use crate::controlled_banner_prefs::ControlledBannerAnchor;

pub(crate) use super::controlled_banner_geometry::{
    BannerScreenRect, STANDARD_DPI, WorkAreaRect, compute_anchor_from_rect, compute_avoidance_rect,
    compute_banner_rect_for_anchor, compute_banner_rect_for_observed_dpi, point_in_rect,
};
pub use super::controlled_banner_input::TaggedConsumptionSnapshot;
use super::controlled_banner_input::{
    BannerInputContext, BannerInputEvent, BannerInputState, BannerOutcome, InputOrigin,
};

/// 锚点持久化回调：仅在释放所有状态锁且经 Windows 本地拖动证明后调用，严禁同步写盘。
pub(crate) type BannerAnchorCallback = Arc<dyn Fn(ControlledBannerAnchor) + Send + Sync>;

/// 配置/定位计划：重复配置沿用同一代次与 subclass，仅首次需要真正安装 subclass。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ConfigurePlan {
    pub generation: usize,
    pub install_subclass: bool,
}

/// 生命周期表条目：绑定 HWND 代次、subclass 安装态、首次定位态、独立输入状态机与锚点回调。
pub(crate) struct BannerWindowEntry {
    pub generation: usize,
    pub subclass_installed: bool,
    pub positioned: bool,
    pub input: BannerInputState,
    pub on_anchor_committed: Option<BannerAnchorCallback>,
}

/// 纯生命周期表：集中管理重复配置幂等、销毁清理与 HWND 复用代次隔离。
#[derive(Default)]
pub(crate) struct BannerLifecycleTable {
    entries: HashMap<isize, BannerWindowEntry>,
    next_generation: usize,
}

impl BannerLifecycleTable {
    /// 登记或复用窗口配置：已存在则保持原代次/定位/输入状态，重复调用绝不重置。
    pub(crate) fn configure(&mut self, hwnd: isize) -> ConfigurePlan {
        if let Some(entry) = self.entries.get(&hwnd) {
            return ConfigurePlan {
                generation: entry.generation,
                install_subclass: !entry.subclass_installed,
            };
        }
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let generation = self.next_generation;
        self.entries.insert(
            hwnd,
            BannerWindowEntry {
                generation,
                subclass_installed: false,
                positioned: false,
                input: BannerInputState::new(hwnd),
                on_anchor_committed: None,
            },
        );
        ConfigurePlan {
            generation,
            install_subclass: true,
        }
    }

    /// 标记指定代次的 subclass 已安装；代次不匹配（窗口已销毁重建）时拒绝并返回 false。
    pub(crate) fn mark_subclass_installed(&mut self, hwnd: isize, generation: usize) -> bool {
        if let Some(entry) = self.entries.get_mut(&hwnd)
            && entry.generation == generation
        {
            entry.subclass_installed = true;
            return true;
        }
        false
    }

    /// 移除指定代次的窗口条目；仅代次匹配才删除，防止旧窗口销毁回调误删复用后的新窗口状态。
    pub(crate) fn remove_window(&mut self, hwnd: isize, generation: usize) -> bool {
        if self
            .entries
            .get(&hwnd)
            .is_some_and(|entry| entry.generation == generation)
        {
            self.entries.remove(&hwnd);
            true
        } else {
            false
        }
    }

    /// 按 HWND 移除任意代次条目，供配置失败回滚与 HWND 复用清理使用。
    pub(crate) fn remove_window_any(&mut self, hwnd: isize) -> bool {
        self.entries.remove(&hwnd).is_some()
    }

    /// 绑定或清除该窗口的本地拖动锚点持久化回调。
    pub(crate) fn set_anchor_callback(
        &mut self,
        hwnd: isize,
        callback: Option<BannerAnchorCallback>,
    ) {
        if let Some(entry) = self.entries.get_mut(&hwnd) {
            entry.on_anchor_committed = callback;
        }
    }

    /// 仅在代次匹配时克隆锚点回调，供锁外调用。
    pub(crate) fn clone_anchor_callback(
        &self,
        hwnd: isize,
        generation: usize,
    ) -> Option<BannerAnchorCallback> {
        let entry = self.entries.get(&hwnd)?;
        if entry.generation != generation {
            return None;
        }
        entry.on_anchor_committed.clone()
    }

    /// 读取指定窗口已消费的 NndeskTagged 消息数（只读观测）。
    pub(crate) fn tagged_consumed_count(&self, hwnd: isize) -> u64 {
        self.entries
            .get(&hwnd)
            .map(|entry| entry.input.tagged_consumed_count())
            .unwrap_or(0)
    }

    /// 读取指定窗口的分类消费快照；窗口不存在时返回全零，保持失败关闭的只读语义。
    pub(crate) fn tagged_consumption_snapshot(&self, hwnd: isize) -> TaggedConsumptionSnapshot {
        self.entries
            .get(&hwnd)
            .map(|entry| entry.input.tagged_consumption_snapshot())
            .unwrap_or_default()
    }

    /// 向匹配代次的窗口状态机派发消息；缺失或代次不匹配返回 None 表示旧 subclass 已失效。
    pub(crate) fn process_message(
        &mut self,
        hwnd: isize,
        generation: usize,
        origin: InputOrigin,
        event: BannerInputEvent,
        ctx: BannerInputContext,
    ) -> Option<BannerOutcome> {
        let entry = self.entries.get_mut(&hwnd)?;
        if entry.generation != generation {
            return None;
        }
        Some(entry.input.process(origin, event, ctx))
    }

    /// 普通鼠标抬起转发完成后清理保护位与未消费授权；代次不匹配时安全忽略。
    pub(crate) fn finish_forwarded_mouse_up(&mut self, hwnd: isize, generation: usize) {
        if let Some(entry) = self.entries.get_mut(&hwnd)
            && entry.generation == generation
        {
            entry.input.finish_forwarded_mouse_up();
        }
    }

    /// 清除匹配窗口与生命周期代次的拖动状态，供 Win32 捕获建立失败后的锁外回滚使用。
    pub(crate) fn clear_drag(&mut self, hwnd: isize, generation: usize) {
        if let Some(entry) = self.entries.get_mut(&hwnd)
            && entry.generation == generation
        {
            entry.input.clear_drag();
        }
    }

    /// 校验在途避让请求仍匹配窗口代次且当前无任何本地交互态。
    pub(crate) fn can_execute_pending_avoidance(&mut self, hwnd: isize, generation: usize) -> bool {
        let Some(entry) = self.entries.get_mut(&hwnd) else {
            return false;
        };
        if entry.generation != generation || !entry.input.has_pending_avoidance() {
            return false;
        }
        if !entry.input.is_idle_for_avoidance() {
            entry.input.cancel_pending_avoidance();
            return false;
        }
        true
    }

    /// 记录延迟避让执行完成（含放弃），统一进入冷却并锁定原地防振荡。
    pub(crate) fn finish_avoidance_attempt(
        &mut self,
        hwnd: isize,
        generation: usize,
        now_ms: u64,
        from_rect: BannerScreenRect,
    ) {
        if let Some(entry) = self.entries.get_mut(&hwnd)
            && entry.generation == generation
        {
            entry.input.finish_avoidance_attempt(now_ms, from_rect);
        }
    }

    /// 取消匹配代次的在途避让请求（如执行前发现捕获态或指针已离开）。
    pub(crate) fn cancel_pending_avoidance(&mut self, hwnd: isize, generation: usize) {
        if let Some(entry) = self.entries.get_mut(&hwnd)
            && entry.generation == generation
        {
            entry.input.cancel_pending_avoidance();
        }
    }

    /// 清空指定窗口的全部临时避让状态（最后一个被控会话断开时调用）。
    pub(crate) fn reset_avoidance(&mut self, hwnd: isize) {
        if let Some(entry) = self.entries.get_mut(&hwnd) {
            entry.input.reset_avoidance();
        }
    }

    /// 查询窗口当前本地按下代次；窗口或生命周期表项缺失时失败关闭。
    pub(crate) fn active_local_press_generation(&self, hwnd: isize) -> Option<u64> {
        self.entries
            .get(&hwnd)
            .and_then(|entry| entry.input.active_local_press_generation(hwnd))
    }

    /// 按手势代次消费一次性授权；授权无论匹配与否都会从窗口状态中清空。
    pub(crate) fn take_action_authorization_for_generation(
        &mut self,
        hwnd: isize,
        expected_generation: u64,
    ) -> bool {
        self.entries.get_mut(&hwnd).is_some_and(|entry| {
            entry
                .input
                .take_action_authorization_for_generation(hwnd, expected_generation)
        })
    }

    /// 消费指定窗口的一次性本地动作授权；表项不存在即返回 false（失败关闭）。
    pub(crate) fn take_action_authorization(&mut self, hwnd: isize) -> bool {
        self.entries
            .get_mut(&hwnd)
            .is_some_and(|entry| entry.input.take_action_authorization(hwnd))
    }

    /// 仅当窗口已配置且从未定位过时允许首次定位，后续会话刷新不得重置本地拖动位置。
    pub(crate) fn should_position_initial(&self, hwnd: isize) -> bool {
        self.entries
            .get(&hwnd)
            .is_some_and(|entry| !entry.positioned)
    }

    /// 记录窗口已完成初次定位。
    pub(crate) fn mark_positioned(&mut self, hwnd: isize) {
        if let Some(entry) = self.entries.get_mut(&hwnd) {
            entry.positioned = true;
        }
    }

    /// 查询窗口是否处于配置且已安装输入保护 subclass 的状态。
    pub(crate) fn is_subclass_installed(&self, hwnd: isize) -> bool {
        self.entries
            .get(&hwnd)
            .is_some_and(|entry| entry.subclass_installed)
    }
}

/// 全进程生命周期表；只在纯状态计算期间持锁，绝不跨 Win32 可重入 API 持锁。
fn banner_states() -> &'static Mutex<BannerLifecycleTable> {
    static STATES: OnceLock<Mutex<BannerLifecycleTable>> = OnceLock::new();
    STATES.get_or_init(|| Mutex::new(BannerLifecycleTable::default()))
}

/// 获取状态表锁并吞掉毒锁，避免线程 panic 后后续窗口配置永久不可用。
pub(super) fn lock_states() -> MutexGuard<'static, BannerLifecycleTable> {
    banner_states()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 查询主屏工作区物理像素 rcWork：优先 MonitorFromPoint(0,0) 主屏信息，失败回退 SPI_GETWORKAREA。
fn query_primary_work_area() -> Option<WorkAreaRect> {
    // SAFETY: 均为只读系统查询；MONITORINFO.cbSize 按规范初始化。
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        if !monitor.is_null() {
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut info) != 0 {
                return Some(WorkAreaRect {
                    left: info.rcWork.left,
                    top: info.rcWork.top,
                    right: info.rcWork.right,
                    bottom: info.rcWork.bottom,
                });
            }
        }
        let mut rect: RECT = std::mem::zeroed();
        if SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut rect as *mut RECT).cast(), 0) != 0 {
            return Some(WorkAreaRect {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            });
        }
    }
    None
}

/// 查询窗口当前所在显示器的工作区物理像素 rcWork；失败时回退主屏工作区。
fn query_window_work_area(hwnd: HWND) -> Option<WorkAreaRect> {
    // SAFETY: 只读多屏信息查询；MONITORINFO.cbSize 按规范初始化。
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if !monitor.is_null() {
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut info) != 0 {
                return Some(WorkAreaRect {
                    left: info.rcWork.left,
                    top: info.rcWork.top,
                    right: info.rcWork.right,
                    bottom: info.rcWork.bottom,
                });
            }
        }
    }
    query_primary_work_area()
}

/// 读取窗口当前物理外框矩形；查询失败返回 None。
pub(super) fn query_window_rect(hwnd: HWND) -> Option<BannerScreenRect> {
    let mut rect: RECT = unsafe { std::mem::zeroed() };
    // SAFETY: hwnd 有效，GetWindowRect 只读写入栈上矩形。
    if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
        return None;
    }
    Some(BannerScreenRect {
        x: rect.left,
        y: rect.top,
        width: rect.right - rect.left,
        height: rect.bottom - rect.top,
    })
}

/// 读取窗口当前 DPI；查询失败时回退系统 DPI，最后回退 96，保证纯计算仍有确定输入。
fn window_dpi(hwnd: HWND) -> u32 {
    // SAFETY: 只读 DPI 查询。
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        if dpi != 0 {
            return dpi;
        }
        let system_dpi = GetDpiForSystem();
        if system_dpi != 0 {
            system_dpi
        } else {
            STANDARD_DPI as u32
        }
    }
}

/// 按物理像素矩形设置胶囊窗口位置与尺寸，不改变 Z 序且不激活窗口。
fn set_banner_window_rect(hwnd: HWND, rect: BannerScreenRect) -> bool {
    // SAFETY: hwnd 已验证存活；仅设置位置/尺寸且不改变 Z 序、不激活窗口。
    unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        ) != 0
    }
}

/// 锁外响应本地拖动提交：读取最终落定矩形与当前显示器 rcWork，计算定点锚点后回调异步落盘。
pub(super) fn notify_drag_committed(hwnd: HWND, generation: usize, fallback_origin: (i32, i32)) {
    let callback = lock_states().clone_anchor_callback(hwnd as isize, generation);
    let Some(callback) = callback else {
        return;
    };
    let Some(work) = query_window_work_area(hwnd) else {
        return;
    };
    let rect = query_window_rect(hwnd).unwrap_or(BannerScreenRect {
        x: fallback_origin.0,
        y: fallback_origin.1,
        width: 0,
        height: 0,
    });
    if rect.width <= 0 || rect.height <= 0 {
        return;
    }
    let anchor = compute_anchor_from_rect(work, rect);
    callback(anchor);
}

/// 锁外执行延迟安全避让：重新校验代次、空闲态、捕获态、指针命中与目标安全位，绝不落盘。
pub(super) fn execute_pending_avoidance(hwnd: HWND, generation: usize, now_ms: u64) {
    let raw_hwnd = hwnd as isize;
    if !lock_states().can_execute_pending_avoidance(raw_hwnd, generation) {
        return;
    }
    // 若本地窗口捕获已激活，放弃避让。
    // SAFETY: 只读查询当前线程捕获句柄。
    if !unsafe { GetCapture() }.is_null() {
        lock_states().cancel_pending_avoidance(raw_hwnd, generation);
        return;
    }
    let Some(current_rect) = query_window_rect(hwnd) else {
        lock_states().cancel_pending_avoidance(raw_hwnd, generation);
        return;
    };
    let mut cursor: POINT = unsafe { std::mem::zeroed() };
    // SAFETY: 只读查询当前物理屏幕光标位置。
    if unsafe { GetCursorPos(&mut cursor) } == 0 {
        lock_states().cancel_pending_avoidance(raw_hwnd, generation);
        return;
    }
    let cursor_pt = (cursor.x, cursor.y);
    if !point_in_rect(cursor_pt, current_rect) {
        lock_states().cancel_pending_avoidance(raw_hwnd, generation);
        return;
    }
    let Some(work) = query_window_work_area(hwnd) else {
        lock_states().finish_avoidance_attempt(raw_hwnd, generation, now_ms, current_rect);
        return;
    };
    let dpi = window_dpi(hwnd);
    if let Some(target_rect) = compute_avoidance_rect(work, current_rect, cursor_pt, dpi) {
        let _ = set_banner_window_rect(hwnd, target_rect);
    }
    // 无论实际移动还是因空间不足放弃，统一进入冷却并锁定旧停靠区防止高频振荡。
    lock_states().finish_avoidance_attempt(raw_hwnd, generation, now_ms, current_rect);
}

/// 配置失败回滚：卸载 subclass 并清空状态表，保证失败窗口不会残留可交互保护状态。
fn rollback_banner_window(raw_hwnd: isize, hwnd: HWND) {
    // SAFETY: hwnd 已核验；卸载本模块 subclass 即使未安装也无害。
    let _ = super::controlled_banner_subclass::uninstall_subclass(hwnd);
    lock_states().remove_window_any(raw_hwnd);
}

/// 配置原生胶囊窗口：置顶、WDA_NONE、WS_EX_NOACTIVATE 与 subclass 安装必须全部成功才返回 true。
/// 任一步失败均回滚 subclass 与状态表，调用方必须 fail-closed，绝不显示按钮失效的残缺胶囊。
pub fn configure_host_controlled_banner_native_window(raw_hwnd: isize) -> bool {
    let Some(hwnd) = super::resolve_verified_own_raw_hwnd(raw_hwnd) else {
        return false;
    };
    // SAFETY: hwnd 已核验为当前进程存活窗口；以下仅更新样式、置顶层级与采集亲和性。
    let attributes_ok = unsafe {
        let topmost_ok = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        ) != 0;
        let affinity_ok = SetWindowDisplayAffinity(hwnd, WDA_NONE) != 0;
        let current_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, current_ex | WS_EX_NOACTIVATE as isize);
        let verified_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let noactivate_ok = (verified_ex & WS_EX_NOACTIVATE as isize) != 0;
        topmost_ok && affinity_ok && noactivate_ok
    };
    if !attributes_ok {
        tracing::warn!("被控悬浮胶囊窗原生属性配置失败，执行 fail-closed 回滚");
        rollback_banner_window(raw_hwnd, hwnd);
        return false;
    }
    let plan = lock_states().configure(raw_hwnd);
    if !plan.install_subclass {
        return true;
    }
    if super::controlled_banner_subclass::install_subclass(hwnd, plan.generation)
        && lock_states().mark_subclass_installed(raw_hwnd, plan.generation)
    {
        return true;
    }
    tracing::warn!("为被控悬浮胶囊窗安装同线程输入保护 subclass 失败，执行 fail-closed 回滚");
    rollback_banner_window(raw_hwnd, hwnd);
    false
}

/// 仅首次创建时按默认标准态与底部居中定位（保留给既有调用与 Win32 回归测试）。
pub fn position_host_controlled_banner_initial(raw_hwnd: isize) -> bool {
    position_host_controlled_banner_initial_with_prefs(raw_hwnd, false, None)
}

/// 仅首次创建时按当前偏好（收起态 + 可选锚点）在主屏 rcWork 定位；混合 DPI 最多二次收敛一次。
/// 重复会话刷新绝不再调用以保留本地拖动后的位置。
pub fn position_host_controlled_banner_initial_with_prefs(
    raw_hwnd: isize,
    collapsed: bool,
    anchor: Option<ControlledBannerAnchor>,
) -> bool {
    let Some(hwnd) = super::resolve_verified_own_raw_hwnd(raw_hwnd) else {
        return false;
    };
    if !lock_states().should_position_initial(raw_hwnd) {
        return false;
    }
    let Some(work) = query_primary_work_area() else {
        tracing::warn!("读取主屏工作区失败，无法定位被控悬浮胶囊窗");
        return false;
    };
    let initial_dpi = window_dpi(hwnd);
    let first = compute_banner_rect_for_anchor(work, initial_dpi, collapsed, anchor);
    if query_window_rect(hwnd) != Some(first) && !set_banner_window_rect(hwnd, first) {
        tracing::warn!("首次定位被控悬浮胶囊窗失败（SetWindowPos 返回 0）");
        return false;
    }
    // 跨屏混合 DPI：首次 SetWindowPos 已把窗口移到目标屏，最多执行一次观察 DPI 二次收敛。
    let observed_dpi = window_dpi(hwnd);
    let final_rect =
        compute_banner_rect_for_observed_dpi(work, initial_dpi, observed_dpi, collapsed, anchor);
    if final_rect != first && !set_banner_window_rect(hwnd, final_rect) {
        tracing::warn!("混合 DPI 二次收敛定位失败（SetWindowPos 返回 0）");
        return false;
    }
    lock_states().mark_positioned(raw_hwnd);
    true
}

/// 在收起/展开切换时按当前显示器 rcWork 与已保存锚点单点提交最终物理矩形。
/// 若目标矩形与当前一致则跳过 SetWindowPos 避免闪烁与重入；混合 DPI 最多二次收敛一次。
pub fn apply_host_controlled_banner_layout(
    raw_hwnd: isize,
    collapsed: bool,
    anchor: Option<ControlledBannerAnchor>,
) -> bool {
    let Some(hwnd) = super::resolve_verified_own_raw_hwnd(raw_hwnd) else {
        return false;
    };
    let Some(work) = query_window_work_area(hwnd) else {
        tracing::warn!("读取当前显示器工作区失败，无法更新被控悬浮胶囊尺寸");
        return false;
    };
    let initial_dpi = window_dpi(hwnd);
    let first = compute_banner_rect_for_anchor(work, initial_dpi, collapsed, anchor);
    if query_window_rect(hwnd) == Some(first) {
        return true;
    }
    if !set_banner_window_rect(hwnd, first) {
        tracing::warn!("切换被控悬浮胶囊收起/展开布局失败（SetWindowPos 返回 0）");
        return false;
    }
    let observed_dpi = window_dpi(hwnd);
    let final_rect =
        compute_banner_rect_for_observed_dpi(work, initial_dpi, observed_dpi, collapsed, anchor);
    if final_rect != first && !set_banner_window_rect(hwnd, final_rect) {
        tracing::warn!("切换胶囊布局后混合 DPI 二次收敛失败（SetWindowPos 返回 0）");
        return false;
    }
    true
}

/// 隐藏创建并完成首帧绘制后无焦点显示窗口；以实际可见态校验成功，ShowWindow 返回 0 不误判失败。
pub fn show_host_controlled_banner_no_activate(raw_hwnd: isize) -> bool {
    let Some(hwnd) = super::resolve_verified_own_raw_hwnd(raw_hwnd) else {
        return false;
    };
    // SAFETY: hwnd 已核验；仅无焦点显示窗口，随后以只读 IsWindowVisible 校验真实可见态。
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        IsWindowVisible(hwnd) != 0
    }
}

/// 注册或清除被控胶囊本地拖动锚点提交回调（仅在 Windows 本地证明拖动结束后触发）。
pub(crate) fn set_host_controlled_banner_anchor_callback(
    raw_hwnd: isize,
    callback: Option<BannerAnchorCallback>,
) {
    lock_states().set_anchor_callback(raw_hwnd, callback);
}

/// 清空指定胶囊窗口的临时会话避让状态（最后一个被控会话断开时调用）。
pub fn reset_host_controlled_banner_avoidance(raw_hwnd: isize) {
    lock_states().reset_avoidance(raw_hwnd);
}

/// 查询胶囊窗口当前本地左键按下手势代次，状态缺失时返回 None。
pub fn active_host_controlled_banner_local_press_generation(raw_hwnd: isize) -> Option<u64> {
    lock_states().active_local_press_generation(raw_hwnd)
}

/// 按本地手势代次消费胶囊窗口的一次性动作授权，任意身份/代次不匹配都返回 false。
pub fn take_host_controlled_banner_action_authorization_for_generation(
    raw_hwnd: isize,
    expected_generation: u64,
) -> bool {
    lock_states().take_action_authorization_for_generation(raw_hwnd, expected_generation)
}

/// 消费窗口一次性本地动作授权；不重读 GetMessageExtraInfo()，不做任何全局来源猜测。
pub fn take_host_controlled_banner_action_authorization(raw_hwnd: isize) -> bool {
    lock_states().take_action_authorization(raw_hwnd)
}

/// 查询窗口输入保护 subclass 是否已安装（供真实 Win32 回归及诊断核验清理状态）。
pub fn is_host_controlled_banner_input_installed(raw_hwnd: isize) -> bool {
    lock_states().is_subclass_installed(raw_hwnd)
}

/// 读取指定窗口已被 subclass 消费的 NndeskTagged 消息数（正向观测，供真实 SendInput 验收）。
pub fn host_controlled_banner_tagged_consumed_count(raw_hwnd: isize) -> u64 {
    lock_states().tagged_consumed_count(raw_hwnd)
}

/// 读取指定窗口的分类注入消费快照（正向观测，供真实 SendInput 验收）。
pub fn host_controlled_banner_tagged_consumption_snapshot(
    raw_hwnd: isize,
) -> TaggedConsumptionSnapshot {
    lock_states().tagged_consumption_snapshot(raw_hwnd)
}
