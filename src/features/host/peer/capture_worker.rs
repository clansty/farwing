//! Capture/encoder worker lifecycle; owns driver objects on one thread.
use super::super::Lease;
use super::super::VideoConfig;
use super::super::capture;
use super::super::encoder;
use super::super::lock;
use super::super::output_size;
use super::Published;
use crate::features::host::format::{Backend, Color, Format};
use anyhow::Context as _;
use anyhow::Result;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

mod cadence;
mod metrics;
mod pipeline;

/// 关键帧请求的唯一入口。写明理由，否则关键帧一密就分不清是重开、丢帧还是
/// 对端要的——这几种的修法完全不同。
fn need_keyframe(flag: &AtomicBool, reason: &'static str) {
    tracing::debug!(reason, "host keyframe requested");
    flag.store(true, Ordering::Release);
}

#[cfg(not(target_os = "windows"))]
struct TimerResolutionGuard;

#[cfg(not(target_os = "windows"))]
impl TimerResolutionGuard {
    fn acquire_1ms() -> Self {
        Self
    }
}

#[cfg(target_os = "windows")]
struct TimerResolutionGuard {
    active: bool,
}

#[cfg(target_os = "windows")]
impl TimerResolutionGuard {
    fn acquire_1ms() -> Self {
        unsafe extern "system" {
            fn timeBeginPeriod(period: u32) -> u32;
        }
        Self {
            active: unsafe { timeBeginPeriod(1) } == 0,
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for TimerResolutionGuard {
    fn drop(&mut self) {
        if self.active {
            unsafe extern "system" {
                fn timeEndPeriod(period: u32) -> u32;
            }
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

/// Sliding 1-second frame rate estimator feeding 4.51's `observed_fps` / `buffer_fps`.
#[derive(Default)]
struct ObservedFps {
    stamps: std::collections::VecDeque<Instant>,
}
impl ObservedFps {
    fn reset(&mut self) {
        self.stamps.clear();
    }
    fn record(&mut self, now: Instant) -> u32 {
        self.stamps.push_back(now);
        while self
            .stamps
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) > Duration::from_secs(1))
        {
            self.stamps.pop_front();
        }
        let count = self.stamps.len();
        if count < 2 {
            return 0;
        }
        let span = now
            .saturating_duration_since(*self.stamps.front().unwrap())
            .as_secs_f64();
        if span < 0.1 {
            return 0;
        }
        (((count - 1) as f64) / span).round().clamp(1.0, 240.0) as u32
    }
    fn current(&self, now: Instant, fallback: u32) -> u32 {
        let count = self
            .stamps
            .iter()
            .filter(|at| now.saturating_duration_since(**at) <= Duration::from_secs(1))
            .count();
        if count < 2 {
            return fallback;
        }
        let Some(first) = self
            .stamps
            .iter()
            .find(|at| now.saturating_duration_since(**at) <= Duration::from_secs(1))
        else {
            return fallback;
        };
        let span = now.saturating_duration_since(*first).as_secs_f64();
        if span < 0.1 {
            return fallback;
        }
        (((count - 1) as f64) / span).round().clamp(1.0, 240.0) as u32
    }
}

pub(super) fn capture_loop(
    mut screen: capture::Screen,
    handle: Lease,
    cancel: CancellationToken,
    encode_cancel: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    business_ready: Arc<AtomicBool>,
    config: Arc<Mutex<VideoConfig>>,
    keyframe: Arc<AtomicBool>,
    sender: mpsc::Sender<encoder::Encoded>,
    started: Instant,
    transport: crate::features::host::transport::Transport,
    negotiated: Arc<crate::features::host::format::Negotiated>,
    publication: tokio::sync::watch::Sender<Published>,
    pointer: Arc<Mutex<Option<crate::platform::cursor_shape::Snapshot>>>,
) -> Result<()> {
    let _activity = crate::platform::host_service::activity::Work::new();
    // Standalone OpenUUYCHost.exe does not run the viewer's 1ms timer guard;
    // without it, Windows quantizes AcquireNextFrame/sleep waits to 15.625ms.
    let _timer_resolution = TimerResolutionGuard::acquire_1ms();
    let mut runtime = encoder::Runtime::new()?;
    let mut desktop = None;
    let mut encoder = None::<encoder::Encoder>;
    // 第三维是这一轮是不是零拷贝：它换了编码器吃哪种帧，必须跟着重建。
    let mut current: Option<((u32, u32), ((u64, Backend, Format), Color), bool)> = None;
    let mut cached = None::<capture::Frame>;
    let mut pending_new = false;
    let mut pending_raw = None::<capture::RawCapture>;
    let mut cadence = cadence::Cadence::default();
    let mut observed_fps = ObservedFps::default();
    let mut last_frame = None::<Instant>;
    let mut failed = std::collections::HashSet::new();
    let mut encode_errors = 0u32;
    let mut tier_requested = None;
    let mut tier_policy = None::<crate::features::host::parameters::TierPolicy>;
    let mut initial_auto = true;
    let mut admission = crate::features::host::parameters::WindowAdmission::default();
    let mut generation = 0;
    let mut encoding_device = None::<(u64, capture::Device)>;
    let mut transfer = None::<crate::features::host::transfer::Transfer>;
    #[cfg(not(target_os = "linux"))]
    let mut frame_metadata = std::collections::BTreeMap::new();
    #[cfg(target_os = "linux")]
    let mut frame_metadata: std::collections::BTreeMap<i64, ()> =
        std::collections::BTreeMap::new();
    let mut last_diagnostics = None;
    // 零拷贝这条路还值不值得试（建过一次失败就不再试）。
    let mut zero_copy_allowed = true;
    let mut metrics = metrics::Metrics::default();
    let mut paused_capture_at = None::<Instant>;
    // 采集线程注册 MMCSS，避免被同机编码/后台任务抢占；失败不影响采集。
    #[cfg(windows)]
    let _capture_priority = match crate::platform::windows::mmcss::CapturePriority::enter() {
        Ok(priority) => Some(priority),
        Err(error) => {
            tracing::warn!(%error, "host capture MMCSS registration failed");
            None
        }
    };
    let mut pipeline = None::<pipeline::Pipeline>;
    let mut pipeline_key = None::<((u32, u32), ((u64, Backend, Format), Color))>;
    #[cfg(target_os = "linux")]
    let mut linux_pipeline = None::<pipeline::linux_pipeline::LinuxPipeline>;
    #[cfg(target_os = "linux")]
    let mut linux_pipeline_key = None::<((u32, u32), ((u64, Backend, Format), Color), bool)>;
    // 共享纹理环在这台机器上建过一次没成就别再试：退回串行编码，
    // 而不是让采集每帧都重建一次失败。
    let mut pipeline_unavailable = false;

    while !cancel.is_cancelled() && handle.requested() {
        let iteration_started = Instant::now();
        let mut wanted = *lock(&config);
        if !negotiated.permits_format(wanted.format) {
            let previous = wanted.revision;
            let chroma = wanted.format.chroma;
            let hdr = wanted.color.is_hdr();
            negotiated.apply(
                &mut wanted,
                None,
                chroma,
                hdr,
                (screen.width, screen.height),
            )?;
            let mut active = lock(&config);
            if active.revision != previous {
                continue;
            }
            wanted.revision = previous.wrapping_add(1);
            *active = wanted;
        }

        let requested_hdr = wanted.color.is_hdr();
        if desktop.is_none() && transport.media_ready() && wanted.sending && wanted.capturing {
            // The authorized track is already negotiated. Prepare its native
            // capture while ICE/DTLS is still connecting; the gate below still
            // forbids frame acquisition/encoding/sending until transport is up.
            // Nothing is kept warm outside this track's lease/cancellation scope.
            let opened_at = Instant::now();
            let connecting = !connected.load(Ordering::Acquire);
            runtime.begin_gpu_work(negotiated.gpu_compatibility);
            desktop = Some(capture::Desktop::open_selected(&screen)?);
            generation = desktop.as_ref().unwrap().generation;
            tracing::info!(
                elapsed_ms = opened_at.elapsed().as_millis(),
                connecting,
                "host capture preparation completed"
            );
            // Native setup may overlap incoming CaptureSetting changes. Read
            // the current revision before configuring or encoding any frame.
            continue;
        }
        if let Some(desktop) = desktop.as_ref() {
            // T CCDCA0/CF3450 gate HDR on the actual source, not only the
            // requested setting. Keep the request so same-source HDR recovery
            // can re-enable the negotiated format without rewriting user intent.
            negotiated.apply_source(
                &mut wanted,
                (screen.width, screen.height),
                desktop.hdr_available(),
            )?;
        }
        // Only reset TierPolicy, BitrateRamp, and route-switch loss samples when
        // quality tier, custom bitrate, or FPS ceiling actually changes; unrelated
        // CaptureSetting revisions (such as toggling cursor_capture or echoing
        // auto_frame_quality while already in Auto mode) preserve live state.
        let tier_settings = (
            wanted.quality,
            if wanted.quality == 6 {
                wanted.bitrate
            } else {
                0
            },
            wanted.fps,
        );
        let changed = tier_requested != Some(tier_settings);
        if changed {
            tier_policy = (wanted.quality != 6).then(|| {
                crate::features::host::parameters::TierPolicy::new(
                    wanted.quality,
                    wanted.auto_quality,
                    wanted.maximum_quality,
                    wanted.fps,
                )
            });
            initial_auto = true;
            tier_requested = Some(tier_settings);
        }
        let candidate = negotiated
            .candidate(
                &wanted,
                (screen.width, screen.height),
                screen.render_adapter.unwrap_or(screen.adapter),
                &failed,
            )
            .context("本会话的协商编码候选已全部失败")?;
        let hardware =
            candidate.capability.backend != crate::features::host::format::Backend::Software;
        let candidate_id = (
            candidate.capability.adapter,
            candidate.capability.backend,
            candidate.capability.format,
        );
        wanted.format = candidate.capability.format;
        if wanted.format.depth < 10 {
            wanted.color = crate::features::host::format::Color::Sdr;
        }
        wanted.maximum = candidate.maximum_for(wanted.requested_maximum);
        let max_fps = wanted.fps.min(candidate.fps).min(screen.fps).max(1);
        wanted.fps = max_fps;
        if let Some(active) = pipeline.as_mut() {
            let stats = active.stats();
            metrics.absorb(stats);
        }
        #[cfg(target_os = "linux")]
        if let Some(active) = linux_pipeline.as_ref() {
            let stats = active.stats();
            metrics.absorb(stats);
            if active.is_finished() {
                let (detail, blacklist, reconfigure) = linux_pipeline
                    .take()
                    .expect("checked above")
                    .finish();
                tracing::warn!(
                    detail = detail.as_deref().unwrap_or(""),
                    blacklist,
                    reconfigure,
                    ?candidate_id,
                    "linux host encode pipeline exited; rebuilding"
                );
                if blacklist {
                    failed.insert(candidate_id);
                }
                linux_pipeline_key = None;
                current = None;
                need_keyframe(&keyframe, "linux_pipeline_exited");
            }
        }
        let maximum_quality = negotiated.maximum_quality(
            wanted.format,
            (screen.width, screen.height),
            wanted.maximum,
        );
        #[cfg(target_os = "android")]
        let budget_size = {
            // Android 竖屏会经 SurfaceControl 硬件旋转 90° 以横屏分辨率编码再配合 CVO 还原，
            // 因此码率预算也按横屏尺寸计算，避免被误砍到 608x1080 的 1/3。
            let landscape = (
                screen.width.max(screen.height),
                screen.width.min(screen.height),
            );
            crate::media::geometry::fit_size(landscape.0, landscape.1, wanted.maximum)
        };
        #[cfg(not(target_os = "android"))]
        let budget_size =
            crate::media::geometry::fit_size(screen.width, screen.height, wanted.maximum);
        let automatic_mode = tier_policy.as_ref().is_some_and(|p| p.is_automatic());
        if let Some(policy) = tier_policy.as_mut() {
            let quality_cap = if policy.is_automatic() {
                maximum_quality.min(wanted.entitlement_quality_limit)
            } else {
                maximum_quality
            };
            policy.limits(quality_cap, max_fps);
            let sample = transport.automatic_rates();
            if wanted.sending
                && wanted.capturing
                && connected.load(Ordering::Acquire)
                && let Some((next_quality, next_fps, reason)) = policy.observe(
                    Instant::now(),
                    wanted.format,
                    budget_size,
                    last_frame.is_some_and(|at| at.elapsed() < Duration::from_secs(1)),
                    sample,
                )
            {
                tracing::info!(
                    automatic = policy.is_automatic(),
                    quality = next_quality,
                    fps = next_fps,
                    ?reason,
                    probe_bps = sample.probe,
                    lower_bps = sample.lower,
                    loss = sample.loss,
                    "host video tier changed"
                );
                metrics.tier_changes += 1;
                initial_auto = false;
            }
            wanted.quality = policy.quality();
            wanted.fps = policy.fps();
        }
        cadence.configure(wanted.fps, screen.fps);
        metrics.report(
            wanted.fps,
            observed_fps.current(Instant::now(), 0),
            screen.adapter,
            candidate.capability.adapter,
        );
        transport.fps(wanted.fps);
        let bounds = if let Some(policy) = tier_policy.as_ref() {
            policy.bounds(wanted.format, budget_size, wanted.bitrate, initial_auto)
        } else {
            crate::features::host::parameters::fixed(
                wanted.format,
                wanted.quality,
                wanted.bitrate,
                budget_size,
                wanted.fps,
            )
        };
        let quality_target = crate::features::host::format::QualityTarget {
            bitrate: bounds.maximum,
            fps: wanted.fps,
        };
        if wanted.sending && wanted.capturing {
            transport.quality(automatic_mode, wanted.quality, changed);
            transport.configure(bounds);
        } else {
            transport.pause();
        }
        if !connected.load(Ordering::Acquire)
            || !business_ready.load(Ordering::Acquire)
            || !transport.media_ready()
            || !wanted.sending
            || !wanted.capturing
        {
            if !wanted.capturing {
                if last_diagnostics.take().is_some() {
                    handle.video(None);
                }
                desktop = None;
                encoder = None;
                pipeline = None;
                pipeline_key = None;
                #[cfg(target_os = "linux")]
                {
                    linux_pipeline = None;
                    linux_pipeline_key = None;
                }
                current = None;
                transfer = None;
                encoding_device = None;
                publication.send_if_modified(|state| {
                    if state.capturing || state.visible {
                        state.capturing = false;
                        state.visible = false;
                        true
                    } else {
                        false
                    }
                });
            }
            cached = None;
            pending_new = false;
            pending_raw = None;
            cadence.reset();
            observed_fps.reset();
            if !wanted.capturing {
                runtime.end_gpu_work();
            }
            last_frame = None;
            need_keyframe(&keyframe, "capture_unavailable");
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        if desktop.is_none() {
            runtime.begin_gpu_work(negotiated.gpu_compatibility);
            desktop = Some(capture::Desktop::open_selected(&screen)?);
            generation = desktop.as_ref().unwrap().generation;
            // Readiness can change after the preparation gate above. Apply the
            // same policy and reread settings after either native open path.
            continue;
        }
        if transport.media_rate().min(bounds.maximum)
            < crate::features::host::parameters::MIN_ENCODER_RATE
        {
            // Keep source/cursor/recovery observations alive during a transport
            // pause, without preprocessing the desktop at the full video rate.
            // Do not advance WindowAdmission: it counts actual candidate frames.
            if paused_capture_at.is_some_and(|at| at.elapsed() < Duration::from_millis(100)) {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            paused_capture_at = Some(Instant::now());
        } else {
            paused_capture_at = None;
        }
        // 零拷贝：编码器能直接吃显存里的帧时，让采集把画面留在显存里，缩放与
        // 色彩转换都交给 GPU。采集那边切不过去（不是 wlr-screencopy、这块屏的
        // 旋转 GPU 还原不了）就照旧走系统内存，两条路给出来的尺寸是一样的。
        // 试过一次不行就不再试，免得每帧都在建滤镜图上失败一遍。
        let want_zero_copy = hardware
            && zero_copy_allowed
            && encoder::Encoder::hardware_images(candidate.capability.backend);
        {
            let desktop = desktop.as_mut().context("缺少采集源")?;
            if want_zero_copy != desktop.hardware_active() {
                desktop.hardware_images(want_zero_copy);
            }
            // 说做不到就别每帧再问一遍。
            if want_zero_copy && !desktop.hardware_active() {
                zero_copy_allowed = false;
            }
        }
        // NVENC 即使和采集同卡也用独立的 D3D11 上下文：采集/预处理在采集上下文
        // 上按 fence 交付，不依赖 NVENC 自己怎么处理采集上下文。采集源可能在本轮
        // 里被换掉（GDI↔DXGI 恢复），所以每次都要拿当时的采集源重算一次。
        let isolated_nvenc = hardware
            && candidate.capability.backend == crate::features::host::format::Backend::Nvidia;
        let select_device = |source: &capture::Device,
                             source_adapter: u64,
                             encoding_device: &mut Option<(u64, capture::Device)>|
         -> Result<(capture::Device, capture::Device)> {
            let source = source.clone();
            if !hardware || (!isolated_nvenc && candidate.capability.adapter == source_adapter) {
                return Ok((source.clone(), source));
            }
            if encoding_device
                .as_ref()
                .is_none_or(|(adapter, _)| *adapter != candidate.capability.adapter)
            {
                let (device, _) = capture::create_device(candidate.capability.adapter)?;
                tracing::info!(
                    source_adapter,
                    encoder_adapter = candidate.capability.adapter,
                    isolated_nvenc,
                    "host encoding device created independently of capture"
                );
                *encoding_device = Some((candidate.capability.adapter, device));
            }
            Ok((source, encoding_device.as_ref().unwrap().1.clone()))
        };
        // 共享环和编码线程只依赖采集源和候选，跟这一帧的内容无关，所以在第一帧
        // 之前就建好：先抓帧再建会把第一个 present 直接吞掉，静态桌面上那意味着
        // 主控一直收不到画面。
        // 建的时候码率估计可能还停在暂停值，编码器会话不接受太小的目标码率，
        // 用一个能建起来的下限起步；真正的码率每帧由 submit 时的 rate 重配。
        let initial_peak = transport
            .media_rate()
            .min(bounds.maximum)
            .max(crate::features::host::parameters::MIN_ENCODER_RATE);
        let pipeline_target = desktop
            .as_ref()
            .and_then(|desktop| desktop.raw_desc())
            .filter(|_| {
                cfg!(windows)
                    && !pipeline_unavailable
                    && hardware
                    && candidate.capability.backend
                        == crate::features::host::format::Backend::Nvidia
                    && candidate.capability.adapter == screen.adapter
                    // 零拷贝那条路要的是编码器直接吃显存帧、串行地交出去；流水线
                    // 自己在编码线程里缩放，两者不能同时开。
                    && !want_zero_copy
            })
            .map(|_| {
                // 缩放/上限由预处理做，编码尺寸必须和它算出来的完全一致，不能只按
                // 画质档位算：档位尺寸被协商上限压小时两者会差一截。
                let (width, height) = output_size(screen.width, screen.height, wanted.quality);
                (
                    crate::media::geometry::fit_size(width, height, wanted.maximum),
                    (candidate_id, wanted.color),
                )
            });
        if pipeline_target != pipeline_key {
            drop(pipeline.take());
            pipeline_key = None;
            // Only the capture source knows the latest desktop across encoding modes.
            cached = None;
            pending_new = false;
            pending_raw = None;
            cadence.reset();
            observed_fps.reset();
            last_frame = None;
            // 进出流水线都等于换了一个编码器会话：串行那个会话要么让位给流水线，
            // 要么切回来时它的参考帧已经被流水线送出的画面顶掉了，必须重建并从
            // 关键帧起播。
            encoder = None;
            current = None;
            transfer = None;
            need_keyframe(&keyframe, "pipeline_mode_changed");
            if let Some(key) = pipeline_target {
                let rebuilding = Instant::now();
                let source = desktop.as_ref().context("缺少采集源")?;
                let raw_desc = source.raw_desc().context("采集源不再提供DXGI原始纹理")?;
                let source_adapter = source.screen.adapter;
                let created =
                    match select_device(&source.device, source_adapter, &mut encoding_device) {
                        Ok((source, destination)) => pipeline::Pipeline::new(
                            &source,
                            destination,
                            raw_desc,
                            key.0,
                            wanted.format,
                            crate::features::host::format::Rate {
                                target: initial_peak,
                                peak: initial_peak,
                                fps: wanted.fps,
                                observed_fps: wanted.fps,
                                quality: wanted.quality,
                                quality_target,
                            },
                            wanted.color,
                            negotiated.av1_visible_size,
                            sender.clone(),
                            keyframe.clone(),
                            encode_cancel.clone(),
                            started,
                        ),
                        Err(error) => Err(error),
                    };
                match created {
                    Ok(created) => {
                        tracing::info!(
                            size = ?key.0,
                            ?candidate_id,
                            elapsed_ms = rebuilding.elapsed().as_secs_f64() * 1000.,
                            "host encode pipeline replacement completed"
                        );
                        handle.encoder(
                            created.implementation(),
                            created.maximum_size(),
                            &screen,
                            desktop.as_ref().context("缺少采集源")?.backend_name(),
                        );
                        pipeline = Some(created);
                        pipeline_key = Some(key);
                        frame_metadata.clear();
                        encode_errors = 0;
                        need_keyframe(&keyframe, "pipeline_rebuilt");
                    }
                    Err(error) => {
                        tracing::warn!(%error,?candidate_id,"host encode pipeline unavailable; falling back to the serial path");
                        pipeline_unavailable = true;
                    }
                }
            }
        }
        let keyframe_due = keyframe.load(Ordering::Acquire);
        cadence.wait_before_capture(
            Instant::now(),
            pending_new || pending_raw.is_some(),
            keyframe_due,
        );
        let now = Instant::now();
        let needs_repeat = if let Some(active) = pipeline.as_ref() {
            active.needs_refinement()
        } else {
            cached.is_some()
        };
        let repeat_at = needs_repeat.then(|| {
            if keyframe_due {
                now
            } else {
                last_frame.map_or(now, |at| {
                    at + Duration::from_secs_f64(1.0 / f64::from(wanted.fps.min(30)))
                })
            }
        });
        let wait_ms = cadence.timeout(now, pending_new || pending_raw.is_some(), repeat_at);
        let refine_due = pipeline.is_some() && repeat_at.is_some_and(|at| now >= at);
        let capture_started = Instant::now();
        // AcquireNextFrame already blocks until the next desktop present (or
        // this timeout). Sleeping to a separate deadline first makes the loop
        // wake just after that present and wait a whole extra refresh.
        let mask_policy = handle.window_protection();
        if pipeline.is_some() {
            let stream = desktop.as_mut().context("缺少采集源")?;
            let generation_before = stream.generation;
            let raw = pipeline
                .as_mut()
                .expect("raw pipeline exists")
                .next_raw(
                    stream,
                    wait_ms,
                    pending_raw.as_ref().map(|frame| frame.revision),
                    wanted.quality,
                    wanted.cursor_capture,
                    refine_due,
                    wanted.color.is_hdr(),
                    wanted.maximum,
                    mask_policy.as_ref(),
                );
            metrics.capture.record(capture_started.elapsed());
            // 采集源被换掉（分辨率/后端/设备变了）时共享环作废：重建流水线，
            // 别把旧设备的纹理环继续往里灌。
            let capture_state = desktop.as_ref().context("缺少采集源")?;
            screen = capture_state.screen.clone();
            if capture_state.generation != generation_before {
                generation = capture_state.generation;
                cached = None;
                pending_new = false;
                pending_raw = None;
                cadence.reset();
                last_frame = None;
                pipeline = None;
                pipeline_key = None;
                encoder = None;
                current = None;
                transfer = None;
                encoding_device = None;
                need_keyframe(&keyframe, "capture_source_changed");
                continue;
            }
            // 画面不在采集线程合成光标，指针通道必须继续喂；否则内嵌光标关掉
            // 时主控的光标位置会停住。
            *lock(&pointer) = capture_state.cursor.clone();
            let raw = match raw {
                Ok(raw) => raw,
                #[cfg(windows)]
                Err(error)
                    if error.is::<crate::platform::windows::transfer::pipeline::Unavailable>() =>
                {
                    tracing::warn!(%error, "capture sharing unavailable; retaining DXGI with serial encoding");
                    pending_raw = None;
                    pipeline = None;
                    pipeline_key = None;
                    pipeline_unavailable = true;
                    cached = None;
                    pending_new = false;
                    last_frame = None;
                    cadence.reset();
                    encoder = None;
                    current = None;
                    transfer = None;
                    need_keyframe(&keyframe, "pipeline_sharing_unavailable");
                    continue;
                }
                Err(error) => return Err(error),
            };
            if !capture_state.available {
                pending_raw = None;
                last_frame = None;
                cadence.reset();
                publication.send_if_modified(|state| {
                    let changed = state.visible;
                    state.visible = false;
                    changed
                });
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            if let Some(raw) = raw {
                metrics.new_frames += u64::from(raw.is_new);
                metrics.coalesced_frames += u64::from(pending_raw.is_some());
                pending_raw = Some(raw);
            }
            if pending_raw.is_none() || !cadence.take(Instant::now()) {
                continue;
            }
            let raw = pending_raw.take().expect("pending raw frame");
            let size = pipeline_key.context("流水线缺少编码尺寸")?.0;
            let delivered_at = Instant::now();
            let raw_peak = transport.media_rate().min(bounds.maximum);
            let peak = tier_policy
                .as_mut()
                .map_or(raw_peak, |p| p.smooth_bitrate(delivered_at, raw_peak));
            let codec_minimum = crate::features::host::parameters::MIN_ENCODER_RATE;
            if peak < codec_minimum {
                continue;
            }
            let (media_rate, discard_frame) =
                admission.next(peak, codec_minimum, transport.cwnd_ratio());
            if discard_frame {
                metrics.admission_drops += 1;
                continue;
            }
            let live_fps = observed_fps.current(delivered_at, wanted.fps);
            let rate = crate::features::host::format::Rate {
                target: media_rate,
                peak,
                fps: wanted.fps,
                observed_fps: live_fps,
                quality: wanted.quality,
                quality_target,
            };
            let submit_started = Instant::now();
            let accepted = pipeline
                .as_mut()
                .expect("raw pipeline exists")
                .submit_raw(raw, rate);
            metrics.transfer.record(submit_started.elapsed());
            metrics.work.record(iteration_started.elapsed());
            match accepted {
                Ok(true) => {
                    metrics.bitrate = media_rate;
                    observed_fps.record(delivered_at);
                    last_frame = Some(delivered_at);
                    handle.source(
                        &screen,
                        desktop.as_ref().map_or("DXGI", |d| d.backend_name()),
                    );
                    if let Some(active) = pipeline.as_ref() {
                        let diagnostics = super::super::ActiveEncoding {
                            preferred_gpu: negotiated.preference().0,
                            preferred_codec: negotiated.preference().1,
                            selection: negotiated
                                .selection_reason(&candidate.capability, !failed.is_empty()),
                            backend: candidate.capability.backend,
                            adapter: candidate.capability.adapter,
                            format: wanted.format,
                            size,
                            fps: wanted.fps,
                            target_bps: media_rate,
                            path: active.path().to_owned(),
                        };
                        if last_diagnostics.as_ref() != Some(&diagnostics) {
                            handle.video(Some(diagnostics.clone()));
                            last_diagnostics = Some(diagnostics);
                        }
                    }
                    let mut active = lock(&config);
                    if active.revision == wanted.revision {
                        active.reported_quality = wanted.quality;
                    }
                    let state = Published {
                        screen: screen.clone(),
                        capturing: true,
                        visible: true,
                        quality: wanted.quality,
                        fps: wanted.fps,
                        format: wanted.format,
                        budget_size,
                        encoder: Some(candidate.capability.backend),
                        capture: desktop.as_ref().map_or("DXGI", |d| d.backend_name()).into(),
                    };
                    publication.send_if_modified(|old| {
                        if *old != state {
                            *old = state;
                            true
                        } else {
                            false
                        }
                    });
                }
                Ok(false) => metrics.transfer_busy += 1,
                Err(error) => {
                    let (detail, blacklist, reconfigure) = pipeline
                        .take()
                        .map(pipeline::Pipeline::finish)
                        .unwrap_or((None, false, false));
                    let detail = detail.unwrap_or_default();
                    tracing::warn!(%error, %detail, blacklist, reconfigure, ?candidate_id, "host encode pipeline submit failed; rebuilding");
                    if blacklist {
                        failed.insert(candidate_id);
                    } else if !reconfigure {
                        pipeline_unavailable = true;
                    }
                    pipeline_key = None;
                    encoder = None;
                    current = None;
                    need_keyframe(&keyframe, "pipeline_submit_failed");
                }
            }
            continue;
        }
        #[cfg(target_os = "android")]
        {
            // 竖屏屏幕通过 SurfaceControl 旋转 90° CW 编为横屏 1920x1080（或随画质降档 1280x720），
            // 再通过 RTP CVO 通知主控端逆向旋转 270° 还原竖屏，充分利用编码器分辨率与码率预算。
            let (enc_src, proj_orientation) = if screen.height > screen.width {
                ((screen.height, screen.width), 1u8)
            } else {
                ((screen.width, screen.height), 0u8)
            };
            let (out_w, out_h) = output_size(enc_src.0, enc_src.1, wanted.quality);
            let target_size = crate::media::geometry::fit_size(out_w, out_h, wanted.maximum);
            desktop
                .as_mut()
                .context("缺少采集源")?
                .ensure_video_started(
                    wanted.format.codec,
                    target_size,
                    wanted.fps,
                    initial_peak,
                    proj_orientation,
                    keyframe_due,
                )?;
        }
        let captured = desktop.as_mut().context("缺少采集源")?.next(
            wait_ms,
            wanted.quality,
            wanted.cursor_capture,
            wanted.color.is_hdr(),
            wanted.maximum,
            mask_policy.as_ref(),
        );
        metrics.capture.record(capture_started.elapsed());
        let captured = captured?;
        let capture_state = desktop.as_ref().context("缺少采集源")?;
        *lock(&pointer) = capture_state.cursor.clone();
        if generation != capture_state.generation {
            generation = capture_state.generation;
            encoder = None;
            pipeline = None;
            pipeline_key = None;
            #[cfg(target_os = "linux")]
            {
                linux_pipeline = None;
                linux_pipeline_key = None;
            }
            cached = None;
            pending_new = false;
            pending_raw = None;
            cadence.reset();
            observed_fps.reset();
            current = None;
            last_frame = None;
            transfer = None;
            need_keyframe(&keyframe, "capture_source_changed");
        }
        screen = capture_state.screen.clone();
        // A selected source remains attached during temporary capture loss.
        // Removing its track here can make the receiver unsubscribe and prevent
        // the next capture attempt. Visibility has its own permission report.
        publication.send_if_modified(|state| {
            let changed = state.screen != screen || !state.capturing;
            if state.screen != screen {
                state.screen.clone_from(&screen);
            }
            state.capturing = true;
            changed
        });
        handle.source(&screen, capture_state.backend_name());
        if wanted.color.is_hdr()
            != (requested_hdr && capture_state.hdr_available() && wanted.format.depth == 10)
        {
            // Capture recovery or source refresh changed the effective format.
            // Rebuild preprocessing/encoder before admitting this frame.
            cached = None;
            pending_new = false;
            pending_raw = None;
            cadence.reset();
            observed_fps.reset();
            continue;
        }
        if !capture_state.available {
            cached = None;
            pending_new = false;
            pending_raw = None;
            cadence.reset();
            observed_fps.reset();
            publication.send_if_modified(|state| {
                if state.visible {
                    state.visible = false;
                    true
                } else {
                    false
                }
            });
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        let mut uncacheable = None::<capture::Frame>;
        if let Some(frame) = captured {
            metrics.new_frames += u64::from(frame.is_new);
            // 门户那种从合成器池子里借来的显存帧不能留「上一帧」：池子本来就
            // 浅，攥着不放合成器就没得写，它报 `Out of buffers` 之后整条流会
            // 重来、一路退到共享内存。wlr 的显存缓冲是我们自己分配的，留一份
            // 不影响合成器，静态屏上还得靠它发保活帧，所以照旧缓存。
            if frame.cacheable() {
                metrics.coalesced_frames += u64::from(pending_new);
                cached = Some(frame);
                pending_new = true;
            } else {
                cached = None;
                pending_new = false;
                uncacheable = Some(frame);
            }
        } else {
            metrics.empty_captures += 1;
        }
        let delivered_at = Instant::now();
        let frame = if let Some(frame) = uncacheable {
            // Android 侧帧已由 MediaCodec 硬编完成（帧率已由 KEY_MAX_FPS_TO_ENCODER 控制），
            // 不能在 cadence 层静默丢弃 P 帧导致 DPB 参考链断裂和关键帧风暴。
            #[cfg(not(target_os = "android"))]
            if !cadence.take(delivered_at) {
                continue;
            }
            #[cfg(target_os = "android")]
            let _ = cadence.take(delivered_at);
            frame
        } else {
            let Some(mut frame) = cached.clone() else {
                continue;
            };
            #[cfg(target_os = "linux")]
            let linux_refining = linux_pipeline
                .as_ref()
                .is_some_and(|active| active.needs_refinement());
            #[cfg(not(target_os = "linux"))]
            let linux_refining = false;
            if !pending_new
                && !keyframe.load(Ordering::Acquire)
                && !linux_refining
                && last_frame.is_some_and(|at| {
                    at.elapsed() < Duration::from_secs_f64(1.0 / f64::from(wanted.fps.min(30)))
                })
            {
                continue;
            }
            if !cadence.take(delivered_at) {
                continue;
            }
            if !pending_new {
                frame.captured = delivered_at;
                frame.is_new = false;
                metrics.repeated_inputs += 1;
            }
            frame
        };
        let raw_peak = transport.media_rate().min(bounds.maximum);
        let peak = tier_policy
            .as_mut()
            .map_or(raw_peak, |p| p.smooth_bitrate(delivered_at, raw_peak));
        // A zero/tiny allocation is a transport pause, not an encoder failure.
        // Do not fabricate bandwidth by clamping it back to a quality floor.
        let codec_minimum = crate::features::host::parameters::MIN_ENCODER_RATE;
        if peak < codec_minimum {
            #[cfg(target_os = "android")]
            need_keyframe(&keyframe, "android_preencoded_drop");
            continue;
        }
        let (media_rate, discard_frame) =
            admission.next(peak, codec_minimum, transport.cwnd_ratio());
        if discard_frame {
            metrics.admission_drops += 1;
            #[cfg(target_os = "android")]
            need_keyframe(&keyframe, "android_preencoded_drop");
            continue;
        }
        // 发送队列满时在编码前就把这一帧丢掉，而不是编完了再丢：编完再丢会丢掉
        // 下游正在引用的参考帧，而主控那边没有 RTP 丢包、不会请求关键帧。队列
        // 只有这个线程往里放，编码期间容量只增不减，所以这里放行就不会再失败。
        anyhow::ensure!(!sender.is_closed(), "画面发送队列已关闭");
        if sender.capacity() == 0 {
            metrics.send_drops += 1;
            #[cfg(target_os = "android")]
            need_keyframe(&keyframe, "android_preencoded_drop");
            continue;
        }
        // 以帧自己为准：后端重建（换屏、换光标设置）之后可能没切回来，也可能这一帧
        // 走的是「上一帧原样再发」，编码器要跟着它走，不然一个喂显存帧、一个等系统内存帧。
        let zero_copy = frame.hardware_image();
        #[cfg(windows)]
        let size = {
            let (width, height) = output_size(screen.width, screen.height, wanted.quality);
            let size = crate::media::geometry::fit_size(width, height, wanted.maximum);
            let mut tex_desc = windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default();
            unsafe {
                frame.image.GetDesc(&mut tex_desc);
            }
            if (frame.width, frame.height) != size || (tex_desc.Width, tex_desc.Height) != size {
                cached = None;
                pending_new = false;
                continue;
            }
            size
        };
        #[cfg(target_os = "android")]
        let size = (frame.width, frame.height);
        #[cfg(not(any(windows, target_os = "android")))]
        let size = output_size(frame.width, frame.height, wanted.quality);
        // 采集源可能刚被换掉（GDI↔DXGI 恢复），设备要按这一帧所属的采集源取。
        let (source_adapter, source_handle) = {
            let source = desktop.as_ref().context("缺少采集源")?;
            (source.screen.adapter, source.device.clone())
        };
        let (source_device, device) =
            match select_device(&source_handle, source_adapter, &mut encoding_device) {
                Ok(pair) => pair,
                Err(error) => {
                    tracing::warn!(%error,?candidate_id,"encoder adapter failed");
                    failed.insert(candidate_id);
                    continue;
                }
            };
        #[cfg(target_os = "linux")]
        {
            let target_key = (size, (candidate_id, wanted.color), zero_copy);
            if linux_pipeline_key != Some(target_key) {
                drop(linux_pipeline.take());
                linux_pipeline_key = None;
                let rate = crate::features::host::format::Rate {
                    target: media_rate,
                    peak,
                    fps: wanted.fps,
                    observed_fps: observed_fps.current(delivered_at, wanted.fps),
                    quality: wanted.quality,
                    quality_target,
                };
                match pipeline::linux_pipeline::LinuxPipeline::new(
                    candidate.capability.backend,
                    hardware,
                    zero_copy,
                    device.clone(),
                    size,
                    wanted.format,
                    rate,
                    wanted.color,
                    negotiated.av1_visible_size,
                    frame.image.clone(),
                    sender.clone(),
                    keyframe.clone(),
                    encode_cancel.clone(),
                    started,
                ) {
                    Ok(created) => {
                        if created.zero_copy_fallback() {
                            zero_copy_allowed = false;
                        }
                        handle.encoder(
                            created.implementation(),
                            created.maximum_size(),
                            &screen,
                            desktop.as_ref().context("缺少采集源")?.backend_name(),
                        );
                        linux_pipeline = Some(created);
                        linux_pipeline_key = Some(target_key);
                        current = Some(target_key);
                        need_keyframe(&keyframe, "linux_pipeline_created");
                    }
                    Err(error) => {
                        tracing::warn!(%error, ?candidate_id, "linux host encode pipeline init failed; disabling candidate");
                        failed.insert(candidate_id);
                        cached = None;
                        pending_new = false;
                        cadence.reset();
                        current = None;
                        continue;
                    }
                }
            }
            pending_new = false;
            let live_fps = observed_fps.record(delivered_at);
            let rate = crate::features::host::format::Rate {
                target: media_rate,
                peak,
                fps: wanted.fps,
                observed_fps: if live_fps > 0 { live_fps } else { wanted.fps },
                quality: wanted.quality,
                quality_target,
            };
            let submit_result = linux_pipeline
                .as_ref()
                .expect("linux pipeline exists")
                .submit(pipeline::linux_pipeline::LinuxJob {
                    frame,
                    rate,
                    size,
                });
            metrics.work.record(iteration_started.elapsed());
            match submit_result {
                Ok(()) => {
                    metrics.bitrate = media_rate;
                    last_frame = Some(delivered_at);
                    if let Some(active) = linux_pipeline.as_ref() {
                        let diagnostics = super::super::ActiveEncoding {
                            preferred_gpu: negotiated.preference().0,
                            preferred_codec: negotiated.preference().1,
                            selection: negotiated
                                .selection_reason(&candidate.capability, !failed.is_empty()),
                            backend: candidate.capability.backend,
                            adapter: candidate.capability.adapter,
                            format: wanted.format,
                            size,
                            fps: wanted.fps,
                            target_bps: media_rate,
                            path: active.path().to_owned(),
                        };
                        if last_diagnostics.as_ref() != Some(&diagnostics) {
                            handle.video(Some(diagnostics.clone()));
                            last_diagnostics = Some(diagnostics);
                        }
                    }
                    let mut active = lock(&config);
                    if active.revision == wanted.revision {
                        active.reported_quality = wanted.quality;
                    }
                    let state = Published {
                        screen: screen.clone(),
                        capturing: true,
                        visible: true,
                        quality: wanted.quality,
                        fps: wanted.fps,
                        format: wanted.format,
                        budget_size,
                        encoder: Some(candidate.capability.backend),
                        capture: desktop.as_ref().map_or("Linux", |d| d.backend_name()).into(),
                    };
                    publication.send_if_modified(|old| {
                        if *old != state {
                            *old = state;
                            true
                        } else {
                            false
                        }
                    });
                }
                Err(error) => {
                    let (detail, blacklist, reconfigure) = linux_pipeline
                        .take()
                        .map(pipeline::linux_pipeline::LinuxPipeline::finish)
                        .unwrap_or((None, false, false));
                    tracing::warn!(%error, detail = detail.as_deref().unwrap_or(""), blacklist, reconfigure, ?candidate_id, "linux host encode pipeline submit failed; rebuilding");
                    if blacklist {
                        failed.insert(candidate_id);
                    }
                    linux_pipeline_key = None;
                    current = None;
                    need_keyframe(&keyframe, "linux_pipeline_submit_failed");
                }
            }
            continue;
        }
        #[cfg(not(target_os = "linux"))]
        {
        // 同一块卡、同一个后端时先试原地重配（目前只有 QSV 会答 true）：尺寸变了
        // 不必拆掉重建整个驱动会话。零拷贝那一维必须没变——它换的是编码器吃哪种帧，
        // 那种变化只能重建。
        if current.is_some_and(|(old_size, old_candidate, old_zero_copy)| {
            (old_size != size || old_candidate != (candidate_id, wanted.color))
                && old_zero_copy == zero_copy
                && old_candidate.0.0 == candidate_id.0
                && old_candidate.0.1 == candidate_id.1
        }) && let Some(active) = encoder.as_mut()
        {
            let rate = crate::features::host::format::Rate {
                target: media_rate,
                peak,
                fps: wanted.fps,
                observed_fps: observed_fps.current(delivered_at, wanted.fps),
                quality: wanted.quality,
                quality_target,
            };
            match active.reconfigure_stream(&device, size, wanted.format, rate, wanted.color) {
                Ok(true) => {
                    handle.encoder(
                        active.implementation(),
                        active.maximum_size(),
                        &screen,
                        desktop.as_ref().context("缺少采集源")?.backend_name(),
                    );
                    current = Some((size, (candidate_id, wanted.color), zero_copy));
                    frame_metadata.clear();
                    encode_errors = 0;
                    need_keyframe(&keyframe, "stream_reconfigured");
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(%error, ?size, ?candidate_id, "host encoder stream reconfiguration rejected; rebuilding candidate")
                }
            }
        }
        if current.is_none_or(|(old_size, old_candidate, old_zero_copy)| {
            old_size != size
                || old_candidate != (candidate_id, wanted.color)
                || old_zero_copy != zero_copy
        }) {
            let rebuilding = Instant::now();
            // Release before replacement to avoid consuming a second driver
            // session solely for a size/candidate transition (T C2D840).
            drop(encoder.take());
            let rate = crate::features::host::format::Rate {
                target: media_rate,
                peak,
                fps: wanted.fps,
                observed_fps: observed_fps.current(delivered_at, wanted.fps),
                quality: wanted.quality,
                quality_target,
            };
            let close_ms = rebuilding.elapsed().as_secs_f64() * 1000.;
            let created = if hardware {
                encoder::Encoder::hardware_format_from_frame(
                    candidate.capability.backend,
                    &device,
                    size,
                    wanted.format,
                    rate,
                    wanted.color,
                    &frame.image,
                )
            } else {
                encoder::Encoder::software_format(&device, size, wanted.format, rate)
            };
            // 零拷贝这条链路建不起来（VPP 转不动、滤镜图出错）不算致命：关掉它，
            // 让采集退回系统内存，这一次按普通那条再建一次。下一轮开头会把
            // 采集也切回去，`current` 认得这个变化，编码器会跟着重建。
            let created = match created {
                Err(error) if zero_copy && hardware => {
                    tracing::warn!(%error, "零拷贝链路建立失败，退回系统内存");
                    // 这里只把「不再试」记下来：`zero_copy` 留着，下一轮开头才会
                    // 真的去让采集切回系统内存，`current` 也才认得出这个变化。
                    zero_copy_allowed = false;
                    encoder::Encoder::hardware_format(
                        candidate.capability.backend,
                        &device,
                        size,
                        wanted.format,
                        rate,
                        wanted.color,
                    )
                }
                other => other,
            };
            encoder = match created {
                Ok(created) => {
                    tracing::info!(
                        ?size,
                        ?candidate_id,
                        close_ms,
                        elapsed_ms = rebuilding.elapsed().as_secs_f64() * 1000.,
                        "host encoder replacement completed"
                    );
                    handle.encoder(
                        created.implementation(),
                        created.maximum_size(),
                        &screen,
                        desktop.as_ref().context("缺少采集源")?.backend_name(),
                    );
                    Some(created)
                }
                Err(error) => {
                    tracing::warn!(%error,?candidate_id,"host encoder initialization failed; disabling this candidate");
                    failed.insert(candidate_id);
                    encoder = None;
                    cached = None;
                    pending_new = false;
                    pending_raw = None;
                    cadence.reset();
                    current = None;
                    continue;
                }
            };
            current = Some((size, (candidate_id, wanted.color), zero_copy));
            frame_metadata.clear();
            encode_errors = 0;
            need_keyframe(&keyframe, "encoder_created");
        }
        let active_encoder = encoder.as_mut().context("缺少编码器")?;
        let needs_transfer = device != source_device;
        let transfer_started = Instant::now();
        let prepared = (|| -> Result<Option<crate::features::host::transfer::Delivery>> {
            if !needs_transfer {
                return Ok(None);
            }
            if transfer
                .as_ref()
                .is_none_or(|t| !t.matches(&source_device, &device, &frame))
            {
                transfer = Some(crate::features::host::transfer::Transfer::new(
                    &source_device,
                    &device,
                    &frame,
                )?);
            }
            transfer
                .as_mut()
                .unwrap()
                .copy(&frame, || !encode_cancel.load(Ordering::Acquire))
        })();
        if needs_transfer {
            metrics.transfer.record(transfer_started.elapsed());
        }
        if needs_transfer && prepared.as_ref().is_ok_and(|frame| frame.is_none()) {
            metrics.transfer_busy += 1;
            continue;
        }
        pending_new = false;
        let encoded = (|| -> Result<_> {
            // Delivery failures share the source-loss/candidate-recovery exits.
            let delivery = prepared?;
            let rate_started = Instant::now();
            let live_fps = observed_fps.record(delivered_at);
            let reconfigured = active_encoder.configure_rate(
                crate::features::host::format::Rate {
                    target: media_rate,
                    peak,
                    fps: wanted.fps,
                    observed_fps: if live_fps > 0 { live_fps } else { wanted.fps },
                    quality: wanted.quality,
                    quality_target,
                },
                &encode_cancel,
            );
            metrics.rate.record(rate_started.elapsed());
            if reconfigured? {
                need_keyframe(&keyframe, "rate_reconfigured");
            }
            // Network requests are rate-limited at their RTCP entry. Explicit
            // quality/source controls and failed inputs must not wait 600ms.
            let force = keyframe.swap(false, Ordering::AcqRel);
            let encode_started = Instant::now();
            let timestamp = (frame.captured.duration_since(started).as_nanos() / 100) as i64;
            frame_metadata.insert(
                timestamp,
                (
                    frame.captured,
                    encode_started,
                    frame.is_new,
                    frame.hdr_metadata,
                    force,
                ),
            );
            while frame_metadata.len() > 2048 {
                frame_metadata.pop_first();
            }
            let encoded = active_encoder.encode_cancellable(
                delivery.as_ref().map_or(&frame.image, |d| &d.frame.image),
                timestamp,
                force,
                &encode_cancel,
            );
            metrics.encode.record(encode_started.elapsed());
            let encoded = encoded?;
            for output in &encoded {
                if !output.keyframe {
                    continue;
                }
                if let Some(actual) = crate::media::video_format::parse_stream_format(
                    output.format.codec.media(),
                    &output.data,
                ) {
                    anyhow::ensure!(
                        actual.chroma_format_idc == output.format.chroma
                            && actual.bit_depth_luma == output.format.depth
                            && actual.bit_depth_chroma == output.format.depth
                            && (actual.visible_width, actual.visible_height) == size,
                        "编码器实际输出偏离协商格式"
                    );
                    // An aligned-only AV1 encoder pads the picture and only
                    // declares its real size; a receiver that cannot crop
                    // would present the padding and misplace the pointer.
                    if output.format.codec == crate::features::host::format::Codec::Av1
                        && !negotiated.av1_visible_size
                        && (actual.coded_width, actual.coded_height) != size
                    {
                        return Err(encoder::SwitchCandidate(format!(
                            "对端不支持裁剪 AV1 对齐补边（编码 {}×{}，画面 {}×{}）",
                            actual.coded_width, actual.coded_height, size.0, size.1
                        ))
                        .into());
                    }
                }
            }
            Ok((encoded, force, Instant::now()))
        })();
        metrics.work.record(iteration_started.elapsed());
        if cancel.is_cancelled() || !handle.requested() {
            break;
        }
        let (encoded, force, encode_finished) = match encoded {
            Ok(encoded) => {
                encode_errors = 0;
                encoded
            }
            Err(error) => {
                if error.is::<encoder::ReconfigureRequired>() {
                    tracing::info!(%error, "encoder settings require a new rate representation");
                    encoder = None;
                    current = None;
                    frame_metadata.clear();
                    need_keyframe(&keyframe, "reconfigure_required");
                    continue;
                }
                if capture::device_lost(&source_device) {
                    tracing::warn!(%error,"capture graphics device was removed; recreating selected source");
                    encoder = None;
                    pipeline = None;
                    pipeline_key = None;
                    current = None;
                    cached = None;
                    pending_new = false;
                    pending_raw = None;
                    cadence.reset();
                    desktop = None;
                    transfer = None;
                    encoding_device = None;
                    last_frame = None;
                    publication.send_if_modified(|state| {
                        if state.visible {
                            state.visible = false;
                            true
                        } else {
                            false
                        }
                    });
                    need_keyframe(&keyframe, "device_lost");
                    continue;
                }
                encode_errors += 1;
                cached = None;
                pending_new = false;
                tracing::warn!(%error,hardware,consecutive=encode_errors,"host encoding failed");
                need_keyframe(&keyframe, "encode_failed");
                std::thread::sleep(Duration::from_secs_f64(1.0 / f64::from(wanted.fps)));
                if encode_errors >= 10
                    || error.downcast_ref::<encoder::SwitchCandidate>().is_some()
                    || capture::device_lost(&device)
                {
                    // T C2C610: disable the failed candidate. Do not endlessly
                    // reopen that same encoder after its consecutive failures.
                    failed.insert(candidate_id);
                    encoder = None;
                    pipeline = None;
                    pipeline_key = None;
                    current = None;
                    cached = None;
                    pending_new = false;
                    pending_raw = None;
                    cadence.reset();
                    last_frame = None;
                }
                continue;
            }
        };
        if force && !encoded.iter().any(|frame| frame.keyframe) {
            need_keyframe(&keyframe, "force_retry");
        }
        last_frame = Some(delivered_at);
        if !encoded.is_empty() {
            let diagnostics = super::super::ActiveEncoding {
                preferred_gpu: negotiated.preference().0,
                preferred_codec: negotiated.preference().1,
                selection: negotiated.selection_reason(&candidate.capability, !failed.is_empty()),
                backend: candidate.capability.backend,
                adapter: candidate.capability.adapter,
                format: wanted.format,
                size,
                fps: wanted.fps,
                target_bps: media_rate,
                path: active_encoder.path().to_owned(),
            };
            if last_diagnostics.as_ref() != Some(&diagnostics) {
                handle.video(Some(diagnostics.clone()));
                last_diagnostics = Some(diagnostics);
            }
            let mut active = lock(&config);
            if active.revision == wanted.revision {
                active.reported_quality = wanted.quality;
            }
            let state = Published {
                screen: screen.clone(),
                capturing: true,
                visible: true,
                quality: wanted.quality,
                fps: wanted.fps,
                format: wanted.format,
                budget_size,
                encoder: Some(candidate.capability.backend),
                capture: desktop.as_ref().map_or("DXGI", |d| d.backend_name()).into(),
            };
            publication.send_if_modified(|old| {
                if *old != state {
                    *old = state;
                    true
                } else {
                    false
                }
            });
        }
        metrics.bitrate = media_rate;
        for mut frame in encoded {
            let input = frame_metadata.remove(&frame.timestamp_100ns);
            let requested_keyframe = input.as_ref().map(|(_, _, _, _, force)| *force);
            metrics.record_encoded(frame.data.len(), frame.keyframe, requested_keyframe);
            if frame.keyframe {
                tracing::debug!(
                    bytes = frame.data.len(),
                    forced = requested_keyframe == Some(true),
                    request_known = requested_keyframe.is_some(),
                    target_bps = media_rate,
                    backend = ?candidate.capability.backend,
                    "host keyframe encoded"
                );
            }
            if let Some((captured, input_started, is_new, metadata, _)) = input {
                frame.is_new = is_new;
                frame.color.hdr_metadata = if frame.color.transfer == 16 {
                    metadata
                } else {
                    None
                };
                frame.timing = Some(encoder::FrameTiming {
                    captured,
                    encode_started: input_started,
                    encode_finished,
                });
            }
            // No B frames: older metadata cannot belong to a later output.
            while frame_metadata
                .first_key_value()
                .is_some_and(|(&timestamp, _)| timestamp < frame.timestamp_100ns)
            {
                frame_metadata.pop_first();
            }
            // 前面已经按 capacity 过了闸，编码期间队列只会变空，这里不该再满；
            // 真满了就说明丢掉的是别人正在引用的帧，必须马上补关键帧，否则主控
            // 看不到丢包、会一直拿到引用不到的画面。
            match sender.try_send(frame) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(frame)) => {
                    metrics.send_drops += 1;
                    need_keyframe(&keyframe, "send_full_after_encode");
                    drop(frame);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    anyhow::bail!("画面发送队列已关闭");
                }
            }
        }
        }
    }
    Ok(())
}
