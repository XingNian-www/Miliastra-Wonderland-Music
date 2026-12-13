use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::friend_delivery::FriendDeliveryRoutineConfig;
use super::residency::{ConversationRef, ResidencyTarget, SettleEnvironment};
use super::transaction::{EntryPolicy, FinishPolicy, UiTask, UiTaskSpec};
use crate::adapters::input::parse_key;
use crate::change_detection::{change_stats, rect_chat_change_fingerprint};
use crate::geometry::{Point, Rect, crop_canvas};
use crate::runtime::ocr::{OcrPriority, OcrRuntimeHandle};
use crate::runtime::recovery::GameRecoveryCoordinator;
use crate::runtime::ui::{
    InputCertainty, UiOperation, UiRoutine, UiRoutineContext, UiRoutineFailure,
    UiRoutineProgressStage, UiRuntimeHandle, UiSubmitError, sealed,
};
use crate::text::normalize_comparison_text as normalize_lock_text;
use crate::ui::frame::{Canvas, resize_to_canvas};
use crate::ui::plan::{
    WorkflowHitSelector, WorkflowMouseButton, WorkflowOperation, WorkflowOrderBy,
    WorkflowPixelStability, WorkflowPoint, WorkflowRect, WorkflowResidency,
};
use crate::ui::template::{TemplateHit, best_template_hit, find_template_hits, template_exists};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CustomActionPlan {
    workflow: String,
    operations: Vec<WorkflowOperation>,
}

impl CustomActionPlan {
    pub(crate) fn new(workflow: impl Into<String>, operations: Vec<WorkflowOperation>) -> Self {
        Self {
            workflow: workflow.into(),
            operations,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CustomActionOutcome {
    completed: usize,
    failure: Option<UiRoutineFailure>,
}

impl CustomActionOutcome {
    pub(crate) fn completed(&self) -> usize {
        self.completed
    }

    pub(crate) fn failure(&self) -> Option<&UiRoutineFailure> {
        self.failure.as_ref()
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.failure.is_none()
    }
}

#[derive(Clone)]
pub(crate) struct CustomActionUi {
    runtime: UiRuntimeHandle,
    ocr: OcrRuntimeHandle,
    running: Arc<AtomicBool>,
    canvas: CustomActionCanvas,
    residency: FriendDeliveryRoutineConfig,
    /// 进程级共享的恢复协调器（见 [`SettleEnvironment::with_recovery`]）。
    recovery: GameRecoveryCoordinator,
}

impl CustomActionUi {
    pub(crate) fn new(
        runtime: UiRuntimeHandle,
        ocr: OcrRuntimeHandle,
        running: Arc<AtomicBool>,
        canvas_width: u32,
        canvas_height: u32,
        residency: FriendDeliveryRoutineConfig,
    ) -> Self {
        Self {
            runtime,
            ocr,
            running,
            canvas: CustomActionCanvas {
                width: canvas_width,
                height: canvas_height,
            },
            residency,
            recovery: GameRecoveryCoordinator::default(),
        }
    }

    /// 用进程级共享的恢复协调器替换默认实例（装配层只 `default()` 一次）。
    pub(crate) fn with_recovery(mut self, recovery: GameRecoveryCoordinator) -> Self {
        self.recovery = recovery;
        self
    }

    pub(crate) fn submit(
        &self,
        request: CustomActionPlan,
    ) -> Result<UiOperation<CustomActionOutcome>, UiSubmitError> {
        self.runtime.submit(CustomActionTask {
            request,
            ocr: self.ocr.clone(),
            running: Arc::clone(&self.running),
            canvas: self.canvas,
            residency: self.residency.clone(),
            recovery: self.recovery.clone(),
        })
    }
}

#[derive(Clone, Copy)]
struct CustomActionCanvas {
    width: u32,
    height: u32,
}

struct CustomActionRoutine {
    request: CustomActionPlan,
    ocr: OcrRuntimeHandle,
    running: Arc<AtomicBool>,
    canvas: CustomActionCanvas,
    residency: FriendDeliveryRoutineConfig,
    recovery: GameRecoveryCoordinator,
}

impl CustomActionRoutine {
    /// 脚本里 `EnsureResidency` 的收尾环境：同样挂进程级协调器。
    fn environment(&self) -> SettleEnvironment {
        SettleEnvironment::new(self.ocr.clone(), self.residency.clone())
            .with_recovery(self.recovery.clone())
    }
}

impl sealed::UiRoutineSealed for CustomActionRoutine {}

impl UiRoutine for CustomActionRoutine {
    type Output = CustomActionOutcome;

    fn execute(self, context: &mut UiRoutineContext<'_>) -> Self::Output {
        let operation_count = self.request.operations.len();
        let environment = self.environment();
        let mut completed = 0;
        let mut input_performed = false;
        for (index, operation) in self.request.operations.into_iter().enumerate() {
            context.publish_progress(UiRoutineProgressStage::ExecutingCustomAction {
                operation_index: index,
                operation_count,
            });
            match execute_operation(
                context,
                &environment,
                &self.ocr,
                &self.running,
                self.canvas,
                &self.residency,
                operation,
                input_performed,
            ) {
                Ok(sent_input) => {
                    completed += 1;
                    input_performed |= sent_input;
                }
                Err(failure) => {
                    log::error!(
                        "自定义动作流程失败（步骤：「{}」）：流程「{}」执行到第 {}/{} 个操作时中断，本次计划未完成，后续操作不会执行（{}）。{}",
                        failure.stage_label(),
                        self.request.workflow,
                        completed + 1,
                        operation_count,
                        failure.certainty().label(),
                        failure.reason()
                    );
                    return CustomActionOutcome {
                        completed,
                        failure: Some(failure),
                    };
                }
            }
        }
        CustomActionOutcome {
            completed,
            failure: None,
        }
    }
}

/// 自定义动作脚本的收尾由脚本自己声明（`EnsureResidency` / `ReturnListenerResidency`
/// 都是显式脚本步骤，后者由应用层在提交前解析一次），包装器不再额外收尾。
///
/// 因此用 `ScriptDeclared` + `Passthrough`：不观测入口、不导航、不在脚本结束后
/// 补 Esc/Return。默认语义就是“脚本跑完停在最后一步所在的界面”。
fn custom_action_task_spec(environment: SettleEnvironment) -> UiTaskSpec {
    UiTaskSpec::new(
        ResidencyTarget::Primary,
        FinishPolicy::ScriptDeclared,
        environment,
    )
    .with_entry(EntryPolicy::Passthrough)
}

fn task_not_started_failure(failure: Option<UiRoutineFailure>) -> UiRoutineFailure {
    failure.unwrap_or_else(|| {
        UiRoutineFailure::new(
            InputCertainty::Cancelled,
            "ui_task_start",
            "UI 任务在开始前已取消，内层例程没有执行",
        )
    })
}

struct CustomActionTask {
    request: CustomActionPlan,
    ocr: OcrRuntimeHandle,
    running: Arc<AtomicBool>,
    canvas: CustomActionCanvas,
    residency: FriendDeliveryRoutineConfig,
    recovery: GameRecoveryCoordinator,
}

impl CustomActionTask {
    /// 收尾环境必须挂着进程级共享的协调器，否则本次恢复记账只活在本任务里。
    fn environment(&self) -> SettleEnvironment {
        SettleEnvironment::new(self.ocr.clone(), self.residency.clone())
            .with_recovery(self.recovery.clone())
    }
}

impl sealed::UiRoutineSealed for CustomActionTask {}

impl UiRoutine for CustomActionTask {
    type Output = CustomActionOutcome;

    fn execute(self, context: &mut UiRoutineContext<'_>) -> Self::Output {
        let environment = self.environment();
        let outcome = UiTask::new(
            custom_action_task_spec(environment),
            CustomActionRoutine {
                request: self.request,
                ocr: self.ocr,
                running: self.running,
                canvas: self.canvas,
                residency: self.residency,
                recovery: self.recovery,
            },
        )
        .execute(context);
        match outcome.output {
            Some(output) => output,
            None => CustomActionOutcome {
                completed: 0,
                failure: Some(task_not_started_failure(outcome.entry_failure)),
            },
        }
    }
}

fn execute_operation(
    context: &mut UiRoutineContext<'_>,
    environment: &SettleEnvironment,
    ocr: &OcrRuntimeHandle,
    running: &Arc<AtomicBool>,
    canvas: CustomActionCanvas,
    residency: &FriendDeliveryRoutineConfig,
    operation: WorkflowOperation,
    input_performed: bool,
) -> Result<bool, UiRoutineFailure> {
    if !running.load(Ordering::SeqCst) {
        return Err(cancelled_failure(input_performed));
    }
    match operation {
        WorkflowOperation::Wait { duration_ms } => {
            wait_custom(
                context,
                running,
                Duration::from_millis(duration_ms),
                input_performed,
                "wait_custom_action",
            )?;
            Ok(false)
        }
        WorkflowOperation::PressKey { key } => {
            let key = parse_key(&key)
                .map_err(|error| observation_failure(input_performed, "parse_custom_key", error))?;
            context
                .device()
                .press_key(key)
                .map_err(|error| input_failure("press_custom_key", error))?;
            Ok(true)
        }
        WorkflowOperation::HoldKey {
            key,
            duration_seconds,
        } => {
            let key = parse_key(&key).map_err(|error| {
                observation_failure(input_performed, "parse_custom_hold_key", error)
            })?;
            context
                .device()
                .hold_key(
                    key,
                    Duration::from_secs(duration_seconds),
                    Arc::clone(running),
                )
                .map_err(|error| input_failure("hold_custom_key", error))?;
            Ok(true)
        }
        WorkflowOperation::ActivateGame { after_activate_ms } => {
            context
                .device()
                .activate(after_activate_ms)
                .map_err(|error| input_failure("activate_custom_game", error))?;
            Ok(true)
        }
        WorkflowOperation::FocusGame { after_activate_ms } => {
            context
                .device()
                .focus(after_activate_ms)
                .map_err(|error| input_failure("focus_custom_game", error))?;
            Ok(true)
        }
        WorkflowOperation::EnsureResidency { target } => {
            context
                .device()
                .ensure_ready(residency.after_activate_ms)
                .map_err(|error| {
                    observation_failure(input_performed, "prepare_custom_residency", error)
                })?;
            let target = match target {
                WorkflowResidency::Primary => ResidencyTarget::Primary,
                WorkflowResidency::SecondaryCurrentHall => {
                    ResidencyTarget::Secondary(ConversationRef::CurrentHall)
                }
            };
            super::residency::settle_to(context, environment, target)
                .map_err(|failure| preserve_input_certainty(input_performed, failure))?;
            Ok(true)
        }
        WorkflowOperation::ReturnListenerResidency => Err(observation_reason(
            input_performed,
            "resolve_custom_listener_residency",
            "return_primary was not resolved by the application layer",
        )),
        WorkflowOperation::ClickPoint { point } => {
            click(context, point).map_err(|error| input_failure("click_custom_point", error))?;
            Ok(true)
        }
        WorkflowOperation::ClickMouseButton { button } => {
            let button = match button {
                WorkflowMouseButton::Left => enigo::Button::Left,
                WorkflowMouseButton::Middle => enigo::Button::Middle,
                WorkflowMouseButton::Right => enigo::Button::Right,
            };
            context
                .device()
                .click_button(button)
                .map_err(|error| input_failure("click_custom_mouse_button", error))?;
            Ok(true)
        }
        WorkflowOperation::WaitTemplate {
            template,
            region,
            threshold,
            timeout_ms,
            poll_ms,
        } => {
            wait_template(
                context,
                running,
                canvas,
                &template,
                region,
                threshold,
                timeout_ms,
                poll_ms,
                input_performed,
            )?;
            Ok(false)
        }
        WorkflowOperation::ClickTemplate {
            template,
            region,
            threshold,
            timeout_ms,
            poll_ms,
            offset,
            selector,
        } => {
            let hit = match selector {
                Some(selector) => wait_template_selected(
                    context,
                    running,
                    canvas,
                    &template,
                    region,
                    threshold,
                    timeout_ms,
                    poll_ms,
                    input_performed,
                    selector,
                )?,
                None => wait_template(
                    context,
                    running,
                    canvas,
                    &template,
                    region,
                    threshold,
                    timeout_ms,
                    poll_ms,
                    input_performed,
                )?,
            };
            let center = hit.center();
            context
                .device()
                .click_point(center.x + offset.x, center.y + offset.y)
                .map_err(|error| input_failure("click_custom_template", error))?;
            Ok(true)
        }
        WorkflowOperation::WaitTemplateAbsent {
            template,
            region,
            threshold,
            timeout_ms,
            poll_ms,
            stability,
        } => {
            wait_template_absent(
                context,
                running,
                canvas,
                &template,
                region,
                threshold,
                timeout_ms,
                poll_ms,
                input_performed,
            )?;
            if let Some(stability) = stability {
                wait_pixels_stable(
                    context,
                    running,
                    canvas,
                    region,
                    poll_ms,
                    stability,
                    input_performed,
                )?;
            }
            Ok(false)
        }
        WorkflowOperation::WaitPixelsStable {
            region,
            poll_ms,
            stability,
        } => {
            wait_pixels_stable(
                context,
                running,
                canvas,
                region,
                poll_ms,
                stability,
                input_performed,
            )?;
            Ok(false)
        }
        WorkflowOperation::WaitText {
            expected,
            region,
            timeout_ms,
            poll_ms,
        } => {
            wait_text(
                context,
                ocr,
                running,
                canvas,
                &expected,
                region,
                timeout_ms,
                poll_ms,
                input_performed,
            )?;
            Ok(false)
        }
        WorkflowOperation::ClickText {
            expected,
            region,
            timeout_ms,
            poll_ms,
            offset,
            selector,
        } => {
            let point = match selector {
                Some(selector) => wait_text_selected(
                    context,
                    ocr,
                    running,
                    canvas,
                    &expected,
                    region,
                    timeout_ms,
                    poll_ms,
                    input_performed,
                    selector,
                )?,
                None => wait_text(
                    context,
                    ocr,
                    running,
                    canvas,
                    &expected,
                    region,
                    timeout_ms,
                    poll_ms,
                    input_performed,
                )?,
            };
            context
                .device()
                .click_point(point.x + offset.x, point.y + offset.y)
                .map_err(|error| input_failure("click_custom_text", error))?;
            Ok(true)
        }
        WorkflowOperation::PasteText {
            text,
            clipboard_hold_ms,
        } => {
            context
                .device()
                .paste_text(&text, clipboard_hold_ms)
                .map_err(|error| input_failure("paste_custom_text", error))?;
            Ok(true)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn wait_template(
    context: &mut UiRoutineContext<'_>,
    running: &AtomicBool,
    canvas: CustomActionCanvas,
    template: &Path,
    region: WorkflowRect,
    threshold: f32,
    timeout_ms: u64,
    poll_ms: u64,
    input_performed: bool,
) -> Result<TemplateHit, UiRoutineFailure> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        ensure_running(running, input_performed)?;
        let image = capture_normalized(context, canvas, input_performed)?;
        let hit = best_template_hit(&image, Some(rect(region)), template, threshold).map_err(
            |error| observation_failure(input_performed, "match_custom_template", error),
        )?;
        if let Some(hit) = hit {
            return Ok(hit);
        }
        if Instant::now() >= deadline {
            return Err(observation_reason(
                input_performed,
                "wait_custom_template",
                "template not found before timeout",
            ));
        }
        wait_custom(
            context,
            running,
            Duration::from_millis(poll_ms.max(50)),
            input_performed,
            "wait_custom_template",
        )?;
    }
}

/// 按 `order_by` 排序后取 `index` 指向的命中；越界返回 None（继续等待）。
///
/// 负数索引与 Python 一致：-1 是最后一个。-1 越界由 `checked_add` 兜住，
/// 不会在 `usize` 转换时回绕成巨大下标。
fn sorted_hits<T>(
    mut hits: Vec<T>,
    selector: WorkflowHitSelector,
    geometry: impl Fn(&T) -> (i32, i32, u32, u32, f32),
) -> Option<T> {
    let coords = |hit: &T| {
        let (x, y, width, height, score) = geometry(hit);
        (
            x,
            y,
            width,
            height,
            score,
            u64::from(width) * u64::from(height),
        )
    };
    hits.sort_by(|left, right| {
        let (lx, ly, lw, lh, ls, larea) = coords(left);
        let (rx, ry, rw, rh, rs, rarea) = coords(right);
        let primary = match selector.order_by {
            WorkflowOrderBy::Score => rs.total_cmp(&ls),
            WorkflowOrderBy::Horizontal => lx.cmp(&rx),
            WorkflowOrderBy::Vertical => ly.cmp(&ry),
            WorkflowOrderBy::Area => rarea.cmp(&larea),
        };
        // 同分/同一行列时保持稳定顺序，避免同一画面两次匹配选到不同目标。
        primary
            .then_with(|| ly.cmp(&ry))
            .then_with(|| lx.cmp(&rx))
            .then_with(|| lw.cmp(&rw))
            .then_with(|| lh.cmp(&rh))
    });
    let len = hits.len() as i64;
    let position = if selector.index < 0 {
        len.checked_add(selector.index)?
    } else {
        selector.index
    };
    (0..len)
        .contains(&position)
        .then(|| hits.swap_remove(position as usize))
}

#[allow(clippy::too_many_arguments)]
fn wait_template_selected(
    context: &mut UiRoutineContext<'_>,
    running: &AtomicBool,
    canvas: CustomActionCanvas,
    template: &Path,
    region: WorkflowRect,
    threshold: f32,
    timeout_ms: u64,
    poll_ms: u64,
    input_performed: bool,
    selector: WorkflowHitSelector,
) -> Result<TemplateHit, UiRoutineFailure> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        ensure_running(running, input_performed)?;
        let image = capture_normalized(context, canvas, input_performed)?;
        let hits = find_template_hits(&image, Some(rect(region)), template, threshold).map_err(
            |error| observation_failure(input_performed, "match_custom_template", error),
        )?;
        if let Some(hit) = sorted_hits(hits, selector, |hit| {
            (hit.x, hit.y, hit.width, hit.height, hit.score)
        }) {
            return Ok(hit);
        }
        if Instant::now() >= deadline {
            return Err(observation_reason(
                input_performed,
                "wait_custom_template",
                "selected template hit not found before timeout",
            ));
        }
        wait_custom(
            context,
            running,
            Duration::from_millis(poll_ms.max(50)),
            input_performed,
            "wait_custom_template",
        )?;
    }
}

#[allow(clippy::too_many_arguments)]
fn wait_template_absent(
    context: &mut UiRoutineContext<'_>,
    running: &AtomicBool,
    canvas: CustomActionCanvas,
    template: &Path,
    region: WorkflowRect,
    threshold: f32,
    timeout_ms: u64,
    poll_ms: u64,
    input_performed: bool,
) -> Result<(), UiRoutineFailure> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        ensure_running(running, input_performed)?;
        let image = capture_normalized(context, canvas, input_performed)?;
        let present =
            template_exists(&image, Some(rect(region)), template, threshold).map_err(|error| {
                observation_failure(input_performed, "match_custom_template", error)
            })?;
        if !present {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(observation_reason(
                input_performed,
                "wait_custom_template_absent",
                "template remained visible before timeout",
            ));
        }
        wait_custom(
            context,
            running,
            Duration::from_millis(poll_ms.max(50)),
            input_performed,
            "wait_custom_template_absent",
        )?;
    }
}

fn wait_pixels_stable(
    context: &mut UiRoutineContext<'_>,
    running: &AtomicBool,
    canvas: CustomActionCanvas,
    region: WorkflowRect,
    poll_ms: u64,
    stability: WorkflowPixelStability,
    input_performed: bool,
) -> Result<(), UiRoutineFailure> {
    let region = rect(region);
    let deadline = Instant::now() + Duration::from_millis(stability.timeout_ms);
    let first = capture_normalized(context, canvas, input_performed)?;
    let mut previous = rect_chat_change_fingerprint(&first, region).map_err(|error| {
        observation_failure(input_performed, "fingerprint_custom_region", error)
    })?;
    loop {
        ensure_running(running, input_performed)?;
        wait_custom(
            context,
            running,
            Duration::from_millis(poll_ms.max(50)),
            input_performed,
            "wait_custom_pixels_stable",
        )?;
        let current = capture_normalized(context, canvas, input_performed)?;
        let current = rect_chat_change_fingerprint(&current, region).map_err(|error| {
            observation_failure(input_performed, "fingerprint_custom_region", error)
        })?;
        let stats = change_stats(&previous, &current);
        if stats.mean_abs_diff <= stability.mean_threshold
            && stats.changed_ratio <= stability.changed_ratio_threshold
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(observation_reason(
                input_performed,
                "wait_custom_pixels_stable",
                "pixels did not stabilize before timeout",
            ));
        }
        previous = current;
    }
}

#[allow(clippy::too_many_arguments)]
fn wait_text(
    context: &mut UiRoutineContext<'_>,
    ocr: &OcrRuntimeHandle,
    running: &AtomicBool,
    canvas: CustomActionCanvas,
    expected: &str,
    region: WorkflowRect,
    timeout_ms: u64,
    poll_ms: u64,
    input_performed: bool,
) -> Result<Point, UiRoutineFailure> {
    let target = normalize_lock_text(expected);
    let region = rect(region);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        ensure_running(running, input_performed)?;
        let image = capture_normalized(context, canvas, input_performed)?;
        let crop = crop_canvas(&image, region)
            .map_err(|error| observation_failure(input_performed, "crop_custom_text", error))?;
        let lines = ocr
            .recognize_lines(crop, OcrPriority::UiConfirmation)
            .map_err(|error| {
                observation_failure(input_performed, "ocr_custom_text", error.into())
            })?;
        let mut fallback = None;
        for line in lines {
            let normalized = normalize_lock_text(&line.text);
            if normalized.is_empty() {
                continue;
            }
            let point = Rect::new(
                region.x + line.bbox.x,
                region.y + line.bbox.y,
                line.bbox.width,
                line.bbox.height,
            )
            .center();
            if normalized == target {
                return Ok(point);
            }
            if fallback.is_none() && (normalized.contains(&target) || target.contains(&normalized))
            {
                fallback = Some(point);
            }
        }
        if let Some(point) = fallback {
            return Ok(point);
        }
        if Instant::now() >= deadline {
            return Err(observation_reason(
                input_performed,
                "wait_custom_text",
                "text not found before timeout",
            ));
        }
        wait_custom(
            context,
            running,
            Duration::from_millis(poll_ms.max(50)),
            input_performed,
            "wait_custom_text",
        )?;
    }
}

/// 一次 OCR 命中；坐标已换算回整帧，`confidence` 用于 `order_by: score`。
struct TextHit {
    point: Point,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    confidence: f32,
}

#[allow(clippy::too_many_arguments)]
fn wait_text_selected(
    context: &mut UiRoutineContext<'_>,
    ocr: &OcrRuntimeHandle,
    running: &AtomicBool,
    canvas: CustomActionCanvas,
    expected: &str,
    region: WorkflowRect,
    timeout_ms: u64,
    poll_ms: u64,
    input_performed: bool,
    selector: WorkflowHitSelector,
) -> Result<Point, UiRoutineFailure> {
    let target = normalize_lock_text(expected);
    let region = rect(region);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        ensure_running(running, input_performed)?;
        let image = capture_normalized(context, canvas, input_performed)?;
        let crop = crop_canvas(&image, region)
            .map_err(|error| observation_failure(input_performed, "crop_custom_text", error))?;
        let lines = ocr
            .recognize_lines(crop, OcrPriority::UiConfirmation)
            .map_err(|error| {
                observation_failure(input_performed, "ocr_custom_text", error.into())
            })?;
        // 与原有单命中路径一致：存在精确匹配时不再考虑包含匹配，
        // 否则包含匹配会把「目标文本的邻居」也当成候选。
        let mut exact = Vec::new();
        let mut partial = Vec::new();
        for line in lines {
            let normalized = normalize_lock_text(&line.text);
            if normalized.is_empty() {
                continue;
            }
            let bbox = Rect::new(
                region.x + line.bbox.x,
                region.y + line.bbox.y,
                line.bbox.width,
                line.bbox.height,
            );
            let hit = TextHit {
                point: bbox.center(),
                x: bbox.x,
                y: bbox.y,
                width: bbox.width,
                height: bbox.height,
                confidence: line.confidence,
            };
            if normalized == target {
                exact.push(hit);
            } else if normalized.contains(&target) || target.contains(&normalized) {
                partial.push(hit);
            }
        }
        let candidates = if exact.is_empty() { partial } else { exact };
        if let Some(hit) = sorted_hits(candidates, selector, |hit| {
            (hit.x, hit.y, hit.width, hit.height, hit.confidence)
        }) {
            return Ok(hit.point);
        }
        if Instant::now() >= deadline {
            return Err(observation_reason(
                input_performed,
                "wait_custom_text",
                "selected text hit not found before timeout",
            ));
        }
        wait_custom(
            context,
            running,
            Duration::from_millis(poll_ms.max(50)),
            input_performed,
            "wait_custom_text",
        )?;
    }
}

fn capture_normalized(
    context: &mut UiRoutineContext<'_>,
    canvas: CustomActionCanvas,
    input_performed: bool,
) -> Result<image::DynamicImage, UiRoutineFailure> {
    let image = context
        .capture_frame()
        .map_err(|error| observation_failure(input_performed, "capture_custom_action", error))?;
    let image = image.into_image();
    let frame_canvas = Canvas {
        width: canvas.width,
        height: canvas.height,
        resize: true,
    };
    let normalized = resize_to_canvas(&image, &frame_canvas, None);
    Ok(normalized.unwrap_or(image))
}

fn click(context: &mut UiRoutineContext<'_>, point: WorkflowPoint) -> anyhow::Result<()> {
    context.device().click_point(point.x, point.y)
}

fn rect(value: WorkflowRect) -> Rect {
    Rect::new(value.x, value.y, value.width, value.height)
}

fn wait_custom(
    context: &mut UiRoutineContext<'_>,
    running: &AtomicBool,
    duration: Duration,
    input_performed: bool,
    stage: &'static str,
) -> Result<(), UiRoutineFailure> {
    let deadline = Instant::now() + duration;
    loop {
        ensure_running(running, input_performed)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        context
            .wait_cancellable(remaining.min(Duration::from_millis(25)))
            .map_err(|failure| {
                if context.is_cancelled() {
                    cancelled_failure(input_performed)
                } else {
                    observation_reason(input_performed, stage, failure.reason())
                }
            })?;
        ensure_running(running, input_performed)?;
        if Instant::now() >= deadline {
            return Ok(());
        }
    }
}

fn ensure_running(running: &AtomicBool, input_performed: bool) -> Result<(), UiRoutineFailure> {
    running
        .load(Ordering::SeqCst)
        .then_some(())
        .ok_or_else(|| cancelled_failure(input_performed))
}

fn cancelled_failure(input_performed: bool) -> UiRoutineFailure {
    UiRoutineFailure::new(
        if input_performed {
            InputCertainty::AfterInputUnknown
        } else {
            InputCertainty::Cancelled
        },
        "custom_action_cancelled",
        "program is stopping",
    )
}

fn observation_failure(
    input_performed: bool,
    stage: &'static str,
    error: anyhow::Error,
) -> UiRoutineFailure {
    observation_reason(input_performed, stage, format!("{error:#}"))
}

fn observation_reason(
    input_performed: bool,
    stage: &'static str,
    reason: impl Into<String>,
) -> UiRoutineFailure {
    UiRoutineFailure::new(
        if input_performed {
            InputCertainty::AfterInputUnknown
        } else {
            InputCertainty::BeforeInput
        },
        stage,
        reason,
    )
}

fn preserve_input_certainty(input_performed: bool, failure: UiRoutineFailure) -> UiRoutineFailure {
    if input_performed
        && matches!(
            failure.certainty(),
            InputCertainty::BeforeInput | InputCertainty::ConfirmedFailure
        )
    {
        UiRoutineFailure::new(
            InputCertainty::AfterInputUnknown,
            failure.stage(),
            failure.reason(),
        )
    } else {
        failure
    }
}

fn input_failure(stage: &'static str, error: anyhow::Error) -> UiRoutineFailure {
    UiRoutineFailure::new(
        InputCertainty::AfterInputUnknown,
        stage,
        format!("{error:#}"),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use anyhow::Result;
    use enigo::{Button, Key};
    use image::DynamicImage;

    use super::*;
    use crate::runtime::ocr::{OcrDevice, OcrLine, OcrRuntime};
    use crate::runtime::ui::{UiDevice, UiRuntime};
    use crate::ui::routines::friend_delivery::FriendDeliveryRoutineConfig;

    struct EmptyOcr;

    impl OcrDevice for EmptyOcr {
        fn recognize_lines(&mut self, _image: &DynamicImage) -> Result<Vec<OcrLine>> {
            Ok(Vec::new())
        }
    }

    /// 设备的截屏统一返回真实大厅帧：例程测试一律不喂合成帧
    /// （见 tests/fixtures/ui/README.md）。
    fn real_frame() -> DynamicImage {
        image::open("tests/fixtures/ui/hall-primary-1920x1080.jpg").expect("打开真实大厅帧失败")
    }

    struct RecordingDevice {
        keys: Arc<Mutex<Vec<Key>>>,
    }

    impl UiDevice for RecordingDevice {
        fn capture(&mut self) -> Result<DynamicImage> {
            Ok(real_frame())
        }

        fn press_key(&mut self, key: Key) -> Result<()> {
            self.keys.lock().unwrap().push(key);
            Ok(())
        }
    }

    struct MarkerRoutine;

    impl sealed::UiRoutineSealed for MarkerRoutine {}

    impl UiRoutine for MarkerRoutine {
        type Output = Result<(), UiRoutineFailure>;

        fn execute(self, context: &mut UiRoutineContext<'_>) -> Self::Output {
            context
                .device()
                .press_key(Key::Unicode('c'))
                .map_err(|error| {
                    UiRoutineFailure::new(
                        InputCertainty::AfterInputUnknown,
                        "marker",
                        format!("{error:#}"),
                    )
                })
        }
    }

    #[derive(Debug, PartialEq)]
    enum OrderedInputEvent {
        Key(Key),
        Hold(Key, u64),
        Mouse(Button),
    }

    struct OrderedInputDevice {
        events: Arc<Mutex<Vec<OrderedInputEvent>>>,
    }

    impl UiDevice for OrderedInputDevice {
        fn capture(&mut self) -> Result<DynamicImage> {
            Ok(real_frame())
        }

        fn press_key(&mut self, key: Key) -> Result<()> {
            self.events
                .lock()
                .unwrap()
                .push(OrderedInputEvent::Key(key));
            Ok(())
        }

        fn hold_key(
            &mut self,
            key: Key,
            duration: Duration,
            _running: Arc<AtomicBool>,
        ) -> Result<()> {
            self.events
                .lock()
                .unwrap()
                .push(OrderedInputEvent::Hold(key, duration.as_secs()));
            Ok(())
        }

        fn click_button(&mut self, button: Button) -> Result<()> {
            self.events
                .lock()
                .unwrap()
                .push(OrderedInputEvent::Mouse(button));
            Ok(())
        }
    }

    #[test]
    fn action_plan_finishes_before_the_next_ui_job_can_run() {
        let keys = Arc::new(Mutex::new(Vec::new()));
        let ui_runtime = UiRuntime::start(RecordingDevice { keys: keys.clone() }, 4).unwrap();
        let ocr_runtime = OcrRuntime::start(EmptyOcr, 1).unwrap();
        let config = crate::config::bundled_config();
        let action_ui = CustomActionUi::new(
            ui_runtime.handle(),
            ocr_runtime.handle(),
            Arc::new(AtomicBool::new(true)),
            config.screen.expected_width,
            config.screen.expected_height,
            FriendDeliveryRoutineConfig::from_app(&config),
        );

        let action = action_ui
            .submit(CustomActionPlan::new(
                "atomic",
                vec![
                    WorkflowOperation::PressKey {
                        key: "a".to_string(),
                    },
                    WorkflowOperation::Wait { duration_ms: 1 },
                    WorkflowOperation::PressKey {
                        key: "b".to_string(),
                    },
                ],
            ))
            .unwrap();
        let marker = ui_runtime.handle().submit(MarkerRoutine).unwrap();

        let outcome = action.wait().unwrap();
        marker.wait().unwrap().unwrap();

        assert!(outcome.is_complete());
        assert_eq!(outcome.completed(), 3);
        assert_eq!(
            *keys.lock().unwrap(),
            vec![Key::Unicode('a'), Key::Unicode('b'), Key::Unicode('c')]
        );
        ocr_runtime.shutdown().unwrap();
        ui_runtime.shutdown().unwrap();
    }

    #[test]
    fn residency_failure_after_a_prior_input_is_result_unknown() {
        let keys = Arc::new(Mutex::new(Vec::new()));
        let ui_runtime = UiRuntime::start(RecordingDevice { keys: keys.clone() }, 2).unwrap();
        let ocr_runtime = OcrRuntime::start(EmptyOcr, 1).unwrap();
        let config = crate::config::bundled_config();
        let action_ui = CustomActionUi::new(
            ui_runtime.handle(),
            ocr_runtime.handle(),
            Arc::new(AtomicBool::new(true)),
            config.screen.expected_width,
            config.screen.expected_height,
            FriendDeliveryRoutineConfig::from_app(&config),
        );

        let outcome = action_ui
            .submit(CustomActionPlan::new(
                "input-then-residency",
                vec![
                    WorkflowOperation::PressKey {
                        key: "a".to_string(),
                    },
                    WorkflowOperation::EnsureResidency {
                        target: WorkflowResidency::Primary,
                    },
                ],
            ))
            .unwrap()
            .wait()
            .unwrap();

        let failure = outcome.failure().expect("residency preparation must fail");
        assert_eq!(outcome.completed(), 1);
        assert_eq!(failure.stage(), "prepare_custom_residency");
        assert_eq!(failure.certainty(), InputCertainty::AfterInputUnknown);
        assert_eq!(*keys.lock().unwrap(), [Key::Unicode('a')]);

        ocr_runtime.shutdown().unwrap();
        ui_runtime.shutdown().unwrap();
    }

    #[test]
    fn mouse_button_operation_clicks_middle_button() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let ui_runtime = UiRuntime::start(
            OrderedInputDevice {
                events: events.clone(),
            },
            2,
        )
        .unwrap();
        let ocr_runtime = OcrRuntime::start(EmptyOcr, 1).unwrap();
        let config = crate::config::bundled_config();
        let action_ui = CustomActionUi::new(
            ui_runtime.handle(),
            ocr_runtime.handle(),
            Arc::new(AtomicBool::new(true)),
            config.screen.expected_width,
            config.screen.expected_height,
            FriendDeliveryRoutineConfig::from_app(&config),
        );

        let outcome = action_ui
            .submit(CustomActionPlan::new(
                "direction-and-middle-click",
                vec![WorkflowOperation::ClickMouseButton {
                    button: WorkflowMouseButton::Middle,
                }],
            ))
            .unwrap()
            .wait()
            .unwrap();

        assert!(outcome.is_complete());
        assert_eq!(outcome.completed(), 1);
        assert_eq!(
            *events.lock().unwrap(),
            [OrderedInputEvent::Mouse(Button::Middle)]
        );
        ocr_runtime.shutdown().unwrap();
        ui_runtime.shutdown().unwrap();
    }

    #[test]
    fn control_direction_workflow_preserves_input_order() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let ui_runtime = UiRuntime::start(
            OrderedInputDevice {
                events: events.clone(),
            },
            2,
        )
        .unwrap();
        let ocr_runtime = OcrRuntime::start(EmptyOcr, 1).unwrap();
        let config = crate::config::bundled_config();
        let action_ui = CustomActionUi::new(
            ui_runtime.handle(),
            ocr_runtime.handle(),
            Arc::new(AtomicBool::new(true)),
            config.screen.expected_width,
            config.screen.expected_height,
            FriendDeliveryRoutineConfig::from_app(&config),
        );

        let outcome = action_ui
            .submit(CustomActionPlan::new(
                "control-hold-w",
                vec![
                    WorkflowOperation::PressKey {
                        key: "Ctrl".to_string(),
                    },
                    WorkflowOperation::ClickMouseButton {
                        button: WorkflowMouseButton::Middle,
                    },
                    WorkflowOperation::HoldKey {
                        key: "W".to_string(),
                        duration_seconds: 3,
                    },
                    WorkflowOperation::PressKey {
                        key: "Ctrl".to_string(),
                    },
                ],
            ))
            .unwrap()
            .wait()
            .unwrap();

        assert!(outcome.is_complete());
        assert_eq!(outcome.completed(), 4);
        assert_eq!(
            *events.lock().unwrap(),
            [
                OrderedInputEvent::Key(Key::Control),
                OrderedInputEvent::Mouse(Button::Middle),
                OrderedInputEvent::Hold(Key::Unicode('w'), 3),
                OrderedInputEvent::Key(Key::Control),
            ]
        );
        ocr_runtime.shutdown().unwrap();
        ui_runtime.shutdown().unwrap();
    }

    /// P1 迁移批次 3：自定义脚本自己声明收尾；包装器不得在脚本结束后补动作。
    #[test]
    fn custom_action_task_spec_is_script_declared() {
        let config = crate::config::bundled_config();
        let spec = custom_action_task_spec(SettleEnvironment::without_ocr(
            FriendDeliveryRoutineConfig::from_app(&config),
        ));
        assert_eq!(spec.entry, EntryPolicy::Passthrough);
        assert_eq!(spec.finish, FinishPolicy::ScriptDeclared);
    }

    /// 脚本没有声明任何收尾 → 跑完就停在最后一步，不补 Esc/Return/回驻留。
    #[test]
    fn script_without_a_finish_step_stops_after_the_last_operation() {
        let keys = Arc::new(Mutex::new(Vec::new()));
        let ui_runtime = UiRuntime::start(RecordingDevice { keys: keys.clone() }, 4).unwrap();
        let ocr_runtime = OcrRuntime::start(EmptyOcr, 1).unwrap();
        let config = crate::config::bundled_config();
        let action_ui = CustomActionUi::new(
            ui_runtime.handle(),
            ocr_runtime.handle(),
            Arc::new(AtomicBool::new(true)),
            config.screen.expected_width,
            config.screen.expected_height,
            FriendDeliveryRoutineConfig::from_app(&config),
        );

        let outcome = action_ui
            .submit(CustomActionPlan::new(
                "no-finish",
                vec![
                    WorkflowOperation::PressKey {
                        key: "a".to_string(),
                    },
                    WorkflowOperation::PressKey {
                        key: "b".to_string(),
                    },
                ],
            ))
            .unwrap()
            .wait()
            .unwrap();

        assert!(outcome.is_complete());
        assert_eq!(outcome.completed(), 2);
        assert_eq!(
            *keys.lock().unwrap(),
            vec![Key::Unicode('a'), Key::Unicode('b')],
            "包装器不得在脚本结束后补发任何收尾输入"
        );
        ocr_runtime.shutdown().unwrap();
        ui_runtime.shutdown().unwrap();
    }

    /// `ReturnListenerResidency` 必须由应用层在提交前解析一次；直接提交未解析的
    /// 计划时，例程只能在该步骤失败一次，不能自行猜测驻留、也不能继续执行后续步骤。
    #[test]
    fn unresolved_return_listener_residency_fails_once_at_that_step() {
        let keys = Arc::new(Mutex::new(Vec::new()));
        let ui_runtime = UiRuntime::start(RecordingDevice { keys: keys.clone() }, 4).unwrap();
        let ocr_runtime = OcrRuntime::start(EmptyOcr, 1).unwrap();
        let config = crate::config::bundled_config();
        let action_ui = CustomActionUi::new(
            ui_runtime.handle(),
            ocr_runtime.handle(),
            Arc::new(AtomicBool::new(true)),
            config.screen.expected_width,
            config.screen.expected_height,
            FriendDeliveryRoutineConfig::from_app(&config),
        );

        let outcome = action_ui
            .submit(CustomActionPlan::new(
                "unresolved-listener-residency",
                vec![
                    WorkflowOperation::PressKey {
                        key: "a".to_string(),
                    },
                    WorkflowOperation::ReturnListenerResidency,
                    WorkflowOperation::PressKey {
                        key: "b".to_string(),
                    },
                ],
            ))
            .unwrap()
            .wait()
            .unwrap();

        let failure = outcome.failure().expect("未解析的步骤必须失败");
        assert_eq!(failure.stage(), "resolve_custom_listener_residency");
        assert_eq!(outcome.completed(), 1, "失败步骤之前的操作已执行");
        assert_eq!(
            *keys.lock().unwrap(),
            vec![Key::Unicode('a')],
            "失败后不得继续执行后续操作，也不得补发收尾输入"
        );
        ocr_runtime.shutdown().unwrap();
        ui_runtime.shutdown().unwrap();
    }

    /// B15-P2-4 回归：自定义脚本任务与 `EnsureResidency` 步骤都必须共享注入的协调器。
    #[test]
    fn custom_action_paths_share_the_injected_recovery_coordinator() {
        let config = crate::config::bundled_config();
        let ocr_runtime = OcrRuntime::start(EmptyOcr, 1).unwrap();
        let shared = GameRecoveryCoordinator::default();
        shared.record_restart_completed(
            std::time::Instant::now(),
            crate::runtime::recovery::RecoveryTrigger::ExternalChatDisconnect,
        );
        let residency = FriendDeliveryRoutineConfig::from_app(&config);
        let canvas = CustomActionCanvas {
            width: config.screen.expected_width,
            height: config.screen.expected_height,
        };
        let plan = || CustomActionPlan::new("共享协调器", Vec::new());
        let running = || Arc::new(std::sync::atomic::AtomicBool::new(true));

        let task = CustomActionTask {
            request: plan(),
            ocr: ocr_runtime.handle(),
            running: running(),
            canvas,
            residency: residency.clone(),
            recovery: shared.clone(),
        };
        assert_eq!(
            task.environment()
                .recovery()
                .health_snapshot_now()
                .total_restarts,
            1,
            "脚本任务的收尾环境必须共享注入的协调器"
        );

        let routine = CustomActionRoutine {
            request: plan(),
            ocr: ocr_runtime.handle(),
            running: running(),
            canvas,
            residency: residency.clone(),
            recovery: shared.clone(),
        };
        assert_eq!(
            routine
                .environment()
                .recovery()
                .health_snapshot_now()
                .total_restarts,
            1,
            "EnsureResidency 步骤的环境也必须共享注入的协调器"
        );

        let unwired = CustomActionTask {
            request: plan(),
            ocr: ocr_runtime.handle(),
            running: running(),
            canvas,
            residency,
            recovery: GameRecoveryCoordinator::default(),
        };
        assert_eq!(
            unwired
                .environment()
                .recovery()
                .health_snapshot_now()
                .total_restarts,
            0,
            "默认构造的协调器不得看到共享实例的重启记录"
        );
        ocr_runtime.shutdown().unwrap();
    }

    fn template_hit(x: i32, y: i32, width: u32, height: u32, score: f32) -> TemplateHit {
        TemplateHit {
            kind: "template".to_string(),
            x,
            y,
            width,
            height,
            score,
            quality_ok: true,
        }
    }

    fn select_template(
        hits: Vec<TemplateHit>,
        order_by: WorkflowOrderBy,
        index: i64,
    ) -> Option<TemplateHit> {
        sorted_hits(hits, WorkflowHitSelector { order_by, index }, |hit| {
            (hit.x, hit.y, hit.width, hit.height, hit.score)
        })
    }

    #[test]
    fn hit_selector_covers_every_order_and_python_negative_index() {
        let hits = || {
            vec![
                template_hit(300, 40, 30, 30, 0.90),
                template_hit(10, 200, 40, 40, 0.95),
                template_hit(10, 100, 20, 20, 0.80),
            ]
        };
        assert_eq!(
            select_template(hits(), WorkflowOrderBy::Score, 0)
                .unwrap()
                .score,
            0.95
        );
        assert_eq!(
            select_template(hits(), WorkflowOrderBy::Horizontal, 0)
                .unwrap()
                .x,
            10
        );
        assert_eq!(
            select_template(hits(), WorkflowOrderBy::Horizontal, -1)
                .unwrap()
                .x,
            300
        );
        assert_eq!(
            select_template(hits(), WorkflowOrderBy::Vertical, 0)
                .unwrap()
                .y,
            40
        );
        assert_eq!(
            select_template(hits(), WorkflowOrderBy::Area, 0)
                .unwrap()
                .width,
            40
        );
        assert!(select_template(hits(), WorkflowOrderBy::Score, 3).is_none());
        assert!(select_template(hits(), WorkflowOrderBy::Score, -4).is_none());
        assert!(select_template(Vec::new(), WorkflowOrderBy::Score, 0).is_none());
    }

    #[test]
    fn hit_selector_ties_are_stable_across_equal_scores() {
        let hits = vec![
            template_hit(50, 10, 10, 10, 0.9),
            template_hit(10, 10, 10, 10, 0.9),
            template_hit(30, 5, 10, 10, 0.9),
        ];
        let first = select_template(hits.clone(), WorkflowOrderBy::Score, 0).unwrap();
        let second = select_template(hits, WorkflowOrderBy::Score, 1).unwrap();
        assert_eq!((first.x, first.y), (30, 5));
        assert_eq!((second.x, second.y), (10, 10));
    }
}
