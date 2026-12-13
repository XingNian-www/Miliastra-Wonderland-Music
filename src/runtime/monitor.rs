use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::features::playback::PlaybackControllerSnapshot as MonitorPlaybackController;
use crate::features::turtle_soup::TurtleSoupSnapshot;
use crate::features::undercover::UndercoverSnapshot;
use crate::runtime::business::{BusinessOperationalSnapshot, BusinessStateSink};
use crate::runtime::decision::DecisionSnapshot;
use crate::runtime::scheduler::{DiagnosticTaskSnapshot, FormalTaskSnapshot};
use crate::runtime::task_engine::{TaskEngineProjection, TaskEngineStateSink};
use crate::runtime::ui::{UiRoutineProgress, UiRoutineProgressSink, UiRoutineProgressStage};

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OcrSnapshot {
    pub(crate) markers: usize,
    pub(crate) messages: Vec<String>,
    pub(crate) marker_ms: u128,
    pub(crate) ocr_ms: u128,
    pub(crate) total_ms: u128,
    pub(crate) source: String,
    pub(crate) captured_at_ms: u64,
}

impl OcrSnapshot {
    pub(crate) fn new(
        markers: usize,
        messages: Vec<String>,
        marker_ms: u128,
        ocr_ms: u128,
        total_ms: u128,
        source: impl Into<String>,
    ) -> Self {
        Self {
            markers,
            messages,
            marker_ms,
            ocr_ms,
            total_ms,
            source: source.into(),
            captured_at_ms: current_unix_millis(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MonitorQueueItem {
    pub(crate) id: u64,
    pub(crate) keyword: String,
    pub(crate) source: String,
    pub(crate) friend_username: String,
    pub(crate) requester: String,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MonitorChatListener {
    pub(crate) mode: String,
    pub(crate) pending_mode: String,
    /// 以下是值守卡在哪一步的排障信息。
    ///
    /// 后端 ChatListenerSnapshot 本来就有这些状态，但 MonitorEvent 这一跳
    /// 只带了 mode/pending_mode，于是面板上四条诊断提示永远为空——
    /// 二级值守卡住时看不到「在清未读」还是「在等返回大厅」。
    pub(crate) temporary_primary: bool,
    pub(crate) initial_unread_clear: bool,
    pub(crate) unread_task_pending: bool,
    pub(crate) hall_round_required: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MonitorOperationalState {
    pub(crate) ui_state: String,
    pub(crate) scanner_paused: bool,
    pub(crate) commands_enabled: bool,
    pub(crate) idle_exit_remaining_seconds: Option<u64>,
    pub(crate) hall_remaining_minutes: Option<u32>,
    pub(crate) hall_remaining_updated_at: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MonitorUiRoutineProgress {
    pub(crate) operation_id: u64,
    pub(crate) stage: &'static str,
    pub(crate) recipient_index: Option<usize>,
    pub(crate) recipient_count: Option<usize>,
    pub(crate) message_index: Option<usize>,
    pub(crate) message_count: Option<usize>,
    pub(crate) action_index: Option<usize>,
    pub(crate) action_count: Option<usize>,
}

impl From<UiRoutineProgress> for MonitorUiRoutineProgress {
    fn from(progress: UiRoutineProgress) -> Self {
        let mut snapshot = Self {
            operation_id: progress.operation_id().get(),
            stage: "unknown",
            recipient_index: None,
            recipient_count: None,
            message_index: None,
            message_count: None,
            action_index: None,
            action_count: None,
        };
        match progress.stage() {
            UiRoutineProgressStage::NormalizingStart => snapshot.stage = "normalizing_start",
            UiRoutineProgressStage::LocatingFriend {
                recipient_index,
                recipient_count,
            } => {
                snapshot.stage = "locating_friend";
                snapshot.recipient_index = Some(*recipient_index);
                snapshot.recipient_count = Some(*recipient_count);
            }
            UiRoutineProgressStage::SendingFriendMessage {
                recipient_index,
                recipient_count,
                message_index,
                message_count,
            } => {
                snapshot.stage = "sending_friend_message";
                snapshot.recipient_index = Some(*recipient_index);
                snapshot.recipient_count = Some(*recipient_count);
                snapshot.message_index = Some(*message_index);
                snapshot.message_count = Some(*message_count);
            }
            UiRoutineProgressStage::ExecutingCustomAction {
                operation_index,
                operation_count,
            } => {
                snapshot.stage = "executing_custom_action";
                snapshot.action_index = Some(*operation_index);
                snapshot.action_count = Some(*operation_count);
            }
            UiRoutineProgressStage::ConfirmingUi => snapshot.stage = "confirming_ui",
            UiRoutineProgressStage::RecoveringResidency => snapshot.stage = "recovering_residency",
        }
        snapshot
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MonitorSnapshot {
    pub(crate) logs: Vec<String>,
    pub(crate) ocr: Option<OcrSnapshot>,
    pub(crate) queue: Vec<MonitorQueueItem>,
    pub(crate) commands: Vec<String>,
    pub(crate) status: String,
    pub(crate) playback_controller: MonitorPlaybackController,
    pub(crate) chat_listener: MonitorChatListener,
    pub(crate) operational: MonitorOperationalState,
    pub(crate) ui_routine: Option<MonitorUiRoutineProgress>,
    pub(crate) pending_tasks: Vec<String>,
    pub(crate) web_tools: Vec<DiagnosticTaskSnapshot>,
    pub(crate) tasks: Vec<FormalTaskSnapshot>,
    pub(crate) decision: Option<DecisionSnapshot>,
    pub(crate) turtle_soup: TurtleSoupSnapshot,
    pub(crate) undercover: UndercoverSnapshot,
}

#[derive(Debug)]
pub(crate) enum MonitorEvent {
    Log(String),
    Ocr(OcrSnapshot),
    Queue(Vec<MonitorQueueItem>),
    Command(String),
    Status(String),
    PlaybackController(MonitorPlaybackController),
    ChatListener {
        mode: String,
        pending_mode: String,
        temporary_primary: bool,
        initial_unread_clear: bool,
        unread_task_pending: bool,
        hall_round_required: bool,
    },
    ScannerPaused(bool),
    BusinessOperational(BusinessOperationalSnapshot),
    UiState(String),
    UiRoutineProgress(MonitorUiRoutineProgress),
    TaskEngine(TaskEngineProjection),
    Decision(Option<DecisionSnapshot>),
    TurtleSoup(TurtleSoupSnapshot),
    Undercover(UndercoverSnapshot),
    HallRemainingMinutes {
        minutes: Option<u32>,
        updated_at: Option<u64>,
    },
}

enum MonitorMessage {
    Event(Box<MonitorEvent>),
    Snapshot(SyncSender<MonitorSnapshot>),
    Shutdown(SyncSender<()>),
}

struct MonitorRuntime {
    events: Sender<MonitorMessage>,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
}

#[derive(Clone)]
pub(crate) struct MonitorShared {
    runtime: Arc<MonitorRuntime>,
}

#[derive(Clone)]
pub(crate) struct MonitorLogSink {
    shared: MonitorShared,
}

#[derive(Debug)]
struct MonitorState {
    logs: VecDeque<String>,
    log_limit: usize,
    ocr: Option<OcrSnapshot>,
    queue: Vec<MonitorQueueItem>,
    commands: VecDeque<String>,
    status: String,
    playback_controller: MonitorPlaybackController,
    chat_listener: MonitorChatListener,
    operational: MonitorOperationalState,
    ui_routine: Option<MonitorUiRoutineProgress>,
    pending_tasks: Vec<String>,
    web_tools: Arc<[DiagnosticTaskSnapshot]>,
    tasks: Vec<FormalTaskSnapshot>,
    task_engine_generation: Option<u64>,
    decision: Option<DecisionSnapshot>,
    turtle_soup: TurtleSoupSnapshot,
    undercover: UndercoverSnapshot,
}

/// TUI 事件日志面板单行字数上限。
///
/// 面板高度固定（8~18 行），一条异常长的日志（例如带完整错误链的失败信息）
/// 会被 `Wrap { trim: false }` 折成十几行，把其余日志全挤出可视区。这里在
/// 进入投影状态时就截断，面板只需要处理短行。
const MONITOR_LOG_LINE_MAX_CHARS: usize = 200;

/// 把一条日志行截断到 [MONITOR_LOG_LINE_MAX_CHARS] 个字符（按字符而非字节，
/// 中文不会被切在 UTF-8 边界中间），超出部分以省略号代替。
///
/// 只影响 TUI/HTTP 的 monitor 投影，**不改写落到文件日志的内容**：
/// 文件日志要保留完整错误链供事后排查。
fn truncate_for_monitor(line: &str) -> String {
    let mut chars = line.chars();
    let head: String = chars.by_ref().take(MONITOR_LOG_LINE_MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

struct MonitorProjection {
    state: MonitorState,
}

impl MonitorProjection {
    fn apply(&mut self, event: MonitorEvent) {
        let state = &mut self.state;
        match event {
            MonitorEvent::Log(line) => {
                let mut pushed = false;
                for part in line.lines() {
                    state.logs.push_back(truncate_for_monitor(part));
                    pushed = true;
                    while state.logs.len() > state.log_limit {
                        state.logs.pop_front();
                    }
                }
                if !pushed {
                    state.logs.push_back(String::new());
                    while state.logs.len() > state.log_limit {
                        state.logs.pop_front();
                    }
                }
            }
            MonitorEvent::Ocr(snapshot) => state.ocr = Some(snapshot),
            MonitorEvent::Queue(queue) => state.queue = queue,
            MonitorEvent::Command(command) => {
                state.commands.push_back(command);
                while state.commands.len() > 20 {
                    state.commands.pop_front();
                }
            }
            MonitorEvent::Status(status) => state.status = status,
            MonitorEvent::PlaybackController(snapshot) => state.playback_controller = snapshot,
            MonitorEvent::ChatListener {
                mode,
                pending_mode,
                temporary_primary,
                initial_unread_clear,
                unread_task_pending,
                hall_round_required,
            } => {
                state.chat_listener = MonitorChatListener {
                    mode,
                    pending_mode,
                    temporary_primary,
                    initial_unread_clear,
                    unread_task_pending,
                    hall_round_required,
                };
            }
            MonitorEvent::ScannerPaused(paused) => state.operational.scanner_paused = paused,
            MonitorEvent::BusinessOperational(snapshot) => {
                state.operational.commands_enabled = snapshot.commands_enabled();
                state.operational.idle_exit_remaining_seconds =
                    snapshot.idle_exit_remaining_seconds();
            }
            MonitorEvent::UiState(ui_state) => state.operational.ui_state = ui_state,
            MonitorEvent::UiRoutineProgress(progress) => state.ui_routine = Some(progress),
            MonitorEvent::TaskEngine(projection) => {
                let is_newer = state
                    .task_engine_generation
                    .map(|generation| projection.generation > generation)
                    .unwrap_or(true);
                if is_newer {
                    state.task_engine_generation = Some(projection.generation);
                    state.pending_tasks = projection.scheduler.pending_labels().to_vec();
                    state.tasks = projection.scheduler.tasks().to_vec();
                    state.web_tools = projection.diagnostics;
                }
            }
            MonitorEvent::Decision(decision) => state.decision = decision,
            MonitorEvent::TurtleSoup(snapshot) => state.turtle_soup = snapshot,
            MonitorEvent::Undercover(snapshot) => state.undercover = snapshot,
            MonitorEvent::HallRemainingMinutes {
                minutes,
                updated_at,
            } => {
                state.operational.hall_remaining_minutes = minutes;
                state.operational.hall_remaining_updated_at = updated_at;
            }
        }
    }

    fn snapshot(&self) -> MonitorSnapshot {
        let state = &self.state;
        MonitorSnapshot {
            logs: state.logs.iter().cloned().collect(),
            ocr: state.ocr.clone(),
            queue: state.queue.clone(),
            commands: state.commands.iter().cloned().collect(),
            status: state.status.clone(),
            playback_controller: state.playback_controller.clone(),
            chat_listener: state.chat_listener.clone(),
            operational: state.operational.clone(),
            ui_routine: state.ui_routine.clone(),
            pending_tasks: state.pending_tasks.clone(),
            web_tools: state.web_tools.as_ref().to_vec(),
            tasks: state.tasks.clone(),
            decision: state.decision.clone(),
            turtle_soup: state.turtle_soup.clone(),
            undercover: state.undercover.clone(),
        }
    }
}

fn new_projection(log_limit: usize) -> MonitorProjection {
    MonitorProjection {
        state: MonitorState {
            logs: VecDeque::new(),
            log_limit: log_limit.max(20),
            ocr: None,
            queue: Vec::new(),
            commands: VecDeque::new(),
            status: "启动中".to_string(),
            playback_controller: MonitorPlaybackController::default(),
            chat_listener: MonitorChatListener::default(),
            operational: MonitorOperationalState {
                commands_enabled: true,
                ..MonitorOperationalState::default()
            },
            ui_routine: None,
            pending_tasks: Vec::new(),
            web_tools: Arc::from(Vec::<DiagnosticTaskSnapshot>::new()),
            tasks: Vec::new(),
            task_engine_generation: None,
            decision: None,
            turtle_soup: TurtleSoupSnapshot::default(),
            undercover: UndercoverSnapshot::default(),
        },
    }
}

fn run_monitor_projection(receiver: Receiver<MonitorMessage>, log_limit: usize) {
    loop {
        let result = catch_unwind(AssertUnwindSafe(|| projection_loop(&receiver, log_limit)));
        match result {
            Ok(()) => return,
            Err(payload) => {
                // 投影线程 panic 后重建投影状态继续服务，不让面板/日志静默停滞；
                // 已消费但未 apply 完成的事件无法重放，状态以下一条事件为准收敛。
                log::error!(
                    "面板状态更新中断（步骤：监控投影线程处理事件），\
本轮事件未能应用，重建状态后继续提供服务：{}",
                    crate::runtime::ui::panic_payload_text(&payload)
                );
                thread::sleep(Duration::from_millis(500));
            }
        }
    }
}

fn projection_loop(receiver: &Receiver<MonitorMessage>, log_limit: usize) {
    let mut projection = new_projection(log_limit);
    while let Ok(message) = receiver.recv() {
        match message {
            MonitorMessage::Event(event) => projection.apply(*event),
            MonitorMessage::Snapshot(response) => {
                let _ = response.send(projection.snapshot());
            }
            MonitorMessage::Shutdown(response) => {
                let _ = response.send(());
                break;
            }
        }
    }
}

impl MonitorShared {
    pub(crate) fn new(log_limit: usize) -> Self {
        let (events, receiver) = mpsc::channel::<MonitorMessage>();
        let worker = thread::Builder::new()
            .name("monitor-projection".to_string())
            .spawn(move || run_monitor_projection(receiver, log_limit))
            .expect("启动监控投影线程失败");
        Self {
            runtime: Arc::new(MonitorRuntime {
                events,
                worker: Mutex::new(Some(worker)),
            }),
        }
    }

    pub(crate) fn log_sink(&self) -> MonitorLogSink {
        MonitorLogSink {
            shared: self.clone(),
        }
    }

    pub(crate) fn publish(&self, event: MonitorEvent) {
        self.publish_async(event);
    }

    pub(crate) fn publish_async(&self, event: MonitorEvent) {
        let _ = self
            .runtime
            .events
            .send(MonitorMessage::Event(Box::new(event)));
    }

    pub(crate) fn snapshot(&self) -> MonitorSnapshot {
        let (response, receiver) = mpsc::sync_channel(1);
        if self
            .runtime
            .events
            .send(MonitorMessage::Snapshot(response))
            .is_err()
        {
            return unavailable_snapshot();
        }
        // 有限等待:worker 卡死时返回降级快照,避免 Web/TUI 线程无限挂起。
        match receiver.recv_timeout(Duration::from_secs(2)) {
            Ok(snapshot) => snapshot,
            Err(_) => {
                log::warn!(
                    "读取面板状态超时（步骤：等待监控投影线程返回快照，已等待 2 秒），\
本次读取返回降级快照，面板与 Web 接口暂时看不到最新状态"
                );
                unavailable_snapshot()
            }
        }
    }

    pub(crate) fn shutdown(&self) {
        self.runtime.shutdown();
    }
}

impl MonitorRuntime {
    fn shutdown(&self) {
        let worker = self.worker.lock().ok().and_then(|mut worker| worker.take());
        let Some(worker) = worker else {
            return;
        };
        let (ack, done) = mpsc::sync_channel(0);
        if self.runtime_send(MonitorMessage::Shutdown(ack)).is_ok() {
            let _ = done.recv();
        }
        if worker.join().is_err() {
            log::error!(
                "面板状态更新线程退出异常（步骤：等待监控投影线程结束），\
退出前可能丢失已投递但未应用的事件"
            );
        }
    }

    fn runtime_send(&self, message: MonitorMessage) -> std::result::Result<(), ()> {
        self.events.send(message).map_err(|_| ())
    }
}

impl Drop for MonitorRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl BusinessStateSink for MonitorShared {
    fn publish_turtle_soup(&self, snapshot: TurtleSoupSnapshot) {
        self.publish_async(MonitorEvent::TurtleSoup(snapshot));
    }

    fn publish_undercover(&self, snapshot: UndercoverSnapshot) {
        self.publish_async(MonitorEvent::Undercover(snapshot));
    }

    fn publish_playback_queue(&self, queue: Vec<crate::features::playback::QueueItem>) {
        // 只发长度：把整个队列塞进事件既大又没必要，需要内容时查 /queue。
        crate::debug_events::bus()
            .publish("queue.changed", serde_json::json!({"size": queue.len()}));
        self.publish_async(MonitorEvent::Queue(
            queue
                .into_iter()
                .map(|item| MonitorQueueItem {
                    id: item.id,
                    keyword: item.keyword,
                    source: item.source,
                    friend_username: item.friend_username,
                    requester: item.requester,
                })
                .collect(),
        ));
    }

    fn publish_hall_remaining_minutes(&self, minutes: Option<u32>, updated_at: Option<u64>) {
        // monitor 是所有可观测状态的唯一汇聚点：在这里发布事件，就不必在应用各处撒钩子。
        // 依赖是"数据"级的——只发 JSON 载荷，不把应用类型塞进事件通道。
        crate::debug_events::bus().publish(
            "hall.remaining",
            serde_json::json!({"minutes": minutes, "updatedAt": updated_at}),
        );
        self.publish_async(MonitorEvent::HallRemainingMinutes {
            minutes,
            updated_at,
        });
    }

    fn publish_chat_listener(&self, snapshot: crate::runtime::chat_listener::ChatListenerSnapshot) {
        crate::debug_events::bus().publish(
            "chat_listener.mode",
            serde_json::json!({
                "mode": snapshot.display_mode(),
                "pendingMode": snapshot.pending_mode.map(|mode| mode.label().to_string()),
            }),
        );
        self.publish_async(MonitorEvent::ChatListener {
            mode: snapshot.display_mode(),
            pending_mode: snapshot
                .pending_mode
                .map(|mode| mode.label().to_string())
                .unwrap_or_default(),
            temporary_primary: snapshot.temporary_primary,
            initial_unread_clear: snapshot.initial_unread_clear,
            unread_task_pending: snapshot.unread_task_pending,
            hall_round_required: snapshot.hall_round_required,
        });
    }

    fn publish_decision(&self, snapshot: Option<DecisionSnapshot>) {
        // 这是 objective 里最难替代的那条通知：**出现**了待裁决项。
        // 外部控制器从此不必轮询 /monitor 就知道该做决定了，也不会因为轮询间隔错过截止时间。
        match &snapshot {
            Some(decision) => crate::debug_events::bus().publish(
                "decision.pending",
                serde_json::json!({
                    "id": decision.id,
                    "label": decision.label,
                    "allowSwitchSource": decision.allow_switch_source,
                    "allowAi": decision.allow_ai,
                    "deadlineAtMs": decision.deadline_at_ms,
                }),
            ),
            None => crate::debug_events::bus().publish("decision.cleared", serde_json::json!({})),
        };
        self.publish_async(MonitorEvent::Decision(snapshot));
    }

    fn publish_operational(&self, snapshot: BusinessOperationalSnapshot) {
        self.publish_async(MonitorEvent::BusinessOperational(snapshot));
    }
}

impl TaskEngineStateSink for MonitorShared {
    fn publish_task_engine(&self, projection: TaskEngineProjection) {
        crate::debug_read_only::observer().record_status(&projection);
        self.publish_async(MonitorEvent::TaskEngine(projection));
    }
}

fn unavailable_snapshot() -> MonitorSnapshot {
    MonitorSnapshot {
        logs: Vec::new(),
        ocr: None,
        queue: Vec::new(),
        commands: Vec::new(),
        status: "监控状态不可用".to_string(),
        playback_controller: MonitorPlaybackController::default(),
        chat_listener: MonitorChatListener::default(),
        operational: MonitorOperationalState::default(),
        ui_routine: None,
        pending_tasks: Vec::new(),
        web_tools: Vec::new(),
        tasks: Vec::new(),
        decision: None,
        turtle_soup: TurtleSoupSnapshot::default(),
        undercover: UndercoverSnapshot::default(),
    }
}

impl MonitorLogSink {
    pub(crate) fn push(&self, line: String) {
        self.shared.publish(MonitorEvent::Log(line));
    }
}

impl UiRoutineProgressSink for MonitorShared {
    fn publish(&self, progress: UiRoutineProgress) {
        self.publish_async(MonitorEvent::UiRoutineProgress(progress.into()));
    }
}

fn current_unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;

    use anyhow::{Result, bail};
    use image::DynamicImage;

    use super::*;
    use crate::runtime::ui::{
        UiDevice, UiRoutine, UiRoutineContext, UiRoutineProgressStage, UiRuntime, sealed,
    };

    /// 超长日志行必须截断，否则一条带完整错误链的失败信息会把整个面板挤满。
    #[test]
    fn overlong_log_lines_are_truncated_for_the_panel_only() {
        let long = "错误".repeat(300);
        let truncated = truncate_for_monitor(&long);
        assert_eq!(
            truncated.chars().count(),
            MONITOR_LOG_LINE_MAX_CHARS + 1,
            "截断后应为上限字符数 + 一个省略号"
        );
        assert!(truncated.ends_with('…'));
        assert!(truncated.starts_with("错误"));

        // 恰好等于上限时不加省略号，避免边界上凭空多一个字符。
        let exact = "字".repeat(MONITOR_LOG_LINE_MAX_CHARS);
        assert_eq!(truncate_for_monitor(&exact), exact);
        // 短行原样返回。
        assert_eq!(truncate_for_monitor("点歌成功：晴天"), "点歌成功：晴天");
        assert_eq!(truncate_for_monitor(""), "");
    }

    /// 截断发生在进投影状态时：面板快照里的行不超过上限，且不影响队列裁剪。
    #[test]
    fn monitor_snapshot_holds_truncated_log_lines() {
        let monitor = MonitorShared::new(20);
        MonitorLogSink::push(&monitor.log_sink(), format!("第一条\n{}", "长".repeat(400)));
        let snapshot = monitor.snapshot();
        assert_eq!(snapshot.logs.len(), 2, "多行日志仍按行拆开");
        assert_eq!(snapshot.logs[0], "第一条");
        assert!(snapshot.logs[1].chars().count() <= MONITOR_LOG_LINE_MAX_CHARS + 1);
        monitor.shutdown();
    }

    /// monitor 是"关键状态变化"的唯一汇聚点：决策与队列变化必须同步推到事件流，
    /// 外部控制器才不必轮询 /monitor。这里断言的是"真的发出去了、且载荷够用"。
    /// 测试用全局总线，因此按类型和 id 筛选，不假设事件之间没有其他用例的事件。
    #[test]
    fn monitor_pushes_decision_and_queue_changes_to_the_event_stream() {
        let monitor = MonitorShared::new(20);
        let since = crate::debug_events::bus().latest_sequence();
        monitor.publish_playback_queue(Vec::new());
        monitor.publish_decision(Some(DecisionSnapshot {
            id: 4242,
            label: "点歌确认".to_string(),
            allow_switch_source: true,
            allow_ai: false,
            deadline_at_ms: 1_700_000_000_000,
        }));
        monitor.publish_decision(None);

        let events = crate::debug_events::bus().replay_after(since);
        assert!(
            events
                .iter()
                .any(|event| event.kind == "queue.changed" && event.payload["size"] == 0),
            "队列变化应当被推送: {events:?}"
        );
        let pending = events
            .iter()
            .position(|event| event.kind == "decision.pending" && event.payload["id"] == 4242)
            .expect("出现待裁决项时必须推送通知，否则 AI 只能靠轮询发现");
        assert!(
            events[pending..]
                .iter()
                .any(|event| event.kind == "decision.cleared"),
            "决策清除也应当被推送"
        );
        // 截止时间必须带上：AI 要靠它决定还剩多久可以慢慢想。
        assert_eq!(
            events[pending].payload["deadlineAtMs"],
            1_700_000_000_000u64
        );
        assert_eq!(events[pending].payload["label"], "点歌确认");
        assert_eq!(events[pending].payload["allowSwitchSource"], true);
        assert_eq!(events[pending].payload["allowAi"], false);
    }

    struct ProgressRoutine;

    impl sealed::UiRoutineSealed for ProgressRoutine {}

    impl UiRoutine for ProgressRoutine {
        type Output = ();

        fn execute(self, context: &mut UiRoutineContext<'_>) -> Self::Output {
            context.publish_progress(UiRoutineProgressStage::SendingFriendMessage {
                recipient_index: 2,
                recipient_count: 3,
                message_index: 1,
                message_count: 2,
            });
        }
    }

    struct UnusedDevice;

    impl UiDevice for UnusedDevice {
        fn capture(&mut self) -> Result<DynamicImage> {
            bail!("progress routine should not capture")
        }
    }

    #[test]
    fn typed_events_update_the_single_monitor_projection() {
        let monitor = MonitorShared::new(20);
        monitor.publish(MonitorEvent::Queue(vec![MonitorQueueItem {
            id: 9,
            keyword: "fixture-song".to_string(),
            source: "qqmusic".to_string(),
            friend_username: String::new(),
            requester: String::new(),
        }]));
        monitor.publish(MonitorEvent::ChatListener {
            mode: "二级".to_string(),
            pending_mode: "一级".to_string(),
            temporary_primary: false,
            initial_unread_clear: false,
            unread_task_pending: false,
            hall_round_required: false,
        });
        monitor.publish(MonitorEvent::ScannerPaused(true));
        BusinessStateSink::publish_operational(
            &monitor,
            BusinessOperationalSnapshot::new(false, Some(12)),
        );
        BusinessStateSink::publish_hall_remaining_minutes(&monitor, Some(8), Some(1_700_000_000));
        monitor.publish(MonitorEvent::UiState("secondary:chat".to_string()));
        monitor.publish(MonitorEvent::TurtleSoup(TurtleSoupSnapshot {
            enabled: true,
            ..TurtleSoupSnapshot::default()
        }));
        monitor.publish(MonitorEvent::Undercover(UndercoverSnapshot {
            enabled: true,
            phase: "lobby",
            ..UndercoverSnapshot::default()
        }));

        let snapshot = monitor.snapshot();
        assert_eq!(snapshot.queue.len(), 1);
        assert_eq!(
            serde_json::to_value(&snapshot.queue[0]).unwrap(),
            serde_json::json!({
                "id": 9,
                "keyword": "fixture-song",
                "source": "qqmusic",
                "friendUsername": "",
                "requester": "",
            })
        );
        assert_eq!(snapshot.chat_listener.mode, "二级");
        assert_eq!(snapshot.chat_listener.pending_mode, "一级");
        assert!(snapshot.operational.scanner_paused);
        assert!(!snapshot.operational.commands_enabled);
        assert_eq!(snapshot.operational.idle_exit_remaining_seconds, Some(12));
        assert_eq!(snapshot.operational.hall_remaining_minutes, Some(8));
        assert_eq!(
            snapshot.operational.hall_remaining_updated_at,
            Some(1_700_000_000)
        );
        assert_eq!(snapshot.operational.ui_state, "secondary:chat");
        assert!(snapshot.turtle_soup.enabled);
        assert!(snapshot.undercover.enabled);
        monitor.shutdown();
    }

    #[test]
    fn hall_state_event_updates_only_the_owned_projection_field() {
        let monitor = MonitorShared::new(20);
        monitor.publish(MonitorEvent::ScannerPaused(true));
        BusinessStateSink::publish_operational(
            &monitor,
            BusinessOperationalSnapshot::new(false, Some(12)),
        );

        BusinessStateSink::publish_hall_remaining_minutes(&monitor, Some(9), Some(1_700_000_001));
        let snapshot = monitor.snapshot();

        assert_eq!(snapshot.operational.hall_remaining_minutes, Some(9));
        assert_eq!(
            snapshot.operational.hall_remaining_updated_at,
            Some(1_700_000_001)
        );
        assert!(snapshot.operational.scanner_paused);
        assert!(!snapshot.operational.commands_enabled);
        assert_eq!(snapshot.operational.idle_exit_remaining_seconds, Some(12));
        monitor.shutdown();
    }

    #[test]
    fn concurrent_older_task_engine_projection_cannot_overwrite_newer_state() {
        let monitor = MonitorShared::new(20);
        let older_monitor = monitor.clone();
        let newer_monitor = monitor.clone();
        let (newer_published, release_older) = mpsc::channel();
        let older = thread::spawn(move || {
            release_older.recv().unwrap();
            TaskEngineStateSink::publish_task_engine(
                &older_monitor,
                TaskEngineProjection {
                    generation: 1,
                    formal_statuses: vec![],
                    dropped_formal_statuses: 0,
                    scheduler: crate::runtime::scheduler::FormalSchedulerSnapshot::default(),
                    diagnostics: vec![DiagnosticTaskSnapshot {
                        id: 1,
                        label: "older".to_string(),
                        status: "queued".to_string(),
                        result: None,
                    }]
                    .into(),
                },
            );
        });
        let newer = thread::spawn(move || {
            TaskEngineStateSink::publish_task_engine(
                &newer_monitor,
                TaskEngineProjection {
                    generation: 2,
                    formal_statuses: vec![],
                    dropped_formal_statuses: 0,
                    scheduler: crate::runtime::scheduler::FormalSchedulerSnapshot::default(),
                    diagnostics: vec![DiagnosticTaskSnapshot {
                        id: 2,
                        label: "newer".to_string(),
                        status: "completed".to_string(),
                        result: None,
                    }]
                    .into(),
                },
            );
            newer_published.send(()).unwrap();
        });
        newer.join().unwrap();
        older.join().unwrap();

        let snapshot = monitor.snapshot();
        assert_eq!(snapshot.web_tools.len(), 1);
        assert_eq!(snapshot.web_tools[0].id, 2);
        assert_eq!(snapshot.web_tools[0].label, "newer");
        monitor.shutdown();
    }

    #[test]
    fn ui_runtime_progress_enters_the_monitor_without_friend_or_message_text() {
        let monitor = MonitorShared::new(20);
        let runtime = UiRuntime::start_with_progress(UnusedDevice, 1, Arc::new(monitor.clone()))
            .expect("UI runtime should start");
        let operation = runtime.handle().submit(ProgressRoutine).unwrap();
        let operation_id = operation.id().get();
        operation.wait().unwrap();

        let snapshot = monitor.snapshot();
        let progress = snapshot.ui_routine.expect("progress should be projected");
        assert_eq!(progress.operation_id, operation_id);
        assert_eq!(progress.stage, "sending_friend_message");
        assert_eq!(progress.recipient_index, Some(2));
        assert_eq!(progress.recipient_count, Some(3));
        assert_eq!(progress.message_index, Some(1));
        assert_eq!(progress.message_count, Some(2));
        let serialized = serde_json::to_string(&progress).unwrap();
        assert!(!serialized.contains("nickname"));
        assert!(!serialized.contains("messageText"));

        runtime.shutdown().unwrap();
        monitor.shutdown();
    }
}
