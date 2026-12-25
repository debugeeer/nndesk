//! 按设备 ID 与窗口槽位（主屏 / 独立副屏）记忆远程会话窗口尺寸与最大化状态的纯模型、几何求解器与观测状态机。
//!
//! 设计约束：
//! - 仅持久化尺寸（`width_px`, `height_px`）与 `maximized` 标记，不存绝对屏幕坐标，
//!   重开时在当前主显示器 `visible_bounds`（工作区）内夹紧并居中，避免跨显示器拔插导致窗口落在屏幕外；
//! - 全屏态（`Fullscreen`）与紧凑迷你窗（Mini Mode）属于临时形态，绝不污染持久化的常规窗口尺寸或最大化状态；
//! - 仅按 `DeviceId` 持久化，一次性远程协助（`device_id == None`）不读写此存储。
//!
//! @author kongweiguang

use std::collections::HashMap;

use gpui_kit::{Bounds, Pixels, Size, WindowBounds, point, px, size};
use nndesk_domain::DeviceId;
use serde::{Deserialize, Serialize};

/// 持久化窗口尺寸记录的 LRU 上限，防止长期使用后配置文件无限膨胀。
pub const MAX_REMEMBERED_WINDOW_ENTRIES: usize = 256;

/// 尺寸变更判重阈值（逻辑像素），忽略 DPI 舍入抖动以避免无意义的磁盘写入。
const SIZE_EPSILON_PX: f32 = 0.5;

/// 同一设备下相互独立的远程会话窗口槽位。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionWindowSlot {
    /// 主会话窗口。
    Primary,
    /// 拆出的独立副屏窗口（按远端显示器编号隔离）。
    Secondary { display_id: u16 },
}

/// 记忆的远程会话常规窗口尺寸与最大化状态。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RememberedWindowSize {
    pub width_px: f32,
    pub height_px: f32,
    #[serde(default)]
    pub maximized: bool,
}

impl RememberedWindowSize {
    /// 校验宽高均为有限正数；`NaN`、`±inf` 或非正值均视为损坏数据并忽略。
    pub fn is_valid(self) -> bool {
        self.width_px.is_finite()
            && self.height_px.is_finite()
            && self.width_px > 0.0
            && self.height_px > 0.0
    }

    /// 以 `0.5px` 容差比较两条尺寸与最大化标记是否等价，避免浮点抖动触发重复落盘。
    pub fn approx_eq(self, other: Self) -> bool {
        self.maximized == other.maximized
            && (self.width_px - other.width_px).abs() <= SIZE_EPSILON_PX
            && (self.height_px - other.height_px).abs() <= SIZE_EPSILON_PX
    }
}

/// 单条持久化记录（以 `(device_id, slot)` 为逻辑主键）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PersistedSessionWindowEntry {
    pub device_id: DeviceId,
    pub slot: SessionWindowSlot,
    pub size: RememberedWindowSize,
    pub updated_at_ms: u64,
}

/// 磁盘存储载体（对应 `session_window_bounds.json`）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionWindowBoundsStore {
    #[serde(default)]
    pub entries: Vec<PersistedSessionWindowEntry>,
}

impl SessionWindowBoundsStore {
    /// 查询指定设备与窗口槽位的有效记忆尺寸；损坏条目自动视作缺失。
    pub fn get(
        &self,
        device_id: DeviceId,
        slot: SessionWindowSlot,
    ) -> Option<RememberedWindowSize> {
        self.entries
            .iter()
            .find(|entry| entry.device_id == device_id && entry.slot == slot)
            .map(|entry| entry.size)
            .filter(|size| size.is_valid())
    }

    /// 写入或更新 `(device_id, slot)` 的记忆尺寸；无效尺寸或未发生实质变化时返回 `false` 以便跳过写盘。
    ///
    /// 超出 `MAX_REMEMBERED_WINDOW_ENTRIES` 时按 `updated_at_ms` 淘汰最旧记录（时间戳相同时淘汰更早插入项）。
    pub fn upsert(
        &mut self,
        device_id: DeviceId,
        slot: SessionWindowSlot,
        size: RememberedWindowSize,
        updated_at_ms: u64,
    ) -> bool {
        if !size.is_valid() {
            return false;
        }
        if let Some(pos) = self
            .entries
            .iter()
            .position(|entry| entry.device_id == device_id && entry.slot == slot)
        {
            if self.entries[pos].size.approx_eq(size) {
                return false;
            }
            let mut entry = self.entries.remove(pos);
            entry.size = size;
            entry.updated_at_ms = updated_at_ms;
            self.entries.push(entry);
            self.enforce_cap();
            return true;
        }
        self.entries.push(PersistedSessionWindowEntry {
            device_id,
            slot,
            size,
            updated_at_ms,
        });
        self.enforce_cap();
        true
    }

    /// 清除指定设备的全部主/副屏窗口尺寸记忆，返回是否实际移除了条目。
    pub fn remove_device(&mut self, device_id: DeviceId) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.device_id != device_id);
        self.entries.len() != before
    }

    /// 清洗从磁盘反序列化的记录：剔除无效尺寸、按 `(device_id, slot)` 保留最新条目并执行容量上限裁剪。
    pub fn sanitize(&mut self) {
        let mut dedup: HashMap<
            (DeviceId, SessionWindowSlot),
            (usize, PersistedSessionWindowEntry),
        > = HashMap::new();
        for (idx, entry) in self.entries.drain(..).enumerate() {
            if !entry.size.is_valid() {
                continue;
            }
            let key = (entry.device_id, entry.slot);
            let should_replace = match dedup.get(&key) {
                None => true,
                Some((prev_idx, prev_entry)) => {
                    (entry.updated_at_ms, idx) >= (prev_entry.updated_at_ms, *prev_idx)
                }
            };
            if should_replace {
                dedup.insert(key, (idx, entry));
            }
        }
        let mut ordered: Vec<(usize, PersistedSessionWindowEntry)> = dedup.into_values().collect();
        ordered.sort_by_key(|(idx, entry)| (entry.updated_at_ms, *idx));
        if ordered.len() > MAX_REMEMBERED_WINDOW_ENTRIES {
            let overflow = ordered.len() - MAX_REMEMBERED_WINDOW_ENTRIES;
            ordered.drain(..overflow);
        }
        self.entries = ordered.into_iter().map(|(_, entry)| entry).collect();
    }

    /// 将条目数裁剪至 `MAX_REMEMBERED_WINDOW_ENTRIES` 以内，按 `(updated_at_ms, 当前索引)` 淘汰最旧项。
    fn enforce_cap(&mut self) {
        if self.entries.len() <= MAX_REMEMBERED_WINDOW_ENTRIES {
            return;
        }
        let mut indexed: Vec<(usize, PersistedSessionWindowEntry)> =
            self.entries.drain(..).enumerate().collect();
        indexed.sort_by_key(|(idx, entry)| (entry.updated_at_ms, *idx));
        let overflow = indexed.len() - MAX_REMEMBERED_WINDOW_ENTRIES;
        indexed.drain(..overflow);
        self.entries = indexed.into_iter().map(|(_, entry)| entry).collect();
    }
}

/// 将可能是非有限或负数的最小尺寸下限归一化为非负有限像素值。
fn sanitize_min_extent(value: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        0.0
    }
}

/// 从 `Bounds<Pixels>` 中提取有效且满足最小尺寸下限的逻辑宽高；最小化/极小/非有限矩形均返回 `None`。
fn extract_valid_normal_size(bounds: Bounds<Pixels>, min_size: Size<Pixels>) -> Option<(f32, f32)> {
    let w = bounds.size.width.as_f32();
    let h = bounds.size.height.as_f32();
    let min_w = sanitize_min_extent(min_size.width.as_f32());
    let min_h = sanitize_min_extent(min_size.height.as_f32());
    if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 && w >= min_w && h >= min_h {
        Some((w, h))
    } else {
        None
    }
}

/// 校验工作区矩形是否有限且宽高为正；无效工作区会被忽略以免夹紧出零尺寸窗口。
fn valid_work_area(work_area: Option<Bounds<Pixels>>) -> Option<Bounds<Pixels>> {
    work_area.filter(|area| {
        let x = area.origin.x.as_f32();
        let y = area.origin.y.as_f32();
        let w = area.size.width.as_f32();
        let h = area.size.height.as_f32();
        x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0
    })
}

/// 根据记忆尺寸、目标工作区、最小尺寸与默认尺寸计算新会话窗口的初始 `WindowBounds`。
///
/// 设计取舍：
/// - 记忆尺寸无效（`NaN`/`±inf`/`<= 0`）时整条忽略，回退到 `default_size` + `WindowBounds::Windowed`；
/// - 当显示器工作区小于 `min_size` 时，以下限 `min_size.min(work_area)` 夹紧，确保窗口始终完整留在工作区内；
/// - `work_area` 为 `None` 时返回原点 `(0, 0)` 与夹紧后的尺寸，调用方可结合 `Bounds::centered(None, ..., cx)` 居中。
pub fn resolve_session_window_bounds(
    saved: Option<RememberedWindowSize>,
    work_area: Option<Bounds<Pixels>>,
    min_size: Size<Pixels>,
    default_size: Size<Pixels>,
) -> WindowBounds {
    let valid_saved = saved.filter(|item| item.is_valid());
    let (target_w, target_h, maximized) = match valid_saved {
        Some(item) => (item.width_px, item.height_px, item.maximized),
        None => (
            sanitize_min_extent(default_size.width.as_f32()),
            sanitize_min_extent(default_size.height.as_f32()),
            false,
        ),
    };

    let raw_min_w = sanitize_min_extent(min_size.width.as_f32());
    let raw_min_h = sanitize_min_extent(min_size.height.as_f32());

    let rect = match valid_work_area(work_area) {
        Some(area) => {
            let area_w = area.size.width.as_f32();
            let area_h = area.size.height.as_f32();
            let effective_min_w = raw_min_w.min(area_w);
            let effective_min_h = raw_min_h.min(area_h);
            let clamped_w = target_w.clamp(effective_min_w, area_w);
            let clamped_h = target_h.clamp(effective_min_h, area_h);
            let origin_x = area.origin.x.as_f32() + (area_w - clamped_w) * 0.5;
            let origin_y = area.origin.y.as_f32() + (area_h - clamped_h) * 0.5;
            Bounds {
                origin: point(px(origin_x), px(origin_y)),
                size: size(px(clamped_w), px(clamped_h)),
            }
        }
        None => Bounds {
            origin: point(px(0.0), px(0.0)),
            size: size(px(target_w.max(raw_min_w)), px(target_h.max(raw_min_h))),
        },
    };

    if maximized {
        WindowBounds::Maximized(rect)
    } else {
        WindowBounds::Windowed(rect)
    }
}

/// 单个远程会话窗口生命周期内的尺寸观测状态机。
///
/// 负责过滤迷你窗、最小化/极小尺寸与全屏瞬态，并在窗口关闭前仅当状态相对初始记录发生实质变化时产出快照。
#[derive(Clone, Debug)]
pub struct TrackedSessionWindowSize {
    baseline: RememberedWindowSize,
    normal_width_px: f32,
    normal_height_px: f32,
    maximized: bool,
    has_recorded_normal: bool,
    dirty: bool,
}

impl TrackedSessionWindowSize {
    /// 以打开窗口时的初始记忆值（无效条目自动丢弃）与实际初始尺寸初始化跟踪器。
    ///
    /// 将初始窗口尺寸作为基线（`baseline`），确保首次打开某设备后若未做任何缩放/最大化直接关闭，
    /// 不会无意义地写入默认尺寸文件；一旦用户实际调整大小或最大化，即会持久化并覆盖基线。
    pub fn new(initial: Option<RememberedWindowSize>, default_size: Size<Pixels>) -> Self {
        let initial = initial.filter(|item| item.is_valid());
        let (normal_width_px, normal_height_px, maximized, has_recorded_normal) = match initial {
            Some(item) => (item.width_px, item.height_px, item.maximized, true),
            None => (
                sanitize_min_extent(default_size.width.as_f32()),
                sanitize_min_extent(default_size.height.as_f32()),
                false,
                false,
            ),
        };
        let baseline = RememberedWindowSize {
            width_px: normal_width_px,
            height_px: normal_height_px,
            maximized,
        };
        Self {
            baseline,
            normal_width_px,
            normal_height_px,
            maximized,
            has_recorded_normal,
            dirty: false,
        }
    }

    /// 吸收一次来自 GPUI 的窗口几何观测；迷你窗与最小化/低于最小尺寸的矩形会被静默忽略。
    pub fn record_observation(
        &mut self,
        bounds: WindowBounds,
        is_mini_mode: bool,
        min_size: Size<Pixels>,
    ) {
        if is_mini_mode {
            return;
        }
        let accepted = match bounds {
            WindowBounds::Windowed(rect) => {
                if let Some((w, h)) = extract_valid_normal_size(rect, min_size) {
                    self.normal_width_px = w;
                    self.normal_height_px = h;
                    self.maximized = false;
                    self.has_recorded_normal = true;
                    true
                } else {
                    false
                }
            }
            WindowBounds::Maximized(restore) => {
                self.maximized = true;
                if let Some((w, h)) = extract_valid_normal_size(restore, min_size) {
                    self.normal_width_px = w;
                    self.normal_height_px = h;
                    self.has_recorded_normal = true;
                }
                true
            }
            WindowBounds::Fullscreen(restore) => {
                // 全屏态不置位 `maximized`，且仅在尚未记录过常规尺寸时采纳有效恢复尺寸。
                if !self.has_recorded_normal
                    && let Some((w, h)) = extract_valid_normal_size(restore, min_size)
                {
                    self.normal_width_px = w;
                    self.normal_height_px = h;
                    self.has_recorded_normal = true;
                    true
                } else {
                    false
                }
            }
        };

        if accepted {
            let current = self.current();
            self.dirty = current.is_valid() && !current.approx_eq(self.baseline);
        }
    }

    /// 若当前窗口尺寸/最大化状态已相对初始基线发生实质变化且合法，返回待落盘快照。
    pub fn snapshot_if_changed(&self) -> Option<RememberedWindowSize> {
        if !self.dirty {
            return None;
        }
        let current = self.current();
        if !current.is_valid() || current.approx_eq(self.baseline) {
            return None;
        }
        Some(current)
    }

    /// 构造当前跟踪到的窗口尺寸快照。
    fn current(&self) -> RememberedWindowSize {
        RememberedWindowSize {
            width_px: self.normal_width_px,
            height_px: self.normal_height_px,
            maximized: self.maximized,
        }
    }
}
