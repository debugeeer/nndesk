//! Windows 被控悬浮胶囊会话内安全自动避让纯策略模块：
//! - 管理冷却期（`1200ms`）、离场防振荡门禁与在途延迟请求去重；
//! - 仅在远程注入移动命中且无任何本地交互时产生 `request_avoidance` 信号，绝不落盘。
//!
//! @author kongweiguang

use super::controlled_banner_geometry::{BannerScreenRect, point_in_rect, rects_overlap};

/// 两次自动避让之间的最小冷却时间（毫秒）。
pub(crate) const AVOIDANCE_COOLDOWN_MS: u64 = 1_200;

/// 单个胶囊窗口的临时避让跟踪状态（会话内纯内存状态，断开或销毁即清空）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct AvoidanceTracker {
    /// 最近一次完成或放弃避让的逻辑单调时间（毫秒）。
    last_triggered_at_ms: Option<u64>,
    /// 避让后是否等待指针离开旧停靠区域，防止原地停留过冷却期后反复跳动。
    awaiting_pointer_exit: bool,
    /// 记录触发/完成避让时的原窗口物理矩形，用于识别窗口已跳离原处或指针仍在原地。
    avoided_from_rect: Option<BannerScreenRect>,
    /// 当前是否已向窗口线程投递但尚未执行的延迟避让请求。
    pending_request: bool,
}

impl AvoidanceTracker {
    /// 清空全部临时避让状态（最后一个被控会话断开或窗口重建时调用）。
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// 本地拖动提交后窗口已处于用户新位置，解除旧位置离场锁但保留冷却时间戳避免瞬时弹跳。
    pub(crate) fn note_local_drag_committed(&mut self) {
        self.awaiting_pointer_exit = false;
        self.avoided_from_rect = None;
        self.pending_request = false;
    }

    /// 是否有待执行的延迟避让请求。
    pub(crate) fn has_pending_request(&self) -> bool {
        self.pending_request
    }

    /// 取消尚未执行的在途避让请求（如本地按下/拖动接管或执行前校验失败）。
    pub(crate) fn cancel_pending(&mut self) {
        self.pending_request = false;
    }

    /// 标记延迟避让执行完成（无论实际移动还是因空间不足放弃），统一进入冷却并锁定原地防振荡。
    pub(crate) fn finish_attempt(&mut self, now_ms: u64, from_rect: BannerScreenRect) {
        self.pending_request = false;
        self.last_triggered_at_ms = Some(now_ms);
        self.awaiting_pointer_exit = true;
        self.avoided_from_rect = Some(from_rect);
    }

    /// 根据带标记移动事件的物理指针与窗口矩形判定是否应发起新的避让请求。
    /// 调用方必须已确认：无本地按下/拖动/授权/捕获保护位/活跃捕获。
    pub(crate) fn evaluate_tagged_move(
        &mut self,
        cursor_screen: (i32, i32),
        window_rect: Option<BannerScreenRect>,
        now_ms: u64,
    ) -> bool {
        let Some(rect) = window_rect else {
            return false;
        };
        if !point_in_rect(cursor_screen, rect) {
            self.awaiting_pointer_exit = false;
            return false;
        }
        if self.awaiting_pointer_exit {
            // 若窗口已跳离原避让位置（无重叠），说明指针已追至新停靠位，解除原地锁并交给冷却门禁；
            // 若仍在同一区域内则持续锁定，即便超过 1200ms 也不原地振荡。
            let moved_away = self
                .avoided_from_rect
                .is_some_and(|old| !rects_overlap(old, rect));
            if !moved_away {
                return false;
            }
            self.awaiting_pointer_exit = false;
        }
        if self.pending_request {
            return false;
        }
        let cooldown_ready = match self.last_triggered_at_ms {
            None => true,
            Some(last) => now_ms.saturating_sub(last) >= AVOIDANCE_COOLDOWN_MS,
        };
        if !cooldown_ready {
            return false;
        }
        self.pending_request = true;
        true
    }
}
