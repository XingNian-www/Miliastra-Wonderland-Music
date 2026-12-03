use super::*;

use std::collections::HashSet;

use miliastra_playback::PlayableTrack;

use crate::features::playback::{
    BackgroundLyricsScope, PlaybackCommandContext, PlaybackCommandPort, PlaybackExecutionPort,
    PlaybackResult, PlaybackSearchFailure, PlaybackVerification, QueueRemoval,
};
use crate::features::song_request::PickedCandidate;

fn immediate_playback_evidence(
    command: &PlaybackCommand,
    outcome: &anyhow::Result<()>,
) -> (&'static str, String) {
    match outcome {
        Ok(()) => ("completed", command.lock_key()),
        Err(_) => (
            "failed",
            format!(
                "handler_error; effects_may_be_partial: {}",
                command.lock_key()
            ),
        ),
    }
}

impl AppServices {
    pub(super) fn stop_background_lyrics_output(&self) -> Result<bool> {
        self.business.background_lyrics.stop()
    }

    pub(super) fn execute_playback_intent(
        &self,
        parsed: &RoutedCommand,
        command: &PlaybackCommand,
    ) -> Result<()> {
        let context = PlaybackCommandContext {
            message_type: parsed.message_type.clone(),
            username: command_username(parsed).to_string(),
            user_command: parsed.user_command.clone(),
        };
        let outcome = self.playback.playback_application.clone().execute_command(
            &context,
            command,
            &mut self.port(),
        );
        // Playback commands are synchronous, but a reply/logging error may follow a
        // player-side effect. Record the dispatch either way; failed means the handler
        // returned an error, whose side effects may be partial.
        let (status, result) = immediate_playback_evidence(command, &outcome);
        crate::debug_read_only::record_command_immediate_with_status(
            parsed,
            "immediatePlayback",
            status,
            result,
        );
        outcome
    }

    pub(super) fn execute_advance_queue_task(&self, reason: &'static str) -> Result<()> {
        if !automatic_advance_allowed(&self.shared.live_configs) {
            log::debug!("配置重载待处理，跳过自动下一曲（原因：{reason}）");
            return Ok(());
        }
        // 自动任务可能比已经入队的手动切歌更晚执行。正式任务串行，但监控作出
        // 决策与提交任务不是原子的；不能用旧决定覆盖此时已建立的播放请求。
        let playback = self.business.business.playback_state_snapshot()?;
        if !automatic_advance_state_is_current(&playback) {
            log::debug!("跳过已过期的自动下一曲：播放状态已经改变（原因：{reason}）");
            return Ok(());
        }
        self.playback
            .playback_application
            .clone()
            .consume_queue_after_monitor(reason, &mut self.port())
            .map(|_| ())
    }

    pub(super) fn play_request_confirmed(
        &self,
        request: &ResolvedSongRequest,
    ) -> Result<PlaybackResult> {
        let selection = request.playback_selection();
        let result: PlaybackResult = self
            .playback
            .playback_application
            .clone()
            .play_confirmed(&selection, &mut self.port())?;
        // 写成句子而不是字段堆砌：维护者要能一眼读出「请求了什么、最后播了什么、
        // 有没有换源、失败原因是什么」，而不是对着 key=value 逐个翻译。
        let actual_uri = result
            .status()
            .map(|status| status.current_uri.as_str())
            .unwrap_or_default();
        log::info!(
            "播放流程完成：请求「{}」，最终播放「{}」，实际播放「{}」{}",
            result.requested().uri(),
            result.final_request().uri(),
            if actual_uri.is_empty() {
                "（播放器未回报曲目）"
            } else {
                actual_uri
            },
            playback_outcome_label(&result)
        );
        Ok(result)
    }

    /// allow_local 为 false 时 @本地 与未开放的 @换源/@AI 一样被忽略，
    /// 不会中断本次点歌，而是继续等待其他确认命令。
    pub(super) fn prompt_and_wait_for_decision_batch(
        &self,
        messages: &[String],
        allow_switch_source: bool,
        allow_ai: bool,
        allow_local: bool,
        timeout_confirms: bool,
    ) -> Result<SongRequestDecision> {
        let reader = self.begin_song_decision_reader()?;
        let refs = messages.iter().map(String::as_str).collect::<Vec<_>>();
        self.reply_batch(&refs, 0)?;
        self.wait_for_decision_with_reader(
            reader,
            allow_switch_source,
            allow_ai,
            allow_local,
            timeout_confirms,
        )
    }

    fn begin_song_decision_reader(&self) -> Result<ChatDecisionReader> {
        let accepts_message_type = |message_type: &str| message_type == "blue";
        let is_decision = |text: &str| SongRequestDecision::parse(text).is_some();
        self.begin_chat_decision_reader(
            ChatDecisionScope::CurrentHall,
            &accepts_message_type,
            &is_decision,
        )
    }

    fn wait_for_decision_with_reader(
        &self,
        mut reader: ChatDecisionReader,
        allow_switch_source: bool,
        allow_ai: bool,
        allow_local: bool,
        timeout_confirms: bool,
    ) -> Result<SongRequestDecision> {
        let timeout =
            Duration::from_millis(super::live_decision_timeout_ms(&self.shared.live_configs));
        let map_web_decision = |decision| match decision {
            DecisionAction::Confirm => SongRequestDecision::Confirm,
            DecisionAction::Skip => SongRequestDecision::Skip,
            DecisionAction::SwitchSource => SongRequestDecision::SwitchSource,
            DecisionAction::Ai => SongRequestDecision::Ai,
        };
        let web_decision = self.business.business.begin_decision(
            "点歌候选确认",
            allow_switch_source,
            allow_ai,
            timeout,
        )?;
        let deadline = Instant::now() + timeout;
        while self.shared.running.load(AtomicOrdering::SeqCst) && Instant::now() < deadline {
            let messages = self.wait_for_chat_decision_messages_with_ids(
                &mut reader,
                super::live_decision_poll_ms(&self.shared.live_configs),
                deadline.saturating_duration_since(Instant::now()),
            )?;
            if !self.shared.running.load(AtomicOrdering::SeqCst) {
                return Ok(SongRequestDecision::Stopped);
            }
            if let Some(decision) = web_decision.wait(Duration::ZERO)? {
                return Ok(map_web_decision(decision));
            }
            for (message, message_id) in messages {
                if message.message_type != "blue"
                    || message.text.is_empty()
                    || SongRequestDecision::is_feedback_text(&message.text)
                {
                    continue;
                }
                let Some(decision) = SongRequestDecision::parse(&message.text) else {
                    log::info!(
                        "命令未执行：点歌确认窗口没能把这条消息识别为决策（应回「@确认」「@跳过」「@换源」等）「{}」",
                        redacted_chat_text(&message.text)
                    );
                    continue;
                };
                if !reader.accept_once(&message) {
                    log::info!(
                        "命令未执行：这条点歌决策属于开场前历史或已被消费，因此不再采纳「{}」",
                        redacted_chat_text(&message.text)
                    );
                    continue;
                }
                // 消费成功即确认 business：独占窗口回放时主链路不再把它当成新增追加，
                // 避免对已被决策读者正常消费的命令误报“未执行”。
                self.ui.chat_timeline.acknowledge_business(&message_id)?;
                // 先判这条决策是否被当前窗口采纳，**再**决定关不关 Web 决策。
                // 未开放的决策（例如没开换源时发「@换源」）必须被忽略并继续等，
                // 提前关掉通道会让面板上的确认/跳过直接失败——大厅里任何人误发
                // 一条未开放指令就能毁掉这个窗口。
                if !song_request_decision_is_open(
                    decision,
                    allow_switch_source,
                    allow_ai,
                    allow_local,
                ) {
                    log::info!(
                        "命令未执行：点歌决策「{}」当前未开放（换源可用：{}，AI 可用：{}，本地曲库可用：{}），忽略「{}」",
                        decision.log_label(),
                        allow_switch_source,
                        allow_ai,
                        allow_local,
                        redacted_chat_text(&message.text)
                    );
                    continue;
                }
                // 聊天侧已作出决定：立即关闭 Web 决策，后续 submit 直接失败而不是假成功。
                web_decision.close();
                return Ok(decision);
            }
        }
        if let Some(decision) = web_decision.wait(Duration::from_millis(0))? {
            return Ok(map_web_decision(decision));
        }
        if !self.shared.running.load(AtomicOrdering::SeqCst) {
            Ok(SongRequestDecision::Stopped)
        } else if timeout_confirms {
            Ok(SongRequestDecision::Timeout)
        } else {
            Ok(SongRequestDecision::Cancelled)
        }
    }
}

/// 当前点歌确认窗口是否采纳这条聊天决策。
///
/// 未开放的决策不是错误：窗口继续等待其他输入。它的唯一后果是**不能**提前
/// 关闭 Web 决策通道，所以判定必须与「关通道」分成两步。
fn song_request_decision_is_open(
    decision: SongRequestDecision,
    allow_switch_source: bool,
    allow_ai: bool,
    allow_local: bool,
) -> bool {
    match decision {
        SongRequestDecision::Confirm
        | SongRequestDecision::Skip
        | SongRequestDecision::Select
        | SongRequestDecision::SelectIndex(_) => true,
        SongRequestDecision::SwitchSource => allow_switch_source,
        SongRequestDecision::Ai => allow_ai,
        SongRequestDecision::LocalLibrary => allow_local,
        // Timeout/Stopped/Cancelled 不是聊天输入能产生的决策，防御性拒绝。
        SongRequestDecision::Timeout
        | SongRequestDecision::Stopped
        | SongRequestDecision::Cancelled => false,
    }
}

/// 待处理的子进程重载优先于值守器安排的所有队列推进。
/// 当前请求进入终态后，队列仍会持久化并由替代进程继续消费。
fn automatic_advance_allowed(live_configs: &crate::config::LiveConfigs) -> bool {
    !live_configs.has_pending_reload()
}

fn automatic_advance_state_is_current(playback: &PlaybackRuntimeState) -> bool {
    playback.active_request.is_none()
        && matches!(
            playback.state,
            ConfirmedPlaybackState::Idle | ConfirmedPlaybackState::ExternalPlayback
        )
}

/// 播放结果的书面说法：把枚举换成维护者能直接读的中文，并带上失败原因。
fn playback_outcome_label(result: &PlaybackResult) -> String {
    use crate::features::playback::PlaybackOutcome;
    match result.outcome() {
        PlaybackOutcome::Success if result.source_switched() => {
            "（已切换音源后播放成功）".to_string()
        }
        PlaybackOutcome::Success => String::new(),
        PlaybackOutcome::ItemScopedFailure => format!(
            "（本条点歌失败，已跳过并继续下一项；原因：{}）",
            result.failure_reason().unwrap_or("未回报")
        ),
        PlaybackOutcome::QueueBlockingFailure => format!(
            "（播放器状态不确定，已保留队首等待重试；原因：{}）",
            result.failure_reason().unwrap_or("未回报")
        ),
        PlaybackOutcome::DedupLimited => "（重复点歌已达上限，本次未执行）".to_string(),
    }
}

impl PlaybackExecutionPort for AppServicesPort<'_> {
    /// 把歌单归属键（`id:<uuid>`）翻译成玩家看得懂的名字。
    ///
    /// 归属键是内部标识，泄露到文案里玩家会看到一长串 UUID。
    /// 这里能拿到身份映射，所以翻译放在这一层；features 层只声明需求。
    fn playlist_owner_display(&self, owner: &str) -> String {
        super::playlist_owner_display(&self.shared.live_configs.identity, owner)
    }

    fn reply(&mut self, message: &str) -> Result<()> {
        AppServices::reply(self, message)
    }

    fn render_reply(
        &mut self,
        spec: &crate::features::reply_template::ReplyTemplate,
        vars: &crate::features::reply_template::ReplyVars,
    ) -> String {
        // 队列分批消息只调 render_reply，必须与 reply_template 共用同一条渲染路径，
        // 否则这些消息会绕过用户配置的覆盖文案。静音时给空串，调用方会跳过空行。
        self.render_template_text(spec, vars).unwrap_or_default()
    }

    fn reply_template(
        &mut self,
        spec: &crate::features::reply_template::ReplyTemplate,
        vars: &crate::features::reply_template::ReplyVars,
    ) -> Result<()> {
        // 静音由渲染入口统一处理，这里不再重复判断。
        let text = self.render_reply(spec, vars);
        if text.is_empty() {
            return Ok(());
        }
        AppServices::reply(self, &text)
    }

    fn update_monitor(&mut self) {
        self.update_monitor_playback_controller();
    }

    fn search_and_pick(
        &mut self,
        keyword: &str,
        source: &str,
        prefer_accompaniment: bool,
    ) -> std::result::Result<Option<PickedCandidate>, PlaybackSearchFailure> {
        // 搜索层已经把「选中项 + 候选列表 + 展示文案」放在同一个结构里，
        // 这里不再拆开重组：播放侧直接复用，换源与 `@N` 重选读到的是同一份快照。
        self.playback
            .player_search
            .search_and_pick(keyword, source, prefer_accompaniment)
            .map_err(playback_search_failure)
    }

    fn song_dedup_limited(&mut self, request: &PlaybackRequest) -> Result<bool> {
        self.playback.player.song_dedup_limited(request)
    }

    fn play_and_verify(&mut self, request: &PlaybackRequest) -> Result<PlaybackVerification> {
        self.playback.player.play_and_verify(request)
    }

    fn is_track_unavailable_error(&self, error: &anyhow::Error) -> bool {
        self.playback.player.is_track_unavailable_error(error)
    }

    fn item_scoped_playback_error_message(&self, error: &anyhow::Error) -> Option<&'static str> {
        self.playback
            .player
            .item_scoped_playback_error_message(error)
    }

    fn player_status(&mut self) -> Result<PlayerStatus> {
        self.playback.player.status()
    }

    fn playback_queue(&mut self) -> Result<Vec<QueueItem>> {
        AppServices::playback_queue(self)
    }

    fn enqueue_playlist_item(&mut self, item: QueueItem) -> Result<bool> {
        self.business
            .business
            .push_playback_queue(item)
            .map(|outcome| outcome.accepted)
            .map_err(anyhow::Error::from)
    }

    fn remove_playlist_auto_items(&mut self) -> Result<()> {
        // 走队列内原子 retain + 落盘，避免「取快照索引 -> 按索引删」之间的并发插入错位。
        self.business
            .business
            .remove_playlist_auto_items()
            .map_err(anyhow::Error::from)?;
        Ok(())
    }

    fn pick_playback_pool_track(
        &mut self,
        excluded: &HashSet<miliastra_playback::TrackKey>,
    ) -> Result<Option<PlayableTrack>> {
        self.business
            .business
            .pick_playback_pool_track(excluded)
            .map_err(anyhow::Error::from)
    }

    fn remove_playback_queue(&mut self, removal: QueueRemoval) -> Result<()> {
        self.business
            .business
            .remove_playback_queue(removal)
            .map(|_| ())
            .map_err(anyhow::Error::from)
    }

    fn user_pause_active(&mut self) -> Result<bool> {
        self.playback.player.user_pause_active()
    }

    fn automatic_queue_advance_allowed(&mut self) -> Result<bool> {
        Ok(automatic_advance_allowed(&self.shared.live_configs))
    }

    fn preload_track(&mut self, track: &miliastra_playback::PlayableTrack) -> Result<()> {
        self.playback
            .native_playback
            .preload(track.clone())
            .map_err(anyhow::Error::from)
    }
}

impl PlaybackCommandPort for AppServicesPort<'_> {
    fn reply_batch(&mut self, messages: &[String], delay_ms: u64) -> Result<()> {
        let refs = messages.iter().map(String::as_str).collect::<Vec<_>>();
        AppServices::reply_batch(self, &refs, delay_ms)
    }

    fn log_executed(
        &mut self,
        context: &PlaybackCommandContext,
        final_command: &str,
    ) -> Result<()> {
        self.log_executed_command_fields(
            &context.message_type,
            &context.username,
            &context.user_command,
            final_command,
        )
    }

    fn pause_by_user(&mut self) -> Result<String> {
        self.playback.player.pause_by_user()
    }

    fn resume_by_user(&mut self) -> Result<String> {
        self.playback.player.resume_by_user()
    }

    fn previous_playback_request(
        &mut self,
    ) -> Result<Option<crate::features::playback::PlaybackRequest>> {
        self.playback.player.previous_playback_request()
    }

    fn set_volume(&mut self, volume: &str) -> Result<()> {
        self.playback.player.set_volume(volume).map(|_| ())
    }

    fn remove_playback_pool_track(&mut self, key: &miliastra_playback::TrackKey) -> Result<bool> {
        self.business
            .business
            .remove_playback_pool_track(key.clone())
            .map_err(anyhow::Error::from)
    }

    fn toggle_lyrics(&mut self) -> Result<String> {
        self.playback.player.toggle_lyrics()
    }

    fn remove_playback_queue_indexes(
        &mut self,
        indexes: Vec<usize>,
    ) -> Result<Vec<(usize, QueueItem)>> {
        self.business
            .business
            .remove_playback_queue_indexes(indexes)
            .map_err(anyhow::Error::from)
    }

    fn clear_playback_queue(&mut self) -> Result<usize> {
        self.business
            .business
            .clear_playback_queue()
            .map_err(anyhow::Error::from)
    }

    fn should_stop_continuous_lyrics(&mut self) -> Result<bool> {
        if !self.shared.running.load(AtomicOrdering::SeqCst) {
            return Ok(true);
        }
        if self
            .business
            .business
            .hall_state_snapshot()?
            .remaining_minutes_now()
            == Some(0)
        {
            return Ok(true);
        }
        Ok(!self
            .business
            .task_engine
            .snapshot()
            .map_err(anyhow::Error::from)?
            .pending_labels()
            .is_empty())
    }

    fn start_background_lyrics(
        &mut self,
        duration: Option<Duration>,
        scope: BackgroundLyricsScope,
    ) -> Result<bool> {
        workers::start_background_lyrics(
            &self.business.background_lyrics,
            self.playback.player.clone(),
            self.business.task_engine.clone(),
            self.shared.running.clone(),
            Duration::from_millis(
                *self
                    .shared
                    .live_configs
                    .monitor_status_ms
                    .read()
                    .expect("播放状态校准间隔共享锁已中毒"),
            ),
            duration,
            scope,
        )
    }

    fn stop_background_lyrics(&mut self) -> Result<bool> {
        self.stop_background_lyrics_output()
    }

    fn wait(&mut self, duration: Duration) {
        sleep(duration);
    }
}

fn playback_search_failure(error: PlayerSearchClientError) -> PlaybackSearchFailure {
    match error {
        PlayerSearchClientError::QueueFull => PlaybackSearchFailure::Busy,
        PlayerSearchClientError::RuntimeStopped => {
            PlaybackSearchFailure::Unavailable("runtime stopped".to_string())
        }
        PlayerSearchClientError::OperationIdExhausted => {
            PlaybackSearchFailure::Unavailable("operation id exhausted".to_string())
        }
        PlayerSearchClientError::NotRun { reason } => PlaybackSearchFailure::Unavailable(reason),
        PlayerSearchClientError::Failed(error) => PlaybackSearchFailure::Backend(error.to_string()),
        PlayerSearchClientError::UnexpectedOutcome(outcome) => {
            PlaybackSearchFailure::Unexpected(outcome.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        automatic_advance_allowed, automatic_advance_state_is_current, immediate_playback_evidence,
    };

    #[test]
    fn old_automatic_advance_cannot_replace_a_new_manual_start() {
        use super::{ConfirmedPlaybackState, PlaybackRuntimeState};
        use crate::features::playback::ActivePlaybackRequest;

        let mut state = PlaybackRuntimeState::default();
        assert!(automatic_advance_state_is_current(&state)); // A 结束，监控准备入队。
        state.active_request = Some(ActivePlaybackRequest::default());
        for new_state in [
            ConfirmedPlaybackState::Starting,
            ConfirmedPlaybackState::RequestedSongPlaying,
        ] {
            state.state = new_state;
            assert!(!automatic_advance_state_is_current(&state)); // 手动 B 先执行，不可切到 C。
        }
        state.active_request = None;
        state.state = ConfirmedPlaybackState::ExternalPlayback;
        assert!(automatic_advance_state_is_current(&state));
    }
    use crate::config::LiveConfigs;
    use crate::features::playback::PlaybackCommand;

    /// 回归：未开放的决策不算采纳，必须继续等——也**不能**关掉 Web 决策通道。
    ///
    /// 旧实现先无条件 `web_decision.close()` 再判 `allow_*`，于是大厅里任何
    /// 人误发一条未开放指令（如没开换源时发「@换源」），面板上的确认/跳过
    /// 就会直接失败。这里钉住判定口径；关通道的时机由下一条源码守卫断言。
    #[test]
    fn an_unopened_song_request_decision_is_not_accepted() {
        use super::song_request_decision_is_open;
        use crate::features::song_request::SongRequestDecision;

        // 常规决策永远开放。
        for decision in [
            SongRequestDecision::Confirm,
            SongRequestDecision::Skip,
            SongRequestDecision::Select,
            SongRequestDecision::SelectIndex(2),
        ] {
            assert!(
                song_request_decision_is_open(decision, false, false, false),
                "「{}」必须始终可以采纳",
                decision.log_label()
            );
        }
        // 可选决策跟随本次窗口的开放项。
        assert!(!song_request_decision_is_open(
            SongRequestDecision::SwitchSource,
            false,
            true,
            true
        ));
        assert!(song_request_decision_is_open(
            SongRequestDecision::SwitchSource,
            true,
            false,
            false
        ));
        assert!(!song_request_decision_is_open(
            SongRequestDecision::Ai,
            true,
            false,
            true
        ));
        assert!(!song_request_decision_is_open(
            SongRequestDecision::LocalLibrary,
            true,
            true,
            false
        ));
        // 非聊天输入产生的终态决策不在此采纳。
        for decision in [
            SongRequestDecision::Timeout,
            SongRequestDecision::Stopped,
            SongRequestDecision::Cancelled,
        ] {
            assert!(!song_request_decision_is_open(decision, true, true, true));
        }
    }

    /// 接线锁定：Web 决策通道只能在确认采纳之后关闭。
    ///
    /// 顺序反了不会报错：聊天窗口继续等，但面板侧的确认/跳过从此全部失败，
    /// 而日志里只有一句「当前未开放」，看不出通道已经被关掉。
    #[test]
    fn web_decision_is_closed_only_after_the_decision_is_accepted() {
        const SOURCE: &str = include_str!("playback.rs");
        let body = SOURCE
            .split("fn wait_for_decision_with_reader(")
            .nth(1)
            .expect("必须保留 wait_for_decision_with_reader");
        let body = &body[..body
            .find("fn song_request_decision_is_open(")
            .unwrap_or(body.len())];
        let accept = body
            .find("song_request_decision_is_open(")
            .expect("必须先判定决策是否开放");
        let close = body
            .find("web_decision.close();")
            .expect("采纳后必须关闭 Web 决策通道");
        assert!(
            accept < close,
            "必须先判定决策是否开放，再关闭 Web 决策通道；否则未开放指令会提前毁掉面板出口"
        );
    }

    #[test]
    fn partial_playback_error_is_distinguished_from_completed_command() {
        let command = PlaybackCommand::Pause;
        let error: anyhow::Result<()> = Err(anyhow::anyhow!("reply failed after pause"));
        let (status, result) = immediate_playback_evidence(&command, &error);
        assert_eq!(status, "failed");
        assert_eq!(result, "handler_error; effects_may_be_partial: pause");

        let success: anyhow::Result<()> = Ok(());
        let (status, result) = immediate_playback_evidence(&command, &success);
        assert_eq!(status, "completed");
        assert_eq!(result, "pause");
    }

    #[test]
    fn pending_reload_suppresses_automatic_queue_advance() {
        let live = LiveConfigs::default();
        assert!(automatic_advance_allowed(&live));

        live.schedule_reload(["queue.max_size".to_string()]);
        assert!(!automatic_advance_allowed(&live));
    }
}
