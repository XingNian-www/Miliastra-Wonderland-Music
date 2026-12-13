use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkflowPoint {
    pub x: i32,
    pub y: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkflowRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorkflowPixelStability {
    pub timeout_ms: u64,
    pub mean_threshold: f32,
    pub changed_ratio_threshold: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkflowResidency {
    Primary,
    SecondaryCurrentHall,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkflowMouseButton {
    Left,
    Middle,
    Right,
}

/// 多个识别结果里选哪一个：与 MaaFramework 的 `order_by` / `index` 同形。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkflowOrderBy {
    /// 置信度从高到低。
    Score,
    /// 从左到右，同列从上到下。
    Horizontal,
    /// 从上到下，同行从左到右。
    Vertical,
    /// 命中区域面积从大到小。
    Area,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkflowHitSelector {
    pub order_by: WorkflowOrderBy,
    /// 0 表示排序后的第一个；负数按 Python 规则从末尾数。
    pub index: i64,
}

/// 业务模块拥有的流程只能请求这些机械 UI 操作。
/// UI 运行时负责执行语义，不读取业务模块配置。
#[derive(Clone, Debug, PartialEq)]
pub enum WorkflowOperation {
    Wait {
        duration_ms: u64,
    },
    PressKey {
        key: String,
    },
    HoldKey {
        key: String,
        duration_seconds: u64,
    },
    ActivateGame {
        after_activate_ms: u64,
    },
    FocusGame {
        after_activate_ms: u64,
    },
    EnsureResidency {
        target: WorkflowResidency,
    },
    /// 恢复当前聊天值守器驻留状态，由应用层解析。
    ReturnListenerResidency,
    ClickPoint {
        point: WorkflowPoint,
    },
    ClickMouseButton {
        button: WorkflowMouseButton,
    },
    WaitTemplate {
        template: PathBuf,
        region: WorkflowRect,
        threshold: f32,
        timeout_ms: u64,
        poll_ms: u64,
    },
    ClickTemplate {
        template: PathBuf,
        region: WorkflowRect,
        threshold: f32,
        timeout_ms: u64,
        poll_ms: u64,
        offset: WorkflowPoint,
        /// 为 `None` 时保持原有行为：选置信度最高的单个命中。
        selector: Option<WorkflowHitSelector>,
    },
    WaitTemplateAbsent {
        template: PathBuf,
        region: WorkflowRect,
        threshold: f32,
        timeout_ms: u64,
        poll_ms: u64,
        stability: Option<WorkflowPixelStability>,
    },
    WaitPixelsStable {
        region: WorkflowRect,
        poll_ms: u64,
        stability: WorkflowPixelStability,
    },
    WaitText {
        expected: String,
        region: WorkflowRect,
        timeout_ms: u64,
        poll_ms: u64,
    },
    ClickText {
        expected: String,
        region: WorkflowRect,
        timeout_ms: u64,
        poll_ms: u64,
        offset: WorkflowPoint,
        /// 为 `None` 时保持原有行为：精确命中优先，否则第一个包含命中。
        selector: Option<WorkflowHitSelector>,
    },
    PasteText {
        text: String,
        clipboard_hold_ms: u64,
    },
}
