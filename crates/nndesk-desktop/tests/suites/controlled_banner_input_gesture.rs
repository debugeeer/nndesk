//! Windows 被控胶囊捕获/取消/失焦与本地 HTCAPTION 拖动状态机回归测试。
//!
//! @author kongweiguang

use super::controlled_banner_avoidance::AVOIDANCE_COOLDOWN_MS;
use super::controlled_banner_geometry::BannerScreenRect;
use super::controlled_banner_input::{
    BannerInputContext, BannerInputEvent, BannerInputState, BannerMouseButton, HT_CAPTION,
    InputOrigin,
};
use super::layout::BannerLifecycleTable;

const HWND: isize = 0x100;

/// 构造默认几何上下文。
fn context() -> BannerInputContext {
    BannerInputContext::default()
}

/// 构造拖动测试几何上下文（物理屏幕坐标与窗口外框左上角）。
fn drag_context(cursor: (i32, i32), origin: (i32, i32)) -> BannerInputContext {
    BannerInputContext {
        cursor_screen: cursor,
        window_origin: origin,
        window_rect: Some(BannerScreenRect {
            x: origin.0,
            y: origin.1,
            width: 388,
            height: 44,
        }),
        left_button_down: true,
        has_capture: true,
        now_ms: 0,
    }
}

/// 构造远程注入移动上下文，用于验证安全自动避让触发与防振荡约束。
fn tagged_move_context(
    cursor: (i32, i32),
    rect: BannerScreenRect,
    now_ms: u64,
    has_capture: bool,
) -> BannerInputContext {
    BannerInputContext {
        cursor_screen: cursor,
        window_origin: (rect.x, rect.y),
        window_rect: Some(rect),
        left_button_down: false,
        has_capture,
        now_ms,
    }
}

/// 验证捕获变化、取消模式、失焦、销毁清理手势与授权；正常抬起同步 WM_CAPTURECHANGED 不误清已提交授权。
#[test]
fn capture_cancel_focus_loss_and_destroy_clear_gesture_state() {
    // 正常抬起提交后同步触发的 WM_CAPTURECHANGED 必须保留刚授予的一次性授权。
    let mut release_sync = BannerInputState::new(HWND);
    release_sync.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    release_sync.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    release_sync.process(
        InputOrigin::Untagged,
        BannerInputEvent::CaptureChanged,
        context(),
    );
    assert!(release_sync.take_action_authorization(HWND));
    release_sync.finish_forwarded_mouse_up();
    assert!(!release_sync.take_action_authorization(HWND));

    // 转发完成后未消费的授权必须立即清空，空白点击不得残留到后续时刻。
    let mut blank_click = BannerInputState::new(HWND);
    blank_click.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    let blank_up = blank_click.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(!blank_up.release_capture);
    assert!(blank_up.clear_up_dispatch_state_after_forward);
    blank_click.process(
        InputOrigin::Untagged,
        BannerInputEvent::CaptureChanged,
        context(),
    );
    blank_click.finish_forwarded_mouse_up();
    assert!(!blank_click.take_action_authorization(HWND));
    blank_click.process(
        InputOrigin::Untagged,
        BannerInputEvent::CaptureChanged,
        context(),
    );
    assert!(!blank_click.take_action_authorization(HWND));

    // 按下期间发生捕获变化/取消/失焦后，后续孤立本地抬起绝不授权。
    for cancel in [
        BannerInputEvent::CaptureChanged,
        BannerInputEvent::CancelMode,
        BannerInputEvent::KillFocus,
        BannerInputEvent::Activate { active: false },
    ] {
        let mut canceled = BannerInputState::new(HWND);
        canceled.process(
            InputOrigin::Untagged,
            BannerInputEvent::ClientDown {
                button: BannerMouseButton::Left,
            },
            context(),
        );
        let outcome = canceled.process(InputOrigin::Untagged, cancel, context());
        if matches!(
            cancel,
            BannerInputEvent::CancelMode
                | BannerInputEvent::KillFocus
                | BannerInputEvent::Activate { active: false }
        ) {
            assert!(
                !outcome.release_capture,
                "非拖动取消/失焦不得插手 GPUI 捕获：{cancel:?}"
            );
        }
        canceled.process(
            InputOrigin::Untagged,
            BannerInputEvent::ClientUp {
                button: BannerMouseButton::Left,
            },
            context(),
        );
        assert!(
            !canceled.take_action_authorization(HWND),
            "取消后不得补授权：{cancel:?}"
        );
    }

    // 已授予授权后遇到取消模式/失焦/销毁均立即清空。
    for cancel in [
        BannerInputEvent::CancelMode,
        BannerInputEvent::KillFocus,
        BannerInputEvent::Activate { active: false },
    ] {
        let mut granted = BannerInputState::new(HWND);
        granted.process(
            InputOrigin::Untagged,
            BannerInputEvent::ClientDown {
                button: BannerMouseButton::Left,
            },
            context(),
        );
        granted.process(
            InputOrigin::Untagged,
            BannerInputEvent::ClientUp {
                button: BannerMouseButton::Left,
            },
            context(),
        );
        // 模拟 GPUI 同步 ReleaseCapture 触发的 WM_CAPTURECHANGED 已吸收保护位但授权仍待消费。
        granted.process(
            InputOrigin::Untagged,
            BannerInputEvent::CaptureChanged,
            context(),
        );
        granted.process(InputOrigin::Untagged, cancel, context());
        assert!(
            !granted.take_action_authorization(HWND),
            "取消应清授权：{cancel:?}"
        );
    }

    let mut destroyed = BannerInputState::new(HWND);
    destroyed.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    destroyed.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    destroyed.clear_all();
    assert!(!destroyed.take_action_authorization(HWND));
    assert!(
        !destroyed
            .process(
                InputOrigin::Untagged,
                BannerInputEvent::ClientMove,
                drag_context((900, 900), (0, 0))
            )
            .consume
    );
}

/// 验证本地 `HTCAPTION` 拖动生命周期：自定义捕获、本地移动换算目标位置、忽略注入移动、本地抬起/取消结束。
#[test]
fn local_caption_drag_only_responds_to_untagged_moves_and_ends_cleanly() {
    let mut state = BannerInputState::new(HWND);
    let start = state.process(
        InputOrigin::Untagged,
        BannerInputEvent::NonClientDown {
            button: BannerMouseButton::Left,
            hit_test: HT_CAPTION,
        },
        drag_context((500, 300), (100, 100)),
    );
    assert!(start.consume && start.set_capture && !start.release_capture);
    assert_eq!(start.return_value, 0);

    // 注入移动被消费且绝不产生 SetWindowPos 目标；本地移动仍按抓取偏移 (400,200) 计算目标。
    let tagged_move = state.process(
        InputOrigin::NndeskTagged,
        BannerInputEvent::ClientMove,
        drag_context((900, 800), (100, 100)),
    );
    assert!(tagged_move.consume && tagged_move.move_window_to.is_none());
    let local_move = state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientMove,
        drag_context((530, 350), (100, 100)),
    );
    assert!(local_move.consume);
    assert_eq!(local_move.move_window_to, Some((130, 150)));

    // 注入抬起被消费但不得结束拖动；本地抬起才结束并释放捕获，且不会授予点击动作资格。
    let tagged_up = state.process(
        InputOrigin::NndeskTagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(tagged_up.consume);
    let still_moving = state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientMove,
        drag_context((540, 360), (100, 100)),
    );
    assert_eq!(still_moving.move_window_to, Some((140, 160)));
    let local_up = state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(local_up.consume && local_up.release_capture);
    assert_eq!(local_up.drag_committed, Some((140, 160)));
    assert!(!state.take_action_authorization(HWND));
    let after_drag = state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientMove,
        drag_context((600, 400), (100, 100)),
    );
    assert!(!after_drag.consume && after_drag.move_window_to.is_none());

    // 注入的非客户区 HTCAPTION 按下被消费且绝不启动拖动/捕获。
    let mut tagged_caption = BannerInputState::new(HWND);
    let tagged_start = tagged_caption.process(
        InputOrigin::NndeskTagged,
        BannerInputEvent::NonClientDoubleClick {
            button: BannerMouseButton::Left,
            hit_test: HT_CAPTION,
        },
        drag_context((500, 300), (100, 100)),
    );
    assert!(tagged_start.consume && !tagged_start.set_capture);
    let after_tagged = tagged_caption.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientMove,
        drag_context((530, 350), (100, 100)),
    );
    assert!(!after_tagged.consume && after_tagged.move_window_to.is_none());

    // 非 HTCAPTION 的非客户区本地按下透传，不进入自定义拖动。
    let mut non_caption = BannerInputState::new(HWND);
    let passthrough = non_caption.process(
        InputOrigin::Untagged,
        BannerInputEvent::NonClientDown {
            button: BannerMouseButton::Left,
            hit_test: 1,
        },
        drag_context((500, 300), (100, 100)),
    );
    assert!(!passthrough.consume && !passthrough.set_capture);

    // 拖动开始会清空旧授权；CancelMode/CaptureChanged/失焦/非客户区抬起均能结束拖动。
    let mut auth_then_drag = BannerInputState::new(HWND);
    auth_then_drag.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    auth_then_drag.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    auth_then_drag.finish_forwarded_mouse_up();
    auth_then_drag.process(
        InputOrigin::Untagged,
        BannerInputEvent::NonClientDown {
            button: BannerMouseButton::Left,
            hit_test: HT_CAPTION,
        },
        drag_context((500, 300), (100, 100)),
    );
    assert!(!auth_then_drag.take_action_authorization(HWND));

    for (cancel, expect_release) in [
        (
            BannerInputEvent::NonClientUp {
                button: BannerMouseButton::Left,
            },
            true,
        ),
        (BannerInputEvent::CancelMode, true),
        (BannerInputEvent::KillFocus, true),
        (BannerInputEvent::Activate { active: false }, true),
        (BannerInputEvent::CaptureChanged, false),
    ] {
        let mut drag = BannerInputState::new(HWND);
        drag.process(
            InputOrigin::Untagged,
            BannerInputEvent::NonClientDown {
                button: BannerMouseButton::Left,
                hit_test: HT_CAPTION,
            },
            drag_context((500, 300), (100, 100)),
        );
        let end = drag.process(InputOrigin::Untagged, cancel, context());
        assert_eq!(
            end.release_capture, expect_release,
            "拖动结束释放标记：{cancel:?}"
        );
        assert_eq!(
            end.drag_committed, None,
            "未位移或取消的拖动不得提交位置锚点：{cancel:?}"
        );
        let moved = drag.process(
            InputOrigin::Untagged,
            BannerInputEvent::ClientMove,
            drag_context((530, 350), (100, 100)),
        );
        assert!(
            !moved.consume && moved.move_window_to.is_none(),
            "结束后不得再移动：{cancel:?}"
        );
    }
}

/// 非激活拖动丢失按键状态或 HWND 捕获时立即放弃拖动，并恢复后续单击授权。
#[test]
fn lost_button_or_capture_ends_background_caption_drag_without_consuming_move() {
    for (left_button_down, has_capture, expect_release) in
        [(false, true, true), (true, false, false)]
    {
        let mut state = BannerInputState::new(HWND);
        state.process(
            InputOrigin::Untagged,
            BannerInputEvent::NonClientDown {
                button: BannerMouseButton::Left,
                hit_test: HT_CAPTION,
            },
            drag_context((500, 300), (100, 100)),
        );
        let move_outcome = state.process(
            InputOrigin::Untagged,
            BannerInputEvent::ClientMove,
            BannerInputContext {
                cursor_screen: (540, 360),
                window_origin: (100, 100),
                window_rect: None,
                left_button_down,
                has_capture,
                now_ms: 0,
            },
        );
        assert!(!move_outcome.consume);
        assert!(move_outcome.move_window_to.is_none());
        assert_eq!(move_outcome.release_capture, expect_release);

        // 丢失 LeftUp 后下一次正常客户区点击仍能独立取得一次性授权。
        state.process(
            InputOrigin::Untagged,
            BannerInputEvent::ClientDown {
                button: BannerMouseButton::Left,
            },
            context(),
        );
        let up = state.process(
            InputOrigin::Untagged,
            BannerInputEvent::ClientUp {
                button: BannerMouseButton::Left,
            },
            context(),
        );
        assert!(up.clear_up_dispatch_state_after_forward);
        assert!(state.take_action_authorization(HWND));
        state.finish_forwarded_mouse_up();
    }
}

/// 新的本地客户区按下必须清除意外残留拖动，使其配对抬起走正常一次性授权路径。
#[test]
fn new_local_down_clears_stale_drag_before_normal_press() {
    let mut state = BannerInputState::new(HWND);
    state.process(
        InputOrigin::Untagged,
        BannerInputEvent::NonClientDown {
            button: BannerMouseButton::Left,
            hit_test: HT_CAPTION,
        },
        drag_context((500, 300), (100, 100)),
    );

    let down = state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(!down.consume);
    let up = state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(!up.consume && up.clear_up_dispatch_state_after_forward);
    assert!(state.take_action_authorization(HWND));
}

/// 验证只有有效位移且正常抬起结束的本地拖动才产出 `drag_committed`，取消/失焦/未位移均为 `None`。
#[test]
fn drag_committed_requires_effective_displacement_and_normal_release() {
    // 无位移按下→抬起（含自动避让后的本地单击）：不得提交锚点。
    let mut no_move = BannerInputState::new(HWND);
    no_move.process(
        InputOrigin::Untagged,
        BannerInputEvent::NonClientDown {
            button: BannerMouseButton::Left,
            hit_test: HT_CAPTION,
        },
        drag_context((500, 300), (100, 100)),
    );
    no_move.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientMove,
        drag_context((500, 300), (100, 100)),
    );
    let end_no_move = no_move.process(
        InputOrigin::Untagged,
        BannerInputEvent::NonClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(end_no_move.consume && end_no_move.release_capture);
    assert_eq!(end_no_move.drag_committed, None);

    // 发生有效位移后被取消/失焦：不得提交锚点。
    for cancel in [
        BannerInputEvent::CancelMode,
        BannerInputEvent::KillFocus,
        BannerInputEvent::CaptureChanged,
        BannerInputEvent::Activate { active: false },
    ] {
        let mut state = BannerInputState::new(HWND);
        state.process(
            InputOrigin::Untagged,
            BannerInputEvent::NonClientDown {
                button: BannerMouseButton::Left,
                hit_test: HT_CAPTION,
            },
            drag_context((500, 300), (100, 100)),
        );
        state.process(
            InputOrigin::Untagged,
            BannerInputEvent::ClientMove,
            drag_context((560, 330), (100, 100)),
        );
        let outcome = state.process(InputOrigin::Untagged, cancel, context());
        assert_eq!(
            outcome.drag_committed, None,
            "取消事件不得提交锚点：{cancel:?}"
        );
    }

    // 发生有效位移并通过 NonClientUp 正常结束：输出新原点。
    let mut committed = BannerInputState::new(HWND);
    committed.process(
        InputOrigin::Untagged,
        BannerInputEvent::NonClientDown {
            button: BannerMouseButton::Left,
            hit_test: HT_CAPTION,
        },
        drag_context((500, 300), (100, 100)),
    );
    committed.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientMove,
        drag_context((560, 340), (100, 100)),
    );
    let end = committed.process(
        InputOrigin::Untagged,
        BannerInputEvent::NonClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert_eq!(end.drag_committed, Some((160, 140)));
}

/// 验证会话内安全自动避让触发门禁、防高频重入、离场防振荡、冷却重置与代次隔离。
#[test]
fn tagged_move_auto_avoidance_gates_cooldown_oscillation_and_generation() {
    let bottom_rect = BannerScreenRect {
        x: 766,
        y: 980,
        width: 388,
        height: 44,
    };
    let top_rect = BannerScreenRect {
        x: 766,
        y: 16,
        width: 388,
        height: 44,
    };

    let mut state = BannerInputState::new(HWND);
    // 非移动事件、本地移动与未命中矩形的注入移动均不得触发避让。
    for (origin, event, ctx) in [
        (
            InputOrigin::Untagged,
            BannerInputEvent::ClientMove,
            tagged_move_context((900, 1000), bottom_rect, 100, false),
        ),
        (
            InputOrigin::NndeskTagged,
            BannerInputEvent::ClientMove,
            tagged_move_context((100, 100), bottom_rect, 100, false),
        ),
        (
            InputOrigin::NndeskTagged,
            BannerInputEvent::MouseActivate,
            tagged_move_context((900, 1000), bottom_rect, 100, false),
        ),
        (
            InputOrigin::NndeskTagged,
            BannerInputEvent::ClientDown {
                button: BannerMouseButton::Left,
            },
            tagged_move_context((900, 1000), bottom_rect, 100, false),
        ),
        (
            InputOrigin::NndeskTagged,
            BannerInputEvent::ClientUp {
                button: BannerMouseButton::Left,
            },
            tagged_move_context((900, 1000), bottom_rect, 100, false),
        ),
        (
            InputOrigin::NndeskTagged,
            BannerInputEvent::Keyboard,
            tagged_move_context((900, 1000), bottom_rect, 100, false),
        ),
        (
            InputOrigin::NndeskTagged,
            BannerInputEvent::ClientMove,
            tagged_move_context((900, 1000), bottom_rect, 100, true),
        ),
    ] {
        assert!(
            !state.process(origin, event, ctx).request_avoidance,
            "不得触发避让：{origin:?} {event:?}"
        );
    }

    // 命中的 Tagged ClientMove 触发一次请求；在途高频移动不得重复派发。
    let first = state.process(
        InputOrigin::NndeskTagged,
        BannerInputEvent::ClientMove,
        tagged_move_context((900, 1000), bottom_rect, 100, false),
    );
    assert!(first.consume && first.request_avoidance);
    let burst = state.process(
        InputOrigin::NndeskTagged,
        BannerInputEvent::NonClientMove,
        tagged_move_context((902, 1001), bottom_rect, 120, false),
    );
    assert!(burst.consume && !burst.request_avoidance);

    // 避让完成后，即使冷却期已过，指针停留在同一矩形内绝不上下振荡。
    state.finish_avoidance_attempt(100, bottom_rect);
    let stayed_after_cooldown = state.process(
        InputOrigin::NndeskTagged,
        BannerInputEvent::ClientMove,
        tagged_move_context(
            (900, 1000),
            bottom_rect,
            100 + AVOIDANCE_COOLDOWN_MS + 500,
            false,
        ),
    );
    assert!(!stayed_after_cooldown.request_avoidance);

    // 窗口跳至对侧无重叠矩形且冷却未到：拒绝立即弹回。
    let chased_too_soon = state.process(
        InputOrigin::NndeskTagged,
        BannerInputEvent::NonClientMove,
        tagged_move_context((900, 30), top_rect, 100 + AVOIDANCE_COOLDOWN_MS - 1, false),
    );
    assert!(!chased_too_soon.request_avoidance);

    // 冷却到期且处于新停靠位（已脱离旧位置）：允许再次安全避让。
    let chased_after_cooldown = state.process(
        InputOrigin::NndeskTagged,
        BannerInputEvent::NonClientMove,
        tagged_move_context((900, 30), top_rect, 100 + AVOIDANCE_COOLDOWN_MS, false),
    );
    assert!(chased_after_cooldown.request_avoidance);

    // 避让后用户本地未位移点击抬起不得误存避让位置。
    state.finish_avoidance_attempt(1_500, top_rect);
    state.process(
        InputOrigin::Untagged,
        BannerInputEvent::NonClientDown {
            button: BannerMouseButton::Left,
            hit_test: HT_CAPTION,
        },
        drag_context((900, 30), (766, 16)),
    );
    let click_after_avoid = state.process(
        InputOrigin::Untagged,
        BannerInputEvent::NonClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert_eq!(click_after_avoid.drag_committed, None);

    // 本地按下/拖动/授权期间 Tagged 移动不得触发避让。
    state.reset_avoidance();
    state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(
        !state
            .process(
                InputOrigin::NndeskTagged,
                BannerInputEvent::ClientMove,
                tagged_move_context((900, 1000), bottom_rect, 2_000, false),
            )
            .request_avoidance
    );
    state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(
        !state
            .process(
                InputOrigin::NndeskTagged,
                BannerInputEvent::ClientMove,
                tagged_move_context((900, 1000), bottom_rect, 2_000, false),
            )
            .request_avoidance,
        "待消费一次性授权期间不得触发避让"
    );
    state.finish_forwarded_mouse_up();

    // HWND 销毁复用后旧代次避让请求失效。
    let mut table = BannerLifecycleTable::default();
    let gen1 = table.configure(HWND).generation;
    let outcome = table
        .process_message(
            HWND,
            gen1,
            InputOrigin::NndeskTagged,
            BannerInputEvent::ClientMove,
            tagged_move_context((900, 1000), bottom_rect, 100, false),
        )
        .unwrap();
    assert!(outcome.request_avoidance);
    assert!(table.remove_window(HWND, gen1));
    let gen2 = table.configure(HWND).generation;
    assert_ne!(gen1, gen2);
    assert!(!table.can_execute_pending_avoidance(HWND, gen1));
    assert!(!table.can_execute_pending_avoidance(HWND, gen2));
}
