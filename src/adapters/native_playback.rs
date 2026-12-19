use std::sync::Arc;
use std::time::Duration;

use miliastra_playback::{
    EndBehavior, EndCause, EngineState, PlaybackEligibility, PlaybackError, PlaybackHandle,
    ProviderId, SearchCandidate, SearchQuery,
};

use crate::features::song_request::PickedCandidate;
use crate::runtime::player::{PlayerRuntimeMetadata, RawPlayerSample, TransportState};
use crate::runtime::player_io::{
    ControlDispatch, ControlDispatchOutcome, PlayerControl, PlayerControlPort,
    PlayerObservationPort, PlayerObservationReadError, PlayerSearchError, PlayerSearchPort,
};

mod volume_smoother;

use self::volume_smoother::VolumeSmoother;

/// 音量渐变总步数（线性插值，防爆音）。
const VOLUME_SMOOTH_STEPS: u8 = 8;

#[derive(Clone)]
pub(crate) struct NativePlaybackAdapter {
    playback: PlaybackHandle,
    /// 音量渐变的代际 worker：一条常驻线程，新目标只更新代际，不新起线程。
    volume_smooth: Arc<VolumeSmoother>,
}

impl NativePlaybackAdapter {
    pub(crate) fn new(playback: PlaybackHandle, volume_smooth_step_ms: u64) -> Self {
        let apply_playback = playback.clone();
        let current_playback = playback.clone();
        Self {
            playback,
            volume_smooth: VolumeSmoother::new(
                volume_smooth_step_ms,
                move |volume| apply_playback.set_volume(volume).is_ok(),
                move || {
                    current_playback
                        .snapshot()
                        .map(|snapshot| snapshot.volume)
                        .ok()
                },
            ),
        }
    }

    /// 异步音量渐变：立即确认命令，由代际 worker 按步进间隔逐步逼近目标音量。
    fn set_volume_smoothed(&self, target: u8) -> ControlDispatch {
        match self.volume_smooth.request(target) {
            Ok(()) => ControlDispatch::immediate(ControlDispatchOutcome::acknowledged("ok")),
            // 渐变线程创建失败:不能静默假装音量已生效。
            Err(error) => ControlDispatch::immediate(ControlDispatchOutcome::rejected(format!(
                "音量渐变线程创建失败: {error}"
            ))),
        }
    }
}

/// 线性渐变序列：从 current 到 target 分 [`VOLUME_SMOOTH_STEPS`] 步插值，
/// 跳过与当前值相同的重复步，目标与当前一致时返回空序列。
fn volume_smooth_sequence(current: u8, target: u8) -> Vec<u8> {
    let current = i32::from(current);
    let target = i32::from(target);
    if current == target {
        return Vec::new();
    }
    let mut sequence = Vec::with_capacity(usize::from(VOLUME_SMOOTH_STEPS));
    let mut last = current;
    for index in 1..=i32::from(VOLUME_SMOOTH_STEPS) {
        let next = current + (target - current) * index / i32::from(VOLUME_SMOOTH_STEPS);
        if next != last {
            sequence.push(next as u8);
            last = next;
        }
        if next == target {
            break;
        }
    }
    sequence
}

/// 播放器上报的秒数转 [`Duration`]。
///
/// 位置/时长来自播放引擎的浮点字段，一次异常计算就可能带出 NaN、负数或无穷大；
/// `Duration::from_secs_f64` 遇到这些输入会 panic，而这条路径在播放采样线程上，
/// panic 等于整个采样停摆。转换失败时这一项留空（位置/时长未知），不影响其余字段。
fn seconds_to_duration(seconds: f64) -> Option<Duration> {
    Duration::try_from_secs_f64(seconds).ok()
}

impl PlayerObservationPort for NativePlaybackAdapter {
    fn read_sample(&mut self) -> Result<RawPlayerSample, PlayerObservationReadError> {
        let snapshot = self
            .playback
            .snapshot()
            .map_err(|error| PlayerObservationReadError::new(error.to_string()))?;
        let track = snapshot.track.clone();
        let metadata = track.as_ref().map(|track| &track.metadata);
        let failure = snapshot.failure.as_ref();
        Ok(RawPlayerSample {
            track: track.clone(),
            transport: transport_state(snapshot.state),
            title: metadata.map(|metadata| metadata.title.clone()),
            artist: metadata.map(|metadata| metadata.artists.join(" / ")),
            album_name: metadata.and_then(|metadata| metadata.album.clone()),
            lyric_line_text: snapshot.lyric_line_text,
            progress: snapshot.position_seconds.and_then(seconds_to_duration),
            duration: snapshot
                .duration_seconds
                .and_then(seconds_to_duration)
                .or_else(|| {
                    metadata
                        .and_then(|metadata| metadata.duration_ms)
                        .map(Duration::from_millis)
                }),
            playback_rate: Some(1.0),
            volume: Some(i64::from(snapshot.volume)),
            runtime: PlayerRuntimeMetadata {
                runtime_identity: snapshot.runtime_identity,
                session_id: snapshot
                    .session_id
                    .map(|session_id| session_id.to_string())
                    .unwrap_or_default(),
                generation: snapshot.generation,
                end_behavior: snapshot
                    .end_behavior
                    .map(end_behavior_name)
                    .unwrap_or_default()
                    .to_owned(),
                last_end_cause: snapshot
                    .last_end_cause
                    .map(end_cause_name)
                    .unwrap_or_default()
                    .to_owned(),
                failure_code: failure
                    .map(|failure| failure.code.clone())
                    .unwrap_or_default(),
                failure_message: failure
                    .map(|failure| failure.message.clone())
                    .unwrap_or_default(),
                failure_retryable: failure.is_some_and(|failure| failure.retryable),
                failure_provider: failure
                    .and_then(|failure| failure.provider.clone())
                    .unwrap_or_default(),
                failure_retry_after_ms: failure
                    .and_then(|failure| failure.retry_after_ms)
                    .unwrap_or_default(),
            },
        })
    }
}

impl PlayerControlPort for NativePlaybackAdapter {
    fn dispatch(&mut self, control: &PlayerControl) -> ControlDispatch {
        match control {
            PlayerControl::Play(track, requested) => {
                return self
                    .dispatch_play(self.playback.play_with_origin(track.clone(), *requested));
            }
            PlayerControl::PlayRestored(track, seek_seconds) => {
                return self.dispatch_play(self.playback.play_with_seek(
                    track.clone(),
                    false,
                    *seek_seconds,
                ));
            }
            _ => {}
        }
        let result = match control {
            PlayerControl::Pause => self.playback.pause(),
            PlayerControl::Resume => self.playback.resume(),
            PlayerControl::SetVolume(volume) => {
                return self.set_volume_smoothed(*volume);
            }
            PlayerControl::ToggleLyrics => {
                return ControlDispatch::immediate(match self.playback.toggle_lyrics() {
                    Ok(use_translation) => {
                        ControlDispatchOutcome::acknowledged(if use_translation {
                            "translation"
                        } else {
                            "original"
                        })
                    }
                    Err(error) => dispatch_error(error),
                });
            }
            PlayerControl::SetLyricsTranslation(use_translation) => {
                return ControlDispatch::immediate(
                    match self.playback.set_lyrics_translation(*use_translation) {
                        Ok(()) => ControlDispatchOutcome::acknowledged("ok"),
                        Err(error) => dispatch_error(error),
                    },
                );
            }
            PlayerControl::Next | PlayerControl::Previous => {
                return ControlDispatch::immediate(ControlDispatchOutcome::not_sent(
                    "native playback queue navigation is owned by the application",
                ));
            }
            PlayerControl::InvalidateAudioCache(key) => {
                return ControlDispatch::immediate(
                    match self.playback.invalidate_audio_cache(key) {
                        Ok(()) => ControlDispatchOutcome::acknowledged("ok"),
                        Err(error) => dispatch_error(error),
                    },
                );
            }
            PlayerControl::Play(_, _) | PlayerControl::PlayRestored(_, _) => {
                unreachable!("play controls are handled above")
            }
        };
        ControlDispatch::immediate(match result {
            Ok(()) => ControlDispatchOutcome::acknowledged("ok"),
            Err(error) => dispatch_error(error),
        })
    }
}

impl NativePlaybackAdapter {
    /// 把播放操作包装为可取消的延迟派发：操作在后台等待引擎回报，取消时停止会话。
    fn dispatch_play(
        &self,
        operation: Result<miliastra_playback::PlaybackOperation, miliastra_playback::PlaybackError>,
    ) -> ControlDispatch {
        match operation {
            Ok(operation) => {
                let cancellation = self.playback.clone();
                ControlDispatch::deferred_with_cancel(
                    move || match operation.wait_started() {
                        Ok(started) => ControlDispatchOutcome::PlayStarted(Box::new(started)),
                        Err(error) => dispatch_error(error),
                    },
                    move || {
                        let _ = cancellation.stop();
                    },
                )
            }
            Err(error) => ControlDispatch::immediate(dispatch_error(error)),
        }
    }
}

impl PlayerSearchPort for NativePlaybackAdapter {
    fn search_text(&mut self, keyword: &str, source: &str) -> Result<String, PlayerSearchError> {
        self.search_candidates(keyword, source)
            .map(|candidates| format_candidates(&candidates))
    }

    fn search_candidates(
        &mut self,
        keyword: &str,
        source: &str,
    ) -> Result<Vec<SearchCandidate>, PlayerSearchError> {
        let providers = providers(source)?;
        self.playback
            .search(SearchQuery {
                keyword: keyword.to_owned(),
                providers,
                limit: 10,
            })
            .map_err(|error| PlayerSearchError::with_code(error.code(), error.to_string()))
    }

    fn search_and_pick(
        &mut self,
        keyword: &str,
        source: &str,
    ) -> Result<Option<PickedCandidate>, PlayerSearchError> {
        let candidates = self.search_candidates(keyword, source)?;
        Ok(pick_playable_candidate(keyword, candidates))
    }
}

fn pick_playable_candidate(
    keyword: &str,
    candidates: Vec<SearchCandidate>,
) -> Option<PickedCandidate> {
    // 搜索已按账号凭据校准 VIP 状态，推荐和手选必须共享同一份可用候选。
    let playable = candidates
        .into_iter()
        .filter(|candidate| {
            matches!(
                candidate.eligibility,
                PlaybackEligibility::Eligible | PlaybackEligibility::Unknown
            )
        })
        .collect::<Vec<_>>();
    // 平台可能先返回推广、同一歌手的热门歌等。默认项必须有匹配证据；
    // 保留候选原顺序，避免改变用户已看到的手选序号。
    let keyword = keyword.trim();
    let bvid = playable
        .iter()
        .any(|item| item.track_ref.key.provider == ProviderId::Bilibili)
        .then(|| miliastra_playback::bilibili_normalize_bvid(keyword))
        .flatten();
    let candidate = playable
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let key = &item.track_ref.key;
            let metadata = &item.metadata;
            let score = if keyword == key.id
                || keyword == key.to_string()
                || (key.provider == ProviderId::Bilibili
                    && bvid.as_deref() == Some(key.id.as_str()))
            {
                2.0
            } else {
                let score = miliastra_playback::keyword_match_score(
                    keyword,
                    &metadata.title,
                    &metadata.artists,
                );
                // 只匹配到歌手、没匹配到歌名时，不能随便播这位歌手的一首歌。
                if miliastra_playback::keyword_match_score(keyword, &metadata.title, &[]) == 0.0
                    && metadata.artists.iter().any(|artist| {
                        miliastra_playback::keyword_match_score(keyword, artist, &[]) > 0.0
                    })
                {
                    0.0
                } else {
                    score
                }
            };
            (score > 0.0).then_some((score, std::cmp::Reverse(index), item))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)))?
        .2
        .clone();
    let formatted = format_candidates(&playable);
    Some(PickedCandidate::with_snapshot(
        candidate, playable, formatted,
    ))
}

fn providers(source: &str) -> Result<Vec<ProviderId>, PlayerSearchError> {
    let source = source.trim();
    if source.is_empty() {
        return Ok(Vec::new());
    }
    let mut providers = Vec::new();
    for value in source.split(',').map(str::trim) {
        if value.is_empty() {
            return Err(PlayerSearchError::new(
                "provider list contains an empty value",
            ));
        }
        let provider = value
            .parse::<ProviderId>()
            .map_err(|_| PlayerSearchError::new(format!("unknown provider: {value}")))?;
        if !providers.contains(&provider) {
            providers.push(provider);
        }
    }
    Ok(providers)
}

fn format_candidates(candidates: &[SearchCandidate]) -> String {
    candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| format!("{}. {}", index + 1, candidate.text))
        .collect::<Vec<_>>()
        .join("\n")
}

fn transport_state(state: EngineState) -> Option<TransportState> {
    match state {
        EngineState::Playing => Some(TransportState::Playing),
        EngineState::Paused => Some(TransportState::Paused),
        EngineState::Idle | EngineState::Stopped | EngineState::Failed => {
            Some(TransportState::Stopped)
        }
        EngineState::Resolving | EngineState::Loading => None,
    }
}

fn end_behavior_name(end_behavior: EndBehavior) -> &'static str {
    match end_behavior {
        EndBehavior::Stop => "stop",
        EndBehavior::RepeatCurrent => "repeat_current",
        EndBehavior::NotifyController => "notify_controller",
    }
}

pub(super) fn end_cause_name(end_cause: EndCause) -> &'static str {
    match end_cause {
        EndCause::NaturalEnd => "natural_end",
        EndCause::Replaced => "replaced",
        EndCause::StoppedByController => "stopped_by_controller",
        EndCause::StreamRejected => "stream_rejected",
        EndCause::DecodeFailure => "decode_failure",
        EndCause::RecoveryPositionUnknown => "recovery_position_unknown",
        EndCause::EngineExited => "engine_exited",
    }
}

fn dispatch_error(error: PlaybackError) -> ControlDispatchOutcome {
    let code = error.code();
    match error {
        PlaybackError::Busy | PlaybackError::RuntimeStopped => {
            ControlDispatchOutcome::not_sent(error.to_string())
        }
        _ => ControlDispatchOutcome::rejected_with_code(error.to_string(), code),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{pick_playable_candidate, providers, seconds_to_duration, volume_smooth_sequence};
    use crate::features::playback::test_candidate;
    use miliastra_playback::{PlaybackEligibility, ProviderId};

    #[test]
    fn candidate_snapshot_and_numbering_only_include_playable_search_results() {
        let candidates = [
            PlaybackEligibility::NoCopyright,
            PlaybackEligibility::Eligible,
            PlaybackEligibility::VipRequired,
            PlaybackEligibility::PaidRequired,
            PlaybackEligibility::Ineligible,
            PlaybackEligibility::Unknown,
        ]
        .into_iter()
        .enumerate()
        .map(|(index, eligibility)| {
            let text = if index == 5 {
                format!("candidate-{index} (Instrumental)")
            } else {
                format!("candidate-{index}")
            };
            let mut candidate =
                test_candidate(&text, &format!("miliastra://track/qqmusic/{index}"));
            candidate.eligibility = eligibility;
            candidate
        })
        .collect();

        let picked =
            pick_playable_candidate("candidate-1", candidates).expect("playable candidates");

        assert_eq!(picked.candidate.track_ref.key.id, "1");
        assert_eq!(
            picked
                .candidate_snapshot
                .iter()
                .map(|candidate| candidate.track_ref.key.id.as_str())
                .collect::<Vec<_>>(),
            ["1", "5"]
        );
        assert_eq!(
            picked.formatted_candidates,
            "1. candidate-1\n2. candidate-5 (Instrumental)"
        );
        assert_eq!(picked.candidate_snapshot[0], picked.candidate);
    }

    #[test]
    fn default_pick_uses_relevance_not_provider_order() {
        let unrelated = test_candidate("Other Track - Artist X", "miliastra://track/qqmusic/1");
        let target = test_candidate("Target Track - Artist Y", "miliastra://track/qqmusic/2");
        let pick =
            pick_playable_candidate("Target Track", vec![unrelated.clone(), target]).unwrap();
        assert_eq!(pick.candidate.track_ref.key.id, "2");
        assert_eq!(pick.candidate_snapshot[0], unrelated);
        assert!(pick_playable_candidate("Target Track", vec![unrelated.clone()]).is_none());
        assert!(pick_playable_candidate("Artist X", vec![unrelated]).is_none());
    }

    #[test]
    fn multi_artist_separator_keyword_picks_eligible_candidate() {
        let mut target = test_candidate("占位测试曲", "miliastra://track/qqmusic/1");
        target.metadata.artists = vec![
            "占位歌手甲".to_string(),
            "占位歌手乙".to_string(),
            "占位歌手丙".to_string(),
        ];
        target.eligibility = PlaybackEligibility::Eligible;
        for separator in ["/", "、", "&", ",", "，", ";", "；", "|"] {
            let keyword =
                format!("占位测试曲 占位歌手甲{separator}占位歌手乙{separator}占位歌手丙");
            let picked = pick_playable_candidate(&keyword, vec![target.clone()]);
            assert!(
                picked.is_some(),
                "separator={separator} 多歌手关键词应当选中 eligible 候选"
            );
            assert_eq!(
                picked.unwrap().candidate.track_ref.key.id,
                "1",
                "separator={separator} 应选中目标候选"
            );
        }
    }

    #[test]
    fn provider_list_accepts_the_ai_multi_platform_source() {
        assert_eq!(
            providers("qqmusic,netease,bilibili").unwrap(),
            vec![
                ProviderId::QqMusic,
                ProviderId::Netease,
                ProviderId::Bilibili,
            ]
        );
    }

    #[test]
    fn provider_list_deduplicates_and_rejects_unknown_values() {
        assert_eq!(
            providers(" qqmusic,netease,qqmusic ").unwrap(),
            vec![ProviderId::QqMusic, ProviderId::Netease]
        );
        assert!(providers("qqmusic,unknown").is_err());
        assert!(providers("qqmusic,,netease").is_err());
    }

    /// B01-P0-4 回归：播放器上报的秒数一旦是 NaN/负数/无穷大，必须退化为
    /// 「位置未知」，而不是让 `Duration::from_secs_f64` panic 打断播放采样线程。
    #[test]
    fn invalid_seconds_degrade_to_unknown_instead_of_panicking() {
        assert_eq!(seconds_to_duration(0.0), Some(Duration::ZERO));
        assert_eq!(
            seconds_to_duration(12.5),
            Some(Duration::from_millis(12_500))
        );
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0, f64::MAX] {
            assert_eq!(
                seconds_to_duration(invalid),
                None,
                "非法秒数 {invalid} 必须退化为缺失，不得 panic"
            );
        }
    }

    #[test]
    fn volume_smooth_sequence_interpolates_linearly_in_eight_steps() {
        assert_eq!(
            volume_smooth_sequence(100, 50),
            vec![94, 88, 82, 75, 69, 63, 57, 50]
        );
        assert_eq!(
            volume_smooth_sequence(0, 100),
            vec![12, 25, 37, 50, 62, 75, 87, 100]
        );
    }

    #[test]
    fn volume_smooth_sequence_skips_duplicate_steps_when_the_delta_is_small() {
        assert_eq!(volume_smooth_sequence(53, 50), vec![52, 51, 50]);
        assert_eq!(volume_smooth_sequence(50, 55), vec![51, 52, 53, 54, 55]);
        assert_eq!(volume_smooth_sequence(50, 51), vec![51]);
    }

    #[test]
    fn volume_smooth_sequence_is_empty_when_already_at_target() {
        assert_eq!(volume_smooth_sequence(50, 50), Vec::<u8>::new());
        assert_eq!(volume_smooth_sequence(0, 0), Vec::<u8>::new());
        assert_eq!(volume_smooth_sequence(100, 100), Vec::<u8>::new());
    }
}
