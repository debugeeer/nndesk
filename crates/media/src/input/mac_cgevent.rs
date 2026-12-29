//! macOS 原生 `CGEvent` 键鼠输入注入器与跨平台纯坐标/Unicode 分块策略：
//! - 跨平台纯函数层（无平台 `cfg` 门控）：Retina 逻辑点坐标换算、双击/三击 `clickState` 状态机、
//!   权威 `CGEventFlags` 防污染计算、滚轮 `Pixel`/`Line` 与 `Shift+Scroll` 换算、
//!   Grapheme 簇感知且单次不超过 20 个 UTF-16 码元的 Unicode 分块器；
//! - macOS 平台层：纯 Rust `extern "C"` 薄 FFI 对接 `CoreGraphics`/`CoreFoundation`，消费
//!   `nndesk_protocol::hid::hid_to_mac_keycode`，完整支持拖拽 `*MouseDragged`、中/侧键（button 2/3/4）、
//!   CapsLock 同步、相对鼠标 `kCGMouseEventDeltaX/Y`、`update_displays` 与 `release_all_modifiers`。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

use nndesk_application::ports::media::DisplayInfo;
use nndesk_protocol::{ModifierFlags, MouseButton, hid::usage};

#[path = "mac_cgevent_mouse.rs"]
mod mouse;
pub use mouse::*;

/// `CGEventKeyboardSetUnicodeString` 单次事件安全上限（Apple 官方截断边界为 20 个 `UniChar`）。
pub const MAX_CGEVENT_UTF16_UNITS: usize = 20;

/// 默认 macOS 双击/三击最大时间间隔（500ms）。
pub const DEFAULT_MAC_DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);

/// 判定连击（双击/三击）允许的最大逻辑点位移半径（5.0 pt）。
pub const DEFAULT_MAC_DOUBLE_CLICK_RADIUS_PT: f64 = 5.0;

/// 离散滚轮每格对应的 macOS 滚动行数。
pub const MAC_SCROLL_LINES_PER_NOTCH: i32 = 3;

/// macOS 被控端高精度滚轮余量累加器的空闲重置阈值（超过后清空双轴余量与 Shift 映射态）。
pub const MAC_WHEEL_RESET_TIMEOUT: Duration = Duration::from_millis(300);

/// Apple `CGEventFlags` 权威修饰键位掩码常量。
pub const CG_EVENT_FLAG_ALPHA_SHIFT: u64 = 0x0001_0000;
pub const CG_EVENT_FLAG_SHIFT: u64 = 0x0002_0000;
pub const CG_EVENT_FLAG_CONTROL: u64 = 0x0004_0000;
pub const CG_EVENT_FLAG_ALTERNATE: u64 = 0x0008_0000;
pub const CG_EVENT_FLAG_COMMAND: u64 = 0x0010_0000;
pub const CG_EVENT_FLAG_NUMERIC_PAD: u64 = 0x0020_0000;
pub const CG_EVENT_FLAG_SECONDARY_FN: u64 = 0x0080_0000;

/// Apple `CGEventFlags` 低 16 位设备相关左右修饰键掩码常量（`NX_DEVICE*KEYMASK`）。
pub const NX_DEVICE_LCTL_MASK: u64 = 0x0000_0001;
pub const NX_DEVICE_LSHIFT_MASK: u64 = 0x0000_0002;
pub const NX_DEVICE_RSHIFT_MASK: u64 = 0x0000_0004;
pub const NX_DEVICE_LCMD_MASK: u64 = 0x0000_0008;
pub const NX_DEVICE_RCMD_MASK: u64 = 0x0000_0010;
pub const NX_DEVICE_LALT_MASK: u64 = 0x0000_0020;
pub const NX_DEVICE_RALT_MASK: u64 = 0x0000_0040;
pub const NX_DEVICE_RCTL_MASK: u64 = 0x0000_2000;

/// 左右独立修饰键位追踪器：
/// - 分别追踪 Left/Right Shift/Control/Option/Command，放开左侧 Shift 时若右侧 Shift 仍按下则保持 `SHIFT` 有效；
/// - 收到普通非修饰键时不盲目覆盖物理按下记录，仅在无物理按键记录时以事件 `ModifierFlags` 作为兜底；
///   普通键 KeyUp 只对兜底位做交集清理，避免滞后事件恢复已经释放的修饰键。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MacModifierTracker {
    left_shift: bool,
    right_shift: bool,
    left_ctrl: bool,
    right_ctrl: bool,
    left_alt: bool,
    right_alt: bool,
    left_meta: bool,
    right_meta: bool,
    fallback_flags: ModifierFlags,
}

impl MacModifierTracker {
    /// 更新一次键盘事件的修饰键状态并返回当前有效权威 `ModifierFlags`。
    pub fn on_key_event(
        &mut self,
        hid: u16,
        pressed: bool,
        event_modifiers: ModifierFlags,
    ) -> ModifierFlags {
        let mut is_modifier = true;
        match hid {
            usage::SHIFT_LEFT => self.left_shift = pressed,
            usage::SHIFT_RIGHT => self.right_shift = pressed,
            usage::CONTROL_LEFT => self.left_ctrl = pressed,
            usage::CONTROL_RIGHT => self.right_ctrl = pressed,
            usage::ALT_LEFT => self.left_alt = pressed,
            usage::ALT_RIGHT => self.right_alt = pressed,
            usage::META_LEFT => self.left_meta = pressed,
            usage::META_RIGHT => self.right_meta = pressed,
            _ => is_modifier = false,
        }
        if is_modifier {
            self.fallback_flags = self.physical_flags();
        } else if pressed {
            self.fallback_flags = event_modifiers;
        } else {
            // 普通键 KeyUp 只允许清除兜底位，不能把滞后事件中的旧修饰键重新置位。
            self.fallback_flags = ModifierFlags(self.fallback_flags.0 & event_modifiers.0);
        }
        self.effective_flags()
    }

    /// 返回当前实际物理按住的修饰键聚合掩码。
    pub fn physical_flags(&self) -> ModifierFlags {
        let mut mask = 0u8;
        if self.left_shift || self.right_shift {
            mask |= ModifierFlags::SHIFT;
        }
        if self.left_ctrl || self.right_ctrl {
            mask |= ModifierFlags::CTRL;
        }
        if self.left_alt || self.right_alt {
            mask |= ModifierFlags::ALT;
        }
        if self.left_meta || self.right_meta {
            mask |= ModifierFlags::META;
        }
        ModifierFlags(mask)
    }

    /// 返回权威有效修饰键位图：物理追踪位与事件兜底位取并集（优先保持真实物理按住状态不断裂）。
    pub fn effective_flags(&self) -> ModifierFlags {
        ModifierFlags(self.physical_flags().0 | self.fallback_flags.0)
    }

    /// 清空全部修饰键状态（用于 `release_all_modifiers` 与断连防卡键）。
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// 单个显示器在 macOS 全局逻辑点（Quartz Points）坐标系中的矩形边界。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MacLogicalDisplayRect {
    pub origin_x: f64,
    pub origin_y: f64,
    pub logical_width: f64,
    pub logical_height: f64,
}

impl MacLogicalDisplayRect {
    /// 由 `DisplayInfo`（物理分辨率 + 逻辑原点 + `scale_percent`）精确还原 macOS 逻辑点边界：
    /// 例如 2x Retina 2560×1600 (`scale_percent = 200`) 还原为 1280.0 × 800.0 逻辑点。
    pub fn from_display_info(info: &DisplayInfo) -> Self {
        let scale = f64::from(info.scale_percent.max(100)) / 100.0;
        let logical_width = (f64::from(info.width.max(1)) / scale).max(1.0);
        let logical_height = (f64::from(info.height.max(1)) / scale).max(1.0);
        Self {
            origin_x: f64::from(info.x),
            origin_y: f64::from(info.y),
            logical_width,
            logical_height,
        }
    }
}

/// 将目标显示器内的归一化绝对坐标（`0..=65535`）映射为 macOS `CGEvent` 所需的全局逻辑点坐标；
/// 严格夹紧在 `[origin, origin + max(0, logical_size - 1)]` 内，避免 Retina 边缘越界漂移至相邻屏幕。
pub fn map_normalized_to_mac_logical_point(
    display: MacLogicalDisplayRect,
    x_norm: u16,
    y_norm: u16,
) -> (f64, f64) {
    let span_x = (display.logical_width - 1.0).max(0.0);
    let span_y = (display.logical_height - 1.0).max(0.0);
    let u = f64::from(x_norm) / f64::from(u16::MAX);
    let v = f64::from(y_norm) / f64::from(u16::MAX);
    let x = (display.origin_x + u * span_x).clamp(display.origin_x, display.origin_x + span_x);
    let y = (display.origin_y + v * span_y).clamp(display.origin_y, display.origin_y + span_y);
    (x, y)
}

/// macOS 鼠标连击（单击/双击/三击）`kCGMouseEventClickState` 追踪器。
#[derive(Clone, Debug)]
pub struct MacClickStateTracker {
    interval: Duration,
    max_radius_pt: f64,
    last_button: Option<MouseButton>,
    last_time: Option<Instant>,
    last_pos: Option<(f64, f64)>,
    click_count: i64,
}

impl Default for MacClickStateTracker {
    fn default() -> Self {
        Self::new(
            DEFAULT_MAC_DOUBLE_CLICK_INTERVAL,
            DEFAULT_MAC_DOUBLE_CLICK_RADIUS_PT,
        )
    }
}

impl MacClickStateTracker {
    /// 以指定双击时间窗与逻辑点半径创建连击追踪器。
    pub fn new(interval: Duration, max_radius_pt: f64) -> Self {
        Self {
            interval,
            max_radius_pt: max_radius_pt.max(0.0),
            last_button: None,
            last_time: None,
            last_pos: None,
            click_count: 1,
        }
    }

    /// 在鼠标按下时更新并返回本次应写入 `kCGMouseEventClickState` 的连击计数（1/2/3...）。
    pub fn on_mouse_down(&mut self, button: MouseButton, pos: (f64, f64), now: Instant) -> i64 {
        let is_consecutive = self.last_button == Some(button)
            && self
                .last_time
                .is_some_and(|prev| now.saturating_duration_since(prev) <= self.interval)
            && self.last_pos.is_some_and(|(px, py)| {
                let dx = pos.0 - px;
                let dy = pos.1 - py;
                (dx * dx + dy * dy).sqrt() <= self.max_radius_pt
            });

        if is_consecutive {
            self.click_count = self.click_count.saturating_add(1);
        } else {
            self.click_count = 1;
        }
        self.last_button = Some(button);
        self.last_time = Some(now);
        self.last_pos = Some(pos);
        self.click_count
    }

    /// 返回与最近一次同按键按下配对的 `clickState`，用于 `MouseUp` 对称回填。
    pub fn current_click_state(&self, button: MouseButton) -> i64 {
        if self.last_button == Some(button) {
            self.click_count.max(1)
        } else {
            1
        }
    }

    /// 重置连击状态（用于切屏或释放所有状态时）。
    pub fn reset(&mut self) {
        self.last_button = None;
        self.last_time = None;
        self.last_pos = None;
        self.click_count = 1;
    }
}

/// 在保留全部高位 device-independent 掩码基础上，精准写入左右 `NX_DEVICE_*` 设备相关位；
/// 若某修饰键仅在 `fallback_flags` 中置位且物理左右位均未按下，则兜底补左侧位。
///
/// 设计原因：部分 macOS AppKit / 终端 / 输入法路径会校验低 16 位 `NX_DEVICE*KEYMASK`，
/// 仅设置高位 `CG_EVENT_FLAG_SHIFT` 而不设置 `NX_DEVICE_LSHIFT_MASK` 可能导致大小写与快捷键失灵。
pub fn build_authoritative_cg_flags_for_tracker(
    tracker: &MacModifierTracker,
    caps_lock_on: bool,
    mac_keycode: Option<u16>,
) -> u64 {
    let effective = tracker.effective_flags();
    let mut flags = build_authoritative_cg_flags(effective, caps_lock_on, mac_keycode);
    if tracker.left_shift {
        flags |= NX_DEVICE_LSHIFT_MASK;
    }
    if tracker.right_shift {
        flags |= NX_DEVICE_RSHIFT_MASK;
    }
    if !tracker.left_shift && !tracker.right_shift && effective.contains(ModifierFlags::SHIFT) {
        flags |= NX_DEVICE_LSHIFT_MASK;
    }
    if tracker.left_ctrl {
        flags |= NX_DEVICE_LCTL_MASK;
    }
    if tracker.right_ctrl {
        flags |= NX_DEVICE_RCTL_MASK;
    }
    if !tracker.left_ctrl && !tracker.right_ctrl && effective.contains(ModifierFlags::CTRL) {
        flags |= NX_DEVICE_LCTL_MASK;
    }
    if tracker.left_alt {
        flags |= NX_DEVICE_LALT_MASK;
    }
    if tracker.right_alt {
        flags |= NX_DEVICE_RALT_MASK;
    }
    if !tracker.left_alt && !tracker.right_alt && effective.contains(ModifierFlags::ALT) {
        flags |= NX_DEVICE_LALT_MASK;
    }
    if tracker.left_meta {
        flags |= NX_DEVICE_LCMD_MASK;
    }
    if tracker.right_meta {
        flags |= NX_DEVICE_RCMD_MASK;
    }
    if !tracker.left_meta && !tracker.right_meta && effective.contains(ModifierFlags::META) {
        flags |= NX_DEVICE_LCMD_MASK;
    }
    flags
}

/// 判断给定 macOS `CGKeyCode` 是否为左右修饰键或 CapsLock（共 9 个键码）。
pub const fn is_mac_modifier_or_lock_keycode(kc: u16) -> bool {
    matches!(kc, 0x36..=0x3E)
}

/// macOS 键盘 `CGEvent` 事件类型分类（修饰键与 CapsLock 必须投递 `FlagsChanged` 而非 `KeyDown`/`KeyUp`）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MacKeyEventKind {
    KeyDown,
    KeyUp,
    FlagsChanged,
}

/// 单次键盘注入动作的纯数据执行计划，便于跨平台回归测试直接校验事件类型、键码、标志位与系统锁目标。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MacKeyEventPlan {
    pub kind: MacKeyEventKind,
    pub keycode: u16,
    pub flags: u64,
    /// 非 `None` 时指示 macOS FFI 薄层通过 `IOHIDSetModifierLockState` 同步硬件级 CapsLock 状态。
    pub target_caps_lock: Option<bool>,
}

/// macOS 键盘修饰键、CapsLock 与已按键生命周期纯状态机（无平台 `cfg` 门控）。
///
/// 设计原因：将 CapsLock 翻转语义、左右修饰键 `FlagsChanged` 分派与防卡键释放序列收敛至跨平台状态机，
/// 彻底隔离 `CoreGraphics`/`IOKit` 薄 FFI 并允许在 Windows/Linux/macOS 直接单测锁死。
#[derive(Clone, Debug, Default)]
pub struct MacKeyboardLifecycle {
    modifier_tracker: MacModifierTracker,
    caps_lock_on: bool,
    pressed_keycodes: HashSet<u16>,
}

impl MacKeyboardLifecycle {
    /// 以当前观察到的系统 CapsLock 初始状态创建键盘生命周期状态机。
    pub fn new(caps_lock_on: bool) -> Self {
        Self {
            modifier_tracker: MacModifierTracker::default(),
            caps_lock_on,
            pressed_keycodes: HashSet::new(),
        }
    }

    /// 返回状态机当前维护的 CapsLock 镜像状态。
    pub const fn caps_lock_on(&self) -> bool {
        self.caps_lock_on
    }

    /// 返回当前权威聚合修饰键标志。
    pub fn modifier_flags(&self) -> ModifierFlags {
        self.modifier_tracker.effective_flags()
    }

    /// 计算供鼠标/滚轮事件使用的完整权威 `CGEventFlags`（含左右 `NX_DEVICE_*` 与 `ALPHA_SHIFT`）。
    pub fn mouse_cg_flags(&self) -> u64 {
        build_authoritative_cg_flags_for_tracker(&self.modifier_tracker, self.caps_lock_on, None)
    }

    /// 根据一次可靠键盘事件更新内部状态并产出精确的 `MacKeyEventPlan`。
    ///
    /// 约束：
    /// - `CAPS_LOCK` 仅在按下边缘翻转 `caps_lock_on` 并回填 `target_caps_lock`，释放边缘不重复翻转；
    /// - 全部 9 个修饰/锁键统一输出 `MacKeyEventKind::FlagsChanged`；
    /// - 普通键按 `pressed` 输出 `KeyDown`/`KeyUp` 并携带完整权威标志位。
    pub fn plan_key_event(
        &mut self,
        hid: u16,
        mac_kc: u16,
        pressed: bool,
        event_modifiers: ModifierFlags,
    ) -> MacKeyEventPlan {
        self.modifier_tracker
            .on_key_event(hid, pressed, event_modifiers);
        if hid == usage::CAPS_LOCK {
            let target_caps_lock = if pressed {
                self.caps_lock_on = !self.caps_lock_on;
                Some(self.caps_lock_on)
            } else {
                None
            };
            let flags = build_authoritative_cg_flags_for_tracker(
                &self.modifier_tracker,
                self.caps_lock_on,
                Some(mac_kc),
            );
            return MacKeyEventPlan {
                kind: MacKeyEventKind::FlagsChanged,
                keycode: mac_kc,
                flags,
                target_caps_lock,
            };
        }
        if pressed {
            self.pressed_keycodes.insert(mac_kc);
        } else {
            self.pressed_keycodes.remove(&mac_kc);
        }
        let kind = if is_mac_modifier_or_lock_keycode(mac_kc) {
            MacKeyEventKind::FlagsChanged
        } else if pressed {
            MacKeyEventKind::KeyDown
        } else {
            MacKeyEventKind::KeyUp
        };
        let flags = build_authoritative_cg_flags_for_tracker(
            &self.modifier_tracker,
            self.caps_lock_on,
            Some(mac_kc),
        );
        MacKeyEventPlan {
            kind,
            keycode: mac_kc,
            flags,
            target_caps_lock: None,
        }
    }

    /// 生成防卡键全释放序列：先释放所有按住的普通键（保留 `caps_lock_on` 对应位），
    /// 清空修饰追踪器后为曾按住的修饰键（或非空 `fallback_flags`）补发 `FlagsChanged` 清零事件。
    pub fn plan_release_all(&mut self) -> Vec<MacKeyEventPlan> {
        let mut normal_keys = Vec::new();
        let mut held_mods = Vec::new();
        for kc in self.pressed_keycodes.drain() {
            if is_mac_modifier_or_lock_keycode(kc) {
                if kc != 0x39 {
                    held_mods.push(kc);
                }
            } else {
                normal_keys.push(kc);
            }
        }
        normal_keys.sort_unstable();
        held_mods.sort_unstable();
        let had_fallback_mods = self.modifier_tracker.effective_flags().0 != 0;
        self.modifier_tracker.reset();

        let mut plans = Vec::with_capacity(normal_keys.len() + held_mods.len().max(1));
        for kc in normal_keys {
            plans.push(MacKeyEventPlan {
                kind: MacKeyEventKind::KeyUp,
                keycode: kc,
                flags: build_authoritative_cg_flags_for_tracker(
                    &self.modifier_tracker,
                    self.caps_lock_on,
                    Some(kc),
                ),
                target_caps_lock: None,
            });
        }
        if !held_mods.is_empty() {
            for kc in held_mods {
                plans.push(MacKeyEventPlan {
                    kind: MacKeyEventKind::FlagsChanged,
                    keycode: kc,
                    flags: build_authoritative_cg_flags_for_tracker(
                        &self.modifier_tracker,
                        self.caps_lock_on,
                        Some(kc),
                    ),
                    target_caps_lock: None,
                });
            }
        } else if had_fallback_mods {
            plans.push(MacKeyEventPlan {
                kind: MacKeyEventKind::FlagsChanged,
                keycode: 0x38,
                flags: build_authoritative_cg_flags_for_tracker(
                    &self.modifier_tracker,
                    self.caps_lock_on,
                    None,
                ),
                target_caps_lock: None,
            });
        }
        plans
    }
}

/// 根据远控端维护的权威修饰键、CapsLock 状态与目标 `CGKeyCode` 计算干净的 `CGEventFlags` 位图：
/// 始终显式覆写事件标志位，彻底防止 macOS 在锁屏快捷键（Ctrl+Cmd+Q）后将旧修饰位污染到后续事件。
pub const fn build_authoritative_cg_flags(
    modifiers: ModifierFlags,
    caps_lock_on: bool,
    mac_keycode: Option<u16>,
) -> u64 {
    let mut flags = 0u64;
    if caps_lock_on {
        flags |= CG_EVENT_FLAG_ALPHA_SHIFT;
    }
    if modifiers.contains(ModifierFlags::SHIFT) {
        flags |= CG_EVENT_FLAG_SHIFT;
    }
    if modifiers.contains(ModifierFlags::CTRL) {
        flags |= CG_EVENT_FLAG_CONTROL;
    }
    if modifiers.contains(ModifierFlags::ALT) {
        flags |= CG_EVENT_FLAG_ALTERNATE;
    }
    if modifiers.contains(ModifierFlags::META) {
        flags |= CG_EVENT_FLAG_COMMAND;
    }
    if let Some(kc) = mac_keycode {
        if is_mac_function_or_nav_keycode(kc) {
            flags |= CG_EVENT_FLAG_SECONDARY_FN;
        }
        if is_mac_numpad_or_arrow_keycode(kc) {
            flags |= CG_EVENT_FLAG_NUMERIC_PAD;
        }
    }
    flags
}

/// 判断给定 macOS `CGKeyCode` 是否为功能键/导航键（如 F1-F20、Home/End/PgUp/PgDn/ForwardDelete），需携带 `SecondaryFn`。
const fn is_mac_function_or_nav_keycode(kc: u16) -> bool {
    matches!(
        kc,
        0x40 | 0x4F
            | 0x50
            | 0x5A
            | 0x60..=0x65
            | 0x67
            | 0x69..=0x6B
            | 0x6D
            | 0x6F
            | 0x71..=0x7A
            | 0x7B..=0x7E
    )
}

/// 判断给定 macOS `CGKeyCode` 是否为小键盘或方向键，按 macOS 事件规范附带 `NumericPad` 标志位。
const fn is_mac_numpad_or_arrow_keycode(kc: u16) -> bool {
    matches!(
        kc,
        0x41 | 0x43
            | 0x45
            | 0x47
            | 0x4B
            | 0x4C
            | 0x4E
            | 0x51..=0x59
            | 0x5B
            | 0x5C
            | 0x5F
            | 0x7B..=0x7E
    )
}

/// `CGEventCreateScrollWheelEvent2` 滚动单位。
#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MacScrollUnit {
    Pixel = 0,
    Line = 1,
}

/// 经单位换算与 `Shift+Scroll` 处理后的 macOS 滚轮事件参数。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MacScrollAction {
    pub unit: MacScrollUnit,
    pub wheel_y: i32,
    pub wheel_x: i32,
    /// `Shift+Scroll` 转为水平滚动时剥离 `Shift` 标志，防止终端/浏览器双重翻转。
    pub clear_shift_flag: bool,
}

/// macOS 被控端高精度滚轮（`1/120` 微步）有理数余量累加器，按 X/Y 轴独立维护 `i32` 分子余数。
///
/// 设计原因：锁定协议中高精度微步以 `1/120` 格计量，而 `CGEventCreateScrollWheelEvent2` 的像素单位
/// 仅接受整数像素；旧实现将任意非零微步强行保底 `±1px` 会过度放大微小触控滑动。
/// 使用 `delta * 12 / 120` 有理数精确累积可消除浮点漂移并保证总量守恒（例如 `120 × 1 == 12px`）。
#[derive(Clone, Debug, Default)]
pub struct MacHighResWheelAccumulator {
    rem_x: i32,
    rem_y: i32,
    last_activity: Option<Instant>,
    last_shift_mapped: bool,
}

impl MacHighResWheelAccumulator {
    /// 创建空白的 macOS 高精度滚轮余量累加器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 清空双轴有理数余数、活动时间戳与 `Shift+Scroll` 轴映射态。
    pub fn reset(&mut self) {
        self.rem_x = 0;
        self.rem_y = 0;
        self.last_activity = None;
        self.last_shift_mapped = false;
    }

    /// 按当前单调时钟累积并计算本次需要注入的 macOS 滚轮事件参数；两轴像素均为 0 时返回 `None`。
    pub fn compute_action(
        &mut self,
        delta_x: i16,
        delta_y: i16,
        high_resolution: bool,
        shift_held: bool,
    ) -> Option<MacScrollAction> {
        self.compute_action_at(
            delta_x,
            delta_y,
            high_resolution,
            shift_held,
            Instant::now(),
        )
    }

    /// 以显式时间戳 `now` 计算 macOS 滚轮事件参数，便于确定性测试 `300ms` 超时重置与轴切换隔离。
    pub fn compute_action_at(
        &mut self,
        delta_x: i16,
        delta_y: i16,
        high_resolution: bool,
        shift_held: bool,
        now: Instant,
    ) -> Option<MacScrollAction> {
        if delta_x == 0 && delta_y == 0 {
            return None;
        }
        if let Some(last) = self.last_activity
            && now.saturating_duration_since(last) > MAC_WHEEL_RESET_TIMEOUT
        {
            self.reset();
        }

        // 先执行 Shift+Scroll 垂直->水平重映射再按目标轴累积，防止微步未满 1px 前串轴或丢失。
        let (eff_x, eff_y, clear_shift_flag) = if shift_held && delta_x == 0 && delta_y != 0 {
            (delta_y, 0, true)
        } else {
            (delta_x, delta_y, false)
        };
        if clear_shift_flag != self.last_shift_mapped {
            // 进入或退出 Shift 横滚映射时清空旧余数，杜绝残留垂直/水平余量串到另一轴。
            self.rem_x = 0;
            self.rem_y = 0;
            self.last_shift_mapped = clear_shift_flag;
        }

        self.last_activity = Some(now);
        if !high_resolution {
            // 离散滚轮到达时清空对应活跃轴的高精度余数，避免离散与精细滚动叠加跳变。
            if eff_x != 0 {
                self.rem_x = 0;
            }
            if eff_y != 0 {
                self.rem_y = 0;
            }
            return Some(MacScrollAction {
                unit: MacScrollUnit::Line,
                wheel_y: i32::from(eff_y).saturating_mul(MAC_SCROLL_LINES_PER_NOTCH),
                wheel_x: i32::from(eff_x).saturating_mul(MAC_SCROLL_LINES_PER_NOTCH),
                clear_shift_flag,
            });
        }

        let wheel_x = accumulate_high_res_axis(&mut self.rem_x, eff_x);
        let wheel_y = accumulate_high_res_axis(&mut self.rem_y, eff_y);
        if wheel_x == 0 && wheel_y == 0 {
            return None;
        }
        Some(MacScrollAction {
            unit: MacScrollUnit::Pixel,
            wheel_y,
            wheel_x,
            clear_shift_flag,
        })
    }
}

/// 按协议 `MouseWheel` 契约计算单次无状态 macOS `Pixel`/`Line` 滚轮步长，并处理 `Shift+Scroll` 水平滚动：
/// - `high_resolution == false`：离散滚轮格数（`±1`），映射为 `Line` 单位（每格 `3` 行）；
/// - `high_resolution == true`：`1/120` 精细微步按 `delta * 12 / 120` 取整，不足 `1px` 返回 `None`；
/// - 真实注入路径由 `MacCgEventInjector` 持有 `MacHighResWheelAccumulator` 进行跨事件余量累积。
pub fn compute_mac_scroll_action(
    delta_x: i16,
    delta_y: i16,
    high_resolution: bool,
    shift_held: bool,
) -> Option<MacScrollAction> {
    MacHighResWheelAccumulator::new().compute_action_at(
        delta_x,
        delta_y,
        high_resolution,
        shift_held,
        Instant::now(),
    )
}

/// 单轴 `1/120` 高精度微步有理数累加；方向反转清空旧余数，返回本次可输出整数像素。
fn accumulate_high_res_axis(remainder: &mut i32, delta: i16) -> i32 {
    if delta == 0 {
        return 0;
    }
    if *remainder != 0 && (*remainder > 0) != (delta > 0) {
        *remainder = 0;
    }
    let numerator = i32::from(delta)
        .saturating_mul(12)
        .saturating_add(*remainder);
    let pixels = numerator / 120;
    *remainder = numerator % 120;
    pixels
}

/// 将任意 UTF-8 文本按扩展字素簇（Grapheme Cluster）切分并打包为多个 UTF-16 块，
/// 每块严格满足 `1 <= len <= 20`（`CGEventKeyboardSetUnicodeString` 上限），绝不截断 UTF-16 代理对或合法字素簇。
pub fn chunk_unicode_for_cgevent(text: &str) -> Vec<Vec<u16>> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut chunks: Vec<Vec<u16>> = Vec::new();
    let mut current: Vec<u16> = Vec::new();

    for cluster in split_grapheme_clusters(text) {
        let cluster_units: Vec<u16> = cluster.encode_utf16().collect();
        if cluster_units.is_empty() {
            continue;
        }
        if cluster_units.len() <= MAX_CGEVENT_UTF16_UNITS {
            if !current.is_empty() && current.len() + cluster_units.len() > MAX_CGEVENT_UTF16_UNITS
            {
                chunks.push(std::mem::take(&mut current));
            }
            current.extend_from_slice(&cluster_units);
        } else {
            // 极端超长组合字素簇（>20 UTF-16 码元）：先刷出已有块，再按完整 `char` 边界安全切分，绝不拆裂代理对。
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            }
            for ch in cluster.chars() {
                let mut pair = [0u16; 2];
                let encoded = ch.encode_utf16(&mut pair);
                if !current.is_empty() && current.len() + encoded.len() > MAX_CGEVENT_UTF16_UNITS {
                    chunks.push(std::mem::take(&mut current));
                }
                current.extend_from_slice(encoded);
            }
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// 零外部依赖的轻量 Unicode 字素簇切分器：
/// 正确保持 CRLF、组合变音符、变体选择符、肤色修饰符、ZWJ 复合 Emoji（如家庭/职业）及双字符国旗完整不断裂。
pub fn split_grapheme_clusters(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut result = Vec::new();
    let mut cluster_start = 0usize;
    let mut prev_char: Option<char> = None;
    let mut regional_run = 0usize;

    for (idx, ch) in text.char_indices() {
        let Some(prev) = prev_char else {
            cluster_start = idx;
            prev_char = Some(ch);
            regional_run = usize::from(is_regional_indicator(ch));
            continue;
        };

        let should_join = if prev == '\r' && ch == '\n' {
            true
        } else if prev == '\u{200D}' {
            // ZWJ 之后紧跟的字符并入同一复合 Emoji 字素簇。
            true
        } else if ch == '\u{200D}' || is_extending_or_modifier(ch) {
            true
        } else {
            is_regional_indicator(prev)
                && is_regional_indicator(ch)
                && !regional_run.is_multiple_of(2)
        };

        if !should_join {
            result.push(&text[cluster_start..idx]);
            cluster_start = idx;
            regional_run = usize::from(is_regional_indicator(ch));
        } else if is_regional_indicator(ch) {
            regional_run += 1;
        } else {
            regional_run = 0;
        }
        prev_char = Some(ch);
    }

    if cluster_start < text.len() {
        result.push(&text[cluster_start..]);
    }
    result
}

/// 判断字符是否属于区域指示符（用于配对组合双字符国旗 Emoji）。
const fn is_regional_indicator(ch: char) -> bool {
    matches!(ch as u32, 0x1F1E6..=0x1F1FF)
}

/// 判断字符是否属于必须附着于前序基字符的组合音标、变体选择符、键帽或 Emoji 肤色修饰符。
const fn is_extending_or_modifier(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0x1F3FB..=0x1F3FF
            | 0xE0020..=0xE007F
            | 0xE0100..=0xE01EF
    )
}

#[cfg(target_os = "macos")]
mod platform {
    use std::{
        collections::HashMap,
        ffi::{c_char, c_void},
        ptr,
        time::{Duration, Instant},
    };

    use nndesk_application::{
        AppError,
        ports::media::{DisplayInfo, InputInjector},
    };
    use nndesk_protocol::{
        KeyState, MacKeyboardLayout, ModifierFlags, MouseButton, ReliableInputEvent,
        hid::{hid_to_mac_keycode, hid_to_mac_keycode_for_layout, resolve_hid_usage},
    };

    use super::{
        CG_EVENT_FLAG_ALPHA_SHIFT, CG_EVENT_FLAG_SHIFT, MacHighResWheelAccumulator,
        MacKeyEventKind, MacKeyEventPlan, MacKeyboardLifecycle, MacLogicalDisplayRect,
        MacMouseLifecycle, MouseEventKind, MouseEventPlan, NX_DEVICE_LSHIFT_MASK,
        NX_DEVICE_RSHIFT_MASK, chunk_unicode_for_cgevent, compose_cg_flags,
        map_normalized_to_mac_logical_point,
    };

    type CfTypeRef = *const c_void;
    type CgEventSourceRef = *mut c_void;
    type CgEventRef = *mut c_void;

    const K_CG_EVENT_SOURCE_STATE_PRIVATE: i32 = -1;
    const K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION: i32 = 0;
    const K_CG_HID_EVENT_TAP: u32 = 0;
    const NNDESK_EVENT_SOURCE_USER_DATA: i64 = 0x4E4E_4453; // "NNDS"

    // `CGEventType` 枚举常量
    const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
    const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
    const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
    const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
    const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
    const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
    const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
    const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
    const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
    const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
    const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;

    // `IOKit` HID CapsLock 同步常量
    const K_IO_MAIN_PORT_DEFAULT: u32 = 0;
    const K_IO_HID_PARAM_CONNECT_TYPE: u32 = 1;
    const K_IO_HID_CAPS_LOCK_STATE: i32 = 1;

    // `CGMouseButton` 枚举常量
    const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
    const K_CG_MOUSE_BUTTON_RIGHT: u32 = 1;
    const K_CG_MOUSE_BUTTON_CENTER: u32 = 2;

    // `CGEventField` 枚举常量
    const K_CG_MOUSE_EVENT_NUMBER: u32 = 0;
    const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
    const K_CG_MOUSE_EVENT_PRESSURE: u32 = 2;
    const K_CG_MOUSE_EVENT_BUTTON_NUMBER: u32 = 3;
    const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
    const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;
    const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    struct CgPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    struct CgSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    struct CgRect {
        origin: CgPoint,
        size: CgSize,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        #[link_name = "CFRelease"]
        fn cf_release(cf: CfTypeRef);
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        #[link_name = "AXIsProcessTrusted"]
        fn ax_is_process_trusted() -> bool;
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        #[link_name = "IOServiceMatching"]
        fn io_service_matching(name: *const c_char) -> *mut c_void;
        #[link_name = "IOServiceGetMatchingService"]
        fn io_service_get_matching_service(main_port: u32, matching: *mut c_void) -> u32;
        #[link_name = "IOServiceOpen"]
        fn io_service_open(service: u32, owning_task: u32, r#type: u32, connect: *mut u32) -> i32;
        #[link_name = "IOServiceClose"]
        fn io_service_close(connect: u32) -> i32;
        #[link_name = "IOObjectRelease"]
        fn io_object_release(object: u32) -> i32;
        #[link_name = "IOHIDSetModifierLockState"]
        fn io_hid_set_modifier_lock_state(handle: u32, selector: i32, state: bool) -> i32;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        #[link_name = "CGGetActiveDisplayList"]
        fn cg_get_active_display_list(
            max_displays: u32,
            active_displays: *mut u32,
            display_count: *mut u32,
        ) -> i32;
        #[link_name = "CGMainDisplayID"]
        fn cg_main_display_id() -> u32;
        #[link_name = "CGDisplayBounds"]
        fn cg_display_bounds(display: u32) -> CgRect;
        #[link_name = "CGEventSourceCreate"]
        fn cg_event_source_create(state_id: i32) -> CgEventSourceRef;
        #[link_name = "CGEventSourceFlagsState"]
        fn cg_event_source_flags_state(state_id: i32) -> u64;
        #[link_name = "CGEventCreate"]
        fn cg_event_create(source: CgEventSourceRef) -> CgEventRef;
        #[link_name = "CGEventGetLocation"]
        fn cg_event_get_location(event: CgEventRef) -> CgPoint;
        #[link_name = "CGEventGetFlags"]
        fn cg_event_get_flags(event: CgEventRef) -> u64;
        #[link_name = "CGEventCreateMouseEvent"]
        fn cg_event_create_mouse_event(
            source: CgEventSourceRef,
            mouse_type: u32,
            mouse_cursor_position: CgPoint,
            mouse_button: u32,
        ) -> CgEventRef;
        #[link_name = "CGEventCreateKeyboardEvent"]
        fn cg_event_create_keyboard_event(
            source: CgEventSourceRef,
            virtual_key: u16,
            key_down: bool,
        ) -> CgEventRef;
        #[link_name = "CGEventCreateScrollWheelEvent2"]
        fn cg_event_create_scroll_wheel_event2(
            source: CgEventSourceRef,
            units: u32,
            wheel_count: u32,
            wheel1: i32,
            wheel2: i32,
            wheel3: i32,
        ) -> CgEventRef;
        #[link_name = "CGEventSetType"]
        fn cg_event_set_type(event: CgEventRef, event_type: u32);
        #[link_name = "CGEventSetFlags"]
        fn cg_event_set_flags(event: CgEventRef, flags: u64);
        #[link_name = "CGEventSetIntegerValueField"]
        fn cg_event_set_integer_value_field(event: CgEventRef, field: u32, value: i64);
        #[link_name = "CGEventSetDoubleValueField"]
        fn cg_event_set_double_value_field(event: CgEventRef, field: u32, value: f64);
        #[link_name = "CGEventKeyboardSetUnicodeString"]
        fn cg_event_keyboard_set_unicode_string(
            event: CgEventRef,
            string_length: usize,
            unicode_string: *const u16,
        );
        #[link_name = "CGEventPost"]
        fn cg_event_post(tap: u32, event: CgEventRef);
    }

    /// 通过 IOKit `IOHIDSetModifierLockState` 同步 macOS 系统级 CapsLock 锁状态，确保句柄成对释放。
    ///
    /// 设计原因：合成 `FlagsChanged` 并不总能翻转系统硬件 CapsLock 锁；显式调用 IOKit 保证
    /// 系统指示态与远端大小写状态一致，失败仅记告警而不阻断后续键盘事件投递。
    fn set_mac_system_caps_lock(enabled: bool) {
        // SAFETY: `IOServiceMatching` 的字典所有权由 `IOServiceGetMatchingService` 消费；
        // `service` 与 `connect` 在退出前均成对释放/关闭。
        unsafe {
            let matching = io_service_matching(c"IOHIDSystem".as_ptr());
            if matching.is_null() {
                tracing::debug!("创建 IOHIDSystem 匹配字典失败，跳过 CapsLock 硬件态同步");
                return;
            }
            let service = io_service_get_matching_service(K_IO_MAIN_PORT_DEFAULT, matching);
            if service == 0 {
                tracing::debug!("未找到 IOHIDSystem 服务，跳过 CapsLock 硬件态同步");
                return;
            }
            let mut connect = 0u32;
            // 复用 libc 既有 Apple 绑定，避免仅为 mach_task_self 引入 mach2 依赖
            #[allow(deprecated)]
            let task_port = libc::mach_task_self();
            let open_rc = io_service_open(
                service,
                task_port,
                K_IO_HID_PARAM_CONNECT_TYPE,
                &mut connect,
            );
            if open_rc == 0 {
                let set_rc =
                    io_hid_set_modifier_lock_state(connect, K_IO_HID_CAPS_LOCK_STATE, enabled);
                if set_rc != 0 {
                    tracing::warn!(
                        rc = set_rc,
                        enabled,
                        "IOHIDSetModifierLockState 同步 CapsLock 失败"
                    );
                }
                let _ = io_service_close(connect);
            } else {
                tracing::warn!(
                    rc = open_rc,
                    enabled,
                    "打开 IOHIDSystem 参数连接失败，跳过 CapsLock 硬件态同步"
                );
            }
            let _ = io_object_release(service);
        }
    }

    /// 辅助功能权限缓存刷新周期（500ms），兼顾高频 500Hz 鼠标注入零开销与授权后秒级生效。
    const AX_TRUST_RECHECK_INTERVAL: Duration = Duration::from_millis(500);

    /// macOS `CGEvent` 键鼠注入器：基于统一 USB HID 0x07 键码枢纽、实时 `CGDisplayBounds` 浮点逻辑坐标与 `AXIsProcessTrusted` 权限守卫。
    pub struct MacCgEventInjector {
        event_source: CgEventSourceRef,
        displays: HashMap<u16, MacLogicalDisplayRect>,
        primary_display_id: Option<u16>,
        keyboard_layout: MacKeyboardLayout,
        mouse_state: MacMouseLifecycle,
        keyboard: MacKeyboardLifecycle,
        wheel_accumulator: MacHighResWheelAccumulator,
        ax_trusted_cache: Option<(Instant, bool)>,
    }

    // SAFETY: `MacCgEventInjector` 由单一输入注入线程独占持有，`CGEventSourceRef` 为线程安全 CoreGraphics 句柄。
    unsafe impl Send for MacCgEventInjector {}

    impl MacCgEventInjector {
        /// 按初始显示器拓扑创建 macOS `CGEvent` 键鼠注入器：使用私有事件源隔离本地物理键盘态，
        /// 并通过 `CGEventSourceFlagsState` 读取系统初始 CapsLock 锁状态。
        pub fn new(displays: Vec<DisplayInfo>) -> Self {
            // SAFETY: 创建私有事件源隔离物理键盘污染，并通过组合会话标志位读取真实 CapsLock 锁态。
            let event_source = unsafe { cg_event_source_create(K_CG_EVENT_SOURCE_STATE_PRIVATE) };
            let caps_lock_on = unsafe {
                (cg_event_source_flags_state(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION)
                    & CG_EVENT_FLAG_ALPHA_SHIFT)
                    != 0
            };
            let main_bounds = query_main_display_logical_rect();
            let initial_cursor = (
                main_bounds.origin_x + main_bounds.logical_width * 0.5,
                main_bounds.origin_y + main_bounds.logical_height * 0.5,
            );

            let mut injector = Self {
                event_source,
                displays: HashMap::new(),
                primary_display_id: None,
                keyboard_layout: MacKeyboardLayout::Ansi,
                mouse_state: MacMouseLifecycle::new(initial_cursor),
                keyboard: MacKeyboardLifecycle::new(caps_lock_on),
                wheel_accumulator: MacHighResWheelAccumulator::new(),
                ax_trusted_cache: None,
            };
            injector.apply_displays(displays);
            injector
        }

        /// 配置物理键盘 ANSI / ISO 布局（用于精确区分 `0x0A` 与 `0x32`）。
        pub fn set_keyboard_layout(&mut self, layout: MacKeyboardLayout) {
            self.keyboard_layout = layout;
        }

        /// 更新内部显示器逻辑点拓扑缓存：优先匹配 CoreGraphics 实时浮点 `CGDisplayBounds`，
        /// 消除 4K / MacBook 非整数缩放档位由整数 `scale_percent` 反推导致的 4~8pt 右下角偏移。
        fn apply_displays(&mut self, displays: Vec<DisplayInfo>) {
            self.displays.clear();
            self.primary_display_id = None;
            let live_bounds = query_all_display_logical_rects();
            for info in displays {
                if info.is_primary {
                    self.primary_display_id = Some(info.id);
                }
                let exact_rect = live_bounds
                    .iter()
                    .find(|rect| {
                        (rect.origin_x - f64::from(info.x)).abs() <= 1.5
                            && (rect.origin_y - f64::from(info.y)).abs() <= 1.5
                    })
                    .copied()
                    .unwrap_or_else(|| MacLogicalDisplayRect::from_display_info(&info));
                self.displays.insert(info.id, exact_rect);
            }
            if self.primary_display_id.is_none() {
                self.primary_display_id = self.displays.keys().copied().min();
            }
        }

        /// 解析目标显示器的逻辑点边界，缺失时回退主屏或实时查询 `CGMainDisplayID`。
        fn resolve_display(&self, display_id: u16) -> MacLogicalDisplayRect {
            if let Some(rect) = self.displays.get(&display_id) {
                return *rect;
            }
            if let Some(primary) = self
                .primary_display_id
                .and_then(|id| self.displays.get(&id))
            {
                return *primary;
            }
            query_main_display_logical_rect()
        }

        /// 检查当前进程是否已获 macOS 辅助功能（Accessibility）授权（带 500ms 缓存，避免高频事件开销）。
        fn ensure_accessibility_trusted(&mut self) -> Result<(), AppError> {
            let now = Instant::now();
            let trusted = match self.ax_trusted_cache {
                Some((checked_at, cached))
                    if now.saturating_duration_since(checked_at) < AX_TRUST_RECHECK_INTERVAL =>
                {
                    cached
                }
                _ => {
                    // SAFETY: `AXIsProcessTrusted` 为只读非阻塞系统权限查询。
                    let current = unsafe { ax_is_process_trusted() };
                    self.ax_trusted_cache = Some((now, current));
                    current
                }
            };
            if !trusted {
                return Err(AppError::PermissionDenied(
                    "macOS 缺少辅助功能（Accessibility）权限，键鼠事件被系统静默丢弃；请在「系统设置 -> 隐私与安全性 -> 辅助功能」勾选 nnDesk".to_owned(),
                ));
            }
            Ok(())
        }

        /// 将事件附带权威 `CGEventFlags` 与 NNDesk 来源标记投递至 `kCGHIDEventTap` 后释放。
        /// 只继承系统事件的 NonCoalesced 位，鼠标/滚轮强制该位，键盘则保持原有语义。
        fn post_event(
            &mut self,
            event: CgEventRef,
            flags: u64,
            ensure_non_coalesced: bool,
        ) -> Result<(), AppError> {
            if event.is_null() {
                return Err(AppError::PermissionDenied(
                    "创建 CGEvent 失败，请检查 macOS 辅助功能（Accessibility）权限".to_owned(),
                ));
            }
            if let Err(err) = self.ensure_accessibility_trusted() {
                // SAFETY: 权限不足提前返回前必须释放已创建的 `CGEventRef`，防止内核句柄泄漏。
                unsafe { cf_release(event as CfTypeRef) };
                return Err(err);
            }
            // SAFETY: `event` 非空且由本函数负责最终 `CFRelease`；读取标志不会转移所有权。
            unsafe {
                let existing_flags = cg_event_get_flags(event);
                cg_event_set_flags(
                    event,
                    compose_cg_flags(flags, existing_flags, ensure_non_coalesced),
                );
                cg_event_set_integer_value_field(
                    event,
                    K_CG_EVENT_SOURCE_USER_DATA,
                    NNDESK_EVENT_SOURCE_USER_DATA,
                );
                cg_event_post(K_CG_HID_EVENT_TAP, event);
                cf_release(event as CfTypeRef);
            }
            Ok(())
        }

        /// 将纯状态机生成的运动计划交给统一 FFI 执行器，保留相对移动的 delta。
        /// 先完成权限预检，避免授权失败后仍留下已移动的内部坐标。
        fn send_mouse_motion(
            &mut self,
            pos: (f64, f64),
            delta: Option<(i32, i32)>,
        ) -> Result<(), AppError> {
            self.ensure_accessibility_trusted()?;
            let flags = self.keyboard.mouse_cg_flags();
            let plan = self.mouse_state.plan_mouse_motion(pos, delta, flags);
            self.execute_mouse_plan(&plan)
        }

        /// 按下时只采样一次真实光标，再由状态机决定是否补 Motion/Drag；抬起不采样。
        /// 权限预检先于任何生命周期变更，防止拒绝投递后留下幽灵按键。
        fn send_mouse_button(
            &mut self,
            button: MouseButton,
            pressed: bool,
            target_pos: Option<(f64, f64)>,
        ) -> Result<(), AppError> {
            self.ensure_accessibility_trusted()?;
            let flags = self.keyboard.mouse_cg_flags();
            let plans = if pressed {
                let observed = self.query_observed_cursor_pos();
                self.mouse_state.plan_mouse_press(
                    button,
                    target_pos,
                    observed,
                    flags,
                    Instant::now(),
                )
            } else {
                self.mouse_state
                    .plan_mouse_release(button, target_pos, flags)
            };
            self.execute_mouse_plans(&plans)
        }

        /// 通过临时 CGEvent 读取真实光标位置；创建失败或坐标非有限时回退且始终释放句柄。
        fn query_observed_cursor_pos(&self) -> (f64, f64) {
            // SAFETY: `CGEventCreate` 接受空 source，返回的临时事件由本函数独占并释放。
            let event = unsafe { cg_event_create(ptr::null_mut()) };
            if event.is_null() {
                return self.mouse_state.cursor_pos();
            }
            // SAFETY: `event` 是有效的临时 CGEvent，读取坐标后立即释放。
            let point = unsafe {
                let point = cg_event_get_location(event);
                cf_release(event as CfTypeRef);
                point
            };
            if point.x.is_finite() && point.y.is_finite() {
                (point.x, point.y)
            } else {
                self.mouse_state.cursor_pos()
            }
        }

        /// 按计划顺序投递，前面的 Motion/Drag 成功后才继续 Down/Up，失败时保留原错误。
        fn execute_mouse_plans(&mut self, plans: &[MouseEventPlan]) -> Result<(), AppError> {
            for plan in plans {
                self.execute_mouse_plan(plan)?;
            }
            Ok(())
        }

        /// 统一写入所有鼠标字段，避免 Down、Drag、Up 各自遗漏 numbering/pressure/clickState。
        fn execute_mouse_plan(&mut self, plan: &MouseEventPlan) -> Result<(), AppError> {
            let (event_type, cg_button) = mouse_event_type(plan);
            let pt = CgPoint {
                x: plan.pos.0,
                y: plan.pos.1,
            };
            // SAFETY: `event_source` 允许为空或有效句柄，返回的事件立即转交 `post_event` 释放。
            let event = unsafe {
                cg_event_create_mouse_event(self.event_source, event_type, pt, cg_button)
            };
            if event.is_null() {
                return Err(AppError::PermissionDenied(
                    "创建鼠标 CGEvent 失败".to_owned(),
                ));
            }
            // SAFETY: `event` 非空；所有字段值均由纯状态机生成，投递后由 `post_event` 释放。
            unsafe {
                cg_event_set_integer_value_field(event, K_CG_MOUSE_EVENT_NUMBER, plan.event_number);
                cg_event_set_integer_value_field(
                    event,
                    K_CG_MOUSE_EVENT_CLICK_STATE,
                    plan.click_state,
                );
                cg_event_set_double_value_field(event, K_CG_MOUSE_EVENT_PRESSURE, plan.pressure);
                if let Some(number) = plan.button_number {
                    cg_event_set_integer_value_field(event, K_CG_MOUSE_EVENT_BUTTON_NUMBER, number);
                }
                if let Some((dx, dy)) = plan.delta {
                    cg_event_set_integer_value_field(
                        event,
                        K_CG_MOUSE_EVENT_DELTA_X,
                        i64::from(dx),
                    );
                    cg_event_set_integer_value_field(
                        event,
                        K_CG_MOUSE_EVENT_DELTA_Y,
                        i64::from(dy),
                    );
                }
            }
            self.post_event(event, plan.flags, true)
        }

        /// 执行由 `MacKeyboardLifecycle` 产出的单条键盘事件计划；修饰键与 CapsLock 强制转为 `FlagsChanged`。
        fn execute_key_plan(&mut self, plan: &MacKeyEventPlan) -> Result<(), AppError> {
            if let Some(enabled) = plan.target_caps_lock {
                set_mac_system_caps_lock(enabled);
            }
            let key_down = matches!(plan.kind, MacKeyEventKind::KeyDown);
            // SAFETY: 构造键盘事件并交由 `post_event` 释放；修饰/锁键覆写类型为 `kCGEventFlagsChanged`。
            let event = unsafe {
                cg_event_create_keyboard_event(self.event_source, plan.keycode, key_down)
            };
            if plan.kind == MacKeyEventKind::FlagsChanged && !event.is_null() {
                unsafe { cg_event_set_type(event, K_CG_EVENT_FLAGS_CHANGED) };
            }
            self.post_event(event, plan.flags, false)
        }

        /// 将 UTF-8 文本按 Grapheme 簇且每块 <= 20 UTF-16 码元注入 macOS 键盘流（传 `flags = 0` 不受锁态干扰）。
        fn send_unicode_text(&mut self, text: &str) -> Result<(), AppError> {
            for chunk in chunk_unicode_for_cgevent(text) {
                let flags = 0u64;
                // SAFETY: 虚拟键码 0 配合 `CGEventKeyboardSetUnicodeString` 发送纯 Unicode 字符事件。
                let down = unsafe { cg_event_create_keyboard_event(self.event_source, 0, true) };
                if down.is_null() {
                    return Err(AppError::PermissionDenied(
                        "创建 Unicode key-down CGEvent 失败".to_owned(),
                    ));
                }
                unsafe {
                    cg_event_keyboard_set_unicode_string(down, chunk.len(), chunk.as_ptr());
                }
                self.post_event(down, flags, false)?;

                let up = unsafe { cg_event_create_keyboard_event(self.event_source, 0, false) };
                if up.is_null() {
                    return Err(AppError::PermissionDenied(
                        "创建 Unicode key-up CGEvent 失败".to_owned(),
                    ));
                }
                unsafe {
                    cg_event_keyboard_set_unicode_string(up, chunk.len(), chunk.as_ptr());
                }
                self.post_event(up, flags, false)?;
            }
            Ok(())
        }
    }

    impl Drop for MacCgEventInjector {
        fn drop(&mut self) {
            let _ = self.release_all_modifiers();
            if !self.event_source.is_null() {
                // SAFETY: `self.event_source` 由 `CGEventSourceCreate` 创建且归本实例独占。
                unsafe { cf_release(self.event_source as CfTypeRef) };
                self.event_source = ptr::null_mut();
            }
        }
    }

    impl InputInjector for MacCgEventInjector {
        fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
            match event {
                ReliableInputEvent::Key {
                    scancode,
                    hid_usage,
                    state,
                    modifiers,
                } => {
                    let Some(hid) = resolve_hid_usage(*scancode, *hid_usage) else {
                        return Ok(());
                    };
                    let Some(mac_kc) = (match self.keyboard_layout {
                        MacKeyboardLayout::Ansi => hid_to_mac_keycode(hid),
                        layout => hid_to_mac_keycode_for_layout(hid, layout),
                    }) else {
                        return Ok(());
                    };
                    let pressed = *state == KeyState::Pressed;
                    // 与鼠标一致，先预检再更新修饰键和按键表，避免未投递的 Cmd 污染后续鼠标 flags。
                    self.ensure_accessibility_trusted()?;
                    let plan = self
                        .keyboard
                        .plan_key_event(hid, mac_kc, pressed, *modifiers);
                    self.execute_key_plan(&plan)
                }
                ReliableInputEvent::UnicodeText { text } => self.send_unicode_text(text),
                ReliableInputEvent::MouseButton {
                    button,
                    state,
                    display_id,
                    pos,
                } => {
                    let target_pos = (*pos).map(|coord| {
                        let display = self.resolve_display(*display_id);
                        map_normalized_to_mac_logical_point(display, coord.x, coord.y)
                    });
                    self.send_mouse_button(*button, *state == KeyState::Pressed, target_pos)
                }
                ReliableInputEvent::MouseWheel {
                    delta_x,
                    delta_y,
                    high_resolution,
                } => {
                    let shift_held = self
                        .keyboard
                        .modifier_flags()
                        .contains(ModifierFlags::SHIFT);
                    let Some(action) = self.wheel_accumulator.compute_action(
                        *delta_x,
                        *delta_y,
                        *high_resolution,
                        shift_held,
                    ) else {
                        return Ok(());
                    };
                    let wheel_count = if action.wheel_x != 0 { 2 } else { 1 };
                    // SAFETY: 非变参 `CGEventCreateScrollWheelEvent2` 在 arm64/x86_64 ABI 下均完全安全。
                    let ev = unsafe {
                        cg_event_create_scroll_wheel_event2(
                            self.event_source,
                            action.unit as u32,
                            wheel_count,
                            action.wheel_y,
                            action.wheel_x,
                            0,
                        )
                    };
                    let mut flags = self.keyboard.mouse_cg_flags();
                    if action.clear_shift_flag {
                        flags &=
                            !(CG_EVENT_FLAG_SHIFT | NX_DEVICE_LSHIFT_MASK | NX_DEVICE_RSHIFT_MASK);
                    }
                    self.post_event(ev, flags, true)
                }
                ReliableInputEvent::ReleaseAllModifiers => self.release_all_modifiers(),
            }
        }

        fn inject_mouse_move(
            &mut self,
            display_id: u16,
            x_norm: u16,
            y_norm: u16,
        ) -> Result<(), AppError> {
            let display = self.resolve_display(display_id);
            let pos = map_normalized_to_mac_logical_point(display, x_norm, y_norm);
            self.send_mouse_motion(pos, None)
        }

        fn inject_mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), AppError> {
            if dx == 0 && dy == 0 {
                return Ok(());
            }
            let bounds = self
                .primary_display_id
                .and_then(|id| self.displays.get(&id).copied())
                .unwrap_or_else(query_main_display_logical_rect);
            let cursor_pos = self.mouse_state.cursor_pos();
            let mut next_x = cursor_pos.0 + f64::from(dx);
            let mut next_y = cursor_pos.1 + f64::from(dy);

            // 临近屏幕边界 5% 安全区时回弹到屏幕中心，同时保留真实 delta 写入，确保 FPS/Pointer Lock 连续旋转不撞墙。
            let margin = (bounds.logical_width.min(bounds.logical_height) * 0.05).max(32.0);
            let min_x = bounds.origin_x + margin;
            let max_x = bounds.origin_x + (bounds.logical_width - margin).max(0.0);
            let min_y = bounds.origin_y + margin;
            let max_y = bounds.origin_y + (bounds.logical_height - margin).max(0.0);
            if next_x < min_x || next_x > max_x || next_y < min_y || next_y > max_y {
                next_x = bounds.origin_x + bounds.logical_width * 0.5;
                next_y = bounds.origin_y + bounds.logical_height * 0.5;
            }
            let clamp_max_x = bounds.origin_x + (bounds.logical_width - 1.0).max(0.0);
            let clamp_max_y = bounds.origin_y + (bounds.logical_height - 1.0).max(0.0);
            let pos = (
                next_x.clamp(bounds.origin_x, clamp_max_x),
                next_y.clamp(bounds.origin_y, clamp_max_y),
            );
            self.send_mouse_motion(pos, Some((i32::from(dx), i32::from(dy))))
        }

        fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
            self.apply_displays(displays);
            self.mouse_state.reset_click_tracking();
        }

        fn release_all_modifiers(&mut self) -> Result<(), AppError> {
            self.wheel_accumulator.reset();
            // 1. 经纯状态机释放全部按住普通键与修饰键，保留当前 CapsLock 锁状态。
            let key_plans = self.keyboard.plan_release_all();
            for plan in &key_plans {
                let _ = self.execute_key_plan(plan);
            }
            // 2. 先保存每个按住键的 Up 身份，再由状态机统一清理，防止断链后卡在拖拽状态。
            let flags = self.keyboard.mouse_cg_flags();
            let plans = self.mouse_state.plan_release_all_buttons(flags);
            for plan in &plans {
                let _ = self.execute_mouse_plan(plan);
            }
            Ok(())
        }
    }

    /// 将纯计划映射为 CoreGraphics 事件类型和创建事件所需的物理按钮。
    fn mouse_event_type(plan: &MouseEventPlan) -> (u32, u32) {
        let cg_button = match plan.button {
            MouseButton::Left => K_CG_MOUSE_BUTTON_LEFT,
            MouseButton::Right => K_CG_MOUSE_BUTTON_RIGHT,
            MouseButton::Middle | MouseButton::Back | MouseButton::Forward => {
                K_CG_MOUSE_BUTTON_CENTER
            }
        };
        let event_type = match plan.kind {
            MouseEventKind::Moved => K_CG_EVENT_MOUSE_MOVED,
            MouseEventKind::Dragged => match plan.button {
                MouseButton::Left => K_CG_EVENT_LEFT_MOUSE_DRAGGED,
                MouseButton::Right => K_CG_EVENT_RIGHT_MOUSE_DRAGGED,
                MouseButton::Middle | MouseButton::Back | MouseButton::Forward => {
                    K_CG_EVENT_OTHER_MOUSE_DRAGGED
                }
            },
            MouseEventKind::Down => match plan.button {
                MouseButton::Left => K_CG_EVENT_LEFT_MOUSE_DOWN,
                MouseButton::Right => K_CG_EVENT_RIGHT_MOUSE_DOWN,
                MouseButton::Middle | MouseButton::Back | MouseButton::Forward => {
                    K_CG_EVENT_OTHER_MOUSE_DOWN
                }
            },
            MouseEventKind::Up => match plan.button {
                MouseButton::Left => K_CG_EVENT_LEFT_MOUSE_UP,
                MouseButton::Right => K_CG_EVENT_RIGHT_MOUSE_UP,
                MouseButton::Middle | MouseButton::Back | MouseButton::Forward => {
                    K_CG_EVENT_OTHER_MOUSE_UP
                }
            },
        };
        (event_type, cg_button)
    }

    /// 实时查询全部活跃显示器的 Quartz 浮点逻辑点边界，避免非整数缩放反推精度误差。
    fn query_all_display_logical_rects() -> Vec<MacLogicalDisplayRect> {
        let mut ids = [0u32; 32];
        let mut count = 0u32;
        // SAFETY: `ids` 容量与 `32` 精确匹配，`CGGetActiveDisplayList` 与 `CGDisplayBounds` 均为只读线程安全 API。
        let rc = unsafe { cg_get_active_display_list(32, ids.as_mut_ptr(), &mut count) };
        if rc != 0 {
            return Vec::new();
        }
        ids.iter()
            .take((count as usize).min(32))
            .map(|&did| {
                let bounds = unsafe { cg_display_bounds(did) };
                MacLogicalDisplayRect {
                    origin_x: bounds.origin.x,
                    origin_y: bounds.origin.y,
                    logical_width: bounds.size.width.max(1.0),
                    logical_height: bounds.size.height.max(1.0),
                }
            })
            .collect()
    }

    /// 实时查询主显示器的 Quartz 逻辑点边界作为兜底拓扑。
    fn query_main_display_logical_rect() -> MacLogicalDisplayRect {
        // SAFETY: `CGMainDisplayID` 与 `CGDisplayBounds` 均为线程安全只读 CoreGraphics API。
        let bounds = unsafe { cg_display_bounds(cg_main_display_id()) };
        MacLogicalDisplayRect {
            origin_x: bounds.origin.x,
            origin_y: bounds.origin.y,
            logical_width: bounds.size.width.max(1.0),
            logical_height: bounds.size.height.max(1.0),
        }
    }
}

#[cfg(target_os = "macos")]
pub use platform::MacCgEventInjector;
