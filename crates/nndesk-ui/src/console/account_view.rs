//! 账号与设备同步视图：支持自建 `nndesk-server` 内联地址编辑、非阻塞登录/注册、设备立即同步与退出登录，
//! 未登录时明示“不登录也可纯局域网 / P2P 票据直接使用 nnDesk”，并提供本机节点 ID 快捷复制。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
    },
    div,
    prelude::*,
    px,
};

use crate::{
    bridge::RegistrationMode,
    console::{
        AccountBusyState, ConsoleNav, MainConsoleView, NoticeKind,
        actions::relay_policy_matches_url, settings_view::SettingsTab,
    },
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, selectable_text, soft_tag, status_dot},
    },
};

pub(crate) use super::account_auth::submit_account_auth;
pub use super::account_registration::{
    AccountRequestScope, INVITE_REQUIRED_PLACEHOLDER, RegistrationPolicyPresentation,
    UNKNOWN_INVITE_PLACEHOLDER, account_request_scope_matches, normalize_account_server_url,
    registration_error_guidance, registration_invite_code, registration_mode_clears_invite,
    registration_policy_presentation, validate_registration_submission,
};
pub(crate) use super::account_registration::{
    on_server_url_changed, toggle_register_mode, trigger_registration_policy_probe,
};

/// 渲染「账号与同步」主内容区，根据当前登录态清晰切换未登录表单与已登录同步卡片。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let account = &view.account_snapshot;
    let body = if account.signed_in {
        render_signed_in_card(view, theme, cx)
    } else {
        render_signed_out_card(view, theme, cx)
    };

    div()
        .id("console-pane-account")
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .px(theme.metrics.main_padding_x)
        .py(theme.metrics.main_padding_y)
        .bg(theme.background)
        .flex()
        .flex_col()
        .gap(px(16.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(theme.text_title)
                        .font_weight(FontWeight::BOLD)
                        .child(crate::i18n::t("console.account.title")),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(crate::i18n::t("console.account.subtitle")),
                ),
        )
        .child(body)
        .child(render_local_node_identity_card(view, theme, cx))
        .into_any_element()
}

/// 渲染未登录态卡片：内联展示可编辑的自建服务器地址输入框、登录/注册表单与安静离线说明。
fn render_signed_out_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let register_mode = view.account_register_mode;
    let busy = view.account_busy.is_busy();
    let error_text = view.account_error.clone();
    let policy = registration_policy_presentation(if register_mode {
        view.account_registration_mode
    } else {
        RegistrationMode::Unknown
    });
    let status_badge = register_mode.then_some(policy.status_badge).flatten();
    let closed_notice = register_mode.then_some(policy.notice).flatten();
    let submit_blocked = register_mode && policy.submit_blocked;
    let invite_error = view.account_invite_error;

    panel_card(theme)
        .bg(theme.surface)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .pb(px(10.0))
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.muted)
                                .child(crate::i18n::t("console.account.server_url_label")),
                        )
                        .child(
                            Button::new("account-goto-network-server")
                                .ghost()
                                .xsmall()
                                .label(crate::i18n::t("console.account.network_settings_link"))
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.settings_tab = SettingsTab::Network;
                                    view.select_nav(ConsoleNav::Settings, cx);
                                })),
                        ),
                )
                .child(Input::new(&view.server_url_input).disabled(busy)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(theme.text_body)
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(if register_mode {
                                    crate::i18n::t("console.account.register_title")
                                } else {
                                    crate::i18n::t("console.account.login_title")
                                }),
                        )
                        .when_some(status_badge, |row, badge| row.child(soft_tag(theme, badge))),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::i18n::t("console.account.server_dual_hint")),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&view.account_username_input).disabled(busy)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&view.account_password_input).disabled(busy)),
                        ),
                )
                .when(register_mode && policy.show_invite_code, |col| {
                    let label = if policy.invite_code_required {
                        crate::i18n::t("console.account.invite_label_required")
                    } else {
                        crate::i18n::t("console.account.invite_label_optional")
                    };
                    col.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(theme.text_xs)
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if invite_error {
                                        theme.danger
                                    } else {
                                        theme.muted
                                    })
                                    .child(label),
                            )
                            .child(
                                div()
                                    .when(invite_error, |el| {
                                        el.rounded(theme.radius_ctrl)
                                            .border_2()
                                            .border_color(theme.danger)
                                            .p(px(1.0))
                                    })
                                    .child(
                                        Input::new(&view.account_invite_code_input).disabled(busy),
                                    ),
                            )
                            .when_some(policy.invite_caption, |el, caption| {
                                el.child(
                                    div()
                                        .text_size(theme.text_xs)
                                        .text_color(if invite_error {
                                            theme.danger
                                        } else {
                                            theme.muted
                                        })
                                        .child(caption),
                                )
                            }),
                    )
                })
                .when_some(closed_notice, |col, notice| {
                    col.child(
                        div()
                            .rounded(theme.radius_ctrl)
                            .border_1()
                            .border_color(theme.border)
                            .px(px(10.0))
                            .py(px(8.0))
                            .text_size(theme.text_xs)
                            .text_color(theme.warning_text)
                            .child(notice),
                    )
                })
                .when_some(error_text, |col, err| {
                    col.child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.danger)
                            .child(err),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .pt(px(2.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    Button::new("account-submit-auth")
                                        .primary()
                                        .small()
                                        .disabled(busy || submit_blocked)
                                        .label(if busy {
                                            if register_mode {
                                                crate::i18n::t("console.account.registering")
                                            } else {
                                                crate::i18n::t("console.account.logging_in")
                                            }
                                        } else if submit_blocked {
                                            crate::i18n::t("console.account.reg_closed_button")
                                        } else if register_mode {
                                            crate::i18n::t("console.account.register_and_login")
                                        } else {
                                            crate::i18n::t("console.account.login_button")
                                        })
                                        .on_click(cx.listener(|view, _, window, cx| {
                                            submit_account_auth(view, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("account-toggle-mode")
                                        .ghost()
                                        .small()
                                        .disabled(busy)
                                        .label(if register_mode {
                                            crate::i18n::t("console.account.switch_to_login")
                                        } else {
                                            crate::i18n::t("console.account.register_title")
                                        })
                                        .on_click(cx.listener(|view, _, window, cx| {
                                            toggle_register_mode(view, window, cx);
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.subtle)
                                .child(crate::i18n::t("console.account.offline_ok_hint")),
                        ),
                ),
        )
        .into_any_element()
}

/// 渲染已登录态卡片：展示账号名、服务器地址、设备同步状态、`立即同步设备` 与危险 `退出登录`。
fn render_signed_in_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let account = &view.account_snapshot;
    let busy = view.account_busy.is_busy();
    let syncing = view.account_busy == AccountBusyState::Syncing;
    let signing_out = view.account_busy == AccountBusyState::SigningOut;
    let relay_busy = view.relay_switch_busy;
    let rebind_busy = view.rebind_busy;
    let local_host_unbound = account.local_host_unbound;
    let username = account
        .username
        .clone()
        .unwrap_or_else(|| crate::i18n::t("console.account.signed_in_user_fallback").to_owned());
    let server = account.server_url.clone();
    let sync_line = match &account.last_synced_at {
        Some(ts) => crate::i18n::tf(
            "console.account.sync_line_with_time",
            &[("summary", &account.sync_summary), ("time", ts)],
        ),
        None => account.sync_summary.clone(),
    };
    let advertised_relay = account
        .advertised_relay_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned);
    let relay_quic_port = account.relay_quic_port;
    let relay_active = advertised_relay
        .as_deref()
        .is_some_and(|url| relay_policy_matches_url(&view.settings_draft.relay_policy, url));

    panel_card(theme)
        .bg(theme.surface)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(12.0))
                        .min_w_0()
                        .child(
                            div()
                                .w(px(38.0))
                                .h(px(38.0))
                                .rounded_full()
                                .bg(theme.accent_soft)
                                .text_color(theme.accent)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(Icon::new(IconName::User).size(px(18.0))),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .text_size(theme.text_heading)
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child(username),
                                        )
                                        .child(soft_tag(
                                            theme,
                                            crate::i18n::t("console.account.signed_in_badge"),
                                        )),
                                )
                                .child(
                                    div()
                                        .font_family(ThemeTokens::mono_font_family())
                                        .text_size(theme.text_xs)
                                        .text_color(theme.muted)
                                        .truncate()
                                        .child(server),
                                ),
                        ),
                )
                .child(
                    Button::new("account-logout")
                        .ghost()
                        .small()
                        .disabled(busy || rebind_busy)
                        .label(if signing_out {
                            crate::i18n::t("console.account.signing_out")
                        } else {
                            crate::i18n::t("console.account.sign_out")
                        })
                        .on_click(cx.listener(|view, _, _, cx| {
                            if view.account_busy.is_busy() || view.rebind_busy {
                                return;
                            }
                            view.account_busy = AccountBusyState::SigningOut;
                            cx.notify();
                            let bridge = Arc::clone(&view.bridge);
                            cx.spawn(async move |this, cx| {
                                let res = cx
                                    .background_executor()
                                    .spawn(async move { bridge.logout_account() })
                                    .await;
                                let _ = this.update(cx, |view, cx| {
                                    view.account_busy = AccountBusyState::Idle;
                                    match res {
                                        Ok(()) => {
                                            view.account_snapshot = view.bridge.account_snapshot();
                                            view.account_error = None;
                                            view.refresh_snapshots(cx);
                                            view.show_notice(
                                                NoticeKind::Info,
                                                crate::i18n::t("console.account.signed_out_notice"),
                                                cx,
                                            );
                                        }
                                        Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                                    }
                                });
                            })
                            .detach();
                        })),
                ),
        )
        .child(
            div()
                .pt(px(10.0))
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(sync_line),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .when(local_host_unbound, |row| {
                            row.child(
                                Button::new("account-rebind-local-host")
                                    .outline()
                                    .small()
                                    .disabled(busy || rebind_busy)
                                    .label(if rebind_busy {
                                        crate::i18n::t("console.account.rebinding")
                                    } else {
                                        crate::i18n::t("console.account.rebind_local_host")
                                    })
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        if view.rebind_busy || view.account_busy.is_busy() {
                                            return;
                                        }
                                        view.rebind_busy = true;
                                        cx.notify();
                                        let bridge = Arc::clone(&view.bridge);
                                        cx.spawn(async move |this, cx| {
                                            let res = cx
                                                .background_executor()
                                                .spawn(async move { bridge.rebind_local_host() })
                                                .await;
                                            let _ = this.update(cx, |view, cx| {
                                                view.rebind_busy = false;
                                                match res {
                                                    Ok(()) => {
                                                        view.account_snapshot =
                                                            view.bridge.account_snapshot();
                                                        view.refresh_snapshots(cx);
                                                        if view.account_snapshot.signed_in {
                                                            view.show_notice(
                                                                NoticeKind::Success,
                                                                crate::i18n::t("console.account.rebind_success"),
                                                                cx,
                                                            );
                                                        }
                                                    }
                                                    Err(err) => {
                                                        view.show_notice(NoticeKind::Error, err, cx)
                                                    }
                                                }
                                            });
                                        })
                                        .detach();
                                    })),
                            )
                        })
                        .child(
                            Button::new("account-sync-now")
                                .primary()
                                .small()
                                .disabled(busy)
                                .icon(IconName::RefreshCw)
                                .label(if syncing {
                                    crate::i18n::t("console.account.syncing")
                                } else {
                                    crate::i18n::t("console.account.sync_now")
                                })
                                .on_click(cx.listener(|view, _, _, cx| {
                                    if view.account_busy.is_busy() {
                                        return;
                                    }
                                    view.account_busy = AccountBusyState::Syncing;
                                    cx.notify();
                                    let bridge = Arc::clone(&view.bridge);
                                    cx.spawn(async move |this, cx| {
                                        let res = cx
                                            .background_executor()
                                            .spawn(async move { bridge.sync_account_devices() })
                                            .await;
                                        let _ = this.update(cx, |view, cx| {
                                            view.account_busy = AccountBusyState::Idle;
                                            match res {
                                                Ok(count) => {
                                                    view.account_snapshot =
                                                        view.bridge.account_snapshot();
                                                    view.refresh_snapshots(cx);
                                                    view.show_notice(
                                                        NoticeKind::Success,
                                                        crate::i18n::tf(
                                                            "console.account.sync_done_notice",
                                                            &[("count", &count.to_string())],
                                                        ),
                                                        cx,
                                                    );
                                                }
                                                Err(err) => {
                                                    view.show_notice(NoticeKind::Error, err, cx)
                                                }
                                            }
                                        });
                                    })
                                    .detach();
                                })),
                        ),
                ),
        )
        .when_some(advertised_relay, |card, relay_url| {
            card.child(render_advertised_relay_banner(
                relay_url,
                relay_quic_port,
                relay_active,
                relay_busy,
                theme,
                cx,
            ))
        })
        .into_any_element()
}

/// 渲染已登录账号卡内的自建中继状态条：已启用时给出柔和成功确认，未启用时提供一键切换按钮。
fn render_advertised_relay_banner(
    relay_url: String,
    relay_quic_port: Option<u16>,
    relay_active: bool,
    relay_busy: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    if relay_active {
        let message = match relay_quic_port {
            Some(port) => crate::i18n::tf(
                "console.account.relay_active_udp",
                &[("port", &port.to_string())],
            ),
            None => crate::i18n::tf("console.account.relay_active_url", &[("url", &relay_url)]),
        };
        return div()
            .mt(px(2.0))
            .px(px(10.0))
            .py(px(8.0))
            .rounded(theme.radius_ctrl)
            .border_1()
            .border_color(theme.border)
            .bg(if theme.is_dark() {
                theme.surface_subtle
            } else {
                theme.background
            })
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(status_dot(theme, true))
            .child(
                div()
                    .text_size(theme.text_xs)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.success_text)
                    .child(message),
            )
            .into_any_element();
    }

    let relay_for_click = relay_url.clone();
    let detail = match relay_quic_port {
        Some(port) => crate::i18n::tf(
            "console.account.relay_detail_udp",
            &[("url", &relay_url), ("port", &port.to_string())],
        ),
        None => relay_url,
    };

    div()
        .mt(px(2.0))
        .px(px(12.0))
        .py(px(9.0))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(theme.accent)
        .bg(theme.accent_soft)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(
            div()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(crate::i18n::t("console.account.relay_detected_banner")),
                )
                .child(
                    div()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(11.0))
                        .text_color(theme.muted)
                        .truncate()
                        .child(detail),
                ),
        )
        .child(
            Button::new("account-switch-custom-relay")
                .primary()
                .xsmall()
                .disabled(relay_busy)
                .label(if relay_busy {
                    crate::i18n::t("console.account.switching_relay")
                } else {
                    crate::i18n::t("console.account.switch_relay_button")
                })
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.apply_custom_relay_async(relay_for_click.clone(), window, cx);
                })),
        )
        .into_any_element()
}

/// 渲染底部本机 P2P 节点状态与 `EndpointId` 速览卡片，方便离线直连复制身份标识。
fn render_local_node_identity_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let endpoint_full = view.node_status.endpoint_id.as_str().to_owned();
    let endpoint_short = view.node_status.endpoint_id.short_label();
    let endpoint_copy = endpoint_full.clone();

    panel_card(theme)
        .bg(if theme.is_dark() {
            theme.surface
        } else {
            theme.surface_subtle
        })
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(crate::i18n::t("console.account.local_node_title")),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(status_dot(theme, view.node_status.ready))
                        .child(SharedString::from(view.node_status.path_summary.clone())),
                ),
        )
        .child(
            div()
                .min_h(px(36.0))
                .px(px(10.0))
                .py(px(6.0))
                .rounded(theme.radius_ctrl)
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    selectable_text(
                        format!("account-local-endpoint-{endpoint_full}"),
                        endpoint_full.clone(),
                        theme,
                        true,
                        1,
                    )
                    .flex_1(),
                )
                .child(
                    div().flex_shrink_0().child(
                        Button::new("account-copy-endpoint")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Copy)
                            .label(crate::i18n::t("console.account.copy"))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.copy_text(
                                    &endpoint_copy,
                                    crate::i18n::tf(
                                        "console.account.copied_endpoint",
                                        &[("id", &endpoint_short)],
                                    ),
                                    cx,
                                );
                            })),
                    ),
                ),
        )
        .into_any_element()
}
