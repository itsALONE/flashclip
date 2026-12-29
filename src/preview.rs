use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::{Receiver, bounded};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFSinkWriter, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MFCreateAttributes,
    MFCreateSinkWriterFromURL,
};
use windows::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows::Win32::System::Com::COINIT_MULTITHREADED;
use windows_core::HSTRING;

use crate::capture::{AcquireFrameOutcome, GpuScreenCapturer, create_d3d11_device_for_display};
use crate::config::{MonitorMode, OutputPreset};
use crate::control_window::UiWakeHandle;
use crate::display::{ActiveGameTracker, DisplayCandidate, enumerate_displays};
use crate::encoder::{HardwareH264Encoder, inspect_h264_annex_b};
use crate::muxer::{create_h264_passthrough_type, packet_to_mf_sample};
use crate::recorder::ManualRecordRebaser;
use crate::ring_buffer::{EncodedPacket, HNS_PER_SEC, VideoCodecConfig};
use crate::runtime::{AppMfGuard, ComThreadGuard};
use crate::save::{TempFileGuard, check_disk_space_available};
use crate::timeline::{EpochTimeline, VideoTickDecision, qpc_now_hns};
use crate::transcoder::probe_mp4_file;

static PREVIEW_EPOCH_SEQ: AtomicU64 = AtomicU64::new(0x7FF0_0000_0000_0001);
static PREVIEW_FILE_SEQ: AtomicU64 = AtomicU64::new(1);
static PREVIEW_JOB_ID_SEQ: AtomicU64 = AtomicU64::new(1);

/// Default reusable temporary preview file (`%TEMP%\FlashClip\quality_preview.mp4`),
/// keeping `%USERPROFILE%\Videos\FlashClip` completely clean.
pub fn default_quality_preview_path() -> PathBuf {
    std::env::temp_dir()
        .join("FlashClip")
        .join("quality_preview.mp4")
}

#[derive(Debug, Clone)]
pub struct QualityPreviewRequest {
    pub monitor_mode: MonitorMode,
    pub monitor_device_path: String,
    pub game_exes: Vec<String>,
    pub output_preset: OutputPreset,
    pub fps: u32,
    pub video_bitrate_bps: u32,
    pub capture_cursor: bool,
    pub duration: Duration,
    pub output_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct QualityPreviewOutcome {
    pub path: PathBuf,
    pub output_width: u32,
    pub output_height: u32,
    pub effective_fps: u32,
    pub duration_secs: f64,
    pub bytes: u64,
    pub avg_mbps: f64,
    pub frames_encoded: u64,
}

/// Formats the concise completion line shown in the `FlashClip Settings` footer:
/// e.g. `Preview ready: 2560×1440 @ 60 FPS · 41.8 Mbps avg · 15.7 MB (opened in player)`
pub fn format_preview_ready_summary(out: &QualityPreviewOutcome, opened_in_player: bool) -> String {
    let mb = (out.bytes as f64) / 1_000_000.0;
    let suffix = if opened_in_player {
        " (opened in player)"
    } else {
        ""
    };
    format!(
        "Preview ready: {}×{} @ {} FPS · {:.1} Mbps avg · {:.1} MB{suffix}",
        out.output_width, out.output_height, out.effective_fps, out.avg_mbps, mb
    )
}

/// Strict RAII teardown guard ensuring `HardwareH264Encoder` flushes and releases all D3D11 NV12
/// surface leases BEFORE `GpuScreenCapturer` and its `ID3D11Device` drop—even on early `?` errors!
struct PreviewCaptureGuard {
    video_encoder: Option<HardwareH264Encoder>,
    capturer: Option<GpuScreenCapturer>,
}

impl PreviewCaptureGuard {
    fn new(capturer: GpuScreenCapturer, video_encoder: HardwareH264Encoder) -> Self {
        Self {
            video_encoder: Some(video_encoder),
            capturer: Some(capturer),
        }
    }

    fn shutdown(&mut self) {
        if let Some(mut enc) = self.video_encoder.take() {
            enc.flush_and_shutdown();
            drop(enc);
        }
        drop(self.capturer.take());
    }
}

impl Drop for PreviewCaptureGuard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn resolve_preview_display(req: &QualityPreviewRequest) -> Result<DisplayCandidate> {
    let displays = enumerate_displays();
    if displays.is_empty() {
        bail!("No active desktop display available for preview");
    }

    match req.monitor_mode {
        MonitorMode::Specific => {
            let wanted = req.monitor_device_path.trim();
            if wanted.is_empty() {
                bail!("Select a specific monitor before running Test (3s)");
            }
            for d in &displays {
                let key = if d.device_path.trim().is_empty() {
                    format!("gdi://{}", d.gdi_name.trim())
                } else {
                    d.device_path.trim().to_string()
                };
                if key.eq_ignore_ascii_case(wanted)
                    || (!d.device_path.trim().is_empty()
                        && d.device_path.trim().eq_ignore_ascii_case(wanted))
                {
                    return Ok(d.clone());
                }
            }
            bail!("Selected monitor is currently disconnected")
        }
        MonitorMode::ActiveGame => {
            let mut tracker = ActiveGameTracker::new();
            if let Some(fg) = tracker.refresh_last_seen_foreground()
                && let Some(found) = displays.iter().find(|d| d.hmonitor_raw == fg.hmonitor_raw)
            {
                return Ok(found.clone());
            }
            // User is sitting on the desktop configuring Settings: preview on the primary monitor cleanly!
            Ok(displays
                .iter()
                .find(|d| d.is_primary)
                .or_else(|| displays.first())
                .cloned()
                .unwrap())
        }
        MonitorMode::Primary => Ok(displays
            .iter()
            .find(|d| d.is_primary)
            .or_else(|| displays.first())
            .cloned()
            .unwrap()),
    }
}

fn open_preview_capture_exact(
    epoch: u64,
    display: &DisplayCandidate,
    req: &QualityPreviewRequest,
) -> Result<(PreviewCaptureGuard, u32, u32)> {
    match open_preview_capture_attempt(epoch, display, req) {
        Ok(ok) => Ok(ok),
        Err(err) if display.hdr_active && format!("{err:#}").contains("HDR unsupported") => {
            let mut sdr_display = display.clone();
            sdr_display.hdr_active = false;
            sdr_display.hdr_profile = None;
            open_preview_capture_attempt(epoch, &sdr_display, req)
        }
        Err(err) => Err(err),
    }
}

fn open_preview_capture_attempt(
    epoch: u64,
    display: &DisplayCandidate,
    req: &QualityPreviewRequest,
) -> Result<(PreviewCaptureGuard, u32, u32)> {
    let d3d = create_d3d11_device_for_display(display.hmonitor(), display.adapter_luid)?;
    let capturer = GpuScreenCapturer::new(
        epoch,
        d3d.device.clone(),
        d3d.context,
        display,
        req.output_preset,
        req.fps,
        req.capture_cursor,
    )?;
    let (out_w, out_h) = capturer.output_dimensions();

    // Test the EXACT drafted `(out_w, out_h, req.fps, req.video_bitrate_bps)` without silent FPS clamping
    // so unsupported modes (e.g. `4K @ 120 FPS` on GPUs capped at H.264 Level 5.2) report an actionable error!
    let encoder = HardwareH264Encoder::new_for_adapter(
        Some(&d3d.device),
        d3d.adapter_luid,
        false,
        out_w,
        out_h,
        req.fps,
        req.video_bitrate_bps,
    )
    .map_err(|e| {
        anyhow!(
            "Unsupported on GPU: {out_w}×{out_h} @ {} FPS rejected by hardware H.264 encoder ({e})",
            req.fps
        )
    })?;
    encoder.request_keyframe();

    Ok((PreviewCaptureGuard::new(capturer, encoder), out_w, out_h))
}

/// Muxes 0-rebased video-only H.264 packets into a guarded `.partial.mp4`, verifies playability via
/// `probe_mp4_file`, and atomically replaces `preferred_path` (`%TEMP%\FlashClip\quality_preview.mp4`),
/// rotating to a small fallback slot (`quality_preview_2..4.mp4`) ONLY if an open media player holds a file lock.
pub fn write_video_only_preview_mp4_atomic(
    packets: &[EncodedPacket],
    video_cfg: &VideoCodecConfig,
    preferred_path: &Path,
) -> Result<(PathBuf, u64, f64)> {
    if packets.is_empty() {
        bail!("Preview captured 0 encoded video frames");
    }

    let mut effective_vcfg = video_cfg.clone();
    if effective_vcfg.sequence_header.is_empty() {
        for pkt in packets {
            if pkt.is_keyframe
                && let (_, Some(hdr)) = inspect_h264_annex_b(&pkt.data)
            {
                effective_vcfg.sequence_header = hdr;
                break;
            }
        }
    }
    if effective_vcfg.sequence_header.is_empty() {
        bail!("Preview H.264 stream missing SPS/PPS sequence header");
    }

    let mut rebaser = ManualRecordRebaser::new();
    let mut rebased_pkts = Vec::with_capacity(packets.len());
    for pkt in packets {
        if let Some(rp) = rebaser.accept_video(pkt) {
            rebased_pkts.push(rp);
        }
    }
    if rebased_pkts.is_empty() {
        bail!("Preview stream contained no IDR keyframe");
    }

    let parent_dir = preferred_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent_dir).with_context(|| {
        format!(
            "Failed creating preview temp folder {}",
            parent_dir.display()
        )
    })?;
    check_disk_space_available(parent_dir, 32 * 1024 * 1024)?;

    let pid = std::process::id();
    let seq = PREVIEW_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let partial_path = parent_dir.join(format!(".quality_preview_{pid}_{seq}.partial.mp4"));
    let mut temp_guard = TempFileGuard::new(partial_path);

    unsafe {
        let mut attrs_opt: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs_opt, 2)?;
        let attrs = attrs_opt.context("MFCreateAttributes returned null")?;
        attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;

        let url = HSTRING::from(temp_guard.path().as_os_str());
        let writer: IMFSinkWriter =
            MFCreateSinkWriterFromURL(&url, None, &attrs).with_context(|| {
                format!(
                    "MFCreateSinkWriterFromURL failed for {}",
                    temp_guard.path().display()
                )
            })?;

        let video_mt = create_h264_passthrough_type(&effective_vcfg, &[])?;
        let video_stream_idx = writer
            .AddStream(&video_mt)
            .context("IMFSinkWriter::AddStream(preview H264) failed")?;
        writer
            .SetInputMediaType(video_stream_idx, &video_mt, None)
            .context("IMFSinkWriter::SetInputMediaType(preview H264) failed")?;
        writer
            .BeginWriting()
            .context("IMFSinkWriter::BeginWriting(preview) failed")?;

        for rp in &rebased_pkts {
            let sample = packet_to_mf_sample(rp)?;
            writer
                .WriteSample(video_stream_idx, &sample)
                .context("IMFSinkWriter::WriteSample(preview video) failed")?;
        }

        writer
            .Finalize()
            .context("IMFSinkWriter::Finalize(preview) failed")?;
    }

    let bytes = fs::metadata(temp_guard.path())
        .context("Missing finalized preview temp MP4")?
        .len();
    if bytes == 0 {
        bail!("Finalized preview MP4 is empty (0 bytes)");
    }

    let probed = probe_mp4_file(temp_guard.path()).context("Preview MP4 probe failed")?;
    let dur_secs = probed
        .duration_secs
        .max(rebaser.recorded_duration_secs())
        .max(0.1);

    // Opportunistically clean up unlocked fallback preview files (`quality_preview_2..4.mp4`):
    let stem = preferred_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("quality_preview");
    let ext = preferred_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mp4");
    for idx in 2..=4 {
        let extra = parent_dir.join(format!("{stem}_{idx}.{ext}"));
        let _ = fs::remove_file(extra);
    }

    let mut candidates = Vec::with_capacity(4);
    candidates.push(preferred_path.to_path_buf());
    for idx in 2..=4 {
        candidates.push(parent_dir.join(format!("{stem}_{idx}.{ext}")));
    }

    let src_w = HSTRING::from(temp_guard.path().as_os_str());
    let mut published_dest: Option<PathBuf> = None;
    let mut last_move_err = None;
    for dest in candidates {
        let dst_w = HSTRING::from(dest.as_os_str());
        let move_res = unsafe {
            MoveFileExW(
                &src_w,
                &dst_w,
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        match move_res {
            Ok(()) => {
                temp_guard.disarm();
                published_dest = Some(dest);
                break;
            }
            Err(e) => {
                last_move_err = Some(e);
            }
        }
    }

    let final_path = match published_dest {
        Some(p) => p,
        None => {
            return Err(anyhow!(
                "Failed writing preview MP4 (close open video player and retry): {:?}",
                last_move_err
            ));
        }
    };

    Ok((final_path, bytes, dur_secs))
}

/// Captures & hardware-encodes a short (`3s`) **video-only** preview using the exact drafted
/// `(Monitor Source, Output Size, FPS, Video Mbps, Capture Mouse Cursor)` settings.
pub fn run_video_only_quality_preview(
    req: QualityPreviewRequest,
    cancel_flag: Option<&AtomicBool>,
) -> Result<QualityPreviewOutcome> {
    if !(1..=120).contains(&req.fps) {
        bail!("Preview FPS must be between 1 and 120");
    }
    if !(1_000_000..=100_000_000).contains(&req.video_bitrate_bps) {
        bail!("Preview video bitrate must be between 1 and 100 Mbps");
    }

    let _com = ComThreadGuard::init(COINIT_MULTITHREADED)?;
    let _mf = AppMfGuard::acquire()?;

    let display = resolve_preview_display(&req)?;
    let epoch = PREVIEW_EPOCH_SEQ.fetch_add(1, Ordering::Relaxed);
    let (mut guard, out_w, out_h) = open_preview_capture_exact(epoch, &display, &req)?;

    let target_hns = ((req.duration.as_secs_f64() * (HNS_PER_SEC as f64)).round() as i64)
        .clamp(HNS_PER_SEC / 2, 15 * HNS_PER_SEC);
    let wall_deadline = Instant::now() + req.duration + Duration::from_secs(4);
    let warmup_deadline = Instant::now() + Duration::from_millis(2500);

    let mut timeline = EpochTimeline::new(epoch, req.fps);
    let mut packets: Vec<EncodedPacket> = Vec::with_capacity((req.fps as usize) * 4);
    let mut first_idr_pts: Option<i64> = None;
    let mut latest_end_pts: i64 = 0;
    let mut frames_submitted: u64 = 0;
    let mut last_idr_nudge: Option<Instant> = None;

    let collect_out = |pkts: Vec<EncodedPacket>,
                       packets_acc: &mut Vec<EncodedPacket>,
                       first_idr: &mut Option<i64>,
                       latest_end: &mut i64| {
        for pkt in pkts {
            if first_idr.is_none() {
                if !pkt.is_keyframe {
                    continue;
                }
                *first_idr = Some(pkt.pts_hns);
            }
            let end_pts = pkt.pts_hns.saturating_add(pkt.duration_hns.max(1));
            *latest_end = (*latest_end).max(end_pts);
            packets_acc.push(pkt);
        }
    };

    while Instant::now() < wall_deadline {
        if cancel_flag.is_some_and(|c| c.load(Ordering::Acquire)) {
            bail!("Quality preview cancelled");
        }

        {
            let enc = guard.video_encoder.as_mut().unwrap();
            let ready = enc.poll_ready_packets()?;
            collect_out(ready, &mut packets, &mut first_idr_pts, &mut latest_end_pts);
        }

        if let Some(idr0) = first_idr_pts
            && latest_end_pts.saturating_sub(idr0) >= target_hns
        {
            break;
        }

        if first_idr_pts.is_none() && Instant::now() >= warmup_deadline {
            if frames_submitted == 0 {
                bail!("Timed out waiting for display frames during 3s preview");
            }
            let should_nudge =
                last_idr_nudge.is_none_or(|t| t.elapsed() >= Duration::from_millis(500));
            if should_nudge {
                guard.video_encoder.as_mut().unwrap().request_keyframe();
                last_idr_nudge = Some(Instant::now());
            }
        }

        let now_qpc = qpc_now_hns();
        if !timeline.has_origin() {
            if guard.video_encoder.as_mut().unwrap().has_input_credit() {
                match guard.capturer.as_mut().unwrap().poll_frame(now_qpc)? {
                    AcquireFrameOutcome::Frame { frame, qpc_hns, .. } => {
                        let (_slot0, pts0) = timeline.anchor_first_video_frame(qpc_hns);
                        frames_submitted += 1;
                        let out_pkts = guard
                            .video_encoder
                            .as_mut()
                            .unwrap()
                            .encode_frame(frame, pts0)?;
                        collect_out(
                            out_pkts,
                            &mut packets,
                            &mut first_idr_pts,
                            &mut latest_end_pts,
                        );
                    }
                    AcquireFrameOutcome::WarmingEmpty | AcquireFrameOutcome::DroppedNoFreeSlot => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    AcquireFrameOutcome::OutputDimensionsChanged { .. }
                    | AcquireFrameOutcome::ItemClosed => {
                        bail!("Display changed or closed during 3s quality preview");
                    }
                    AcquireFrameOutcome::DeviceLost { hr, .. } => {
                        bail!("GPU device reset during 3s quality preview ({hr:?})");
                    }
                }
            } else {
                thread::sleep(Duration::from_millis(1));
            }
        } else {
            match timeline.schedule_video_tick(now_qpc) {
                VideoTickDecision::NotDueYet { wait_hns } => {
                    let sleep_ns = ((wait_hns.clamp(5_000, 50_000)) as u64) * 100;
                    thread::sleep(Duration::from_nanos(sleep_ns));
                }
                VideoTickDecision::Discontinuity { gap_hns } => {
                    // Absorb transient >500ms GPU/driver hiccup so the preview resumes capturing
                    // frames instead of livelocking until `wall_deadline`!
                    timeline.absorb_discontinuity(gap_hns);
                }
                VideoTickDecision::Emit { pts_hns, .. } => {
                    if guard.video_encoder.as_mut().unwrap().has_input_credit() {
                        match guard.capturer.as_mut().unwrap().poll_frame(now_qpc)? {
                            AcquireFrameOutcome::Frame { frame, .. } => {
                                frames_submitted += 1;
                                let out_pkts = guard
                                    .video_encoder
                                    .as_mut()
                                    .unwrap()
                                    .encode_frame(frame, pts_hns)?;
                                collect_out(
                                    out_pkts,
                                    &mut packets,
                                    &mut first_idr_pts,
                                    &mut latest_end_pts,
                                );
                            }
                            AcquireFrameOutcome::WarmingEmpty
                            | AcquireFrameOutcome::DroppedNoFreeSlot => {}
                            AcquireFrameOutcome::OutputDimensionsChanged { .. }
                            | AcquireFrameOutcome::ItemClosed => {
                                bail!("Display changed or closed during 3s quality preview");
                            }
                            AcquireFrameOutcome::DeviceLost { hr, .. } => {
                                bail!("GPU device reset during 3s quality preview ({hr:?})");
                            }
                        }
                    }
                }
            }
        }
    }

    // Drain any buffered tail packets and shut down encoder + WGC cleanly BEFORE muxing:
    let video_cfg = {
        let enc = guard.video_encoder.as_mut().unwrap();
        if let Ok(drained) = enc.drain() {
            collect_out(
                drained,
                &mut packets,
                &mut first_idr_pts,
                &mut latest_end_pts,
            );
        }
        if let Some(tail) = enc.flush_pending_tail() {
            collect_out(
                vec![tail],
                &mut packets,
                &mut first_idr_pts,
                &mut latest_end_pts,
            );
        }
        enc.video_codec_config()
    };
    guard.shutdown();

    if cancel_flag.is_some_and(|c| c.load(Ordering::Acquire)) {
        bail!("Quality preview cancelled");
    }

    let frames_encoded = packets.len() as u64;
    let (final_path, bytes, duration_secs) =
        write_video_only_preview_mp4_atomic(&packets, &video_cfg, &req.output_path)?;
    let avg_mbps = ((bytes as f64) * 8.0) / (duration_secs.max(0.25) * 1_000_000.0);

    Ok(QualityPreviewOutcome {
        path: final_path,
        output_width: out_w,
        output_height: out_h,
        effective_fps: req.fps,
        duration_secs,
        bytes,
        avg_mbps,
        frames_encoded,
    })
}

/// Non-blocking single-flight background runner for `Test (3s)` quality previews in `SettingsWindow`.
///
/// Tracks monotonic `job_id` + non-blocking `request_cancel()` so closing and immediately reopening
/// `SettingsWindow` mid-preview NEVER launches a stale video player or corrupts the new window's UI.
pub struct QualityPreviewWorker {
    wake: UiWakeHandle,
    active_job_id: Option<u64>,
    active_cancel: Arc<AtomicBool>,
    cancel_requested: bool,
    busy: Arc<AtomicBool>,
    result_rx: Option<Receiver<(u64, std::result::Result<QualityPreviewOutcome, String>)>>,
    handle: Option<JoinHandle<()>>,
}

impl QualityPreviewWorker {
    pub fn new(wake: UiWakeHandle) -> Self {
        Self {
            wake,
            active_job_id: None,
            active_cancel: Arc::new(AtomicBool::new(false)),
            cancel_requested: false,
            busy: Arc::new(AtomicBool::new(false)),
            result_rx: None,
            handle: None,
        }
    }

    #[inline]
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    #[inline]
    pub fn active_job_id(&self) -> Option<u64> {
        self.active_job_id
    }

    /// Requests asynchronous cancellation of any in-flight preview WITHOUT blocking the Win32 UI thread.
    pub fn request_cancel(&mut self) {
        self.active_cancel.store(true, Ordering::Release);
        self.cancel_requested = true;
        self.active_job_id = None;
    }

    /// Starts a new 3-second preview on a background thread and returns its monotonic `job_id`.
    /// Rejects double-trigger (`None`) while an uncancelled preview is active; if a previously *cancelled*
    /// preview is in its final teardown milliseconds, waits briefly (up to 300 ms) to reap it cleanly.
    pub fn try_start(&mut self, req: QualityPreviewRequest) -> Option<u64> {
        self.try_start_with_runner(req, |r, c| run_video_only_quality_preview(r, Some(c)))
    }

    /// Deterministic test-injectable variant of `try_start` using a custom background runner closure.
    pub fn try_start_with_runner<F>(&mut self, req: QualityPreviewRequest, runner: F) -> Option<u64>
    where
        F: FnOnce(QualityPreviewRequest, &AtomicBool) -> Result<QualityPreviewOutcome>
            + Send
            + 'static,
    {
        if self.busy.load(Ordering::Acquire) {
            if !self.cancel_requested {
                return None;
            }
            // Previous window was closed and cancelled; wait briefly for its thread to release GPU/WGC:
            let wait_deadline = Instant::now() + Duration::from_millis(300);
            while self.busy.load(Ordering::Acquire) && Instant::now() < wait_deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if self.busy.load(Ordering::Acquire) {
                return None;
            }
        }

        if self
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return None;
        }
        if let Some(prev_h) = self.handle.take() {
            let _ = prev_h.join();
        }

        let job_id = PREVIEW_JOB_ID_SEQ.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.active_cancel = Arc::clone(&cancel);
        self.cancel_requested = false;
        self.active_job_id = Some(job_id);
        let busy_cl = Arc::clone(&self.busy);
        let wake = self.wake;
        let (tx, rx) = bounded(1);
        self.result_rx = Some(rx);

        let handle = thread::Builder::new()
            .name("flashclip-quality-preview".to_string())
            .spawn(move || {
                let res = runner(req, &cancel).map_err(|e| format!("{e}"));
                busy_cl.store(false, Ordering::Release);
                let _ = tx.send((job_id, res));
                wake.wake();
            })
            .expect("Failed spawning flashclip-quality-preview thread");

        self.handle = Some(handle);
        Some(job_id)
    }

    pub fn try_recv_outcome(
        &mut self,
    ) -> Option<(u64, std::result::Result<QualityPreviewOutcome, String>)> {
        let out = self.result_rx.as_ref()?.try_recv().ok()?;
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.result_rx = None;
        if self.active_job_id == Some(out.0) {
            self.active_job_id = None;
        }
        self.cancel_requested = false;
        Some(out)
    }

    pub fn cancel_and_join(&mut self) {
        self.active_cancel.store(true, Ordering::Release);
        self.cancel_requested = true;
        self.active_job_id = None;
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.busy.store(false, Ordering::Release);
        self.result_rx = None;
        self.cancel_requested = false;
    }
}

impl Drop for QualityPreviewWorker {
    fn drop(&mut self) {
        self.cancel_and_join();
    }
}
