use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use ffmpeg_next as ffmpeg;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use super::{AudioEngine, EngineCommand, EngineError};
use crate::domain::{
    EndBehavior, EndCause, EngineState, Failure, PlaybackSnapshot, SessionRef, StreamSource,
};

const COMMAND_QUEUE_CAPACITY: usize = 32;
const PCM_BUFFER_DEFAULT_DURATION: Duration = Duration::from_secs(3);
const PCM_WAIT_INTERVAL: Duration = Duration::from_millis(20);
const PROGRESS_POLL_INTERVAL: Duration = Duration::from_millis(200);
const MAX_CONSECUTIVE_INVALID_PACKETS: usize = 16;
/// 回收已结束解码线程的最长等待。
///
/// 解码线程可能卡在不可中断的阻塞调用（FFmpeg 读/重采样）里，actor 不能在
/// `task.await` 上无限等待——否则一次卡死会让后续 Start/Seek 永久排队。
const WORKER_RETIRE_TIMEOUT: Duration = Duration::from_secs(3);

const INITIAL_OUTPUT_GENERATION: u64 = 1;
/// WASAPI may report startup failure asynchronously after `play()` accepts the command.
/// Do not spin rebuilding a default device that immediately fails on every open.
const OUTPUT_REBUILD_SETTLE: Duration = Duration::from_secs(2);

static FFMPEG_INITIALIZED: OnceLock<Result<(), ()>> = OnceLock::new();

#[derive(Clone, Debug)]
pub struct FfmpegConfig {
    pub command_timeout: Duration,
    pub io_timeout: Duration,
    pub pcm_buffer_duration: Duration,
}

impl Default for FfmpegConfig {
    fn default() -> Self {
        Self {
            command_timeout: Duration::from_secs(3),
            io_timeout: Duration::from_secs(15),
            pcm_buffer_duration: PCM_BUFFER_DEFAULT_DURATION,
        }
    }
}

#[derive(Clone)]
pub struct FfmpegEngine {
    command_tx: mpsc::Sender<CommandEnvelope>,
    snapshots: watch::Receiver<PlaybackSnapshot>,
    command_timeout: Duration,
    runtime: Arc<RuntimeControl>,
}

struct RuntimeControl {
    shutdown_tx: watch::Sender<bool>,
    shutdown_result_tx: watch::Sender<Option<Result<(), EngineError>>>,
    _supervisor: JoinHandle<()>,
}

impl FfmpegEngine {
    /// 启动进程内 FFmpeg 解码器和 CPAL 输出流。
    pub async fn spawn(config: FfmpegConfig) -> Result<Self, EngineError> {
        if config.command_timeout.is_zero()
            || config.io_timeout.is_zero()
            || config.pcm_buffer_duration.is_zero()
        {
            return Err(EngineError::Unavailable(
                "FFmpeg engine timeouts and PCM buffer duration must be positive".to_owned(),
            ));
        }
        initialize_ffmpeg()?;

        let (worker_events_tx, worker_events_rx) = mpsc::unbounded_channel();
        let (stream, output) = open_output_stream(
            config.pcm_buffer_duration,
            config.io_timeout,
            worker_events_tx.clone(),
        )?;
        stream.play().map_err(|error| {
            EngineError::Unavailable(format!("start default audio output device: {error}"))
        })?;

        let (command_tx, command_rx) = mpsc::channel(COMMAND_QUEUE_CAPACITY);
        let (snapshot_tx, snapshots) = watch::channel(PlaybackSnapshot::default());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (shutdown_result_tx, _) = watch::channel(None);
        let actor = tokio::spawn(run_actor(
            command_rx,
            worker_events_rx,
            worker_events_tx,
            shutdown_rx,
            snapshot_tx,
            stream,
            output,
        ));
        let result_publisher = shutdown_result_tx.clone();
        let supervisor = tokio::spawn(async move {
            let result = actor
                .await
                .map_err(|error| EngineError::Unavailable(format!("FFmpeg actor failed: {error}")));
            result_publisher.send_replace(Some(result));
        });

        Ok(Self {
            command_tx,
            snapshots,
            command_timeout: config.command_timeout.saturating_mul(4),
            runtime: Arc::new(RuntimeControl {
                shutdown_tx,
                shutdown_result_tx,
                _supervisor: supervisor,
            }),
        })
    }

    pub async fn shutdown(&self) -> Result<(), EngineError> {
        let mut shutdown_result = self.runtime.shutdown_result_tx.subscribe();
        self.runtime.shutdown_tx.send_replace(true);
        loop {
            if let Some(result) = shutdown_result.borrow_and_update().clone() {
                return result;
            }
            shutdown_result.changed().await.map_err(|_| {
                EngineError::Unavailable("FFmpeg shutdown result sender dropped".to_owned())
            })?;
        }
    }
}

#[async_trait]
impl AudioEngine for FfmpegEngine {
    async fn command(&self, command: EngineCommand) -> Result<(), EngineError> {
        let (response_tx, response_rx) = oneshot::channel();
        self.command_tx
            .send(CommandEnvelope {
                command,
                response_tx,
            })
            .await
            .map_err(|_| EngineError::Unavailable("FFmpeg engine task has stopped".to_owned()))?;

        tokio::time::timeout(self.command_timeout, response_rx)
            .await
            .map_err(|_| EngineError::TimedOut)?
            .map_err(|_| EngineError::Unavailable("FFmpeg engine task has stopped".to_owned()))?
    }

    fn subscribe(&self) -> watch::Receiver<PlaybackSnapshot> {
        self.snapshots.clone()
    }
}

struct CommandEnvelope {
    command: EngineCommand,
    response_tx: oneshot::Sender<Result<(), EngineError>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AttemptIdentity {
    id: u64,
    session: SessionRef,
}

#[derive(Clone)]
struct ActivePlayback {
    session: SessionRef,
    stream: StreamSource,
    end_behavior: EndBehavior,
    paused: bool,
    /// 首帧尚未提交时的显式定位目标，不把它当作已播放的位置对外发布。
    startup_seek_seconds: Option<f64>,
    stream_recovery_finished: bool,
}

#[derive(Clone)]
struct PendingLaunch {
    session: SessionRef,
    stream: StreamSource,
    end_behavior: EndBehavior,
    seek_seconds: Option<f64>,
}

struct ActiveWorker {
    identity: AttemptIdentity,
    cancel: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

/// 正在回收的解码线程：超过 `deadline` 仍不退出即视为孤儿。
///
/// 线程可能卡在不可中断的阻塞调用（FFmpeg 读/重采样）里，actor 不能在
/// `task.await` 上无限等待，也不能让这类线程永久阻塞后续 Start/Seek。
struct RetiringWorker {
    worker: ActiveWorker,
    deadline: Instant,
}

impl RetiringWorker {
    fn new(worker: ActiveWorker) -> Self {
        Self {
            worker,
            deadline: Instant::now() + WORKER_RETIRE_TIMEOUT,
        }
    }
}

struct ActorState {
    snapshot: PlaybackSnapshot,
    active: Option<ActivePlayback>,
    active_worker: Option<ActiveWorker>,
    retiring_workers: Vec<RetiringWorker>,
    pending_launch: Option<PendingLaunch>,
    playback_committed: bool,
    position_base_seconds: Option<f64>,
    next_attempt_id: u64,
}

impl ActorState {
    fn new() -> Self {
        Self {
            snapshot: PlaybackSnapshot::default(),
            active: None,
            active_worker: None,
            retiring_workers: Vec::new(),
            pending_launch: None,
            playback_committed: false,
            position_base_seconds: None,
            next_attempt_id: 1,
        }
    }

    fn publish(&self, snapshots: &watch::Sender<PlaybackSnapshot>) {
        snapshots.send_replace(self.snapshot.clone());
    }

    fn current_session_matches(&self, session: SessionRef) -> bool {
        self.snapshot.session_id == Some(session.session_id)
            && self.snapshot.generation == session.generation
    }

    fn active_attempt_matches(&self, identity: AttemptIdentity) -> bool {
        self.active_worker
            .as_ref()
            .is_some_and(|worker| worker.identity == identity)
            && self
                .active
                .as_ref()
                .is_some_and(|active| active.session == identity.session)
    }
}

#[derive(Clone, Copy)]
struct OutputFormat {
    sample_rate: u32,
    channels: u16,
}

impl OutputFormat {
    fn samples_per_second(self) -> f64 {
        f64::from(self.sample_rate) * f64::from(self.channels)
    }
}

struct PcmBuffer {
    samples: Mutex<VecDeque<f32>>,
    space_available: Condvar,
    capacity_samples: usize,
    active_attempt: AtomicU64,
    paused: AtomicBool,
    rendered_samples: AtomicU64,
}

impl PcmBuffer {
    fn new(capacity_samples: usize) -> Self {
        Self {
            samples: Mutex::new(VecDeque::with_capacity(capacity_samples)),
            space_available: Condvar::new(),
            capacity_samples,
            active_attempt: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            rendered_samples: AtomicU64::new(0),
        }
    }

    fn activate(&self, attempt_id: u64, paused: bool) {
        self.active_attempt.store(attempt_id, Ordering::Release);
        self.paused.store(paused, Ordering::Release);
        self.rendered_samples.store(0, Ordering::Release);
        self.clear();
    }

    fn retire(&self, attempt_id: u64) {
        if self.active_attempt.load(Ordering::Acquire) == attempt_id {
            self.active_attempt.store(0, Ordering::Release);
            self.paused.store(false, Ordering::Release);
            self.clear();
        }
    }

    fn clear(&self) {
        let mut samples = self
            .samples
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        samples.clear();
        drop(samples);
        self.space_available.notify_all();
    }

    fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
        self.space_available.notify_all();
    }

    fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    fn is_current(&self, attempt_id: u64, cancelled: &AtomicBool) -> bool {
        !cancelled.load(Ordering::Acquire)
            && self.active_attempt.load(Ordering::Acquire) == attempt_id
    }

    fn push(&self, attempt_id: u64, pcm: &[f32], cancelled: &AtomicBool) -> bool {
        let mut offset = 0;
        while offset < pcm.len() {
            if !self.is_current(attempt_id, cancelled) {
                return false;
            }
            let mut samples = self
                .samples
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if !self.is_current(attempt_id, cancelled) {
                return false;
            }
            let available = self.capacity_samples.saturating_sub(samples.len());
            if available == 0 {
                let (guard, _) = self
                    .space_available
                    .wait_timeout(samples, PCM_WAIT_INTERVAL)
                    .unwrap_or_else(|error| error.into_inner());
                drop(guard);
                continue;
            }
            let end = (offset + available).min(pcm.len());
            samples.extend(pcm[offset..end].iter().copied());
            offset = end;
        }
        true
    }

    fn wait_until_empty(&self, attempt_id: u64, cancelled: &AtomicBool) -> bool {
        loop {
            if !self.is_current(attempt_id, cancelled) {
                return false;
            }
            let samples = self
                .samples
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if samples.is_empty() {
                return true;
            }
            let (guard, _) = self
                .space_available
                .wait_timeout(samples, PCM_WAIT_INTERVAL)
                .unwrap_or_else(|error| error.into_inner());
            drop(guard);
        }
    }

    fn reset_rendered_samples(&self) {
        self.rendered_samples.store(0, Ordering::Release);
    }

    fn rendered_samples(&self) -> u64 {
        self.rendered_samples.load(Ordering::Acquire)
    }

    /// 每帧输出 = 样本 × `volume/100 × duck/100`。
    ///
    /// `duck` 是 TTS 说话期间的独立压低增益（100=不压低），与 `volume` 正交：
    /// 它只影响实际输出，不同步进快照，因此 `@状态` 显示的音量永远来自 `volume`。
    fn fill<T>(&self, output: &mut [T], volume: u8, duck: u8)
    where
        T: SizedSample + FromSample<f32>,
    {
        let silence = T::from_sample(0.0_f32);
        if self.is_paused() {
            output.fill(silence);
            return;
        }

        let Ok(mut samples) = self.samples.try_lock() else {
            output.fill(silence);
            return;
        };
        let gain = (f32::from(volume) / 100.0) * (f32::from(duck) / 100.0);
        let mut consumed = 0_u64;
        for value in output {
            match samples.pop_front() {
                Some(sample) => {
                    *value = T::from_sample(sample * gain);
                    consumed += 1;
                }
                None => *value = silence,
            }
        }
        self.rendered_samples.fetch_add(consumed, Ordering::Relaxed);
        drop(samples);
        if consumed > 0 {
            self.space_available.notify_one();
        }
    }
}

enum WorkerEvent {
    Opened {
        identity: AttemptIdentity,
        duration_seconds: Option<f64>,
    },
    Started {
        identity: AttemptIdentity,
        position_seconds: Option<f64>,
    },
    /// 首帧没有可信 PTS，靠「起点 + 样本数」估了个值；后续帧出现了可信 PTS，
    /// 用「PTS − 已解码样本数」反推出真正的首帧位置并回传，供上层修正进度基准。
    Reanchored {
        identity: AttemptIdentity,
        position_seconds: Option<f64>,
    },
    Looping {
        identity: AttemptIdentity,
    },
    Failed {
        identity: AttemptIdentity,
        phase: WorkerFailurePhase,
    },
    EofDrained {
        identity: AttemptIdentity,
    },
    Retired {
        identity: AttemptIdentity,
    },
    OutputFailed(u64),
}

#[derive(Clone, Copy, Debug)]
enum WorkerFailurePhase {
    Opening,
    Decoding(DecodeFailureStage),
}

#[derive(Clone, Copy, Debug)]
enum DecodeFailureStage {
    Seek,
    PacketRead,
    SubmitPacket,
    DecoderDrain,
    Resample,
    ResamplerDrain,
    EofSignal,
    NoAudioFrames,
}

impl DecodeFailureStage {
    fn label(self) -> &'static str {
        match self {
            Self::Seek => "seek",
            Self::PacketRead => "packet_read",
            Self::SubmitPacket => "submit_packet",
            Self::DecoderDrain => "decoder_drain",
            Self::Resample => "resample",
            Self::ResamplerDrain => "resampler_drain",
            Self::EofSignal => "eof_signal",
            Self::NoAudioFrames => "no_audio_frames",
        }
    }
}

async fn run_actor(
    mut commands: mpsc::Receiver<CommandEnvelope>,
    mut worker_events: mpsc::UnboundedReceiver<WorkerEvent>,
    worker_events_tx: mpsc::UnboundedSender<WorkerEvent>,
    mut shutdown: watch::Receiver<bool>,
    snapshots: watch::Sender<PlaybackSnapshot>,
    stream: Stream,
    output: OutputRuntime,
) {
    let mut device = OutputStream::new(stream);
    let mut state = ActorState::new();
    let mut progress = tokio::time::interval(PROGRESS_POLL_INTERVAL);
    progress.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            shutdown_result = shutdown.changed() => {
                if shutdown_result.is_err() || *shutdown.borrow_and_update() {
                    shutdown_workers(&mut state, &output.audio).await;
                    break;
                }
            }
            Some(event) = worker_events.recv() => {
                match event {
                    WorkerEvent::OutputFailed(generation) => device.recover(
                        generation,
                        &mut state,
                        &snapshots,
                        &output,
                        |generation| rebuild_output_stream(&output, &worker_events_tx, generation),
                    ),
                    event => handle_worker_event(
                        event,
                        &mut state,
                        &snapshots,
                        &output,
                        &worker_events_tx,
                    ).await,
                }
            }
            Some(envelope) = commands.recv() => {
                let result = if device.stream.is_none()
                    && matches!(&envelope.command, EngineCommand::Start { .. })
                {
                    Err(EngineError::Unavailable("default audio output device failed".to_owned()))
                } else {
                    handle_command(
                        envelope.command,
                        &mut state,
                        &snapshots,
                        &output,
                        &worker_events_tx,
                    )
                };
                let _ = envelope.response_tx.send(result);
            }
            _ = progress.tick() => {
                refresh_progress(&mut state, &snapshots, &output);
                // 看门狗：回收超时的解码线程被标记为孤儿后，立即恢复排队中的起播。
                let before = state.retiring_workers.len();
                orphan_expired_retiring_workers(&mut state);
                if state.retiring_workers.len() != before {
                    maybe_start_pending(&mut state, &output, &worker_events_tx);
                }
            }
            else => {
                shutdown_workers(&mut state, &output.audio).await;
                break;
            }
        }
    }
}

struct OutputStream<S> {
    stream: Option<S>,
    generation: u64,
    rebuilt_at: Option<Instant>,
}

impl<S> OutputStream<S> {
    fn new(stream: S) -> Self {
        Self {
            stream: Some(stream),
            generation: INITIAL_OUTPUT_GENERATION,
            rebuilt_at: None,
        }
    }

    fn recover(
        &mut self,
        failed_generation: u64,
        state: &mut ActorState,
        snapshots: &watch::Sender<PlaybackSnapshot>,
        output: &OutputRuntime,
        rebuild: impl FnOnce(u64) -> Result<S, EngineError>,
    ) {
        if failed_generation != self.generation || self.stream.is_none() {
            return;
        }
        // Both streams use the same PCM buffer. Stop the old callback before starting a new one.
        drop(self.stream.take());
        self.generation += 1;
        let result = if self
            .rebuilt_at
            .is_some_and(|at| at.elapsed() < OUTPUT_REBUILD_SETTLE)
        {
            Err(EngineError::Unavailable(
                "replacement audio output failed shortly after startup".to_owned(),
            ))
        } else {
            rebuild(self.generation)
        };
        match result {
            Ok(stream) => {
                self.stream = Some(stream);
                self.rebuilt_at = Some(Instant::now());
                // Preserve the decoder, pending PCM, rendered-sample clock and pause state.
                // EngineExited is terminal to consumers, so don't publish it for a recovered swap.
                tracing::warn!("音频输出设备发生故障，已重建输出流并保留当前播放会话");
            }
            Err(error) => {
                tracing::warn!("重建音频输出流失败，播放器保持不可用：{error}");
                state.pending_launch = None;
                retire_active_worker(state, &output.audio);
                state.active = None;
                state.playback_committed = false;
                state.position_base_seconds = None;
                mark_output_lost(state);
                state.publish(snapshots);
            }
        }
    }
}

struct OutputRuntime {
    audio: Arc<PcmBuffer>,
    volume: Arc<AtomicU8>,
    /// TTS 说话期间的独立「压低增益」（0–100，100=不压低）。只作用于实际输出，
    /// 与 `volume`（用户音量/快照）解耦：`SetDuckGain` 不写 `PlaybackSnapshot.volume`。
    duck: Arc<AtomicU8>,
    format: OutputFormat,
    io_timeout: Duration,
}

fn open_output_stream(
    pcm_buffer_duration: Duration,
    io_timeout: Duration,
    worker_events_tx: mpsc::UnboundedSender<WorkerEvent>,
) -> Result<(Stream, OutputRuntime), EngineError> {
    let host = cpal::default_host();
    let device = host.default_output_device().ok_or_else(|| {
        EngineError::Unavailable("no default audio output device is available".to_owned())
    })?;
    let supported = device.default_output_config().map_err(|error| {
        EngineError::Unavailable(format!("query default audio output device: {error}"))
    })?;
    let sample_format = supported.sample_format();
    let stream_config: StreamConfig = supported.into();
    if stream_config.channels == 0 || stream_config.sample_rate == 0 {
        return Err(EngineError::Unavailable(
            "default audio output device returned an invalid format".to_owned(),
        ));
    }
    let format = OutputFormat {
        sample_rate: stream_config.sample_rate,
        channels: stream_config.channels,
    };
    let capacity_samples = (format.samples_per_second() * pcm_buffer_duration.as_secs_f64())
        .ceil()
        .max(f64::from(format.channels)) as usize;
    let output = OutputRuntime {
        audio: Arc::new(PcmBuffer::new(capacity_samples)),
        volume: Arc::new(AtomicU8::new(100)),
        duck: Arc::new(AtomicU8::new(100)),
        format,
        io_timeout,
    };
    let stream = build_output_stream(
        &device,
        stream_config,
        sample_format,
        &output,
        worker_events_tx,
        INITIAL_OUTPUT_GENERATION,
    )?;
    Ok((stream, output))
}

/// 音频设备丢失后重建 cpal 输出流：复用现有 PCM 缓冲与音量，仅重新打开默认设备。
/// 设备格式与丢失前不一致时保持不可用，避免用错误的采样率/声道播放。
fn rebuild_output_stream(
    output: &OutputRuntime,
    worker_events_tx: &mpsc::UnboundedSender<WorkerEvent>,
    generation: u64,
) -> Result<Stream, EngineError> {
    let host = cpal::default_host();
    let device = host.default_output_device().ok_or_else(|| {
        EngineError::Unavailable("no default audio output device is available".to_owned())
    })?;
    let supported = device.default_output_config().map_err(|error| {
        EngineError::Unavailable(format!("query default audio output device: {error}"))
    })?;
    let sample_format = supported.sample_format();
    let stream_config: StreamConfig = supported.into();
    if stream_config.sample_rate != output.format.sample_rate
        || stream_config.channels != output.format.channels
    {
        return Err(EngineError::Unavailable(
            "default audio output format changed after device loss".to_owned(),
        ));
    }
    let stream = build_output_stream(
        &device,
        stream_config,
        sample_format,
        output,
        worker_events_tx.clone(),
        generation,
    )?;
    stream.play().map_err(|error| {
        EngineError::Unavailable(format!("start rebuilt audio output stream: {error}"))
    })?;
    Ok(stream)
}

fn build_output_stream(
    device: &cpal::Device,
    config: StreamConfig,
    sample_format: SampleFormat,
    output: &OutputRuntime,
    worker_events_tx: mpsc::UnboundedSender<WorkerEvent>,
    generation: u64,
) -> Result<Stream, EngineError> {
    macro_rules! build {
        ($sample:ty) => {
            build_typed_output_stream::<$sample>(
                device,
                config,
                output,
                worker_events_tx,
                generation,
            )
        };
    }

    match sample_format {
        SampleFormat::I8 => build!(i8),
        SampleFormat::I16 => build!(i16),
        SampleFormat::I24 => build!(cpal::I24),
        SampleFormat::I32 => build!(i32),
        SampleFormat::I64 => build!(i64),
        SampleFormat::U8 => build!(u8),
        SampleFormat::U16 => build!(u16),
        SampleFormat::U24 => build!(cpal::U24),
        SampleFormat::U32 => build!(u32),
        SampleFormat::U64 => build!(u64),
        SampleFormat::F32 => build!(f32),
        SampleFormat::F64 => build!(f64),
        unsupported => Err(EngineError::Unavailable(format!(
            "default audio output sample format {unsupported:?} is unsupported"
        ))),
    }
}

fn build_typed_output_stream<T>(
    device: &cpal::Device,
    config: StreamConfig,
    output: &OutputRuntime,
    worker_events_tx: mpsc::UnboundedSender<WorkerEvent>,
    generation: u64,
) -> Result<Stream, EngineError>
where
    T: SizedSample + FromSample<f32>,
{
    let callback_audio = output.audio.clone();
    let callback_volume = output.volume.clone();
    let callback_duck = output.duck.clone();
    let stream_events = worker_events_tx;
    device
        .build_output_stream(
            config,
            move |output: &mut [T], _| {
                callback_audio.fill(
                    output,
                    callback_volume.load(Ordering::Relaxed),
                    callback_duck.load(Ordering::Relaxed),
                );
            },
            move |_| {
                let _ = stream_events.send(WorkerEvent::OutputFailed(generation));
            },
            None,
        )
        .map_err(|error| EngineError::Unavailable(format!("create audio output stream: {error}")))
}

fn handle_command(
    command: EngineCommand,
    state: &mut ActorState,
    snapshots: &watch::Sender<PlaybackSnapshot>,
    output: &OutputRuntime,
    worker_events_tx: &mpsc::UnboundedSender<WorkerEvent>,
) -> Result<(), EngineError> {
    match command {
        EngineCommand::Start {
            session_id,
            generation,
            song_key,
            stream,
            end_behavior,
            seek_seconds,
        } => {
            let session = SessionRef {
                session_id,
                generation,
            };
            if generation < state.snapshot.generation {
                return Err(EngineError::Rejected(format!(
                    "stale playback generation {generation}; current generation is {}",
                    state.snapshot.generation
                )));
            }
            if generation == state.snapshot.generation
                && state.snapshot.session_id == Some(session_id)
            {
                return Ok(());
            }
            if generation == state.snapshot.generation && state.snapshot.session_id.is_some() {
                return Err(EngineError::Rejected(format!(
                    "playback generation {generation} is already in use"
                )));
            }

            retire_active_worker(state, &output.audio);
            state.active = Some(ActivePlayback {
                session,
                stream: stream.clone(),
                end_behavior,
                paused: false,
                startup_seek_seconds: trustworthy_position(seek_seconds),
                stream_recovery_finished: false,
            });
            state.pending_launch = Some(PendingLaunch {
                session,
                stream,
                end_behavior,
                seek_seconds,
            });
            state.playback_committed = false;
            state.position_base_seconds = None;
            state.snapshot.generation = generation;
            state.snapshot.session_id = Some(session_id);
            state.snapshot.song_key = Some(song_key);
            state.snapshot.end_behavior = Some(end_behavior);
            state.snapshot.state = EngineState::Loading;
            state.snapshot.position_seconds = None;
            state.snapshot.duration_seconds = None;
            state.snapshot.last_end_cause = None;
            state.snapshot.error = None;
            state.snapshot.failure = None;
            state.publish(snapshots);
            maybe_start_pending(state, output, worker_events_tx);
            Ok(())
        }
        EngineCommand::RefreshStream {
            session_id,
            generation,
            stream,
        } => {
            let session = SessionRef {
                session_id,
                generation,
            };
            ensure_current_session(state, session, "stream refresh")?;
            if state.snapshot.state != EngineState::Failed {
                return Err(EngineError::Rejected(
                    "stream refresh requires a failed playback session".to_owned(),
                ));
            }
            let position = trustworthy_position(state.snapshot.position_seconds);
            let seek_seconds = position.or_else(|| {
                state
                    .active
                    .as_ref()
                    .and_then(|active| active.startup_seek_seconds)
            });
            if state.playback_committed && seek_seconds.is_none() {
                recovery_position_unknown(state, snapshots);
                return Err(EngineError::Rejected(
                    "same-track recovery position is unknown".to_owned(),
                ));
            }
            let active = state.active.as_mut().ok_or_else(|| {
                EngineError::Rejected("failed playback session is no longer active".to_owned())
            })?;
            active.stream = stream.clone();
            state.pending_launch = Some(PendingLaunch {
                session,
                stream,
                end_behavior: active.end_behavior,
                seek_seconds,
            });
            state.position_base_seconds = None;
            state.snapshot.state = EngineState::Loading;
            // 同一会话换源不是新歌。首帧前保留续播点，避免面板回零，也让本轮在
            // 打开音源或定位时失败后，下一轮仍有可信的续播位置。
            state.snapshot.position_seconds = position;
            state.snapshot.duration_seconds = None;
            state.snapshot.last_end_cause = None;
            state.snapshot.error = None;
            state.snapshot.failure = None;
            state.publish(snapshots);
            retire_active_worker(state, &output.audio);
            maybe_start_pending(state, output, worker_events_tx);
            Ok(())
        }
        EngineCommand::FinishStreamRecovery { session } => {
            ensure_current_session(state, session, "finish stream recovery")?;
            if let Some(active) = state.active.as_mut() {
                active.stream_recovery_finished = true;
            }
            if matches!(
                state.snapshot.last_end_cause,
                Some(EndCause::StreamRejected | EndCause::DecodeFailure)
            ) && let Some(failure) = state.snapshot.failure.as_mut()
                && failure.retryable
            {
                failure.retryable = false;
                state.publish(snapshots);
            }
            Ok(())
        }
        EngineCommand::Pause { session } => {
            ensure_current_session(state, session, "pause")?;
            let Some(active) = state.active.as_mut() else {
                return Err(EngineError::Rejected(
                    "pause requires a loading or playing session".to_owned(),
                ));
            };
            match state.snapshot.state {
                EngineState::Paused => return Ok(()),
                EngineState::Loading | EngineState::Playing => {}
                // 同会话的换源可能还在解析。锁存暂停意图，不把实际失败伪报成已暂停。
                EngineState::Failed
                    if matches!(
                        state.snapshot.last_end_cause,
                        Some(EndCause::StreamRejected | EndCause::DecodeFailure)
                    ) => {}
                _ => {
                    return Err(EngineError::Rejected(
                        "pause requires a loading or playing session".to_owned(),
                    ));
                }
            }
            active.paused = true;
            output.audio.set_paused(true);
            if state.snapshot.state == EngineState::Playing {
                state.snapshot.state = EngineState::Paused;
                state.publish(snapshots);
            }
            Ok(())
        }
        EngineCommand::Resume { session } => {
            ensure_current_session(state, session, "resume")?;
            let Some(active) = state.active.as_mut() else {
                return Err(EngineError::Rejected(
                    "resume requires a loading or paused session".to_owned(),
                ));
            };
            match state.snapshot.state {
                EngineState::Playing => return Ok(()),
                EngineState::Loading | EngineState::Paused => {}
                _ => {
                    return Err(EngineError::Rejected(
                        "resume requires a loading or paused session".to_owned(),
                    ));
                }
            }
            active.paused = false;
            output.audio.set_paused(false);
            if state.snapshot.state == EngineState::Paused {
                state.snapshot.state = EngineState::Playing;
                state.publish(snapshots);
            }
            Ok(())
        }
        EngineCommand::Stop { session } => {
            ensure_current_session(state, session, "stop")?;
            if state.active.is_none()
                && matches!(
                    state.snapshot.state,
                    EngineState::Idle | EngineState::Stopped
                )
            {
                return Ok(());
            }
            state.pending_launch = None;
            retire_active_worker(state, &output.audio);
            state.active = None;
            state.playback_committed = false;
            state.position_base_seconds = None;
            state.snapshot.state = EngineState::Stopped;
            state.snapshot.last_end_cause = Some(EndCause::StoppedByController);
            state.snapshot.error = None;
            state.snapshot.failure = None;
            state.publish(snapshots);
            Ok(())
        }
        EngineCommand::Seek {
            session,
            position_seconds,
        } => {
            ensure_current_session(state, session, "seek")?;
            if !position_seconds.is_finite() || position_seconds < 0.0 {
                return Err(EngineError::Rejected(
                    "seek position must be a finite non-negative number".to_owned(),
                ));
            }
            let Some(active) = state.active.as_mut() else {
                return Err(EngineError::Rejected(
                    "seek requires a playing or paused session".to_owned(),
                ));
            };
            if !matches!(
                state.snapshot.state,
                EngineState::Playing | EngineState::Paused
            ) {
                return Err(EngineError::Rejected(
                    "seek requires a playing or paused session".to_owned(),
                ));
            }
            active.startup_seek_seconds = Some(position_seconds);
            state.pending_launch = Some(PendingLaunch {
                session,
                stream: active.stream.clone(),
                end_behavior: active.end_behavior,
                seek_seconds: Some(position_seconds),
            });
            state.position_base_seconds = None;
            state.snapshot.state = EngineState::Loading;
            state.snapshot.position_seconds = None;
            state.snapshot.duration_seconds = None;
            state.snapshot.last_end_cause = None;
            state.snapshot.error = None;
            state.snapshot.failure = None;
            state.publish(snapshots);
            retire_active_worker(state, &output.audio);
            maybe_start_pending(state, output, worker_events_tx);
            Ok(())
        }
        EngineCommand::SetVolume { volume } => {
            if volume > 100 {
                return Err(EngineError::Rejected(
                    "volume must be between 0 and 100".to_owned(),
                ));
            }
            output.volume.store(volume, Ordering::Release);
            state.snapshot.volume = volume;
            state.publish(snapshots);
            Ok(())
        }
        EngineCommand::SetDuckGain { gain } => {
            if gain > 100 {
                return Err(EngineError::Rejected(
                    "duck gain must be between 0 and 100".to_owned(),
                ));
            }
            // 只改实际输出增益；**绝不**触碰 state.snapshot.volume / 不发布快照，
            // 这样 `@状态`、状态栏与持久化音量都保持原值（「不回显示」）。
            output.duck.store(gain, Ordering::Release);
            Ok(())
        }
    }
}

fn ensure_current_session(
    state: &ActorState,
    session: SessionRef,
    operation: &str,
) -> Result<(), EngineError> {
    if state.current_session_matches(session) {
        return Ok(());
    }
    Err(EngineError::Rejected(format!(
        "{operation} targets stale playback {}/{}; current playback is {}/{}",
        session.session_id,
        session.generation,
        state
            .snapshot
            .session_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "none".to_owned()),
        state.snapshot.generation,
    )))
}

fn retire_active_worker(state: &mut ActorState, audio: &PcmBuffer) {
    if let Some(worker) = state.active_worker.take() {
        worker.cancel.store(true, Ordering::Release);
        audio.retire(worker.identity.id);
        state.retiring_workers.push(RetiringWorker::new(worker));
    }
}

/// 丢弃回收超时的 worker，使其不再阻塞后续 Start/Seek。
///
/// 丢弃 `JoinHandle` 只是分离线程（`spawn_blocking` 线程继续跑到自然结束），
/// 取消位已在退休时置位，孤儿线程会在下一次 `is_current` 检查处退出。
fn orphan_expired_retiring_workers(state: &mut ActorState) {
    let now = Instant::now();
    state.retiring_workers.retain(|retiring| {
        if now < retiring.deadline {
            return true;
        }
        tracing::error!(
            attempt = retiring.worker.identity.id,
            timeout_seconds = WORKER_RETIRE_TIMEOUT.as_secs(),
            "解码线程回收超时，标记为孤儿以解除后续播放阻塞"
        );
        false
    });
}

fn maybe_start_pending(
    state: &mut ActorState,
    output: &OutputRuntime,
    worker_events_tx: &mpsc::UnboundedSender<WorkerEvent>,
) {
    // 回收中的 worker 仍会短暂阻塞新的起播（避免两个解码线程同时向输出写帧），
    // 但阻塞是有界的：超过 `WORKER_RETIRE_TIMEOUT` 仍不退出的线程被标记为
    // 孤儿并解除阻塞，保证卡死的解码线程不会让后续 Start/Seek 永久排队。
    orphan_expired_retiring_workers(state);
    if state.active_worker.is_some() || !state.retiring_workers.is_empty() {
        return;
    }
    let Some(launch) = state.pending_launch.take() else {
        return;
    };
    let Some(active) = state.active.as_ref() else {
        return;
    };
    if active.session != launch.session {
        return;
    }

    let identity = AttemptIdentity {
        id: state.next_attempt_id,
        session: launch.session,
    };
    state.next_attempt_id = state.next_attempt_id.wrapping_add(1).max(1);
    let cancel = Arc::new(AtomicBool::new(false));
    output.audio.activate(identity.id, active.paused);
    let request = WorkerRequest {
        identity,
        stream: launch.stream,
        end_behavior: launch.end_behavior,
        seek_seconds: launch.seek_seconds,
        output: output.format,
        io_timeout: output.io_timeout,
    };
    let task_audio = output.audio.clone();
    let task_cancel = cancel.clone();
    let task_events = worker_events_tx.clone();
    let task = tokio::task::spawn_blocking(move || {
        run_decode_worker(request, task_audio, task_cancel, task_events);
    });
    state.active_worker = Some(ActiveWorker {
        identity,
        cancel,
        task,
    });
}

/// 输出流无法重建时保留 `engine_unavailable`，让控制器暂停自动出队。
fn mark_output_lost(state: &mut ActorState) {
    state.snapshot.state = EngineState::Failed;
    state.snapshot.last_end_cause = Some(EndCause::EngineExited);
    state.snapshot.error = Some("default audio output device failed".to_owned());
    state.snapshot.failure = Some(Failure::new(
        "engine_unavailable",
        "default audio output device failed",
    ));
}

async fn handle_worker_event(
    event: WorkerEvent,
    state: &mut ActorState,
    snapshots: &watch::Sender<PlaybackSnapshot>,
    output: &OutputRuntime,
    worker_events_tx: &mpsc::UnboundedSender<WorkerEvent>,
) {
    match event {
        WorkerEvent::Opened {
            identity,
            duration_seconds,
        } if state.active_attempt_matches(identity) => {
            state.snapshot.duration_seconds = duration_seconds;
            state.publish(snapshots);
        }
        WorkerEvent::Started {
            identity,
            position_seconds,
        } if state.active_attempt_matches(identity) => {
            state.playback_committed = true;
            if let Some(active) = state.active.as_mut() {
                active.startup_seek_seconds = None;
            }
            // 兜底：worker 正常会用「流起点 + 已解码样本数 / 采样率」补齐缺失 PTS；
            // 万一仍无证据，也绝不让 position_base_seconds 永久为 None（否则
            // 进度/歌词永不推进，EOF 还会被误判为 DecodeFailure）。
            state.position_base_seconds =
                Some(trustworthy_position(position_seconds).unwrap_or_else(|| {
                    tracing::warn!(?position_seconds, "首帧缺少可信 PTS，播放进度基准回退为 0");
                    0.0
                }));
            state.snapshot.position_seconds = state.position_base_seconds;
            state.snapshot.state = if state.active.as_ref().is_some_and(|active| active.paused) {
                EngineState::Paused
            } else {
                EngineState::Playing
            };
            state.snapshot.error = None;
            state.snapshot.failure = None;
            state.publish(snapshots);
        }
        WorkerEvent::Reanchored {
            identity,
            position_seconds,
        } if state.active_attempt_matches(identity) => {
            // 首帧曾经没有可信 PTS（用流起点估的），现在拿到了：把进度基准平移到
            // 真实首帧位置。不做这一步，兜底起点里携带的 `start_time` 偏差会一直
            // 保留在歌词/进度上（V2）。
            let Some(reanchored) = trustworthy_position(position_seconds) else {
                return;
            };
            if !matches!(
                state.snapshot.state,
                EngineState::Playing | EngineState::Paused
            ) {
                return;
            }
            let rendered = output.audio.rendered_samples() as f64
                / output.format.samples_per_second().max(f64::MIN_POSITIVE);
            state.position_base_seconds = Some(reanchored);
            state.snapshot.position_seconds = trustworthy_position(Some(reanchored + rendered));
            state.publish(snapshots);
            tracing::debug!(
                reanchored_seconds = reanchored,
                "首帧兜底起点已用可信 PTS 校准"
            );
        }
        WorkerEvent::Looping { identity } if state.active_attempt_matches(identity) => {
            // 下一次循环从头开始。保留可信的当前位置，确保可安全刷新已过期 URL。
            state.position_base_seconds = Some(0.0);
            state.snapshot.position_seconds = Some(0.0);
            state.snapshot.state = EngineState::Loading;
            state.snapshot.last_end_cause = None;
            state.snapshot.error = None;
            state.snapshot.failure = None;
            state.publish(snapshots);
        }
        WorkerEvent::Failed { identity, phase } if state.active_attempt_matches(identity) => {
            output.audio.retire(identity.id);
            // 关掉输出后再取样：恢复应采用最后实际送出的 PCM 位置，
            // 不能回到上一次进度 tick，也不能把尚未播放的缓冲算进去。
            refresh_progress(state, snapshots, output);
            let (cause, code, message) = match phase {
                WorkerFailurePhase::Opening => (
                    EndCause::StreamRejected,
                    "stream_rejected",
                    "FFmpeg could not open the stream".to_owned(),
                ),
                WorkerFailurePhase::Decoding(stage) => (
                    EndCause::DecodeFailure,
                    "decode_failure",
                    format!("FFmpeg could not decode the stream ({})", stage.label()),
                ),
            };
            state.snapshot.state = EngineState::Failed;
            state.snapshot.last_end_cause = Some(cause);
            state.snapshot.error = Some(message.clone());
            state.snapshot.failure = Some(stream_failure(state, code, message));
            state.publish(snapshots);
        }
        WorkerEvent::EofDrained { identity } if state.active_attempt_matches(identity) => {
            refresh_progress(state, snapshots, output);
            let position = state.snapshot.position_seconds;
            let duration = state.snapshot.duration_seconds;
            let end_cause = classify_eof(&state.snapshot);
            if end_cause == EndCause::NaturalEnd && (position.is_none() || duration.is_none()) {
                // 数据已由解码器正常排空，只是缺位置/时长证据：不足以证明流被
                // 截断，按正常结束处理，但保留 warn 以便排查时间轴异常。
                tracing::warn!(
                    ?position,
                    ?duration,
                    generation = state.snapshot.generation,
                    "流正常结束但缺少位置/时长证据，按正常结束处理"
                );
            }
            state.snapshot.state = if end_cause == EndCause::NaturalEnd {
                EngineState::Stopped
            } else {
                EngineState::Failed
            };
            state.snapshot.last_end_cause = Some(end_cause);
            state.snapshot.error = (end_cause == EndCause::DecodeFailure)
                .then_some("stream ended without trustworthy completion evidence".to_owned());
            state.snapshot.failure = (end_cause == EndCause::DecodeFailure).then(|| {
                stream_failure(
                    state,
                    "decode_failure",
                    "stream ended without trustworthy completion evidence",
                )
            });
            if end_cause == EndCause::NaturalEnd {
                state.active = None;
                state.playback_committed = false;
                state.position_base_seconds = None;
            }
            state.publish(snapshots);
        }
        WorkerEvent::Retired { identity } => {
            retire_finished_worker(identity, state).await;
            maybe_start_pending(state, output, worker_events_tx);
        }
        _ => {}
    }
}

async fn retire_finished_worker(identity: AttemptIdentity, state: &mut ActorState) {
    let worker = if state
        .active_worker
        .as_ref()
        .is_some_and(|worker| worker.identity == identity)
    {
        state.active_worker.take()
    } else if let Some(index) = state
        .retiring_workers
        .iter()
        .position(|retiring| retiring.worker.identity == identity)
    {
        Some(state.retiring_workers.swap_remove(index).worker)
    } else {
        None
    };
    let Some(worker) = worker else {
        return;
    };
    // 恢复线程应该已经自然结束；仍置取消位，保证孤儿线程下次检查时退出。
    worker.cancel.store(true, Ordering::Release);
    match tokio::time::timeout(WORKER_RETIRE_TIMEOUT, worker.task).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) if error.is_cancelled() => {}
        Ok(Err(error)) => {
            tracing::error!(
                attempt = identity.id,
                %error,
                "解码线程异常结束，回收结果不可用"
            );
        }
        Err(_) => {
            // 超时：不再等待（也绝不把它留回 `retiring_workers`，否则后续
            // Start/Seek 仍会被阻塞）。取消位已置位，线程会在下一次检查时退出。
            tracing::error!(
                attempt = identity.id,
                timeout_seconds = WORKER_RETIRE_TIMEOUT.as_secs(),
                "解码线程回收超时，已标记为孤儿并继续后续播放"
            );
        }
    }
}

fn refresh_progress(
    state: &mut ActorState,
    snapshots: &watch::Sender<PlaybackSnapshot>,
    output: &OutputRuntime,
) {
    if !matches!(
        state.snapshot.state,
        EngineState::Playing | EngineState::Paused
    ) || state.active_worker.is_none()
    {
        return;
    }
    let Some(base) = state.position_base_seconds else {
        return;
    };
    let elapsed = output.audio.rendered_samples() as f64 / output.format.samples_per_second();
    let mut position = base + elapsed;
    if let Some(duration) = state.snapshot.duration_seconds {
        position = position.min(duration);
    }
    let position = trustworthy_position(Some(position));
    if state.snapshot.position_seconds != position {
        state.snapshot.position_seconds = position;
        state.publish(snapshots);
    }
}

async fn shutdown_workers(state: &mut ActorState, audio: &PcmBuffer) {
    state.pending_launch = None;
    if let Some(worker) = state.active_worker.take() {
        worker.cancel.store(true, Ordering::Release);
        audio.retire(worker.identity.id);
        state.retiring_workers.push(RetiringWorker::new(worker));
    }
    // 停机同样不能无限等：卡死的解码线程只会成为孤儿，不能把 actor 的关闭
    // 流程（最终会让 `FfmpegEngine::shutdown` 挂住）一起拖死。所有 worker 共享
    // 同一个截止时间，避免总等待时间随线程数线性增长。
    let deadline = Instant::now() + WORKER_RETIRE_TIMEOUT;
    for retiring in state.retiring_workers.drain(..) {
        let worker = retiring.worker;
        worker.cancel.store(true, Ordering::Release);
        let attempt = worker.identity.id;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            tracing::error!(attempt, "停机时解码线程回收超时，已放弃等待");
            continue;
        }
        match tokio::time::timeout(remaining, worker.task).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) if error.is_cancelled() => {}
            Ok(Err(error)) => tracing::error!(attempt, %error, "停机时解码线程异常结束"),
            Err(_) => tracing::error!(
                attempt,
                timeout_seconds = WORKER_RETIRE_TIMEOUT.as_secs(),
                "停机时解码线程回收超时，已放弃等待"
            ),
        }
    }
    audio.clear();
}

fn recovery_position_unknown(state: &mut ActorState, snapshots: &watch::Sender<PlaybackSnapshot>) {
    state.snapshot.state = EngineState::Failed;
    state.snapshot.last_end_cause = Some(EndCause::RecoveryPositionUnknown);
    state.snapshot.error = Some(
        "same-track recovery cannot resume without a trustworthy playback position".to_owned(),
    );
    state.snapshot.failure = Some(Failure::new(
        "recovery_position_unknown",
        "same-track recovery requires a trustworthy playback position",
    ));
    state.active = None;
    state.pending_launch = None;
    state.playback_committed = false;
    state.position_base_seconds = None;
    state.publish(snapshots);
}

fn stream_failure(state: &ActorState, code: &str, message: impl Into<String>) -> Failure {
    let mut failure = Failure::new(code, message);
    failure.retryable = state
        .active
        .as_ref()
        .is_some_and(|active| !active.stream_recovery_finished);
    failure
}

fn classify_eof(snapshot: &PlaybackSnapshot) -> EndCause {
    match (snapshot.position_seconds, snapshot.duration_seconds) {
        (Some(position), Some(duration))
            if position.is_finite()
                && position >= 0.0
                && duration.is_finite()
                && duration > 0.0 =>
        {
            let remaining = duration - position;
            if remaining <= 5.0 || position / duration >= 0.98 {
                EndCause::NaturalEnd
            } else {
                EndCause::DecodeFailure
            }
        }
        // 缺少位置或时长证据时，不再仅凭「没有时间轴」判失败：能走到
        // EofDrained 说明解复用器/解码器已正常排空数据（截断会先触发
        // PacketRead/Decode 失败），此时按正常结束处理，调用方记 warn。
        _ => EndCause::NaturalEnd,
    }
}

fn trustworthy_position(value: Option<f64>) -> Option<f64> {
    value.filter(|position| position.is_finite() && *position >= 0.0)
}

struct WorkerRequest {
    identity: AttemptIdentity,
    stream: StreamSource,
    end_behavior: EndBehavior,
    seek_seconds: Option<f64>,
    output: OutputFormat,
    io_timeout: Duration,
}

fn run_decode_worker(
    request: WorkerRequest,
    audio: Arc<PcmBuffer>,
    cancelled: Arc<AtomicBool>,
    events: mpsc::UnboundedSender<WorkerEvent>,
) {
    let outcome = if initialize_ffmpeg().is_err() {
        WorkerOutcome::Failed(WorkerFailurePhase::Opening)
    } else {
        decode_worker_loop(&request, &audio, &cancelled, &events)
    };
    match outcome {
        WorkerOutcome::Failed(phase) => {
            let _ = events.send(WorkerEvent::Failed {
                identity: request.identity,
                phase,
            });
        }
        WorkerOutcome::EofDrained => {
            let _ = events.send(WorkerEvent::EofDrained {
                identity: request.identity,
            });
        }
        WorkerOutcome::Cancelled => {}
    }
    let _ = events.send(WorkerEvent::Retired {
        identity: request.identity,
    });
}

enum WorkerOutcome {
    Cancelled,
    Failed(WorkerFailurePhase),
    EofDrained,
}

fn decode_worker_loop(
    request: &WorkerRequest,
    audio: &PcmBuffer,
    cancelled: &Arc<AtomicBool>,
    events: &mpsc::UnboundedSender<WorkerEvent>,
) -> WorkerOutcome {
    let mut seek_seconds = request.seek_seconds;
    loop {
        let outcome = decode_once(request, seek_seconds, audio, cancelled, events);
        match outcome {
            WorkerOutcome::EofDrained if request.end_behavior == EndBehavior::RepeatCurrent => {
                if !audio.is_current(request.identity.id, cancelled) {
                    return WorkerOutcome::Cancelled;
                }
                audio.reset_rendered_samples();
                let _ = events.send(WorkerEvent::Looping {
                    identity: request.identity,
                });
                seek_seconds = None;
            }
            outcome => return outcome,
        }
    }
}

fn decode_once(
    request: &WorkerRequest,
    seek_seconds: Option<f64>,
    audio: &PcmBuffer,
    cancelled: &Arc<AtomicBool>,
    events: &mpsc::UnboundedSender<WorkerEvent>,
) -> WorkerOutcome {
    if !audio.is_current(request.identity.id, cancelled) {
        return WorkerOutcome::Cancelled;
    }
    let options = match ffmpeg_input_options(&request.stream.headers, request.io_timeout) {
        Ok(options) => options,
        Err(()) => return WorkerOutcome::Failed(WorkerFailurePhase::Opening),
    };
    let interrupt = cancelled.clone();
    let mut input = match ffmpeg::format::input_with_interrupt_and_dictionary(
        request.stream.url.as_str(),
        move || interrupt.load(Ordering::Acquire),
        options,
    ) {
        Ok(input) => input,
        Err(_) if cancelled.load(Ordering::Acquire) => return WorkerOutcome::Cancelled,
        Err(_) => return WorkerOutcome::Failed(WorkerFailurePhase::Opening),
    };
    if !audio.is_current(request.identity.id, cancelled) {
        return WorkerOutcome::Cancelled;
    }

    let input_duration = duration_from_input(&input);
    let (stream_index, stream_time_base, stream_duration, stream_start_time, parameters) =
        match input.streams().best(ffmpeg::media::Type::Audio) {
            Some(stream) => (
                stream.index(),
                stream.time_base(),
                stream.duration(),
                stream.start_time(),
                stream.parameters(),
            ),
            None => return WorkerOutcome::Failed(WorkerFailurePhase::Opening),
        };
    let duration_seconds =
        input_duration.or_else(|| duration_from_stream(stream_duration, stream_time_base));
    let context = match ffmpeg::codec::context::Context::from_parameters(parameters) {
        Ok(context) => context,
        Err(_) => return WorkerOutcome::Failed(WorkerFailurePhase::Opening),
    };
    let mut decoder = match context.decoder().audio() {
        Ok(decoder) => decoder,
        Err(_) => return WorkerOutcome::Failed(WorkerFailurePhase::Opening),
    };
    if decoder.rate() == 0 || request.output.sample_rate == 0 || request.output.channels == 0 {
        return WorkerOutcome::Failed(WorkerFailurePhase::Opening);
    }
    let destination_layout = ffmpeg::ChannelLayout::default(i32::from(request.output.channels));
    let destination_format = ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Packed);
    let mut resampler = match ffmpeg::software::resampling::Context::get(
        decoder.format(),
        decoder.channel_layout(),
        decoder.rate(),
        destination_format,
        destination_layout,
        request.output.sample_rate,
    ) {
        Ok(resampler) => resampler,
        Err(_) => return WorkerOutcome::Failed(WorkerFailurePhase::Opening),
    };
    let _ = events.send(WorkerEvent::Opened {
        identity: request.identity,
        duration_seconds,
    });

    if let Some(seconds) = seek_seconds.filter(|seconds| *seconds > 0.0) {
        let timestamp = (seconds * f64::from(ffmpeg::ffi::AV_TIME_BASE)).round() as i64;
        if input.seek(timestamp, ..).is_err() {
            return if cancelled.load(Ordering::Acquire) {
                WorkerOutcome::Cancelled
            } else {
                WorkerOutcome::Failed(WorkerFailurePhase::Decoding(DecodeFailureStage::Seek))
            };
        }
        decoder.flush();
    }

    let mut packet = ffmpeg::Packet::empty();
    let mut started = false;
    // 首帧无 PTS 时的进度兜底：起点 + 已解码样本数 / 采样率。
    //
    // 起点优先级：seek 目标（时间轴确实从目标位置继续）> 首个可信的容器位置
    // （首帧 PTS，见 `FrameTimeline::frame_position` 的延迟锚定）> 流的
    // `start_time`。`start_time` 只作最后兜底：它不是「首帧位置」，在带 edit
    // list 的 MP4 / 部分 TS 上可能非零甚至与首帧相差整段静音，直接采用会让
    // 歌词整体偏移一个固定量；这里只作为两者都拿不到时的估计。
    let stream_start_seconds =
        timestamp_to_seconds(Some(stream_start_time), stream_time_base).unwrap_or(0.0);
    let fallback_start_seconds = seek_seconds
        .filter(|seconds| *seconds > 0.0)
        .unwrap_or(stream_start_seconds);
    let mut timeline = FrameTimeline::new(fallback_start_seconds, request.output.sample_rate);
    let mut consecutive_invalid_packets = 0_usize;
    loop {
        if !audio.is_current(request.identity.id, cancelled) {
            return WorkerOutcome::Cancelled;
        }
        match packet.read(&mut input) {
            Ok(()) => {
                if packet.stream() != stream_index {
                    continue;
                }
                match submit_packet(&mut decoder, &packet, &mut consecutive_invalid_packets) {
                    PacketSubmit::Accepted => {}
                    PacketSubmit::SkipInvalid => continue,
                    PacketSubmit::Failed => {
                        return decode_error_outcome(cancelled, DecodeFailureStage::SubmitPacket);
                    }
                }
                match drain_decoder_frames(
                    &mut decoder,
                    &mut resampler,
                    stream_time_base,
                    request.identity,
                    audio,
                    cancelled,
                    events,
                    &mut started,
                    &mut timeline,
                    false,
                ) {
                    FrameDrain::Continue => {}
                    FrameDrain::Cancelled => return WorkerOutcome::Cancelled,
                    FrameDrain::Failed(stage) => {
                        return WorkerOutcome::Failed(WorkerFailurePhase::Decoding(stage));
                    }
                }
            }
            Err(ffmpeg::Error::Eof) => break,
            Err(_) if cancelled.load(Ordering::Acquire) => return WorkerOutcome::Cancelled,
            Err(_) => {
                return WorkerOutcome::Failed(WorkerFailurePhase::Decoding(
                    DecodeFailureStage::PacketRead,
                ));
            }
        }
    }

    match decoder.send_eof() {
        Ok(()) | Err(ffmpeg::Error::Eof) => {}
        Err(_) => return decode_error_outcome(cancelled, DecodeFailureStage::EofSignal),
    }
    match drain_decoder_frames(
        &mut decoder,
        &mut resampler,
        stream_time_base,
        request.identity,
        audio,
        cancelled,
        events,
        &mut started,
        &mut timeline,
        true,
    ) {
        FrameDrain::Continue => {}
        FrameDrain::Cancelled => return WorkerOutcome::Cancelled,
        FrameDrain::Failed(stage) => {
            return WorkerOutcome::Failed(WorkerFailurePhase::Decoding(stage));
        }
    }
    match flush_resampler(
        &mut resampler,
        request.identity,
        audio,
        cancelled,
        events,
        &mut started,
        &mut timeline,
    ) {
        FrameDrain::Continue => {}
        FrameDrain::Cancelled => return WorkerOutcome::Cancelled,
        FrameDrain::Failed(stage) => {
            return WorkerOutcome::Failed(WorkerFailurePhase::Decoding(stage));
        }
    }
    if !started {
        return WorkerOutcome::Failed(WorkerFailurePhase::Decoding(
            DecodeFailureStage::NoAudioFrames,
        ));
    }
    if audio.wait_until_empty(request.identity.id, cancelled) {
        WorkerOutcome::EofDrained
    } else {
        WorkerOutcome::Cancelled
    }
}

fn decode_error_outcome(cancelled: &AtomicBool, stage: DecodeFailureStage) -> WorkerOutcome {
    if cancelled.load(Ordering::Acquire) {
        WorkerOutcome::Cancelled
    } else {
        WorkerOutcome::Failed(WorkerFailurePhase::Decoding(stage))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PacketSubmit {
    Accepted,
    SkipInvalid,
    Failed,
}

fn classify_packet_submit(
    result: Result<(), ffmpeg::Error>,
    consecutive_invalid_packets: &mut usize,
) -> PacketSubmit {
    match result {
        Ok(()) => {
            *consecutive_invalid_packets = 0;
            PacketSubmit::Accepted
        }
        Err(ffmpeg::Error::InvalidData) => {
            *consecutive_invalid_packets = consecutive_invalid_packets.saturating_add(1);
            if *consecutive_invalid_packets <= MAX_CONSECUTIVE_INVALID_PACKETS {
                PacketSubmit::SkipInvalid
            } else {
                PacketSubmit::Failed
            }
        }
        Err(_) => PacketSubmit::Failed,
    }
}

fn submit_packet(
    decoder: &mut ffmpeg::decoder::Audio,
    packet: &ffmpeg::Packet,
    consecutive_invalid_packets: &mut usize,
) -> PacketSubmit {
    classify_packet_submit(decoder.send_packet(packet), consecutive_invalid_packets)
}

enum FrameDrain {
    Continue,
    Cancelled,
    Failed(DecodeFailureStage),
}

#[allow(clippy::too_many_arguments)]
fn drain_decoder_frames(
    decoder: &mut ffmpeg::decoder::Audio,
    resampler: &mut ffmpeg::software::resampling::Context,
    time_base: ffmpeg::Rational,
    identity: AttemptIdentity,
    audio: &PcmBuffer,
    cancelled: &AtomicBool,
    events: &mpsc::UnboundedSender<WorkerEvent>,
    started: &mut bool,
    timeline: &mut FrameTimeline,
    draining_at_eof: bool,
) -> FrameDrain {
    let mut decoded = ffmpeg::frame::Audio::empty();
    let mut eof_drain_eagain = false;
    loop {
        match decoder.receive_frame(&mut decoded) {
            Ok(()) => match resample_and_enqueue(
                &decoded, time_base, resampler, identity, audio, cancelled, events, started,
                timeline,
            ) {
                FrameDrain::Continue => {}
                result => return result,
            },
            Err(ffmpeg::Error::Eof) => return FrameDrain::Continue,
            Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::error::EAGAIN => {
                if !draining_at_eof {
                    return FrameDrain::Continue;
                }
                if eof_drain_eagain {
                    return FrameDrain::Failed(DecodeFailureStage::DecoderDrain);
                }
                // 部分解码器在 NULL 数据包后、报告 EOF 前会先返回一次 EAGAIN。
                // 重试一次，避免将延迟帧队列误判为流被截断。
                eof_drain_eagain = true;
            }
            Err(_) if cancelled.load(Ordering::Acquire) => return FrameDrain::Cancelled,
            Err(_) => return FrameDrain::Failed(DecodeFailureStage::DecoderDrain),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn resample_and_enqueue(
    decoded: &ffmpeg::frame::Audio,
    time_base: ffmpeg::Rational,
    resampler: &mut ffmpeg::software::resampling::Context,
    identity: AttemptIdentity,
    audio: &PcmBuffer,
    cancelled: &AtomicBool,
    events: &mpsc::UnboundedSender<WorkerEvent>,
    started: &mut bool,
    timeline: &mut FrameTimeline,
) -> FrameDrain {
    let position_seconds = timestamp_to_seconds(decoded.timestamp(), time_base);
    let mut converted = ffmpeg::frame::Audio::empty();
    if resampler.run(decoded, &mut converted).is_err() {
        return if cancelled.load(Ordering::Acquire) {
            FrameDrain::Cancelled
        } else {
            FrameDrain::Failed(DecodeFailureStage::Resample)
        };
    }
    enqueue_resampled_frame(
        &converted,
        position_seconds,
        identity,
        audio,
        cancelled,
        events,
        started,
        timeline,
    )
}

#[allow(clippy::too_many_arguments)]
fn flush_resampler(
    resampler: &mut ffmpeg::software::resampling::Context,
    identity: AttemptIdentity,
    audio: &PcmBuffer,
    cancelled: &AtomicBool,
    events: &mpsc::UnboundedSender<WorkerEvent>,
    started: &mut bool,
    timeline: &mut FrameTimeline,
) -> FrameDrain {
    loop {
        if resampler.delay().is_none() {
            return FrameDrain::Continue;
        }
        let mut converted = ffmpeg::frame::Audio::empty();
        converted.set_format(resampler.output().format);
        converted.set_channel_layout(resampler.output().channel_layout);
        let delay = match resampler.flush(&mut converted) {
            Ok(delay) => delay,
            Err(_) if cancelled.load(Ordering::Acquire) => return FrameDrain::Cancelled,
            Err(_) => return FrameDrain::Failed(DecodeFailureStage::ResamplerDrain),
        };
        if converted.samples() == 0 {
            return FrameDrain::Continue;
        }
        match enqueue_resampled_frame(
            &converted, None, identity, audio, cancelled, events, started, timeline,
        ) {
            FrameDrain::Continue => {}
            result => return result,
        }
        if delay.is_none() {
            return FrameDrain::Continue;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn enqueue_resampled_frame(
    frame: &ffmpeg::frame::Audio,
    position_seconds: Option<f64>,
    identity: AttemptIdentity,
    audio: &PcmBuffer,
    cancelled: &AtomicBool,
    events: &mpsc::UnboundedSender<WorkerEvent>,
    started: &mut bool,
    timeline: &mut FrameTimeline,
) -> FrameDrain {
    if frame.samples() == 0 {
        return FrameDrain::Continue;
    }
    let samples = frame.plane::<f32>(0);
    if samples.is_empty() {
        return FrameDrain::Continue;
    }
    if !audio.push(identity.id, samples, cancelled) {
        return FrameDrain::Cancelled;
    }
    if !*started {
        *started = true;
        // 首帧无有效 PTS（NOPTS/负值/仅重采样器尾样本）时用时间轴兜底：
        // 位置取「本帧起始」——记录样本数之前的值，首帧即起点。
        let trusted = trustworthy_position(position_seconds);
        if trusted.is_none() {
            tracing::debug!(
                fallback_seconds = timeline.position_seconds(),
                "首帧缺少有效 PTS，使用流起点与已解码样本数推算播放进度"
            );
        }
        let position_seconds = timeline.frame_position(position_seconds);
        let _ = events.send(WorkerEvent::Started {
            identity,
            position_seconds: Some(position_seconds),
        });
        // 首帧就有可信 PTS：直接锚定，后续帧的兜底推算与它同一条时间轴。
        if timeline.anchor_on_pts(trusted) {
            tracing::trace!(
                start_seconds = timeline.start_seconds,
                "首帧 PTS 可信，已锚定时间轴起点"
            );
        }
    } else if timeline.anchor_on_pts(position_seconds) {
        // 首帧无 PTS、后续帧才出现可信 PTS（很常见）：此时用「本帧 PTS − 已解码
        // 样本数」反推真正的**首帧**起点，纠正 `stream.start_time()` 带来的固定
        // 偏移。上层进度基准是首帧发布的值，必须同步修正，否则歌词会整体偏移。
        let corrected = timeline.start_seconds;
        let _ = events.send(WorkerEvent::Reanchored {
            identity,
            position_seconds: Some(corrected),
        });
        tracing::debug!(
            corrected_seconds = corrected,
            "用后续可信 PTS 校准了首帧兜底起点"
        );
    }
    // 位置兜底只服务首帧；样本计数用于后续帧的推算（当前不发送，保持通用）。
    timeline.record_frame(frame.samples());
    FrameDrain::Continue
}

fn initialize_ffmpeg() -> Result<(), EngineError> {
    if FFMPEG_INITIALIZED
        .get_or_init(|| {
            // 否则 FFmpeg 的进程级日志可能在执行器分类错误前输出带签名的输入 URL 或请求头。
            ffmpeg::log::set_level(ffmpeg::log::Level::Quiet);
            ffmpeg::init().map_err(|_| ())?;
            ffmpeg::format::network::init();
            Ok(())
        })
        .is_err()
    {
        return Err(EngineError::Unavailable(
            "initialize FFmpeg runtime".to_owned(),
        ));
    }
    Ok(())
}

fn ffmpeg_input_options(
    headers: &BTreeMap<String, String>,
    io_timeout: Duration,
) -> Result<ffmpeg::Dictionary<'_>, ()> {
    let io_timeout_us = u64::try_from(io_timeout.as_micros()).map_err(|_| ())?;
    if io_timeout_us == 0 {
        return Err(());
    }
    let mut options = ffmpeg::Dictionary::new();
    options.set("rw_timeout", &io_timeout_us.to_string());
    if let Some(headers) = ffmpeg_http_headers(headers)? {
        options.set("headers", &headers);
    }
    Ok(options)
}

fn ffmpeg_http_headers(headers: &BTreeMap<String, String>) -> Result<Option<String>, ()> {
    if headers.is_empty() {
        return Ok(None);
    }
    let mut serialized = String::new();
    for (name, value) in headers {
        if !is_http_token(name) || value.contains(['\r', '\n', '\0']) {
            return Err(());
        }
        serialized.push_str(name);
        serialized.push_str(": ");
        serialized.push_str(value);
        serialized.push_str("\r\n");
    }
    Ok(Some(serialized))
}

fn is_http_token(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn duration_from_input(input: &ffmpeg::format::context::Input) -> Option<f64> {
    let duration = input.duration();
    (duration > 0)
        .then(|| duration as f64 / f64::from(ffmpeg::ffi::AV_TIME_BASE))
        .filter(|duration| duration.is_finite() && *duration > 0.0)
}

fn duration_from_stream(duration: i64, time_base: ffmpeg::Rational) -> Option<f64> {
    (duration > 0)
        .then(|| duration as f64 * f64::from(time_base))
        .filter(|duration| duration.is_finite() && *duration > 0.0)
}

fn timestamp_to_seconds(timestamp: Option<i64>, time_base: ffmpeg::Rational) -> Option<f64> {
    timestamp
        .map(|timestamp| timestamp as f64 * f64::from(time_base))
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
}

/// 首帧缺少有效 PTS 时的时间轴兜底，并允许用后续可信 PTS 回头校准起点。
///
/// 部分容器/编码的首帧 `best_effort_timestamp` 是 `AV_NOPTS_VALUE`，seek 后
/// 也可能是负值，甚至只有重采样器尾样本（PTS 为 `None`）。没有兜底时
/// `position_base_seconds` 会永久为 `None`，进度与歌词不再推进，EOF 还会因
/// 「缺位置证据」被误判为 `DecodeFailure`。
///
/// 推算口径：`起点 + 已解码样本数 / 采样率`。起点不是一次定死的：
/// 首个**可信 PTS**（通常是紧接着的那一帧）会把它平移到「本帧起始 == PTS」，
/// 从而把已解码样本数换算成绝对位置。因此 `stream.start_time()` 只在整条流
/// 从未给出可信 PTS 时才真正生效——它是「流的起点」，不是「首帧的位置」，
/// 在带 edit list 的 MP4 / 部分 TS 上二者可能相差一段固定偏移，直接采用会让
/// 进度与歌词整体偏移。
struct FrameTimeline {
    start_seconds: f64,
    sample_rate: u32,
    samples: u64,
    /// 起点是否已由可信 PTS 校准；校准后不再改动，避免后续 PTS 抖动。
    anchored: bool,
}

/// 允许用可信 PTS 反推首帧起点的最长窗口（已解码秒数）。
///
/// 超窗后不再动时间轴：太晚的修正会被用户感知成进度跳变，也更容易撞上中途的
/// 时间戳不连续，用它改历史起点反而更危险。
const REANCHOR_WINDOW_SECONDS: u64 = 2;

impl FrameTimeline {
    fn new(start_seconds: f64, sample_rate: u32) -> Self {
        Self {
            start_seconds: start_seconds.max(0.0),
            sample_rate,
            samples: 0,
            anchored: false,
        }
    }

    fn position_seconds(&self) -> f64 {
        self.start_seconds + self.samples as f64 / f64::from(self.sample_rate.max(1))
    }

    /// 记录本帧解码出的每声道样本数（在计算完本帧起始位置之后调用）。
    fn record_frame(&mut self, frame_samples: usize) {
        self.samples = self.samples.saturating_add(frame_samples as u64);
    }

    /// 用可信 PTS 校准起点：令「本帧起始（`samples` 处）== `position_seconds`」。
    ///
    /// 返回 `true` 表示本次完成了首次校准（起点可能变化），调用方可据此决定是否
    /// 通知上层修正已发布的进度基准。已校准或 PTS 不可信时返回 `false`。
    ///
    /// 只允许在开头很短的窗口内校准：越晚校准，修正量越可能被用户感知为进度
    /// 跳变，而且越可能撞上中途的时间戳不连续。窗口外的值只用于当前帧位置，
    /// 不再改动时间轴。
    fn anchor_on_pts(&mut self, position_seconds: Option<f64>) -> bool {
        if self.anchored {
            return false;
        }
        let Some(position) = trustworthy_position(position_seconds) else {
            return false;
        };
        let window_samples =
            u64::from(self.sample_rate.max(1)).saturating_mul(REANCHOR_WINDOW_SECONDS);
        if self.samples > window_samples {
            return false;
        }
        self.start_seconds =
            (position - self.samples as f64 / f64::from(self.sample_rate.max(1))).max(0.0);
        self.anchored = true;
        true
    }

    /// 取本帧起始位置：优先用容器给出的 PTS，缺失时用样本数推算。
    fn frame_position(&self, position_seconds: Option<f64>) -> f64 {
        trustworthy_position(position_seconds).unwrap_or_else(|| self.position_seconds())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    use std::sync::mpsc as std_mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use ffmpeg_next as ffmpeg;
    use tokio::sync::{mpsc, watch};
    use url::Url;
    use uuid::Uuid;

    use crate::domain::SongKey;

    use super::{
        ActivePlayback, ActiveWorker, ActorState, AttemptIdentity, AudioEngine, DecodeFailureStage,
        EndBehavior, EndCause, EngineCommand, EngineError, EngineState, FrameDrain, FrameTimeline,
        INITIAL_OUTPUT_GENERATION, MAX_CONSECUTIVE_INVALID_PACKETS, OutputFormat, OutputRuntime,
        OutputStream, PacketSubmit, PcmBuffer, PendingLaunch, PlaybackSnapshot,
        REANCHOR_WINDOW_SECONDS, RetiringWorker, SessionRef, StreamSource, WORKER_RETIRE_TIMEOUT,
        WorkerEvent, WorkerFailurePhase, WorkerRequest, classify_eof, classify_packet_submit,
        ffmpeg_http_headers, ffmpeg_input_options, flush_resampler, handle_command,
        handle_worker_event, initialize_ffmpeg, maybe_start_pending,
        orphan_expired_retiring_workers, refresh_progress, run_decode_worker,
    };

    fn stream() -> StreamSource {
        StreamSource {
            url: Url::parse("https://media.example.test/track.m4s").unwrap(),
            headers: BTreeMap::new(),
            expires_at_epoch_ms: None,
        }
    }

    fn output() -> OutputRuntime {
        OutputRuntime {
            audio: Arc::new(PcmBuffer::new(96_000)),
            volume: Arc::new(AtomicU8::new(100)),
            duck: Arc::new(AtomicU8::new(100)),
            format: OutputFormat {
                sample_rate: 48_000,
                channels: 2,
            },
            io_timeout: Duration::from_secs(15),
        }
    }

    /// 实际输出 = 样本 × volume/100 × duck/100：volume=80、duck=30 → 0.8×0.3=0.24。
    #[test]
    fn fill_applies_volume_and_duck_gain_product() {
        let buffer = PcmBuffer::new(8);
        buffer.activate(1, false);
        let cancelled = AtomicBool::new(false);
        assert!(buffer.push(1, &[1.0_f32, 1.0, 1.0, 1.0], &cancelled));
        let mut out = vec![0.0_f32; 4];
        buffer.fill(&mut out, 80, 30);
        for value in out {
            assert!(
                (value - 0.24).abs() < 1e-6,
                "期望 0.8*0.3=0.24，实际 {value}"
            );
        }
    }

    #[test]
    fn fill_gain_defaults_to_full_when_volume_and_duck_are_100() {
        let buffer = PcmBuffer::new(8);
        buffer.activate(1, false);
        let cancelled = AtomicBool::new(false);
        assert!(buffer.push(1, &[0.5_f32, -0.25], &cancelled));
        let mut out = vec![0.0_f32; 2];
        buffer.fill(&mut out, 100, 100);
        assert!((out[0] - 0.5).abs() < 1e-6);
        assert!((out[1] + 0.25).abs() < 1e-6);
    }

    /// 关键不变量：`SetDuckGain` 只改实际 duck 增益，**不修改** `snapshot.volume`
    /// （`@状态`/持久化音量不变）；对照 `SetVolume` 会改 snapshot.volume。
    #[test]
    fn set_duck_gain_does_not_change_snapshot_volume_while_set_volume_does() {
        let output = output();
        let mut state = ActorState::new();
        state.snapshot.volume = 80;
        let (snapshots, _snapshot_rx) = watch::channel(state.snapshot.clone());
        let (worker_tx, _worker_rx) = mpsc::unbounded_channel();

        handle_command(
            EngineCommand::SetDuckGain { gain: 30 },
            &mut state,
            &snapshots,
            &output,
            &worker_tx,
        )
        .unwrap();
        assert_eq!(output.duck.load(Ordering::Acquire), 30);
        assert_eq!(
            state.snapshot.volume, 80,
            "SetDuckGain 不得修改 snapshot.volume（不回显示）"
        );

        // 反例对照：SetVolume 会改 snapshot.volume。
        handle_command(
            EngineCommand::SetVolume { volume: 60 },
            &mut state,
            &snapshots,
            &output,
            &worker_tx,
        )
        .unwrap();
        assert_eq!(
            state.snapshot.volume, 60,
            "SetVolume 应当修改 snapshot.volume"
        );
    }

    /// SetDuckGain 不得发布快照（否则 Web/monitor 会看到音量变化）；
    /// 对照 SetVolume 会发布。
    #[test]
    fn set_duck_gain_does_not_publish_a_snapshot() {
        let output = output();
        let mut state = ActorState::new();
        state.snapshot.volume = 80;
        let (snapshots, mut rx) = watch::channel(state.snapshot.clone());
        let (worker_tx, _worker_rx) = mpsc::unbounded_channel();
        rx.borrow_and_update();

        handle_command(
            EngineCommand::SetDuckGain { gain: 30 },
            &mut state,
            &snapshots,
            &output,
            &worker_tx,
        )
        .unwrap();
        assert_eq!(output.duck.load(Ordering::Acquire), 30);
        assert_eq!(state.snapshot.volume, 80);
        assert!(
            !rx.has_changed().unwrap(),
            "SetDuckGain 不得发布快照（不改状态/不落库）"
        );

        // 对照：SetVolume 会发布快照。
        handle_command(
            EngineCommand::SetVolume { volume: 80 },
            &mut state,
            &snapshots,
            &output,
            &worker_tx,
        )
        .unwrap();
        assert!(rx.has_changed().unwrap(), "SetVolume 应发布快照");
    }

    #[test]
    fn output_runtime_duck_defaults_to_100() {
        assert_eq!(
            output().duck.load(Ordering::Acquire),
            100,
            "duck 默认 100（不压低）"
        );
    }

    #[test]
    fn set_duck_gain_rejects_out_of_range() {
        let output = output();
        let mut state = ActorState::new();
        let (snapshots, _rx) = watch::channel(state.snapshot.clone());
        let (worker_tx, _worker_rx) = mpsc::unbounded_channel();
        let error = handle_command(
            EngineCommand::SetDuckGain { gain: 101 },
            &mut state,
            &snapshots,
            &output,
            &worker_tx,
        )
        .unwrap_err();
        assert!(matches!(error, EngineError::Rejected(_)));
        assert_eq!(
            output.duck.load(Ordering::Acquire),
            100,
            "非法值不得改动 duck"
        );
    }

    fn active_state(session: SessionRef, engine_state: EngineState) -> ActorState {
        let song_key = SongKey::new("bilibili", "BV1us411d75p").unwrap();
        ActorState {
            snapshot: PlaybackSnapshot {
                generation: session.generation,
                session_id: Some(session.session_id),
                state: engine_state,
                song_key: Some(song_key),
                end_behavior: Some(EndBehavior::NotifyController),
                ..PlaybackSnapshot::default()
            },
            active: Some(ActivePlayback {
                session,
                stream: stream(),
                end_behavior: EndBehavior::NotifyController,
                paused: false,
                startup_seek_seconds: None,
                stream_recovery_finished: false,
            }),
            active_worker: None,
            retiring_workers: Vec::new(),
            pending_launch: None,
            playback_committed: false,
            position_base_seconds: Some(0.0),
            next_attempt_id: 2,
        }
    }

    #[test]
    fn stale_stop_cannot_replace_the_current_ffmpeg_session() {
        let current = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 2,
        };
        let mut state = active_state(current, EngineState::Playing);
        let output = output();
        let (snapshots, _) = watch::channel(PlaybackSnapshot::default());
        let (events, _) = mpsc::unbounded_channel();

        let result = handle_command(
            EngineCommand::Stop {
                session: SessionRef {
                    session_id: Uuid::new_v4(),
                    generation: 1,
                },
            },
            &mut state,
            &snapshots,
            &output,
            &events,
        );

        assert!(matches!(result, Err(EngineError::Rejected(message)) if message.contains("stale")));
        assert_eq!(state.snapshot.session_id, Some(current.session_id));
        assert_eq!(state.snapshot.state, EngineState::Playing);
    }

    #[test]
    fn pause_and_resume_update_the_pcm_gate_and_snapshot() {
        let session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 1,
        };
        let mut state = active_state(session, EngineState::Playing);
        let output = output();
        let (snapshots, _) = watch::channel(PlaybackSnapshot::default());
        let (events, _) = mpsc::unbounded_channel();

        handle_command(
            EngineCommand::Pause { session },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .unwrap();
        assert_eq!(state.snapshot.state, EngineState::Paused);
        assert!(output.audio.is_paused());

        handle_command(
            EngineCommand::Resume { session },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .unwrap();
        assert_eq!(state.snapshot.state, EngineState::Playing);
        assert!(!output.audio.is_paused());
    }

    #[tokio::test]
    async fn worker_failure_silences_buffered_pcm_and_captures_rendered_position() {
        let session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 1,
        };
        let mut state = active_state(session, EngineState::Playing);
        state.playback_committed = true;
        let output = output();
        output.audio.activate(1, false);
        state.active_worker = Some(ActiveWorker {
            identity: AttemptIdentity { id: 1, session },
            cancel: Arc::new(AtomicBool::new(false)),
            task: tokio::spawn(async {}),
        });
        let cancelled = AtomicBool::new(false);
        // 模拟上次进度 tick 后已输出半秒，缓冲中还留半秒。
        assert!(output.audio.push(1, &vec![0.25; 96_000], &cancelled));
        output.audio.fill(&mut vec![0.0_f32; 48_000], 100, 100);
        state.position_base_seconds = Some(42.0);
        state.snapshot.position_seconds = Some(42.0);
        let (snapshots, _) = watch::channel(PlaybackSnapshot::default());
        let (events, _) = mpsc::unbounded_channel();

        handle_worker_event(
            WorkerEvent::Failed {
                identity: AttemptIdentity { id: 1, session },
                phase: WorkerFailurePhase::Decoding(DecodeFailureStage::PacketRead),
            },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .await;

        assert_eq!(state.snapshot.state, EngineState::Failed);
        assert_eq!(state.snapshot.position_seconds, Some(42.5));
        assert!(state.snapshot.failure.as_ref().unwrap().retryable);
        assert_eq!(output.audio.active_attempt.load(Ordering::Acquire), 0);
        assert!(
            output
                .audio
                .samples
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty()
        );
        handle_command(
            EngineCommand::RefreshStream {
                session_id: session.session_id,
                generation: session.generation,
                stream: stream(),
            },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .unwrap();
        assert_eq!(state.snapshot.state, EngineState::Loading);
        assert_eq!(state.snapshot.position_seconds, Some(42.5));
        assert_eq!(state.pending_launch.unwrap().seek_seconds, Some(42.5));
    }

    #[tokio::test]
    async fn output_rebuild_preserves_paused_session_pcm_and_checkpoint() {
        let session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 1,
        };
        let mut state = active_state(session, EngineState::Playing);
        state.playback_committed = true;
        state.position_base_seconds = Some(42.0);
        state.snapshot.position_seconds = Some(42.0);
        let output = output();
        output.audio.activate(1, false);
        let cancel = Arc::new(AtomicBool::new(false));
        state.active_worker = Some(ActiveWorker {
            identity: AttemptIdentity { id: 1, session },
            cancel: cancel.clone(),
            task: tokio::spawn(async {}),
        });
        assert!(output.audio.push(1, &vec![0.25; 48_000], &cancel));
        output.audio.fill(&mut [0.0_f32; 24_000], 100, 100);
        let (snapshots, mut receiver) = watch::channel(state.snapshot.clone());
        let (events, _) = mpsc::unbounded_channel();
        handle_command(
            EngineCommand::Pause { session },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .unwrap();
        assert_eq!(receiver.borrow_and_update().state, EngineState::Paused);

        // Fake only the physical device. Run the production rebuild/retention decision.
        let mut device = OutputStream::new(());
        device.recover(
            INITIAL_OUTPUT_GENERATION,
            &mut state,
            &snapshots,
            &output,
            |generation| {
                assert_eq!(generation, INITIAL_OUTPUT_GENERATION + 1);
                Ok(())
            },
        );
        assert!(!receiver.has_changed().unwrap());
        assert!(state.current_session_matches(session));
        assert!(state.playback_committed);
        assert!(state.active_attempt_matches(AttemptIdentity { id: 1, session }));
        assert!(!cancel.load(Ordering::Acquire));

        // The old callback can already have queued a second error when the stream was dropped.
        device.recover(
            INITIAL_OUTPUT_GENERATION,
            &mut state,
            &snapshots,
            &output,
            |_| panic!("stale stream error must not trigger another rebuild"),
        );
        let mut pcm = [1.0_f32; 2];
        output.audio.fill(&mut pcm, 100, 100);
        assert_eq!(pcm, [0.0; 2]);
        refresh_progress(&mut state, &snapshots, &output);
        assert_eq!(receiver.borrow().position_seconds, Some(42.25));
        handle_command(
            EngineCommand::Resume { session },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .unwrap();
        assert_eq!(receiver.borrow().state, EngineState::Playing);
        output.audio.fill(&mut pcm, 100, 100);
        assert_eq!(pcm, [0.25; 2]);
        refresh_progress(&mut state, &snapshots, &output);
        assert!(receiver.borrow().position_seconds.unwrap() > 42.25);
    }

    #[test]
    fn output_rebuild_does_not_replace_a_pending_seek() {
        let session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 1,
        };
        let mut state = active_state(session, EngineState::Loading);
        state.pending_launch = Some(PendingLaunch {
            session,
            stream: stream(),
            end_behavior: EndBehavior::NotifyController,
            seek_seconds: Some(37.0),
        });
        let (snapshots, receiver) = watch::channel(state.snapshot.clone());
        let mut device = OutputStream::new(());
        device.recover(
            INITIAL_OUTPUT_GENERATION,
            &mut state,
            &snapshots,
            &output(),
            |_| Ok(()),
        );
        assert_eq!(receiver.borrow().state, EngineState::Loading);
        let launch = state.pending_launch.unwrap();
        assert_eq!(launch.session, session);
        assert_eq!(launch.seek_seconds, Some(37.0));
    }

    #[tokio::test]
    async fn failed_output_rebuild_remains_observably_unavailable() {
        let session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 1,
        };
        for asynchronous_start_failure in [false, true] {
            let mut state = active_state(session, EngineState::Playing);
            let output = output();
            output.audio.activate(1, false);
            let cancel = Arc::new(AtomicBool::new(false));
            state.active_worker = Some(ActiveWorker {
                identity: AttemptIdentity { id: 1, session },
                cancel: cancel.clone(),
                task: tokio::spawn(async {}),
            });
            let (snapshots, receiver) = watch::channel(state.snapshot.clone());
            let mut device = OutputStream::new(());
            if asynchronous_start_failure {
                device.recover(
                    INITIAL_OUTPUT_GENERATION,
                    &mut state,
                    &snapshots,
                    &output,
                    |_| Ok(()),
                );
                device.recover(
                    INITIAL_OUTPUT_GENERATION + 1,
                    &mut state,
                    &snapshots,
                    &output,
                    |_| panic!("immediate startup errors must not start a rebuild loop"),
                );
            } else {
                device.recover(
                    INITIAL_OUTPUT_GENERATION,
                    &mut state,
                    &snapshots,
                    &output,
                    |_| Err(EngineError::Unavailable("no matching device".to_owned())),
                );
            }
            let published = receiver.borrow();
            assert_eq!(published.state, EngineState::Failed);
            assert_eq!(published.last_end_cause, Some(EndCause::EngineExited));
            let failure = published.failure.as_ref().unwrap();
            assert_eq!(failure.code, "engine_unavailable");
            assert!(!failure.retryable);
            assert!(state.active.is_none());
            assert!(device.stream.is_none());
            assert!(cancel.load(Ordering::Acquire));
        }
    }

    #[tokio::test]
    async fn cancelling_a_stalled_http_open_finishes_within_the_io_deadline() {
        initialize_ffmpeg().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = std_mpsc::channel();
        let (release_tx, release_rx) = std_mpsc::channel();
        let server = thread::spawn(move || {
            if listener.accept().is_ok() {
                let _ = accepted_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            }
        });
        let session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 1,
        };
        let identity = AttemptIdentity { id: 1, session };
        let audio = Arc::new(PcmBuffer::new(96_000));
        audio.activate(identity.id, false);
        let cancelled = Arc::new(AtomicBool::new(false));
        let (events, _) = mpsc::unbounded_channel();
        let request = WorkerRequest {
            identity,
            stream: StreamSource {
                url: Url::parse(&format!("http://{address}/stalled.mp3")).unwrap(),
                headers: BTreeMap::new(),
                expires_at_epoch_ms: None,
            },
            end_behavior: EndBehavior::NotifyController,
            seek_seconds: None,
            output: OutputFormat {
                sample_rate: 48_000,
                channels: 2,
            },
            io_timeout: Duration::from_secs(1),
        };
        let task_audio = audio.clone();
        let task_cancelled = cancelled.clone();
        let task = tokio::task::spawn_blocking(move || {
            run_decode_worker(request, task_audio, task_cancelled, events);
        });

        accepted_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        cancelled.store(true, Ordering::Release);
        audio.retire(identity.id);
        let mut task = task;
        let finished = tokio::time::timeout(Duration::from_secs(3), &mut task).await;
        let _ = release_tx.send(());
        server.join().unwrap();

        assert!(finished.is_ok());
        finished.unwrap().unwrap();
    }

    #[test]
    fn resampler_flush_allocates_a_frame_for_delayed_samples() {
        initialize_ffmpeg().unwrap();
        let format = ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Packed);
        let layout = ffmpeg::ChannelLayout::STEREO;
        let mut resampler = ffmpeg::software::resampling::Context::get(
            format, layout, 44_100, format, layout, 48_000,
        )
        .unwrap();
        let mut decoded = ffmpeg::frame::Audio::new(format, 1_024, layout);
        decoded.set_rate(44_100);
        decoded.plane_mut::<f32>(0).fill(0.0);
        let mut converted = ffmpeg::frame::Audio::empty();
        resampler.run(&decoded, &mut converted).unwrap();
        assert!(resampler.delay().is_some());

        let audio = PcmBuffer::new(96_000);
        audio.activate(1, false);
        let (events, _) = mpsc::unbounded_channel();
        let identity = AttemptIdentity {
            id: 1,
            session: SessionRef {
                session_id: Uuid::new_v4(),
                generation: 1,
            },
        };
        let mut started = false;
        let mut timeline = FrameTimeline::new(0.0, 48_000);
        let result = flush_resampler(
            &mut resampler,
            identity,
            &audio,
            &AtomicBool::new(false),
            &events,
            &mut started,
            &mut timeline,
        );

        assert!(matches!(result, FrameDrain::Continue));
        assert!(started);
    }

    /// 首帧无 PTS（`None`）或负 PTS 时必须回退到「起点 + 已解码样本数 / 采样率」，
    /// 否则 `position_base_seconds` 永久为 None，进度/歌词永不推进。
    #[test]
    fn frame_position_falls_back_when_pts_is_missing_or_negative() {
        let timeline = FrameTimeline::new(30.5, 48_000);

        assert!((timeline.frame_position(None) - 30.5).abs() < 1e-9);
        // seek 后的负 PTS 不可信，同样走兜底。
        assert!((timeline.frame_position(Some(-0.4)) - 30.5).abs() < 1e-9);
        assert!((timeline.frame_position(Some(f64::NAN)) - 30.5).abs() < 1e-9);
        // 有效 PTS 优先，不能被兜底覆盖。
        assert!((timeline.frame_position(Some(12.0)) - 12.0).abs() < 1e-9);

        // 兜底起点本身也必须是非负有限值。
        let negative_start = FrameTimeline::new(-5.0, 48_000);
        assert!(negative_start.position_seconds() >= 0.0);
    }

    #[test]
    fn isolated_invalid_packet_is_skipped_and_success_resets_the_streak() {
        let mut consecutive = 0;

        assert_eq!(
            classify_packet_submit(Err(ffmpeg::Error::InvalidData), &mut consecutive),
            PacketSubmit::SkipInvalid
        );
        assert_eq!(consecutive, 1);
        assert_eq!(
            classify_packet_submit(Ok(()), &mut consecutive),
            PacketSubmit::Accepted
        );
        assert_eq!(consecutive, 0);
    }

    #[test]
    fn too_many_consecutive_invalid_packets_fail_the_worker() {
        let mut consecutive = 0;
        for _ in 0..MAX_CONSECUTIVE_INVALID_PACKETS {
            assert_eq!(
                classify_packet_submit(Err(ffmpeg::Error::InvalidData), &mut consecutive),
                PacketSubmit::SkipInvalid
            );
        }

        assert_eq!(
            classify_packet_submit(Err(ffmpeg::Error::InvalidData), &mut consecutive),
            PacketSubmit::Failed
        );
    }

    #[test]
    fn non_data_submit_errors_fail_immediately() {
        let mut consecutive = 0;

        assert_eq!(
            classify_packet_submit(
                Err(ffmpeg::Error::Other {
                    errno: ffmpeg::error::EAGAIN,
                }),
                &mut consecutive,
            ),
            PacketSubmit::Failed
        );
    }

    #[test]
    fn ffmpeg_input_options_set_a_positive_network_io_timeout() {
        let headers = BTreeMap::new();
        let options = ffmpeg_input_options(&headers, Duration::from_millis(1_250)).unwrap();

        assert_eq!(options.get("rw_timeout"), Some("1250000"));
        assert!(ffmpeg_input_options(&headers, Duration::ZERO).is_err());
    }

    #[tokio::test]
    async fn seek_defers_the_next_attempt_and_does_not_claim_requested_position() {
        let session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 1,
        };
        let mut state = active_state(session, EngineState::Playing);
        state
            .retiring_workers
            .push(RetiringWorker::new(ActiveWorker {
                identity: AttemptIdentity { id: 1, session },
                cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                task: tokio::spawn(async {}),
            }));
        let output = output();
        let (snapshots, _) = watch::channel(PlaybackSnapshot::default());
        let (events, _) = mpsc::unbounded_channel();

        handle_command(
            EngineCommand::Seek {
                session,
                position_seconds: 73.5,
            },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .unwrap();

        assert_eq!(state.snapshot.state, EngineState::Loading);
        assert_eq!(state.snapshot.position_seconds, None);
        assert_eq!(
            state
                .pending_launch
                .as_ref()
                .and_then(|launch| launch.seek_seconds),
            Some(73.5)
        );
        assert!(state.active_worker.is_none());
    }

    #[tokio::test]
    async fn start_keeps_the_restored_seek_position_for_the_next_launch() {
        // 新会话（generation 2）以恢复起始位置起播：Start 命令的 seek_seconds
        // 必须进入 pending_launch，让下一次解码尝试从该进度续播。
        let new_session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 2,
        };
        let mut state = active_state(
            SessionRef {
                session_id: Uuid::new_v4(),
                generation: 1,
            },
            EngineState::Playing,
        );
        state
            .retiring_workers
            .push(RetiringWorker::new(ActiveWorker {
                identity: AttemptIdentity {
                    id: 1,
                    session: new_session,
                },
                cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                task: tokio::spawn(async {}),
            }));
        let output = output();
        let (snapshots, _) = watch::channel(PlaybackSnapshot::default());
        let (events, _) = mpsc::unbounded_channel();

        handle_command(
            EngineCommand::Start {
                session_id: new_session.session_id,
                generation: new_session.generation,
                song_key: SongKey::new("bilibili", "BV1us411d75p").unwrap(),
                stream: stream(),
                end_behavior: EndBehavior::NotifyController,
                seek_seconds: Some(37.0),
            },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .unwrap();

        assert_eq!(state.snapshot.state, EngineState::Loading);
        assert_eq!(
            state
                .pending_launch
                .as_ref()
                .and_then(|launch| launch.seek_seconds),
            Some(37.0)
        );
        assert!(state.active_worker.is_none());

        // 该次恢复若在首帧前失败，换源仍应按原目标定位，但不能声称已经播到那里。
        state.snapshot.state = EngineState::Failed;
        handle_command(
            EngineCommand::RefreshStream {
                session_id: new_session.session_id,
                generation: new_session.generation,
                stream: stream(),
            },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .unwrap();
        assert_eq!(state.snapshot.position_seconds, None);
        assert_eq!(state.pending_launch.unwrap().seek_seconds, Some(37.0));
    }

    #[tokio::test]
    async fn repeated_stream_failure_can_refresh_from_the_known_restart_position() {
        let session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 1,
        };
        let mut state = active_state(session, EngineState::Playing);
        state.playback_committed = true;
        state.position_base_seconds = Some(47.0);
        state.snapshot.position_seconds = Some(47.0);
        let output = output();
        output.audio.activate(1, false);
        state.active_worker = Some(ActiveWorker {
            identity: AttemptIdentity { id: 1, session },
            cancel: Arc::new(AtomicBool::new(false)),
            task: tokio::spawn(async {}),
        });
        let (snapshots, _) = watch::channel(PlaybackSnapshot::default());
        let (events, _) = mpsc::unbounded_channel();

        handle_worker_event(
            WorkerEvent::Looping {
                identity: AttemptIdentity { id: 1, session },
            },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .await;
        assert_eq!(state.snapshot.state, EngineState::Loading);
        assert_eq!(state.snapshot.position_seconds, Some(0.0));

        handle_worker_event(
            WorkerEvent::Failed {
                identity: AttemptIdentity { id: 1, session },
                phase: WorkerFailurePhase::Opening,
            },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .await;
        handle_command(
            EngineCommand::RefreshStream {
                session_id: session.session_id,
                generation: session.generation,
                stream: stream(),
            },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .unwrap();

        assert_eq!(
            state
                .pending_launch
                .as_ref()
                .and_then(|launch| launch.seek_seconds),
            Some(0.0)
        );
    }

    #[tokio::test]
    async fn retry_open_failure_preserves_position_for_the_next_refresh() {
        let session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 1,
        };
        let mut state = active_state(session, EngineState::Failed);
        state.playback_committed = true;
        state.snapshot.position_seconds = Some(47.0);
        let output = output();
        let (snapshots, _) = watch::channel(PlaybackSnapshot::default());
        let (events, _) = mpsc::unbounded_channel();
        let refresh = || EngineCommand::RefreshStream {
            session_id: session.session_id,
            generation: session.generation,
            stream: stream(),
        };

        // 模拟第一轮重试；用测试 worker 代替实际网络解码。
        let first = AttemptIdentity { id: 1, session };
        state.active_worker = Some(ActiveWorker {
            identity: first,
            cancel: Arc::new(AtomicBool::new(false)),
            task: tokio::spawn(async {}),
        });
        handle_command(refresh(), &mut state, &snapshots, &output, &events).unwrap();
        assert_eq!(snapshots.borrow().state, EngineState::Loading);
        assert_eq!(snapshots.borrow().position_seconds, Some(47.0));
        assert_eq!(
            state.pending_launch.take().unwrap().seek_seconds,
            Some(47.0)
        );
        let retry = AttemptIdentity { id: 2, session };
        state.active_worker = Some(ActiveWorker {
            identity: retry,
            cancel: Arc::new(AtomicBool::new(false)),
            task: tokio::spawn(async {}),
        });
        handle_worker_event(
            WorkerEvent::Failed {
                identity: retry,
                phase: WorkerFailurePhase::Opening,
            },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .await;

        // 第一轮尚未出声，不应丢掉原进度或拒绝第二轮换源。
        handle_command(refresh(), &mut state, &snapshots, &output, &events).unwrap();
        assert_eq!(state.snapshot.position_seconds, Some(47.0));
        assert_eq!(state.pending_launch.unwrap().seek_seconds, Some(47.0));
    }

    #[tokio::test]
    async fn pause_during_failed_attempt_keeps_replacement_silent_until_resume() {
        let session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 1,
        };
        let mut state = active_state(session, EngineState::Failed);
        state.snapshot.last_end_cause = Some(EndCause::DecodeFailure);
        state.snapshot.position_seconds = Some(20.0);
        let output = output();
        let (snapshots, _) = watch::channel(PlaybackSnapshot::default());
        let (events, _) = mpsc::unbounded_channel();

        handle_command(
            EngineCommand::Pause { session },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .unwrap();
        assert_eq!(state.snapshot.state, EngineState::Failed);
        let active = state.active.as_ref().unwrap();
        assert!(active.paused);
        // 模拟替代 worker 已启动并写入首帧。
        let identity = AttemptIdentity { id: 2, session };
        state.active_worker = Some(ActiveWorker {
            identity,
            cancel: Arc::new(AtomicBool::new(false)),
            task: tokio::spawn(async {}),
        });
        state.snapshot.state = EngineState::Loading;
        output.audio.activate(identity.id, active.paused);
        let cancelled = AtomicBool::new(false);
        assert!(output.audio.push(identity.id, &[0.25_f32; 2], &cancelled));
        handle_worker_event(
            WorkerEvent::Started {
                identity,
                position_seconds: Some(20.0),
            },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .await;
        assert_eq!(state.snapshot.state, EngineState::Paused);
        let mut out = [1.0_f32; 2];
        output.audio.fill(&mut out, 100, 100);
        assert_eq!(out, [0.0; 2]);
        handle_command(
            EngineCommand::Resume { session },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .unwrap();
        output.audio.fill(&mut out, 100, 100);
        assert_eq!(out, [0.25; 2]);
    }

    #[test]
    fn refresh_rejects_committed_playback_without_position_evidence() {
        let session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 1,
        };
        let mut state = active_state(session, EngineState::Failed);
        state.playback_committed = true;
        state.snapshot.position_seconds = None;
        let output = output();
        let (snapshots, _) = watch::channel(PlaybackSnapshot::default());
        let (events, _) = mpsc::unbounded_channel();

        let result = handle_command(
            EngineCommand::RefreshStream {
                session_id: session.session_id,
                generation: session.generation,
                stream: stream(),
            },
            &mut state,
            &snapshots,
            &output,
            &events,
        );

        assert!(
            matches!(result, Err(EngineError::Rejected(message)) if message.contains("position"))
        );
        assert_eq!(
            state.snapshot.last_end_cause,
            Some(EndCause::RecoveryPositionUnknown)
        );
    }

    #[tokio::test]
    async fn retired_worker_events_are_fenced_from_a_replacement_session() {
        let old_session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 1,
        };
        let new_session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 2,
        };
        let mut state = active_state(old_session, EngineState::Playing);
        let output = output();
        output.audio.activate(1, false);
        state.active_worker = Some(ActiveWorker {
            identity: AttemptIdentity {
                id: 1,
                session: old_session,
            },
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            task: tokio::spawn(async {}),
        });
        let (snapshots, _) = watch::channel(PlaybackSnapshot::default());
        let (events, _) = mpsc::unbounded_channel();

        handle_command(
            EngineCommand::Start {
                session_id: new_session.session_id,
                generation: new_session.generation,
                song_key: SongKey::new("bilibili", "BV1us411d75p").unwrap(),
                stream: stream(),
                end_behavior: EndBehavior::NotifyController,
                seek_seconds: None,
            },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .unwrap();
        handle_worker_event(
            WorkerEvent::Failed {
                identity: AttemptIdentity {
                    id: 1,
                    session: old_session,
                },
                phase: WorkerFailurePhase::Decoding(DecodeFailureStage::PacketRead),
            },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .await;

        assert_eq!(state.snapshot.session_id, Some(new_session.session_id));
        assert_eq!(state.snapshot.state, EngineState::Loading);
        assert_eq!(state.snapshot.last_end_cause, None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "makes a public network request and plays the complete Bilibili track"]
    async fn bilibili_public_stream_reaches_natural_end() {
        let client = reqwest::Client::builder().build().unwrap();
        let view = client
            .get("https://api.bilibili.com/x/web-interface/view?bvid=BV1us411d75p")
            .header("Referer", "https://www.bilibili.com/")
            .header("User-Agent", "Mozilla/5.0")
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        assert_eq!(
            view.get("code").and_then(serde_json::Value::as_i64),
            Some(0)
        );
        let cid = view
            .pointer("/data/cid")
            .and_then(serde_json::Value::as_u64)
            .unwrap();
        let duration_seconds = view
            .pointer("/data/duration")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(600);
        let playurl = client
            .get(format!(
                "https://api.bilibili.com/x/player/playurl?bvid=BV1us411d75p&cid={cid}&fnval=4048&fourk=1"
            ))
            .header("Referer", "https://www.bilibili.com/")
            .header("User-Agent", "Mozilla/5.0")
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        assert_eq!(
            playurl.get("code").and_then(serde_json::Value::as_i64),
            Some(0)
        );
        let stream_url = playurl
            .pointer("/data/dash/audio")
            .and_then(serde_json::Value::as_array)
            .and_then(|audio| {
                audio.iter().max_by_key(|stream| {
                    stream
                        .get("bandwidth")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or_default()
                })
            })
            .and_then(|stream| {
                stream
                    .get("base_url")
                    .or_else(|| stream.get("baseUrl"))
                    .and_then(serde_json::Value::as_str)
            })
            .and_then(|value| Url::parse(value).ok())
            .unwrap();

        let engine = super::FfmpegEngine::spawn(super::FfmpegConfig {
            command_timeout: std::time::Duration::from_secs(3),
            io_timeout: std::time::Duration::from_secs(15),
            pcm_buffer_duration: std::time::Duration::from_secs(2),
        })
        .await
        .unwrap();
        let mut snapshots = engine.subscribe();
        let session_id = Uuid::new_v4();
        engine
            .command(EngineCommand::Start {
                session_id,
                generation: 1,
                song_key: SongKey::new("bilibili", "BV1us411d75p").unwrap(),
                stream: StreamSource {
                    url: stream_url,
                    headers: BTreeMap::from([
                        ("Referer".to_owned(), "https://www.bilibili.com/".to_owned()),
                        ("User-Agent".to_owned(), "Mozilla/5.0".to_owned()),
                    ]),
                    expires_at_epoch_ms: None,
                },
                end_behavior: EndBehavior::NotifyController,
                seek_seconds: None,
            })
            .await
            .unwrap();

        let timeout_seconds = duration_seconds.saturating_add(30).clamp(30, 900);
        tokio::time::timeout(std::time::Duration::from_secs(timeout_seconds), async {
            loop {
                let snapshot = snapshots.borrow_and_update().clone();
                if snapshot.last_end_cause == Some(EndCause::NaturalEnd) {
                    assert_eq!(snapshot.state, EngineState::Stopped);
                    break;
                }
                assert_ne!(
                    snapshot.state,
                    EngineState::Failed,
                    "{:#?}",
                    snapshot.failure
                );
                snapshots.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        engine.shutdown().await.unwrap();
    }

    #[test]
    fn ffmpeg_headers_preserve_all_provider_headers_without_url_logging() {
        let headers = BTreeMap::from([
            ("Referer".to_owned(), "https://www.bilibili.com/".to_owned()),
            ("User-Agent".to_owned(), "Miliastra/1.0".to_owned()),
        ]);

        assert_eq!(
            ffmpeg_http_headers(&headers).unwrap().as_deref(),
            Some("Referer: https://www.bilibili.com/\r\nUser-Agent: Miliastra/1.0\r\n")
        );
    }

    #[test]
    fn ffmpeg_headers_reject_line_injection() {
        let headers = BTreeMap::from([(
            "Cookie".to_owned(),
            "SESSDATA=secret\r\nInjected: value".to_owned(),
        )]);

        assert!(ffmpeg_http_headers(&headers).is_err());
    }

    #[test]
    fn eof_without_position_or_duration_evidence_is_a_normal_end() {
        // 解码器已正常排空（EofDrained）时，缺时间轴证据不足以判失败：
        // 严格检查只保留给「有证据但与时长矛盾」的情形。
        assert_eq!(
            classify_eof(&PlaybackSnapshot::default()),
            EndCause::NaturalEnd
        );
        assert_eq!(
            classify_eof(&PlaybackSnapshot {
                position_seconds: Some(12.0),
                duration_seconds: None,
                ..PlaybackSnapshot::default()
            }),
            EndCause::NaturalEnd
        );
        assert_eq!(
            classify_eof(&PlaybackSnapshot {
                position_seconds: None,
                duration_seconds: Some(180.0),
                ..PlaybackSnapshot::default()
            }),
            EndCause::NaturalEnd
        );

        let snapshot = PlaybackSnapshot {
            position_seconds: Some(178.0),
            duration_seconds: Some(180.0),
            ..PlaybackSnapshot::default()
        };
        assert_eq!(classify_eof(&snapshot), EndCause::NaturalEnd);
    }

    #[test]
    fn eof_with_position_far_before_duration_is_a_decode_failure() {
        // 有可信证据但明显提前结束：截断/源站异常，仍然判失败。
        let snapshot = PlaybackSnapshot {
            position_seconds: Some(10.0),
            duration_seconds: Some(180.0),
            ..PlaybackSnapshot::default()
        };
        assert_eq!(classify_eof(&snapshot), EndCause::DecodeFailure);
    }

    #[tokio::test]
    async fn started_without_pts_still_establishes_a_progress_base() {
        let session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 1,
        };
        let mut state = active_state(session, EngineState::Loading);
        state.active_worker = Some(ActiveWorker {
            identity: AttemptIdentity { id: 1, session },
            cancel: Arc::new(AtomicBool::new(false)),
            task: tokio::spawn(async {}),
        });
        let output = output();
        output.audio.activate(1, false);
        let (snapshots, _) = watch::channel(PlaybackSnapshot::default());
        let (events, _) = mpsc::unbounded_channel();

        handle_worker_event(
            WorkerEvent::Started {
                identity: AttemptIdentity { id: 1, session },
                position_seconds: None,
            },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .await;

        // 进度基准必须建立（否则进度/歌词永不推进，EOF 还会误判失败）。
        assert_eq!(state.position_base_seconds, Some(0.0));
        assert_eq!(state.snapshot.position_seconds, Some(0.0));
        assert_eq!(state.snapshot.state, EngineState::Playing);
    }

    #[test]
    fn frame_timeline_extrapolates_position_from_decoded_samples() {
        let mut timeline = FrameTimeline::new(30.5, 48_000);
        assert!((timeline.position_seconds() - 30.5).abs() < 1e-9);
        // 48_000 个每声道样本 = 1 秒。
        timeline.record_frame(48_000);
        assert!((timeline.position_seconds() - 31.5).abs() < 1e-9);
        // 采样率为 0 时按 1 处理，不能产生 inf/NaN。
        let mut degenerate = FrameTimeline::new(0.0, 0);
        degenerate.record_frame(1_000);
        assert!(degenerate.position_seconds().is_finite());
    }

    /// 回归（V2）：首帧无 PTS 时用 `stream.start_time()` 兜底，后续出现可信 PTS
    /// 必须把起点**反过来校准**到真实首帧位置。
    ///
    /// `start_time` 是「流的起点」而不是「首帧的位置」：在带 edit list 的 MP4 /
    /// 部分 TS 上二者相差一段固定偏移，只信 `start_time` 会让进度与歌词整体偏移。
    #[test]
    fn timeline_reanchors_the_fallback_start_on_the_first_trusted_pts() {
        // 容器 `start_time = 1.4s`，首帧却没有 PTS：兜底从 1.4 起算（错误起点）。
        let mut timeline = FrameTimeline::new(1.4, 1_000);
        assert!(!timeline.anchored);
        assert!(!timeline.anchor_on_pts(None), "None 不能锚定");
        assert_eq!(timeline.start_seconds, 1.4);

        // 首帧 1_000 个样本 = 1s（这里是 1kHz 便于计数）。
        timeline.record_frame(1_000);
        assert!((timeline.position_seconds() - 2.4).abs() < 1e-9);

        // 第二帧带来可信 PTS 2.0s：本帧起始即 2.0，反推首帧起点 = 2.0 - 1.0 = 1.0。
        assert!(timeline.anchor_on_pts(Some(2.0)));
        assert!(timeline.anchored);
        assert!((timeline.start_seconds - 1.0).abs() < 1e-9);
        assert!((timeline.position_seconds() - 2.0).abs() < 1e-9);

        // 只校准一次：后续 PTS 抖动不得再移动起点。
        timeline.record_frame(1_000);
        assert!(!timeline.anchor_on_pts(Some(9.9)));
        assert!((timeline.start_seconds - 1.0).abs() < 1e-9);

        // 负起点被钳到 0，不能把进度推到负值（1kHz 下 1s 样本仍在校准窗口内）。
        let mut negative = FrameTimeline::new(0.0, 1_000);
        negative.record_frame(1_000);
        assert!(negative.anchor_on_pts(Some(1.0)));
        assert_eq!(negative.start_seconds, 0.0);

        // 窗口外不再校准：太晚纠正会变成可见的进度跳变。
        let mut late = FrameTimeline::new(0.0, 1_000);
        late.record_frame((REANCHOR_WINDOW_SECONDS as usize) * 1_000 + 1);
        assert!(!late.anchor_on_pts(Some(30.0)));
        assert!(!late.anchored);
        assert_eq!(late.start_seconds, 0.0);
    }

    /// 回归（V2）：校准事件必须真的到达上层并改写进度基准，而不只是内部状态。
    #[tokio::test]
    async fn reanchored_event_moves_the_published_progress_base() {
        let session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 1,
        };
        let mut state = active_state(session, EngineState::Playing);
        let output = output();
        output.audio.activate(1, false);
        state.active_worker = Some(ActiveWorker {
            identity: AttemptIdentity { id: 1, session },
            cancel: Arc::new(AtomicBool::new(false)),
            task: tokio::spawn(async {}),
        });
        // 首帧兜底用了错误的流起点。
        state.position_base_seconds = Some(1.4);
        state.snapshot.position_seconds = Some(1.4);
        let (snapshots, mut receiver) = watch::channel(PlaybackSnapshot::default());
        let (events, _) = mpsc::unbounded_channel();

        handle_worker_event(
            WorkerEvent::Reanchored {
                identity: AttemptIdentity { id: 1, session },
                position_seconds: Some(1.0),
            },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .await;

        assert_eq!(state.position_base_seconds, Some(1.0));
        let published = receiver.borrow_and_update().clone();
        assert_eq!(published.state, EngineState::Playing);
        // 尚未渲染任何样本，位置就等于校准后的起点（不能残留 1.4）。
        assert_eq!(published.position_seconds, Some(1.0));

        // 不可信值不得改动基准（否则会把歌词甩到任意位置）。
        handle_worker_event(
            WorkerEvent::Reanchored {
                identity: AttemptIdentity { id: 1, session },
                position_seconds: Some(f64::NAN),
            },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .await;
        assert_eq!(state.position_base_seconds, Some(1.0));
    }

    /// 回归：回收中的 worker 只做**有界**阻塞；超时后必须解除，不得让后续
    /// Start/Seek 永久排队。
    #[tokio::test]
    async fn stalled_retiring_worker_blocks_the_next_launch_only_until_the_deadline() {
        let session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 1,
        };
        let mut state = active_state(session, EngineState::Playing);
        // 模拟卡在不可中断阻塞调用里的解码线程：远长于回收超时的阻塞任务。
        let (block_tx, block_rx) = std::sync::mpsc::channel::<()>();
        let stuck = tokio::task::spawn_blocking(move || {
            let _ = block_rx.recv_timeout(WORKER_RETIRE_TIMEOUT * 4);
        });
        state
            .retiring_workers
            .push(RetiringWorker::new(ActiveWorker {
                identity: AttemptIdentity { id: 1, session },
                cancel: Arc::new(AtomicBool::new(false)),
                task: stuck,
            }));
        let output = output();
        let (snapshots, _) = watch::channel(PlaybackSnapshot::default());
        let (events, _) = mpsc::unbounded_channel();
        // 新会话的 Start：进入 pending，等待旧 worker 回收完成后再起播。
        handle_command(
            EngineCommand::Start {
                session_id: Uuid::new_v4(),
                generation: 2,
                song_key: SongKey::new("bilibili", "BV1us411d75p").unwrap(),
                stream: stream(),
                end_behavior: EndBehavior::NotifyController,
                seek_seconds: None,
            },
            &mut state,
            &snapshots,
            &output,
            &events,
        )
        .unwrap();
        assert!(state.pending_launch.is_some());

        // 回收窗口内仍保持原语义：先等旧线程退出，避免两个解码线程同时写帧。
        assert!(
            state.active_worker.is_none(),
            "回收窗口内不应启动第二个解码线程"
        );

        // 超过回收超时后，卡死的 worker 被标记为孤儿，起播必须继续。
        {
            let mut entries = state.retiring_workers.iter_mut();
            let retiring = entries.next().expect("retiring worker should exist");
            retiring.deadline = Instant::now() - Duration::from_millis(1);
        }
        maybe_start_pending(&mut state, &output, &events);
        assert!(
            state.retiring_workers.is_empty(),
            "回收超时的 worker 必须被标记为孤儿并从列表移除"
        );
        assert!(
            state.active_worker.is_some(),
            "回收超时后必须继续起播（否则播放永久排队）"
        );
        let _ = block_tx.send(());
    }

    /// 回归：回收超时的孤儿 worker 也必须能被进度看门狗清理。
    #[tokio::test]
    async fn orphan_sweep_drops_only_expired_retiring_workers() {
        let session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 1,
        };
        let mut state = active_state(session, EngineState::Playing);
        let fresh = ActiveWorker {
            identity: AttemptIdentity { id: 1, session },
            cancel: Arc::new(AtomicBool::new(false)),
            task: tokio::spawn(async {}),
        };
        let expired = ActiveWorker {
            identity: AttemptIdentity { id: 2, session },
            cancel: Arc::new(AtomicBool::new(false)),
            task: tokio::spawn(async {}),
        };
        state.retiring_workers.push(RetiringWorker::new(fresh));
        let mut expired = RetiringWorker::new(expired);
        expired.deadline = Instant::now() - Duration::from_millis(1);
        state.retiring_workers.push(expired);

        orphan_expired_retiring_workers(&mut state);

        assert_eq!(state.retiring_workers.len(), 1);
        assert_eq!(state.retiring_workers[0].worker.identity.id, 1);
    }

    /// 回归：回收等待必须有超时，超时后不再保留 worker 阻塞后续起播。
    #[tokio::test]
    async fn retiring_a_stalled_worker_times_out_and_releases_the_slot() {
        let session = SessionRef {
            session_id: Uuid::new_v4(),
            generation: 1,
        };
        let mut state = active_state(session, EngineState::Playing);
        let (block_tx, block_rx) = std::sync::mpsc::channel::<()>();
        let stuck = tokio::task::spawn_blocking(move || {
            let _ = block_rx.recv_timeout(WORKER_RETIRE_TIMEOUT * 4);
        });
        let identity = AttemptIdentity { id: 1, session };
        state.active_worker = Some(ActiveWorker {
            identity,
            cancel: Arc::new(AtomicBool::new(false)),
            task: stuck,
        });

        let started = std::time::Instant::now();
        super::retire_finished_worker(identity, &mut state).await;

        assert!(
            started.elapsed() < WORKER_RETIRE_TIMEOUT * 3,
            "回收不得无限等待（实际 {:?}）",
            started.elapsed()
        );
        assert!(state.active_worker.is_none());
        assert!(state.retiring_workers.is_empty());
        let _ = block_tx.send(());
    }
}
