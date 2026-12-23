//! 本机被远控桌面置顶悬浮提示窗视图（`HostControlledBannerView`）：
//! 当主控制台最小化至托盘或被其他窗口遮挡时，在屏幕边缘呈现极简可拖拽胶囊提示条：
//! - 标准态（`388 × 44 DIP`）显示蓝色状态点、控制端设备名、等宽连接计时 `HH:MM:SS`、「收起」「详情」与一键「断开」；
//! - 紧凑态（`204 × 32 DIP`）始终保留蓝色状态点、完整等宽计时（兼容 `100:00:00`）、展开按钮与本地断开入口，严禁隐身隐藏。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    ClickEvent, Context, FontWeight, IntoElement, MouseButton, Render, Subscription, Window,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_application::ports::storage::ThemePreference;

use crate::{
    bridge::{IncomingControllerSession, UiAppBridge},
    theme::{ActiveThemePreferences, ThemeTokens, apply_theme_preference},
    window_drag::{TitlebarInteractiveExt, WindowDragRegion},
};

/// 标准态被控悬浮胶囊逻辑宽度（DIP，96 DPI 基准）。
pub const BANNER_WIDTH_DIP: i32 = 388;
/// 标准态被控悬浮胶囊逻辑高度（DIP，96 DPI 基准）。
pub const BANNER_HEIGHT_DIP: i32 = 44;
/// 紧凑态被控悬浮胶囊逻辑宽度（DIP，96 DPI 基准）：
/// 预算：左右内边距 20 + 圆点 8 + 间距 6 + 三位小时等宽计时 `100:00:00` (~68) + 间距 6
/// + 展开图标按钮 (~24) + 间距 4 + 断开按钮 (~46) + 字体/DPI 安全余量 ~22 = 204 DIP。
pub const BANNER_COMPACT_WIDTH_DIP: i32 = 204;
/// 紧凑态被控悬浮胶囊逻辑高度（DIP，96 DPI 基准）。
pub const BANNER_COMPACT_HEIGHT_DIP: i32 = 32;
/// 被控悬浮胶囊默认工作区边缘安全边距（DIP，96 DPI 基准）。
pub const BANNER_EDGE_MARGIN_DIP: i32 = 16;

/// 返回指定收起状态对应的胶囊逻辑尺寸 `(width_dip, height_dip)`，作为全仓唯一尺寸真值源。
pub fn banner_logical_size_dip(collapsed: bool) -> (i32, i32) {
    if collapsed {
        (BANNER_COMPACT_WIDTH_DIP, BANNER_COMPACT_HEIGHT_DIP)
    } else {
        (BANNER_WIDTH_DIP, BANNER_HEIGHT_DIP)
    }
}

/// 格式化秒数为 `HH:MM:SS` 等宽时长文本（超过 99 小时自然扩展为三位及以上小时）。
pub fn format_duration_hms(total_secs: u64) -> String {
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

/// Windows 原生胶囊输入层提供的本地手势授权守卫；UI 只按手势代次取用令牌，不接触平台 API。
pub trait HostBannerLocalActionGuard: Send + Sync {
    /// 返回当前窗口尚未抬起的本地左键手势代次。
    fn active_local_press_generation(&self) -> Option<u64>;

    /// 消费与指定手势代次匹配的一次性详情/断开授权。
    fn take_action_authorization(&self, expected_generation: u64) -> bool;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BannerActionKind {
    Details,
    Disconnect,
    ToggleCollapse,
}

/// 构造 `HostControlledBannerView` 所需的回调、初始布局与平台安全边界配置。
///
/// 设计原因：将随功能演进增长的回调与可选配置收敛为具名结构体，
/// 避免构造器参数膨胀并彻底消除 `clippy::too_many_arguments`。
pub struct HostControlledBannerOptions {
    pub on_expand_console: Arc<dyn Fn() + Send + Sync>,
    /// 切换收起/展开态后通知桌面宿主层统一调整窗口尺寸与持久化偏好，UI 层不直接竞争 resize。
    pub on_toggle_collapse: Arc<dyn Fn(bool) + Send + Sync>,
    pub initial_collapsed: bool,
    pub theme_prefs: ActiveThemePreferences,
    /// 平台注入的本地安全动作守卫；非 Windows 为 `None` 并保留原有鼠标/键盘行为。
    pub local_action_guard: Option<Arc<dyn HostBannerLocalActionGuard>>,
}

/// 桌面置顶「本机被控中」悬浮胶囊窗根视图。
pub struct HostControlledBannerView {
    bridge: Arc<dyn UiAppBridge>,
    on_expand_console: Arc<dyn Fn() + Send + Sync>,
    /// 切换收起/展开态后通知桌面宿主层统一调整窗口尺寸与持久化偏好，UI 层不直接竞争 resize。
    on_toggle_collapse: Arc<dyn Fn(bool) + Send + Sync>,
    /// 平台注入的本地安全动作守卫；非 Windows 为 None 并保留原有鼠标/键盘行为。
    local_action_guard: Option<Arc<dyn HostBannerLocalActionGuard>>,
    /// 鼠标按下时绑定按钮类型与本地手势代次，避免取消后跨按钮复用授权。
    armed_action: Option<(BannerActionKind, u64)>,
    collapsed: bool,
    controllers: Vec<IncomingControllerSession>,
    theme_prefs: ActiveThemePreferences,
    _appearance_sub: Subscription,
}

impl HostControlledBannerView {
    /// 创建胶囊视图并绑定系统主题外观订阅，同时接收平台提供的手势授权边界与初始收起状态。
    pub fn new(
        bridge: Arc<dyn UiAppBridge>,
        options: HostControlledBannerOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        apply_theme_preference(
            options.theme_prefs.preference,
            options.theme_prefs.reduce_motion,
            window.appearance(),
            cx,
        );
        let controllers = bridge.incoming_controllers();
        let appearance_sub = cx.observe_window_appearance(window, |view, window, cx| {
            if view.theme_prefs.preference == ThemePreference::System {
                apply_theme_preference(
                    ThemePreference::System,
                    view.theme_prefs.reduce_motion,
                    window.appearance(),
                    cx,
                );
                cx.notify();
            }
        });
        Self {
            bridge,
            on_expand_console: options.on_expand_console,
            on_toggle_collapse: options.on_toggle_collapse,
            local_action_guard: options.local_action_guard,
            armed_action: None,
            collapsed: options.initial_collapsed,
            controllers,
            theme_prefs: options.theme_prefs,
            _appearance_sub: appearance_sub,
        }
    }

    /// 返回当前胶囊是否处于紧凑收起态。
    pub fn is_collapsed(&self) -> bool {
        self.collapsed
    }

    /// 由宿主层同步或回滚收起态；布局变化时强制清除未完成的武装手势，防止跨布局复用按下状态。
    pub fn set_collapsed(&mut self, collapsed: bool, cx: &mut Context<Self>) {
        self.armed_action = None;
        if self.collapsed != collapsed {
            self.collapsed = collapsed;
            cx.notify();
        }
    }

    /// 切换收起/展开态并回调宿主层执行单点尺寸调整与偏好保存，不直接调用 `window.resize`。
    fn apply_toggle_collapse(&mut self, cx: &mut Context<Self>) {
        self.armed_action = None;
        let next = !self.collapsed;
        self.collapsed = next;
        cx.notify();
        (self.on_toggle_collapse)(next);
    }

    /// 按左键时记录该动作对应的当前手势代次；无活跃本地按下时清空旧武装状态。
    fn arm_local_action(&mut self, kind: BannerActionKind) {
        self.armed_action = self.local_action_guard.as_ref().and_then(|guard| {
            guard
                .active_local_press_generation()
                .map(|generation| (kind, generation))
        });
    }

    /// 有守卫时仅允许同一按钮的鼠标点击消费同代次授权，且先清除武装状态再判定。
    fn local_action_permitted(
        &mut self,
        event: &ClickEvent,
        expected_kind: BannerActionKind,
    ) -> bool {
        let Some(guard) = self.local_action_guard.as_ref() else {
            self.armed_action = None;
            return true;
        };
        let armed = self.armed_action.take();
        if !matches!(event, ClickEvent::Mouse(_)) {
            return false;
        }
        let Some((armed_kind, generation)) = armed else {
            return false;
        };
        armed_kind == expected_kind && guard.take_action_authorization(generation)
    }

    /// 刷新当前入站被控会话快照并重绘计时器。
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.controllers = self.bridge.incoming_controllers();
        cx.notify();
    }

    /// 同步主控制台广播的主题变更。
    pub fn apply_theme(
        &mut self,
        preference: ThemePreference,
        reduce_motion: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.theme_prefs = ActiveThemePreferences {
            preference,
            reduce_motion,
        };
        apply_theme_preference(preference, reduce_motion, window.appearance(), cx);
        cx.notify();
    }

    /// 构建独立稳定 ID 的收起/展开按钮，保留标题栏隔离与冒泡逆序绑定手势代次。
    fn toggle_collapse_button(&self, collapsed: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let icon = if collapsed {
            IconName::Maximize2
        } else {
            IconName::Minimize2
        };
        Button::new("host-banner-toggle-collapse")
            .ghost()
            .xsmall()
            .icon(icon)
            .titlebar_interactive()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, _, _, _| {
                    view.arm_local_action(BannerActionKind::ToggleCollapse)
                }),
            )
            .on_click(cx.listener(|view, event: &ClickEvent, _, cx| {
                if view.local_action_permitted(event, BannerActionKind::ToggleCollapse) {
                    view.apply_toggle_collapse(cx);
                }
            }))
    }

    /// 构建标准态与紧凑态共用的本地「断开」按钮，确保可见且仅接受同代次本地鼠标点击。
    fn disconnect_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        Button::new("host-banner-disconnect")
            .danger()
            .xsmall()
            .label("断开")
            .titlebar_interactive()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, _, _, _| view.arm_local_action(BannerActionKind::Disconnect)),
            )
            .on_click(cx.listener(|view, event: &ClickEvent, _, cx| {
                if !view.local_action_permitted(event, BannerActionKind::Disconnect) {
                    return;
                }
                let _ = view.bridge.disconnect_all_incoming_controllers();
                view.controllers = view.bridge.incoming_controllers();
                cx.notify();
            }))
    }
}

impl Render for HostControlledBannerView {
    /// 渲染胶囊摘要与按钮；每个按钮先声明标题栏命中隔离，再注册手势绑定监听，
    /// 利用 GPUI 冒泡监听的逆序派发，在阻断冒泡前记录按钮类型与本地手势代次。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let count = self.controllers.len();
        let longest_secs = self
            .controllers
            .iter()
            .map(|item| item.connected_secs)
            .max()
            .unwrap_or(0);
        let timer_text = format_duration_hms(longest_secs);
        let summary = match self.controllers.first() {
            Some(first) if count > 1 => format!("{} 等 {count} 台正在远控", first.client_name),
            Some(first) => format!("正在被 {} 远控", first.client_name),
            None => "本机远控已结束".to_owned(),
        };
        let collapsed = self.collapsed;
        let expand_cb = Arc::clone(&self.on_expand_console);

        let root = WindowDragRegion::new("nndesk-host-controlled-banner")
            .allow_double_click(false)
            .size_full()
            .px(px(if collapsed { 10.0 } else { 12.0 }))
            .bg(theme.popup_surface)
            .border_1()
            .border_color(theme.accent)
            .rounded(theme.radius_panel)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(if collapsed { 6.0 } else { 8.0 }));

        if collapsed {
            return root
                .child(
                    div()
                        .id("host-controlled-banner-drag")
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .w(px(8.0))
                                .h(px(8.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(theme.accent),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_family(ThemeTokens::mono_font_family())
                                .text_size(theme.text_xs)
                                .text_color(theme.accent)
                                .child(timer_text),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(self.toggle_collapse_button(true, cx))
                        .child(self.disconnect_button(cx)),
                );
        }

        root.child(
            div()
                .id("host-controlled-banner-drag")
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .w(px(8.0))
                        .h(px(8.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(theme.accent),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(theme.text_xs)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(summary),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(theme.text_xs)
                        .text_color(theme.accent)
                        .child(timer_text),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(
                    Button::new("host-banner-expand")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Maximize2)
                        .label("详情")
                        .titlebar_interactive()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|view, _, _, _| {
                                view.arm_local_action(BannerActionKind::Details)
                            }),
                        )
                        .on_click(cx.listener(move |view, event: &ClickEvent, _, _| {
                            if view.local_action_permitted(event, BannerActionKind::Details) {
                                (expand_cb)();
                            }
                        })),
                )
                .child(self.toggle_collapse_button(false, cx))
                .child(self.disconnect_button(cx))
                .child(
                    Icon::new(IconName::Shield)
                        .size(px(13.0))
                        .text_color(theme.accent),
                ),
        )
    }
}
