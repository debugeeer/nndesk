//! 侧栏「更多」只读设备信息页：仅展示本机与未配对移动端/浏览器/桌面主控端的静态身份与在线状态，
//! 严格不提供远程控制、文件传输、终端、端口映射、电源、重命名或删除入口。
//!
//! @author kongweiguang

use chrono::{DateTime, Local, Utc};
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, SharedString, TestSupportExt as _,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::{DeviceInfoItem, DeviceInfoKind, DeviceOs, EndpointIdentity};

use crate::{
    console::MainConsoleView,
    theme::{
        ThemeTokens,
        ui_surface::{empty_state, os_badge, panel_card, soft_tag},
    },
};

/// 只读设备信息页的固定说明文案，明确此页不承载远控与设备操作。
pub const DEVICE_INFO_READ_ONLY_NOTICE: &str = "此设备仅展示状态信息，不支持远程控制或设备操作";
/// 目标设备不在「更多」列表时的空态标题。
pub const DEVICE_INFO_EMPTY_TITLE: &str = "未找到该设备信息";

/// 将服务端平台原文归一化为固定展示键，未知值统一收敛为 `unknown`。
pub fn normalize_platform(platform: &str) -> &'static str {
    match platform.trim().to_ascii_lowercase().as_str() {
        "windows" | "win" | "win32" => "windows",
        "macos" | "mac" | "osx" | "darwin" => "macos",
        "linux" => "linux",
        "android" => "android",
        "ios" | "iphone" | "ipad" => "ios",
        _ => "unknown",
    }
}

/// 返回平台系统的精确中文/产品展示标签。
pub fn platform_label(platform: &str) -> &'static str {
    match normalize_platform(platform) {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        "android" => "Android",
        "ios" => "iOS",
        _ => crate::i18n::t("console.device_info.platform_unknown"),
    }
}

/// 返回设备只读设备类型的准确中文标签，覆盖全部 `DeviceInfoKind` 变体。
pub fn kind_label(kind: DeviceInfoKind) -> &'static str {
    match kind {
        DeviceInfoKind::LocalHost => crate::i18n::t("console.device_info.kind_local_host"),
        DeviceInfoKind::LocalController => {
            crate::i18n::t("console.device_info.kind_local_controller")
        }
        DeviceInfoKind::MobileController => {
            crate::i18n::t("console.device_info.kind_mobile_controller")
        }
        DeviceInfoKind::BrowserController => {
            crate::i18n::t("console.device_info.kind_browser_controller")
        }
        DeviceInfoKind::DesktopController => {
            crate::i18n::t("console.device_info.kind_desktop_controller")
        }
        DeviceInfoKind::UnknownController => crate::i18n::t("console.device_info.kind_controller"),
    }
}

/// 返回页头角色短标签：本机优先标为「本机」，其余按主控端形态区分。
pub fn role_label(item: &DeviceInfoItem) -> &'static str {
    if item.is_local
        || matches!(
            item.kind,
            DeviceInfoKind::LocalHost | DeviceInfoKind::LocalController
        )
    {
        return crate::i18n::t("console.device_info.role_local");
    }
    match item.kind {
        DeviceInfoKind::MobileController => {
            crate::i18n::t("console.device_info.kind_mobile_controller")
        }
        DeviceInfoKind::BrowserController => {
            crate::i18n::t("console.device_info.kind_browser_controller")
        }
        DeviceInfoKind::DesktopController => {
            crate::i18n::t("console.device_info.kind_desktop_controller")
        }
        DeviceInfoKind::UnknownController => crate::i18n::t("console.device_info.kind_controller"),
        DeviceInfoKind::LocalHost | DeviceInfoKind::LocalController => {
            crate::i18n::t("console.device_info.role_local")
        }
    }
}

/// 返回在线状态的中文标签，区分在线、离线与未知三态。
pub fn status_label(online: Option<bool>) -> &'static str {
    match online {
        Some(true) => crate::i18n::t("console.device_info.status_online"),
        Some(false) => crate::i18n::t("console.device_info.status_offline"),
        None => crate::i18n::t("console.device_info.status_unknown"),
    }
}

/// 渲染与设备指挥卡一致的 `20px` 几何平台徽标，完整覆盖桌面端、移动端与未知平台。
pub(crate) fn platform_badge(theme: ThemeTokens, platform: &str, online: Option<bool>) -> Div {
    let canonical = normalize_platform(platform);
    match canonical {
        "windows" => os_badge(theme, DeviceOs::Windows, online == Some(true)),
        "macos" => os_badge(theme, DeviceOs::MacOs, online == Some(true)),
        "linux" => os_badge(theme, DeviceOs::Linux, online == Some(true)),
        _ => {
            let bg = if online != Some(true) {
                theme.os_offline
            } else {
                match canonical {
                    "android" => theme.os_linux,
                    "ios" => theme.os_macos,
                    _ => theme.muted,
                }
            };
            let fg = theme.primary_foreground;
            let glyph: AnyElement = match canonical {
                "android" => Icon::new(IconName::Smartphone)
                    .size(px(12.0))
                    .text_color(fg)
                    .into_any_element(),
                "ios" => Icon::new(IconName::Apple)
                    .size(px(12.5))
                    .text_color(fg)
                    .into_any_element(),
                _ => Icon::new(IconName::Monitor)
                    .size(px(11.5))
                    .text_color(fg)
                    .into_any_element(),
            };
            div()
                .w(px(20.0))
                .h(px(20.0))
                .flex_shrink_0()
                .rounded(px(5.0))
                .bg(bg)
                .flex()
                .items_center()
                .justify_center()
                .child(glyph)
        }
    }
}

/// 渲染三态在线状态胶囊，避免仅靠颜色传达状态。
fn status_pill(theme: ThemeTokens, online: Option<bool>) -> AnyElement {
    let (bg, border, fg, dot) = match online {
        Some(true) => (
            theme
                .success
                .opacity(if theme.is_dark() { 0.16 } else { 0.10 }),
            theme
                .success
                .opacity(if theme.is_dark() { 0.34 } else { 0.24 }),
            theme.success,
            theme.success_dot,
        ),
        Some(false) => (
            theme.surface_subtle,
            theme.border,
            theme.muted,
            theme.os_offline,
        ),
        None => (
            theme.surface_subtle,
            theme.border,
            theme.subtle,
            theme.subtle,
        ),
    };
    div()
        .px(px(9.0))
        .py(px(3.0))
        .rounded_full()
        .border_1()
        .border_color(border)
        .bg(bg)
        .flex()
        .items_center()
        .gap(px(5.0))
        .flex_shrink_0()
        .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(dot))
        .child(
            div()
                .text_size(theme.text_xs)
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .child(status_label(online)),
        )
        .into_any_element()
}

/// 渲染设备身份头卡：平台徽标、设备名、角色短标签与三态状态胶囊。
fn render_header_card(item: &DeviceInfoItem, theme: ThemeTokens) -> AnyElement {
    panel_card(theme)
        .bg(theme.surface)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(14.0))
                .min_w_0()
                .child(platform_badge(theme, &item.platform, item.online))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .min_w_0()
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(theme.text_title)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(item.name.clone()),
                                )
                                .child(soft_tag(theme, role_label(item))),
                        )
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .truncate()
                                .child(format!(
                                    "{} · {}",
                                    platform_label(&item.platform),
                                    kind_label(item.kind)
                                )),
                        ),
                )
                .child(status_pill(theme, item.online)),
        )
        .into_any_element()
}

/// 渲染安静的信息提示条，向用户明确该页的只读边界。
fn render_readonly_notice(theme: ThemeTokens) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .px(px(12.0))
        .py(px(9.0))
        .text_size(theme.text_xs)
        .text_color(theme.muted)
        .child(
            Icon::new(IconName::Info)
                .size(px(14.0))
                .text_color(theme.accent),
        )
        .child(crate::i18n::t("console.device_info.read_only_notice"))
        .into_any_element()
}

/// 构造元数据行外壳：左侧固定标签列，可选顶部细分割线保持卡片节奏一致。
fn meta_row_shell(theme: ThemeTokens, label: &'static str, first: bool) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(14.0))
        .min_w_0()
        .py(px(8.0))
        .when(!first, |row| row.border_t_1().border_color(theme.border))
        .child(
            div()
                .w(px(92.0))
                .flex_shrink_0()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(label),
        )
}

/// 渲染单行只读元数据条目，值过长时安全截断而不撑破卡片宽度。
fn meta_row(
    theme: ThemeTokens,
    label: &'static str,
    value: String,
    mono: bool,
    first: bool,
) -> AnyElement {
    let value_el = div()
        .min_w_0()
        .flex_1()
        .truncate()
        .text_size(theme.text_sm)
        .text_color(theme.foreground)
        .child(value);
    let value_el = if mono {
        value_el
            .font_family(ThemeTokens::mono_font_family())
            .text_size(theme.text_xs)
    } else {
        value_el
    };
    meta_row_shell(theme, label, first)
        .child(value_el)
        .into_any_element()
}

/// 将 UTC 最近在线时间格式化为本地可读时间。
fn format_last_seen(ts: DateTime<Utc>) -> String {
    ts.with_timezone(&Local)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

/// 渲染结构化只读元数据卡片：平台、类型、状态、时间、模式、EndpointId、中继与直连地址。
fn render_metadata_card(
    item: &DeviceInfoItem,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let mut specs: Vec<(&'static str, String, bool)> = vec![
        (
            crate::i18n::t("console.device_info.field_platform"),
            platform_label(&item.platform).to_string(),
            false,
        ),
        (
            crate::i18n::t("console.device_info.field_type"),
            kind_label(item.kind).to_string(),
            false,
        ),
        (
            crate::i18n::t("console.device_info.field_status"),
            status_label(item.online).to_string(),
            false,
        ),
    ];
    if let Some(ts) = item.last_seen_at {
        specs.push((
            crate::i18n::t("console.device_info.field_last_seen"),
            format_last_seen(ts),
            false,
        ));
    }
    if let Some(mode) = item
        .service_mode_summary
        .as_deref()
        .map(str::trim)
        .filter(|mode| !mode.is_empty())
    {
        specs.push((
            crate::i18n::t("console.device_info.field_mode"),
            mode.to_string(),
            false,
        ));
    }

    let mut rows = div().flex().flex_col();
    for (index, (label, value, mono)) in specs.into_iter().enumerate() {
        rows = rows.child(meta_row(theme, label, value, mono, index == 0));
    }

    let endpoint_text = item.endpoint_id.as_str().to_string();
    let copy_text = endpoint_text.clone();
    rows = rows.child(
        meta_row_shell(theme, "EndpointId", false).child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(6.0))
                .min_w_0()
                .flex_1()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(theme.text_xs)
                        .text_color(theme.foreground)
                        .child(endpoint_text),
                )
                .child(
                    Button::new("device-info-copy-endpoint")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Copy)
                        .label(crate::i18n::t("console.device_info.copy"))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.copy_text(
                                &copy_text,
                                crate::i18n::t("console.device_info.copied_endpoint"),
                                cx,
                            );
                        })),
                ),
        ),
    );

    if let Some(relay) = item
        .relay_url
        .as_deref()
        .map(str::trim)
        .filter(|relay| !relay.is_empty())
    {
        rows = rows.child(meta_row(
            theme,
            crate::i18n::t("console.device_info.field_relay"),
            relay.to_string(),
            true,
            false,
        ));
    }
    if !item.direct_addrs.is_empty() {
        let joined = item
            .direct_addrs
            .iter()
            .map(|addr| addr.trim())
            .filter(|addr| !addr.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        if !joined.is_empty() {
            rows = rows.child(meta_row(
                theme,
                crate::i18n::t("console.device_info.field_direct_addrs"),
                joined,
                true,
                false,
            ));
        }
    }

    panel_card(theme)
        .bg(theme.surface)
        .child(rows)
        .into_any_element()
}

/// 渲染侧栏「更多」选中的只读设备信息页；条目失效时显示清晰空态而非伪造数据。
pub fn render(
    view: &MainConsoleView,
    endpoint_id: &EndpointIdentity,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let content = match view
        .more_devices
        .iter()
        .find(|item| &item.endpoint_id == endpoint_id)
    {
        Some(item) => div()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(render_header_card(item, theme))
            .child(render_readonly_notice(theme))
            .child(render_metadata_card(item, theme, cx)),
        None => div().flex().flex_col().child(empty_state(
            theme,
            IconName::Info,
            crate::i18n::t("console.device_info.empty_title"),
            Some(SharedString::from(crate::i18n::t(
                "console.device_info.empty_desc",
            ))),
        )),
    };

    div()
        .id("console-pane-device-info")
        .test_support()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .px(theme.metrics.main_padding_x)
        .py(theme.metrics.main_padding_y)
        .bg(theme.background)
        .flex()
        .flex_col()
        .child(content)
        .into_any_element()
}
