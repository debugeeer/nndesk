//! 被控悬浮胶囊独立偏好持久化存储（`controlled_banner_prefs.json`）：
//! - 与通用设置 `ui_preferences.json` / `UiExtraPreferences` 完全解耦，避免设置页保存与鉴权同步并发覆盖；
//! - 使用 `0..=10000` 定点 `u16` 比例锚点保留 `Eq` 并消除浮点 NaN/Inf；
//! - 提供字段级容错反序列化与互不覆盖的 `save_collapsed` / `save_anchor` 原子写入方法。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::warn;

use crate::desktop_prefs::write_raw_atomic;

/// 独立胶囊偏好文件名（位于与 `desktop_prefs.rs` 相同的配置根目录）。
pub const CONTROLLED_BANNER_PREFS_FILE: &str = "controlled_banner_prefs.json";
/// 归一化锚点定点比例上限（代表 100.00%）。
pub const BANNER_ANCHOR_SCALE: u16 = 10_000;

/// 定点归一化屏幕锚点：表示胶囊左上角在工作区可移动行程中的比例位置（`0..=10000`）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ControlledBannerAnchor {
    pub x_ratio: u16,
    pub y_ratio: u16,
}

impl ControlledBannerAnchor {
    /// 校验双轴定点比例均未越界。
    pub fn is_valid(self) -> bool {
        self.x_ratio <= BANNER_ANCHOR_SCALE && self.y_ratio <= BANNER_ANCHOR_SCALE
    }
}

/// 被控悬浮胶囊持久化偏好快照。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ControlledBannerPrefs {
    pub collapsed: bool,
    pub anchor: Option<ControlledBannerAnchor>,
}

/// 带独立字段修订号的内部状态，保证异步落盘乱序到达时旧值绝不覆盖新值。
#[derive(Debug, Default)]
struct StoreState {
    prefs: ControlledBannerPrefs,
    collapsed_seq: u64,
    anchor_seq: u64,
}

/// 线程安全的独立胶囊偏好存储；严禁在 Win32 subclass 回调内直接调用同步写盘方法。
pub struct ControlledBannerPrefsStore {
    path: PathBuf,
    state: Mutex<StoreState>,
    next_collapsed_seq: AtomicU64,
    next_anchor_seq: AtomicU64,
}

impl ControlledBannerPrefsStore {
    /// 从指定配置根目录加载 `controlled_banner_prefs.json`；缺失静默回退默认，损坏仅记录警告并安全回退。
    pub fn load(root_dir: &Path) -> Self {
        let path = root_dir.join(CONTROLLED_BANNER_PREFS_FILE);
        let prefs = load_prefs_from_file(&path);
        Self {
            path,
            state: Mutex::new(StoreState {
                prefs,
                collapsed_seq: 0,
                anchor_seq: 0,
            }),
            next_collapsed_seq: AtomicU64::new(0),
            next_anchor_seq: AtomicU64::new(0),
        }
    }

    /// 返回当前内存偏好快照。
    pub fn snapshot(&self) -> ControlledBannerPrefs {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).prefs
    }

    /// 返回实际落盘的 JSON 文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 独立原子保存紧凑收起状态，绝不改动已有锚点字段。
    pub fn save_collapsed(&self, collapsed: bool) -> Result<(), String> {
        let seq = self.next_collapsed_seq.fetch_add(1, Ordering::AcqRel) + 1;
        self.save_collapsed_with_seq(collapsed, seq)
    }

    /// 独立原子保存定点归一化锚点，绝不改动已有 `collapsed` 字段；越界锚点拒绝写入。
    pub fn save_anchor(&self, anchor: ControlledBannerAnchor) -> Result<(), String> {
        let seq = self.next_anchor_seq.fetch_add(1, Ordering::AcqRel) + 1;
        self.save_anchor_with_seq(anchor, seq)
    }

    /// 预分配 `collapsed` 写盘序号，供后台异步队列丢弃过期提交。
    pub fn alloc_collapsed_seq(&self) -> u64 {
        self.next_collapsed_seq.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// 预分配 `anchor` 写盘序号，供后台异步队列丢弃过期提交。
    pub fn alloc_anchor_seq(&self) -> u64 {
        self.next_anchor_seq.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// 仅当 `seq` 不落后于已提交修订号时更新并原子落盘 `collapsed`，避免并发后台任务乱序回退。
    pub fn save_collapsed_with_seq(&self, collapsed: bool, seq: u64) -> Result<(), String> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if seq < guard.collapsed_seq {
            return Ok(());
        }
        let mut next = guard.prefs;
        next.collapsed = collapsed;
        persist_prefs_atomic(&self.path, &next)?;
        guard.prefs = next;
        guard.collapsed_seq = seq;
        Ok(())
    }

    /// 仅当锚点合法且 `seq` 不落后于已提交修订号时更新并原子落盘 `anchor`。
    pub fn save_anchor_with_seq(
        &self,
        anchor: ControlledBannerAnchor,
        seq: u64,
    ) -> Result<(), String> {
        if !anchor.is_valid() {
            return Err(format!(
                "胶囊锚点比例越界：x_ratio={}, y_ratio={}（合法范围 0..={BANNER_ANCHOR_SCALE}）",
                anchor.x_ratio, anchor.y_ratio
            ));
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if seq < guard.anchor_seq {
            return Ok(());
        }
        let mut next = guard.prefs;
        next.anchor = Some(anchor);
        persist_prefs_atomic(&self.path, &next)?;
        guard.prefs = next;
        guard.anchor_seq = seq;
        Ok(())
    }
}

/// 读取并容错解析胶囊偏好文件：单字段异常只回退该字段，不影响其余有效字段。
fn load_prefs_from_file(path: &Path) -> ControlledBannerPrefs {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return ControlledBannerPrefs::default();
        }
        Err(err) => {
            warn!("读取被控胶囊偏好文件失败，回退默认值：{err}");
            return ControlledBannerPrefs::default();
        }
    };
    parse_controlled_banner_prefs_bytes(&bytes)
}

/// 字段级容错解析 JSON 字节：
/// - `anchor` 缺失、类型错误或任一轴超过 `10000` 时仅将 `anchor` 回退为 `None`，保留 `collapsed`；
/// - `collapsed` 类型错误时仅将 `collapsed` 回退为 `false`，保留合法 `anchor`；
/// - 整体 JSON 语法损坏或根节点非对象时回退默认值并记录 warning。
pub fn parse_controlled_banner_prefs_bytes(bytes: &[u8]) -> ControlledBannerPrefs {
    let value: Value = match serde_json::from_slice(bytes) {
        Ok(value) => value,
        Err(err) => {
            warn!("被控胶囊偏好文件 JSON 解析失败，回退默认值：{err}");
            return ControlledBannerPrefs::default();
        }
    };
    let Some(obj) = value.as_object() else {
        warn!("被控胶囊偏好文件根节点非 JSON 对象，回退默认值");
        return ControlledBannerPrefs::default();
    };
    let collapsed = match obj.get("collapsed") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            warn!("被控胶囊偏好字段 collapsed 类型非法，仅回退为 false");
            false
        }
    };
    let anchor = match obj.get("anchor") {
        None | Some(Value::Null) => None,
        Some(raw_anchor) => parse_anchor_value(raw_anchor),
    };
    ControlledBannerPrefs { collapsed, anchor }
}

/// 解析并校验单个 `anchor` JSON 字段；任一字段缺失、非整数或越界均安全回退为 `None`。
fn parse_anchor_value(value: &Value) -> Option<ControlledBannerAnchor> {
    let Some(obj) = value.as_object() else {
        warn!("被控胶囊偏好字段 anchor 类型非法，仅回退为默认位置");
        return None;
    };
    let x = obj.get("x_ratio").and_then(Value::as_u64);
    let y = obj.get("y_ratio").and_then(Value::as_u64);
    let (Some(x), Some(y)) = (x, y) else {
        warn!("被控胶囊偏好字段 anchor 缺少合法整型坐标，仅回退为默认位置");
        return None;
    };
    let max = u64::from(BANNER_ANCHOR_SCALE);
    if x > max || y > max {
        warn!("被控胶囊偏好字段 anchor 超出 0..={BANNER_ANCHOR_SCALE}，仅回退为默认位置");
        return None;
    }
    Some(ControlledBannerAnchor {
        x_ratio: x as u16,
        y_ratio: y as u16,
    })
}

/// 将胶囊偏好序列化为可读 JSON 并复用同目录临时文件原子替换落盘。
fn persist_prefs_atomic(path: &Path, prefs: &ControlledBannerPrefs) -> Result<(), String> {
    let bytes =
        serde_json::to_vec_pretty(prefs).map_err(|err| format!("序列化被控胶囊偏好失败：{err}"))?;
    write_raw_atomic(path, &bytes)
}
