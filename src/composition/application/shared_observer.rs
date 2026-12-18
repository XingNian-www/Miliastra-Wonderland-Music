use super::*;
use crate::observation::chat::PassiveScanGate;
use crate::observation::chat::{
    ChatIdentity, PassiveLayout, passive_layout, recognize_passive_secondary,
};
use std::sync::mpsc::{self, RecvTimeoutError};

const OBSERVER_WAIT: Duration = Duration::from_millis(100);
// Test-only diagnostic crop and ROI microbenchmark coordinate; never identity evidence.
#[cfg(test)]
const PASSIVE_SECONDARY_TITLE: Rect = Rect::new(600, 24, 480, 72);

pub(super) struct SharedChatObserverGuard {
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Drop for SharedChatObserverGuard {
    fn drop(&mut self) {
        self.stop.store(true, AtomicOrdering::Release);
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            log::error!(
                "共享聊天观察线程在关停时崩溃（步骤：等待观察线程退出），该线程没能正常收尾，本轮观测结果可能不完整"
            );
        }
    }
}

impl ApplicationRuntime {
    pub(super) fn start_shared_chat_observer(&self) -> Result<SharedChatObserverGuard> {
        let ui = self.ui.ui_handle.clone();
        let config = self.shared.config.clone();
        let live_configs = self.shared.live_configs.clone();
        let ocr = self.ui.ocr.clone();
        let templates = self.ui.chat_templates.clone();
        let monitor = self.shared.monitor.clone();
        let timeline = self.ui.chat_timeline.clone();
        let external_chat = self.shared.external_chat.clone();
        let running = Arc::clone(&self.shared.running);
        // 只把**句柄容器**带进线程，不预先克隆某个具体 Arc：HTTP 面板在
        // `lifecycle.rs` 之后才启动，启动时才把占位替换成真实闸门（见
        // `HttpReloadGates::attach`）。启动前克隆一份的话，本线程会永远盯着
        // 占位，`draining.load()` 恒为 false，配置重载排空信号永远传不进来。
        let draining_gate = ReloadDrainingGate::new(self.shared.http_reload.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let initial_interval = live_configs.snapshot().timing.loop_idle_ms.max(1);
        let subscription = ui
            .declare_frame_demand(FrameDemand::new(Duration::from_millis(initial_interval))?)
            .context("declare independent shared chat frame demand")?;
        let (ready, ready_rx) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("shared-chat-observer".into())
            .spawn(move || {
                let canvas = Canvas {
                    width: config.screen.expected_width,
                    height: config.screen.expected_height,
                    resize: true,
                };
                let mut subscription = subscription;
                let mut interval = initial_interval;
                let mut gate = PassiveScanGate::default();
                let mut ready = Some(ready);
                while running.load(AtomicOrdering::Acquire)
                    && !worker_stop.load(AtomicOrdering::Acquire)
                {
                    crate::runtime::health::shared_observer().touch();
                    let live = live_configs.snapshot();
                    let next_interval = live.timing.loop_idle_ms.max(1);
                    if next_interval != interval {
                        match ui.declare_frame_demand(
                            FrameDemand::new(Duration::from_millis(next_interval))
                                .expect("nonzero observer interval"),
                        ) {
                            Ok(next) => {
                                subscription = next;
                                interval = next_interval;
                            }
                            Err(error) => {
                                let _ = timeline.report_failure(format!(
                                    "update passive frame demand: {error}"
                                ));
                            }
                        }
                    }
                    let publication = match subscription.recv_timeout(OBSERVER_WAIT) {
                        Ok(publication) => publication,
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => {
                            let _ =
                                timeline.report_failure("passive frame subscription disconnected");
                            break;
                        }
                    };
                    // The first publication proves the runtime has activated the demand.
                    if let Some(ready) = ready.take() {
                        let _ = ready.send(());
                    }
                    let published = match publication {
                        FramePublication::Captured(frame) => frame,
                        FramePublication::Failed(failure) => {
                            let _ = timeline.report_failure(format!(
                                "passive frame capture: {}",
                                failure.reason()
                            ));
                            continue;
                        }
                    };
                    if draining_gate.is_draining()
                        || !running.load(AtomicOrdering::Acquire)
                        || worker_stop.load(AtomicOrdering::Acquire)
                    {
                        continue;
                    }
                    let performance = log::log_enabled!(target: "performance", log::Level::Debug);
                    let observer_started = performance.then(Instant::now);
                    let mut stage_started = observer_started;
                    let mut normalize_time = Duration::ZERO;
                    let mut layout_time = Duration::ZERO;
                    let mut hash_time = Duration::ZERO;
                    let mut gate_time = Duration::ZERO;
                    let mut ocr_time = Duration::ZERO;
                    let mut publish_age = Duration::ZERO;
                    let mut layout_kind = "unknown";
                    let mut outcome = "failed";
                    let result = (|| -> Result<()> {
                        let refresh = timeline.pending_refresh()?;
                        if !capture_satisfies_refresh(published.captured_at(), refresh) {
                            outcome = "waiting_refresh";
                            return Ok(());
                        }
                        stage_started = performance.then(Instant::now);
                        let frame = from_captured_frame(&published, &canvas);
                        normalize_time = finish_observer_stage(&mut stage_started);
                        let layout = passive_layout(&frame, &config, &templates)?;
                        layout_time = finish_observer_stage(&mut stage_started);
                        layout_kind = match &layout {
                            PassiveLayout::Primary(_) => "primary",
                            PassiveLayout::Secondary { .. } => "secondary",
                            PassiveLayout::NoChat => "no_chat",
                        };
                        // 变化判据用 v5.9.4 的「均值差 / 变化比例」而不是精确像素哈希：
                        // 聊天区透出 3D 场景、粒子、半透明底纹的轻微抖动会被阈值吸收；
                        // 真实消息（文字出现）差异远大于阈值，仍能及时触发。
                        //
                        // **ROI 必须跟 layout 走**：`config.screen.chat_rect` 是**一级**
                        // 聊天区 `(39,879,416,143)`，与二级消息区 `(390,87)-(1180,957)`
                        // **完全不相交**。旧实现在二级帧上也用一级 ROI 算指纹，指纹恒定
                        // → 门控永远判「无变化」→ 只能靠 `timing.chat_scan.fallback_ms`
                        // 兜底（默认 2s），线上就是「发了命令半天没反应」。
                        //
                        // 同一 layout 恒用同一 ROI，所以「与上一帧比较」始终是同区域比较，
                        // layout 切换时 ROI 也切换（跨 layout 比较无意义，此时首个新 layout
                        // 帧本就是基线）。
                        let scan_roi = scan_roi_for_layout(&layout, config.screen.chat_rect.into());
                        let fingerprint = crate::change_detection::rect_chat_change_fingerprint(
                            &frame.image,
                            scan_roi,
                        )?;
                        hash_time = finish_observer_stage(&mut stage_started);
                        let now = Instant::now();
                        // 变化门控阈值每次从当前 live 快照取（保存配置后下一帧即生效），
                        // 不能退回启动期冻结的 `self.shared.config` 副本。
                        let (change_mean_threshold, change_pixel_threshold) =
                            chat_change_thresholds(&live);
                        let scan_due = gate.scan_due(
                            &fingerprint,
                            now,
                            refresh.is_some(),
                            Duration::from_millis(live.timing.chat_scan.fallback_ms.max(1)),
                            Duration::from_millis(live.timing.chat_scan.change_debounce_ms),
                            change_mean_threshold,
                            change_pixel_threshold,
                        );
                        gate_time = finish_observer_stage(&mut stage_started);
                        if !scan_due {
                            outcome = "gated";
                            return Ok(());
                        }
                        match layout {
                            PassiveLayout::Primary(markers) => {
                                // 外部源接管：内容由 WS 提供，这里不再 OCR。
                                // 不发布任何帧——空帧会把 cold_baseline_consumed 置 true，
                                // 影响 API 断开后回落 OCR 的首帧语义；而注入本身不依赖界面帧。
                                if crate::composition::application::external_chat::should_skip_ocr(
                                    &external_chat,
                                    &live.chat_source,
                                ) {
                                    outcome = "external";
                                    monitor.publish_chat_scan(ChatScanTelemetry {
                                        marker_count: 0,
                                        lines: Vec::new(),
                                        marker_ms: 0,
                                        ocr_ms: 0,
                                        total_ms: 0,
                                        scope: "external-skip",
                                    });
                                    return Ok(());
                                }
                                let prepared = prepare_chat_scan_with_markers(
                                    &frame.image,
                                    &templates,
                                    config.screen.chat_rect.into(),
                                    Some(markers),
                                )?;
                                let messages = recognize_prepared_chat(
                                    &ocr,
                                    OcrPriority::ChatObservation,
                                    &templates,
                                    prepared,
                                    Some(&monitor),
                                )?;
                                ocr_time = finish_observer_stage(&mut stage_started);
                                crate::debug_read_only::observer().cache_frame(published.clone());
                                timeline.publish(
                                    frame.captured_at,
                                    ChatIdentity::PrimaryHall,
                                    messages,
                                )?;
                            }
                            PassiveLayout::Secondary {
                                hall,
                                selected,
                                bubbles,
                                latest,
                            } => {
                                if crate::composition::application::external_chat::should_skip_ocr(
                                    &external_chat,
                                    &live.chat_source,
                                ) {
                                    // 外部源接管：这个聊天桶由 `inject_external` 独占。
                                    // 这里**什么都不发布**——连空帧也不发：
                                    //   · 空帧会把 `cold_baseline_consumed` 置 true，
                                    //     污染 API 断开后回落 OCR 的首帧语义；
                                    //   · API 注入不依赖 `prev`/`state.latest`，不需要界面帧喂数据；
                                    //   · 界面识别（hall/selected/bubbles）已经算完，结果只用于日志。
                                    // 唯一保留的是界面判定的副作用：让值守逻辑知道当前不在大厅。
                                    outcome = "external";
                                    monitor.publish_chat_scan(ChatScanTelemetry {
                                        marker_count: 0,
                                        lines: Vec::new(),
                                        marker_ms: 0,
                                        ocr_ms: 0,
                                        total_ms: 0,
                                        scope: "external-skip",
                                    });
                                    return Ok(());
                                }
                                let started = Instant::now();
                                let (identity, messages) = recognize_passive_secondary(
                                    &ocr, &frame.image, &config, hall, selected, &bubbles, latest,
                                )?;
                                monitor.publish_chat_scan(ChatScanTelemetry {
                                    marker_count: messages.len(),
                                    lines: messages
                                        .iter()
                                        .map(|message| redacted_chat_text(&message.text).to_string())
                                        .collect(),
                                    marker_ms: 0,
                                    ocr_ms: started.elapsed().as_millis(),
                                    total_ms: started.elapsed().as_millis(),
                                    scope: "shared-secondary",
                                });
                                ocr_time = finish_observer_stage(&mut stage_started);
                                crate::debug_read_only::observer().cache_frame(published.clone());
                                timeline.publish(frame.captured_at, identity, messages)?;
                            }
                            PassiveLayout::NoChat => {
                                // 这里的 NoChat 表示聊天区真的不在画面上（含闲置超时收起），
                                // 重开时旧气泡早已滚走，必须整体重建基准。
                                timeline.publish_no_chat(
                                    frame.captured_at,
                                    "no reliable primary markers or secondary chat geometry",
                                    crate::observation::chat::ViewAbsence::Long,
                                )?;
                            }
                        }
                        if performance {
                            publish_age = frame.captured_at.elapsed();
                        }
                        outcome = "published";
                        gate.complete(now);
                        Ok(())
                    })();
                    if let Some(started) = observer_started {
                        log::debug!(
                            target: "performance",
                            "shared_observer frame_id={} layout={} outcome={} normalize_us={} layout_us={} hash_us={} gate_us={} ocr_total_us={} total_us={} capture_age_us={} capture_to_publish_us={}",
                            published.id(),
                            layout_kind,
                            outcome,
                            normalize_time.as_micros(),
                            layout_time.as_micros(),
                            hash_time.as_micros(),
                            gate_time.as_micros(),
                            ocr_time.as_micros(),
                            started.elapsed().as_micros(),
                            published.captured_at().elapsed().as_micros(),
                            publish_age.as_micros(),
                        );
                    }
                    if let Err(error) = result {
                        // Failures never advance the successful scan cache or satisfy refresh.
                        let _ =
                            timeline.report_failure(format!("passive chat recognition: {error:#}"));
                        log::warn!(
                            "共享聊天观察本轮识别失败（步骤：被动 OCR 识别聊天区），这一帧不计入成功扫描缓存，也不会满足刷新请求，下一轮会重新尝试：{error:#}"
                        );
                    }
                }
            })
            .context("spawn shared chat observer")?;
        let guard = SharedChatObserverGuard {
            stop,
            worker: Some(worker),
        };
        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .context("wait for shared chat frame demand activation")?;
        Ok(guard)
    }
}

fn finish_observer_stage(started: &mut Option<Instant>) -> Duration {
    let Some(previous) = started.as_mut() else {
        return Duration::ZERO;
    };
    let now = Instant::now();
    let elapsed = now.saturating_duration_since(*previous);
    *previous = now;
    elapsed
}

fn capture_satisfies_refresh(captured_at: Instant, refresh: Option<Instant>) -> bool {
    refresh.is_none_or(|requested_at| captured_at >= requested_at)
}

/// 观察线程持有的「配置重载排空」读取器。
///
/// 只保存**句柄容器**（[`HttpReloadGates`] 自身是 Arc 包装，可克隆），
/// 每次读取时才向容器要当前真实句柄。HTTP 面板在观察线程启动**之后**
/// 才由 `lifecycle.rs` 建起来，建好时 [`HttpReloadGates::attach`] 会把
/// 本地占位替换成真实闸门。若在构造时就把某个 `Arc<AtomicBool>` 存下来，
/// 这里会永远盯着占位（恒 false），排空期间本线程仍会继续截图 / OCR
/// （B03-P1-1）。
///
/// 「HTTP 未启动」仍然视为未排空：`detached()` 占位就是 false，语义不变。
struct ReloadDrainingGate {
    http_reload: HttpReloadGates,
}

impl ReloadDrainingGate {
    fn new(http_reload: HttpReloadGates) -> Self {
        Self { http_reload }
    }

    /// 当前是否正在为配置重载排空；HTTP 未启动时占位恒为 false。
    fn is_draining(&self) -> bool {
        self.http_reload.draining().load(AtomicOrdering::Acquire)
    }
}

/// 聊天区变化门控的两个阈值。
///
/// 入参必须是**当前** live 快照（`live_configs.snapshot()`），而不是启动期
/// 缓存的配置：`ocr.change_mean_threshold` / `ocr.change_pixel_threshold`
/// 接线为 Live 后，保存配置应在下一帧生效，无需重载子进程。
/// 变化门控用的 ROI：**二级用二级消息区，其余仍用配置的一级聊天区**。
///
/// 抽成函数是为了能脱离观察线程单测「Secondary 布局选的是二级区域」。
fn scan_roi_for_layout(layout: &PassiveLayout, configured_primary: Rect) -> Rect {
    match layout {
        PassiveLayout::Secondary { .. } => crate::observation::chat::SECONDARY_MESSAGE_SCAN_RECT,
        // 一级与「没有聊天」都用配置的一级聊天区：前者本就该看它，
        // 后者没有可信的二级几何（面板可能不在），沿用旧行为最安全。
        PassiveLayout::Primary(_) | PassiveLayout::NoChat => configured_primary,
    }
}

fn chat_change_thresholds(config: &crate::config::AppConfig) -> (f32, f32) {
    (
        config.ocr.change_mean_threshold,
        config.ocr.change_pixel_threshold,
    )
}

#[cfg(test)]
mod tests {
    use std::hash::{Hash, Hasher};

    use super::*;
    use crate::observation::chat::{
        hash_region, passive_secondary_identity, passive_sender, recognize_passive_hall,
    };

    /// 回归（B03-P1-1）：HTTP 闸门在观察线程启动**之后**才 attach，
    /// 线程必须在每次需要时重新取句柄，才能看到真实 draining。
    ///
    /// 旧实现是在线程启动前 `Arc::clone(&http_reload.draining())`：那一刻
    /// HTTP 还没启动，克隆到的是占位 Arc，之后真实句柄置位也永远不会影响它。
    #[test]
    fn reload_draining_sees_a_gate_attached_after_the_observer_started() {
        let gates = HttpReloadGates::detached();
        // 模拟旧实现：线程启动时克隆一份（HTTP 尚未启动，只能拿到占位）。
        let cloned_before_start = gates.draining();
        // 新实现：线程只持有容器，读取时才现取当前句柄。
        let draining_gate = ReloadDrainingGate::new(gates.clone());
        assert!(!draining_gate.is_draining(), "HTTP 未启动时必须视为未排空");

        let real = Arc::new(AtomicBool::new(false));
        gates.attach(Arc::new(AtomicUsize::new(0)), Arc::clone(&real));
        assert!(
            !draining_gate.is_draining(),
            "真实句柄刚接上、还没置位时仍不得视为排空"
        );

        real.store(true, AtomicOrdering::Release);
        assert!(
            draining_gate.is_draining(),
            "attach 之后置位的真实 draining 必须被现取句柄看到"
        );
        assert!(
            !cloned_before_start.load(AtomicOrdering::Acquire),
            "启动前克隆的占位永远不会变化——这正是 B03-P1-1 的旧行为"
        );
    }

    #[test]
    fn reload_draining_keeps_the_detached_placeholder_false() {
        let detached = HttpReloadGates::detached();
        let gate = ReloadDrainingGate::new(detached.clone());
        for _ in 0..3 {
            assert!(!gate.is_draining());
        }
        assert!(!detached.is_attached());
    }

    fn reference_hash_region(
        image: &DynamicImage,
        rect: Rect,
        hash: &mut impl Hasher,
    ) -> Result<()> {
        (rect.x, rect.y, rect.width, rect.height).hash(hash);
        crop_canvas(image, rect)?.as_bytes().hash(hash);
        Ok(())
    }

    fn assert_region_hash_equivalent(image: &DynamicImage, rects: &[Rect]) {
        let mut actual = std::collections::hash_map::DefaultHasher::new();
        let mut expected = std::collections::hash_map::DefaultHasher::new();
        for &rect in rects {
            let actual_result = hash_region(image, rect, &mut actual).map_err(|e| e.to_string());
            let expected_result =
                reference_hash_region(image, rect, &mut expected).map_err(|e| e.to_string());
            assert_eq!(actual_result, expected_result, "{rect:?}");
            assert_eq!(actual.finish(), expected.finish(), "{rect:?}");
        }
        assert_eq!(actual.finish(), expected.finish());
    }

    #[test]
    fn observer_stage_timing_is_disabled_without_a_start_and_advances_when_enabled() {
        let mut disabled = None;
        assert_eq!(finish_observer_stage(&mut disabled), Duration::ZERO);
        assert!(disabled.is_none());

        let previous = Instant::now() - Duration::from_millis(10);
        let mut enabled = Some(previous);
        let elapsed = finish_observer_stage(&mut enabled);
        assert!(elapsed >= Duration::from_millis(10));
        assert_eq!(enabled, Some(previous + elapsed));
    }

    #[test]
    fn roi_hash_matches_crop_for_all_pixel_formats_and_valid_boundaries() {
        let rgba = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(7, 5, |x, y| {
            image::Rgba([
                (x * 23 + y * 7) as u8,
                (x * 11 + y * 31) as u8,
                (x * 3 + y * 41) as u8,
                (x * 17 + y * 13) as u8,
            ])
        }));
        let images = [
            DynamicImage::ImageLuma8(rgba.to_luma8()),
            DynamicImage::ImageLumaA8(rgba.to_luma_alpha8()),
            DynamicImage::ImageRgb8(rgba.to_rgb8()),
            rgba.clone(),
            DynamicImage::ImageLuma16(rgba.to_luma16()),
            DynamicImage::ImageLumaA16(rgba.to_luma_alpha16()),
            DynamicImage::ImageRgb16(rgba.to_rgb16()),
            DynamicImage::ImageRgba16(rgba.to_rgba16()),
            DynamicImage::ImageRgb32F(rgba.to_rgb32f()),
            DynamicImage::ImageRgba32F(rgba.to_rgba32f()),
        ];
        for image in &images {
            for x in 0..=image.width() {
                for y in 0..=image.height() {
                    for width in 0..=image.width() - x {
                        for height in 0..=image.height() - y {
                            assert_region_hash_equivalent(
                                image,
                                &[Rect::new(x as i32, y as i32, width, height)],
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn roi_hash_matches_crop_errors_and_partial_hash_state() {
        let image = DynamicImage::new_rgb8(7, 5);
        for rect in [
            Rect::new(-1, 0, 1, 1),
            Rect::new(0, -1, 1, 1),
            Rect::new(-1, -1, 0, 0),
            Rect::new(7, 0, 1, 1),
            Rect::new(0, 5, 1, 1),
            Rect::new(8, 0, 0, 0),
            Rect::new(0, 6, 0, 0),
            Rect::new(i32::MAX, i32::MAX, u32::MAX, u32::MAX),
            Rect::new(1, 1, u32::MAX, u32::MAX),
        ] {
            assert_region_hash_equivalent(&image, &[Rect::new(1, 1, 2, 2), rect]);
        }
    }

    #[test]
    fn roi_hash_matches_crop_for_empty_and_multiple_regions() {
        let image = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(7, 5, |x, y| {
            image::Rgba([x as u8, y as u8, (x + y * 7) as u8, 255])
        }));
        assert_region_hash_equivalent(&image, &[]);
        assert_region_hash_equivalent(
            &image,
            &[
                Rect::new(1, 1, 3, 2),
                Rect::new(7, 5, 0, 0),
                Rect::new(7, 0, 0, 5),
                Rect::new(0, 5, 7, 0),
                Rect::new(0, 0, 7, 5),
                Rect::new(4, 3, 3, 2),
                Rect::new(1, 1, 3, 2),
            ],
        );
        assert_region_hash_equivalent(&DynamicImage::new_rgba8(0, 0), &[Rect::new(0, 0, 0, 0)]);
    }

    #[test]
    #[ignore = "release-only ROI hashing microbenchmark; run explicitly with --nocapture"]
    fn roi_hash_copy_reduction_benchmark() {
        let image = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(1920, 1080, |x, y| {
            image::Rgba([x as u8, y as u8, (x + y) as u8, 255])
        }));
        let scenarios = [
            ("primary", vec![Rect::new(0, 540, 1920, 540)]),
            (
                "secondary",
                vec![
                    PASSIVE_SECONDARY_TITLE,
                    Rect::new(600, 200, 600, 100),
                    Rect::new(600, 170, 300, 30),
                    Rect::new(600, 500, 600, 100),
                    Rect::new(600, 470, 300, 30),
                ],
            ),
        ];
        for (name, rects) in scenarios {
            assert_region_hash_equivalent(&image, &rects);
            let iterations = 200;
            let run = |copy: bool| {
                let started = Instant::now();
                for _ in 0..iterations {
                    let mut hash = std::collections::hash_map::DefaultHasher::new();
                    for &rect in &rects {
                        if copy {
                            reference_hash_region(std::hint::black_box(&image), rect, &mut hash)
                                .unwrap();
                        } else {
                            hash_region(std::hint::black_box(&image), rect, &mut hash).unwrap();
                        }
                    }
                    std::hint::black_box(hash.finish());
                }
                started.elapsed()
            };
            let crop = run(true);
            let roi = run(false);
            let copied_bytes: u64 = rects
                .iter()
                .map(|rect| u64::from(rect.width) * u64::from(rect.height) * 4)
                .sum();
            println!(
                "ROI hash {name}: iterations={iterations}, crop={crop:?}, roi={roi:?}, avoided_copy_bytes_per_iteration={copied_bytes}"
            );
        }
    }

    #[test]
    fn refresh_rejects_old_capture_and_bypasses_unchanged_cache() {
        let requested = Instant::now();
        assert!(!capture_satisfies_refresh(
            requested - Duration::from_millis(1),
            Some(requested)
        ));
        assert!(capture_satisfies_refresh(requested, Some(requested)));
    }

    #[test]
    fn ordinary_and_empty_texts_always_recognize_their_sender_rectangles() {
        let regions = [
            (Rect::new(1, 1, 10, 10), Some(Rect::new(1, 20, 10, 10))),
            (Rect::new(1, 40, 10, 10), Some(Rect::new(1, 60, 10, 10))),
        ];
        let mut visited = Vec::new();
        let messages = recognize_passive_hall(regions, |rect| {
            visited.push(rect.y);
            Ok(match rect.y {
                1 => "ordinary conversation",
                20 => "player(remark)",
                40 => "",
                60 => "second player",
                _ => unreachable!(),
            }
            .into())
        })
        .unwrap();
        assert_eq!(visited, vec![1, 20, 40, 60]);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].sender.as_deref(), Some("remark"));
        assert_eq!(messages[0].raw_sender.as_deref(), Some("player(remark)"));
        assert!(messages[1].text.is_empty());
        assert_eq!(messages[1].sender.as_deref(), Some("second player"));
    }

    #[test]
    fn signature_tracks_selected_row_and_message_but_ignores_unrelated_pixels() {
        let mut pixels = image::RgbaImage::new(1920, 1080);
        let layout = PassiveLayout::Secondary {
            hall: false,
            selected: Some(Rect::new(80, 228, 170, 67)),
            bubbles: Vec::new(),
            latest: Some(Rect::new(280, 200, 400, 80)),
        };
        let primary = Rect::new(0, 0, 10, 10);
        let first = layout
            .signature(&DynamicImage::ImageRgba8(pixels.clone()), primary)
            .unwrap();
        pixels.put_pixel(1800, 1000, image::Rgba([255, 0, 0, 255]));
        assert_eq!(
            first,
            layout
                .signature(&DynamicImage::ImageRgba8(pixels.clone()), primary)
                .unwrap()
        );
        pixels.put_pixel(100, 260, image::Rgba([255, 0, 0, 255]));
        let selection_changed = layout
            .signature(&DynamicImage::ImageRgba8(pixels.clone()), primary)
            .unwrap();
        assert_ne!(first, selection_changed);
        pixels.put_pixel(300, 220, image::Rgba([255, 0, 0, 255]));
        assert_ne!(
            selection_changed,
            layout
                .signature(&DynamicImage::ImageRgba8(pixels), primary)
                .unwrap()
        );
    }

    #[test]
    fn empty_identity_is_unknown_and_remark_is_effective_sender() {
        for name in [
            "",
            "公共频道",
            "陌生人消息",
            "添加会话对象",
            "当前大厅",
            "truncated...",
            "partial…",
        ] {
            assert_eq!(
                passive_secondary_identity(false, Some(name)),
                ChatIdentity::Unknown,
                "{name}"
            );
        }
        assert_eq!(
            passive_secondary_identity(false, None),
            ChatIdentity::Unknown
        );
        assert_eq!(
            passive_secondary_identity(true, None),
            ChatIdentity::SecondaryHall
        );
        assert_eq!(passive_sender("player(remark)"), Some("remark".into()));
        assert_eq!(
            passive_secondary_identity(false, Some("player(remark)")),
            ChatIdentity::Friend("remark".into())
        );
    }

    /// 回归（Live 化批次4b）：变化门控阈值取自当前 live 快照，不是启动期缓存。
    ///
    /// 生产读取点在观察循环里传 `&live`（`live_configs.snapshot()`）；
    /// 这里直接证明该纯函数使用传入配置的 `ocr.change_*`，且 LiveConfigs
    /// 的快照携带被保存后的新值——若有人改回读 `self.shared.config`，
    /// 该读取点就不再经过此函数，需同步修改本测试。
    #[test]
    fn chat_change_thresholds_read_the_current_live_snapshot() {
        let mut config = crate::config::AppConfig::default();
        config.ocr.change_mean_threshold = 12.5;
        config.ocr.change_pixel_threshold = 0.25;
        assert_eq!(chat_change_thresholds(&config), (12.5, 0.25));

        let live = crate::config::LiveConfigs::from_config(&config);
        assert_eq!(chat_change_thresholds(&live.snapshot()), (12.5, 0.25));

        assert_ne!(
            chat_change_thresholds(&crate::config::AppConfig::default()),
            (12.5, 0.25),
            "默认配置应与自定义值不同，避免测试因默认值巧合通过"
        );
    }
    /// 变化门控 ROI 必须跟随 layout：二级消息区与一级 `chat_rect` 完全不相交，
    /// 沿用一级区域当指纹时，二级新消息**根本不改变**该指纹，只能靠 2s 兜底扫描
    /// （实测：一级 ROI 恒 0.000，二级 ROI 27.8/0.51）。
    /// 这里同时钉住「其余布局仍沿用配置的一级区域」，避免二级分支顺手改坏老行为。
    #[test]
    fn scan_roi_follows_layout_so_secondary_messages_trigger_scans() {
        let primary: Rect = crate::geometry::Rect::new(39, 879, 416, 143);
        let secondary = PassiveLayout::Secondary {
            hall: false,
            selected: None,
            bubbles: Vec::new(),
            latest: None,
        };
        assert_eq!(
            scan_roi_for_layout(&secondary, primary),
            crate::observation::chat::SECONDARY_MESSAGE_SCAN_RECT,
            "二级布局必须用二级消息区做变化指纹，否则二级新消息不触发扫描"
        );
        // 两个区域只在一个小角落相交（实测 x 390..455、y 879..957），
        // 重叠面积占比很小：真正的新消息变化落在二级区域的独有部分。
        // 钉住这个比例，防止有人把二级区域改回一级区域（重叠会变成 100%）。
        let s = crate::observation::chat::SECONDARY_MESSAGE_SCAN_RECT;
        let overlap_w = (primary.x + primary.width as i32)
            .min(s.x + s.width as i32)
            .saturating_sub(primary.x.max(s.x));
        let overlap_h = (primary.y + primary.height as i32)
            .min(s.y + s.height as i32)
            .saturating_sub(primary.y.max(s.y));
        let overlap = overlap_w as f64 * overlap_h as f64;
        let secondary_area = s.width as f64 * s.height as f64;
        assert!(
            overlap / secondary_area < 0.05,
            "二级扫描区域与一级聊天区的重叠不应超过 5%（否则换 ROI 没意义）：\
             overlap={overlap} secondary_area={secondary_area} primary={primary:?} secondary={s:?}"
        );
        assert_eq!(
            scan_roi_for_layout(&PassiveLayout::NoChat, primary),
            primary,
            "没有可信二级几何时沿用配置的一级区域"
        );
    }
}
