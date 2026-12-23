//! Windows 被控悬浮胶囊纯几何计算模块：
//! - 统一处理 DPI 换算、标准态/紧凑态矩形、定点归一化锚点往返、多屏工作区夹紧；
//! - 提供会话内安全自动避让的目标停靠位计算（仅允许预定义的上下居中安全位，绝不接受远端任意坐标）。
//!
//! @author kongweiguang

use nndesk_ui::{BANNER_EDGE_MARGIN_DIP, banner_logical_size_dip};

use crate::controlled_banner_prefs::{BANNER_ANCHOR_SCALE, ControlledBannerAnchor};

/// 物理像素屏幕矩形：`x/y` 为左上角，`width/height` 为宽高。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BannerScreenRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// 显示器工作区矩形（`rcWork`，物理像素）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct WorkAreaRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Windows 标准 100% 缩放基准 DPI。
pub(crate) const STANDARD_DPI: f64 = 96.0;

/// 按当前窗口 DPI 将逻辑 DIP 换算为非负物理像素整数（`dpi == 0` 时回退 96）。
fn scale_dip_i64(dip: i32, dpi: u32) -> i64 {
    let effective_dpi = if dpi == 0 { STANDARD_DPI as u32 } else { dpi };
    let scale = f64::from(effective_dpi) / STANDARD_DPI;
    ((f64::from(dip) * scale).round() as i64).max(0)
}

/// 计算物理像素点是否落在矩形半开区间 `[x, x + width) × [y, y + height)` 内。
pub(crate) fn point_in_rect(point: (i32, i32), rect: BannerScreenRect) -> bool {
    let px = i64::from(point.0);
    let py = i64::from(point.1);
    let left = i64::from(rect.x);
    let top = i64::from(rect.y);
    let right = left + i64::from(rect.width).max(0);
    let bottom = top + i64::from(rect.height).max(0);
    px >= left && px < right && py >= top && py < bottom
}

/// 判断两个矩形是否存在正面积重叠，供避让防振荡判定窗口是否已离开旧停靠区。
pub(crate) fn rects_overlap(a: BannerScreenRect, b: BannerScreenRect) -> bool {
    let a_left = i64::from(a.x);
    let a_top = i64::from(a.y);
    let a_right = a_left + i64::from(a.width).max(0);
    let a_bottom = a_top + i64::from(a.height).max(0);
    let b_left = i64::from(b.x);
    let b_top = i64::from(b.y);
    let b_right = b_left + i64::from(b.width).max(0);
    let b_bottom = b_top + i64::from(b.height).max(0);
    a_left < b_right && b_left < a_right && a_top < b_bottom && b_top < a_bottom
}

/// 纯定位函数：按当前窗口 DPI 将逻辑尺寸与底部安全边距统一换算物理像素，
/// 在 `work` 工作区底部居中并夹紧进工作区，绝不混算物理 `rcWork` 与 GPUI 逻辑 DIP。
pub(crate) fn compute_banner_rect_in_work_area(
    work: WorkAreaRect,
    dpi: u32,
    width_dip: i32,
    height_dip: i32,
    margin_dip: i32,
) -> BannerScreenRect {
    let desired_width = scale_dip_i64(width_dip, dpi).max(1);
    let desired_height = scale_dip_i64(height_dip, dpi).max(1);
    let margin = scale_dip_i64(margin_dip, dpi);
    let work_width = (i64::from(work.right) - i64::from(work.left)).max(1);
    let work_height = (i64::from(work.bottom) - i64::from(work.top)).max(1);
    let width = desired_width.min(work_width);
    let height = desired_height.min(work_height);
    let x = i64::from(work.left) + ((work_width - width) / 2).max(0);
    let y = (i64::from(work.bottom) - margin - height).max(i64::from(work.top));
    BannerScreenRect {
        x: x as i32,
        y: y as i32,
        width: width as i32,
        height: height as i32,
    }
}

/// 从当前工作区与窗口物理矩形推导定点归一化锚点（`0..=10000`），全程 `i64` 防溢出。
/// 行程为 0（窗口宽高不小于工作区）时按约定记为 `0`。
pub(crate) fn compute_anchor_from_rect(
    work: WorkAreaRect,
    rect: BannerScreenRect,
) -> ControlledBannerAnchor {
    let work_width = (i64::from(work.right) - i64::from(work.left)).max(0);
    let work_height = (i64::from(work.bottom) - i64::from(work.top)).max(0);
    let travel_x = (work_width - i64::from(rect.width).max(0)).max(0);
    let travel_y = (work_height - i64::from(rect.height).max(0)).max(0);
    let ratio = |pos: i64, work_start: i64, travel: i64| -> u16 {
        if travel <= 0 {
            0
        } else {
            let offset = (pos - work_start).clamp(0, travel);
            (((offset as f64 / travel as f64) * f64::from(BANNER_ANCHOR_SCALE)).round() as i64)
                .clamp(0, i64::from(BANNER_ANCHOR_SCALE)) as u16
        }
    };
    ControlledBannerAnchor {
        x_ratio: ratio(i64::from(rect.x), i64::from(work.left), travel_x),
        y_ratio: ratio(i64::from(rect.y), i64::from(work.top), travel_y),
    }
}

/// 按收起状态与可选定点锚点计算工作区内的最终物理矩形；缺失或越界锚点回退底部居中 `16 DIP`。
/// 收起/展开切换始终保留原锚点而不覆盖，确保标准↔紧凑反复切换零累计漂移。
pub(crate) fn compute_banner_rect_for_anchor(
    work: WorkAreaRect,
    dpi: u32,
    collapsed: bool,
    anchor: Option<ControlledBannerAnchor>,
) -> BannerScreenRect {
    let (width_dip, height_dip) = banner_logical_size_dip(collapsed);
    let Some(valid_anchor) = anchor.filter(|a| a.is_valid()) else {
        return compute_banner_rect_in_work_area(
            work,
            dpi,
            width_dip,
            height_dip,
            BANNER_EDGE_MARGIN_DIP,
        );
    };
    let desired_width = scale_dip_i64(width_dip, dpi).max(1);
    let desired_height = scale_dip_i64(height_dip, dpi).max(1);
    let work_width = (i64::from(work.right) - i64::from(work.left)).max(1);
    let work_height = (i64::from(work.bottom) - i64::from(work.top)).max(1);
    let width = desired_width.min(work_width);
    let height = desired_height.min(work_height);
    let travel_x = (work_width - width).max(0);
    let travel_y = (work_height - height).max(0);
    let scale = f64::from(BANNER_ANCHOR_SCALE);
    let offset_x = ((travel_x as f64 * f64::from(valid_anchor.x_ratio) / scale).round() as i64)
        .clamp(0, travel_x);
    let offset_y = ((travel_y as f64 * f64::from(valid_anchor.y_ratio) / scale).round() as i64)
        .clamp(0, travel_y);
    BannerScreenRect {
        x: (i64::from(work.left) + offset_x) as i32,
        y: (i64::from(work.top) + offset_y) as i32,
        width: width as i32,
        height: height as i32,
    }
}

/// 混合 DPI 两段收敛的第二段纯计算：首次移动后重新读取窗口 DPI，
/// 若观察值有效则按新 DPI 重算矩形，否则回退初始 DPI，避免跨屏混合 DPI 下尺寸错位。
pub(crate) fn compute_banner_rect_for_observed_dpi(
    work: WorkAreaRect,
    initial_dpi: u32,
    observed_dpi: u32,
    collapsed: bool,
    anchor: Option<ControlledBannerAnchor>,
) -> BannerScreenRect {
    let effective_dpi = if observed_dpi == 0 {
        initial_dpi
    } else {
        observed_dpi
    };
    compute_banner_rect_for_anchor(work, effective_dpi, collapsed, anchor)
}

/// 计算会话内安全自动避让的目标停靠矩形：
/// - 只能切换到当前工作区对侧预定义的上下居中安全位（边距 `16 DIP`），远端坐标绝不能指定任意位置；
/// - 若工作区过小、候选与当前位置相同、或目标仍覆盖当前指针，则返回 `None` 放弃避让。
pub(crate) fn compute_avoidance_rect(
    work: WorkAreaRect,
    current: BannerScreenRect,
    cursor: (i32, i32),
    dpi: u32,
) -> Option<BannerScreenRect> {
    let work_width = i64::from(work.right) - i64::from(work.left);
    let work_height = i64::from(work.bottom) - i64::from(work.top);
    if work_width <= 0 || work_height <= 0 {
        return None;
    }
    let width = i64::from(current.width).max(1).min(work_width);
    let height = i64::from(current.height).max(1).min(work_height);
    let margin = scale_dip_i64(BANNER_EDGE_MARGIN_DIP, dpi);
    let current_center_y_2 = i64::from(current.y) * 2 + i64::from(current.height);
    let work_center_y_2 = i64::from(work.top) + i64::from(work.bottom);
    let target_y = if current_center_y_2 >= work_center_y_2 {
        // 当前在工作区下半 → 停靠上缘居中 16 DIP。
        let max_y = (i64::from(work.bottom) - height).max(i64::from(work.top));
        (i64::from(work.top) + margin).min(max_y)
    } else {
        // 当前在工作区上半 → 停靠下缘居中 16 DIP。
        (i64::from(work.bottom) - margin - height).max(i64::from(work.top))
    };
    let target_x = i64::from(work.left) + ((work_width - width) / 2).max(0);
    let candidate = BannerScreenRect {
        x: target_x as i32,
        y: target_y as i32,
        width: width as i32,
        height: height as i32,
    };
    if candidate == current || point_in_rect(cursor, candidate) {
        return None;
    }
    Some(candidate)
}
