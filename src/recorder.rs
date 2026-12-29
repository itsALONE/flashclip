use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local};
use crossbeam_channel::{Receiver, Sender, bounded, select, unbounded};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFSinkWriter, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MFCreateAttributes,
    MFCreateSinkWriterFromURL,
};
use windows::Win32::System::Com::COINIT_MULTITHREADED;
use windows_core::HSTRING;

use crate::config::sanitize_game_name;
use crate::control_window::UiWakeHandle;
use crate::encoder::inspect_h264_annex_b;
use crate::muxer::{
    create_aac_passthrough_type, create_h264_passthrough_type, packet_to_mf_sample,
};
use crate::ring_buffer::{AudioCodecConfig, EncodedPacket, HNS_PER_SEC, VideoCodecConfig};
use crate::runtime::{AppMfGuard, ComThreadGuard, UiEvent};
use crate::save::{TempFileGuard, check_disk_space_available, publish_guarded_partial_with_limit};
use crate::transcoder::probe_mp4_file;

static REC_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Maximum post-IDR audio format wait window (`450 ms`) before opening `IMFSinkWriter` video-only.
const AUDIO_FORMAT_STARTUP_GRACE_HNS: i64 = 4_500_000;
/// Maximum queued post-IDR startup packets while waiting briefly for `AudioCodecConfig`.
const MAX_STARTUP_QUEUE_PACKETS: usize = 64;
/// Interval between free-disk-space safety checks during long manual recordings.
const DISK_SPACE_CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// Maximum queued media packets before dropping high-rate A/V frames on a stalled disk.
pub const MEDIA_PACKET_QUEUE_CAP: usize = 1024;

fn allocate_unique_rec_partial_path(dir: &Path) -> PathBuf {
    let ts = Local::now().format("%Y%m%d_%H%M%S_%3f").to_string();
    let pid = std::process::id();
    let seq = REC_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".rec_{ts}_{pid}_{seq}.partial.mp4"))
}

/// Pure, deterministic IDR-gated timestamp rebaser for direct-to-disk manual recording.
///
/// Guarantees:
/// 1. All pre-IDR delta video frames and pre-IDR audio packets are dropped cleanly.
/// 2. The first IDR video keyframe anchors `base_pts_hns` and maps to exact `pts_hns = 0`.
/// 3. Subsequent video and whole-AAC audio packets are rebased to `pkt.pts_hns - base_pts_hns`
///    with strict per-stream monotonicity (`pts > prev_pts`) and exact A/V sync.
#[derive(Debug, Default, Clone)]
pub struct ManualRecordRebaser {
    base_pts_hns: Option<i64>,
    last_video_pts_hns: Option<i64>,
    last_audio_pts_hns: Option<i64>,
    max_end_pts_hns: i64,
    written_video_packets: u64,
    written_audio_packets: u64,
}

impl ManualRecordRebaser {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn has_started_on_idr(&self) -> bool {
        self.base_pts_hns.is_some()
    }

    #[inline]
    pub fn base_pts_hns(&self) -> Option<i64> {
        self.base_pts_hns
    }

    #[inline]
    pub fn written_video_packets(&self) -> u64 {
        self.written_video_packets
    }

    #[inline]
    pub fn written_audio_packets(&self) -> u64 {
        self.written_audio_packets
    }

    #[inline]
    pub fn recorded_duration_hns(&self) -> i64 {
        self.max_end_pts_hns.max(0)
    }

    #[inline]
    pub fn recorded_duration_secs(&self) -> f64 {
        (self.recorded_duration_hns() as f64) / (HNS_PER_SEC as f64)
    }

    /// Gates on the first IDR keyframe (`is_keyframe == true`) and returns a 0-rebased monotonic video packet.
    pub fn accept_video(&mut self, pkt: &EncodedPacket) -> Option<EncodedPacket> {
        let base = match self.base_pts_hns {
            Some(b) => b,
            None => {
                if !pkt.is_keyframe {
                    return None;
                }
                self.base_pts_hns = Some(pkt.pts_hns);
                pkt.pts_hns
            }
        };

        let raw_rel = (pkt.pts_hns - base).max(0);
        let monotonic_pts = match self.last_video_pts_hns {
            None => 0,
            Some(prev) => raw_rel.max(prev + 1),
        };
        let dur = pkt.duration_hns.max(1);
        self.last_video_pts_hns = Some(monotonic_pts);
        self.max_end_pts_hns = self.max_end_pts_hns.max(monotonic_pts.saturating_add(dur));
        self.written_video_packets += 1;

        Some(EncodedPacket {
            data: Arc::clone(&pkt.data),
            pts_hns: monotonic_pts,
            duration_hns: dur,
            is_keyframe: pkt.is_keyframe,
        })
    }

    /// Accepts ONLY whole AAC packets at or after the first video IDR (`pkt.pts_hns >= base_pts_hns`),
    /// enforcing strict monotonic timestamps so two AAC packets can never overlap or clamp to `0`.
    pub fn accept_audio(&mut self, pkt: &EncodedPacket) -> Option<EncodedPacket> {
        let base = self.base_pts_hns?;
        if pkt.pts_hns < base {
            return None;
        }
        let rel_pts = pkt.pts_hns - base;
        if let Some(prev_a) = self.last_audio_pts_hns
            && rel_pts <= prev_a
        {
            return None;
        }
        let dur = pkt.duration_hns.max(1);
        self.last_audio_pts_hns = Some(rel_pts);
        self.max_end_pts_hns = self.max_end_pts_hns.max(rel_pts.saturating_add(dur));
        self.written_audio_packets += 1;

        Some(EncodedPacket {
            data: Arc::clone(&pkt.data),
            pts_hns: rel_pts,
            duration_hns: dur,
            is_keyframe: true,
        })
    }
}

#[derive(Debug, Clone)]
pub struct FinalizedRecordingSegment {
    pub path: PathBuf,
    pub bytes: u64,
    pub duration_secs: f64,
    pub video_packets: u64,
    pub audio_packets: u64,
}

/// Live streaming MP4 segment writer (`IMFSinkWriter` H.264/AAC passthrough -> `.partial.mp4` -> atomic `FlashClip_Rec_*.mp4`).
pub struct StreamingMp4Segment {
    epoch: u64,
    game_name: String,
    output_root: PathBuf,
    started_local: DateTime<Local>,
    video_cfg: VideoCodecConfig,
    audio_cfg: Option<AudioCodecConfig>,
    expect_audio_format: bool,
    rebaser: ManualRecordRebaser,
    startup_video: VecDeque<EncodedPacket>,
    startup_audio: VecDeque<EncodedPacket>,
    open_writer: Option<OpenSinkState>,
    last_disk_check: Instant,
}

struct OpenSinkState {
    writer: IMFSinkWriter,
    video_stream_idx: u32,
    audio_stream_idx: Option<u32>,
    temp_guard: TempFileGuard,
    game_dir: PathBuf,
}

impl StreamingMp4Segment {
    pub fn new(
        epoch: u64,
        game_name: &str,
        output_root: PathBuf,
        video_cfg: VideoCodecConfig,
        initial_audio_cfg: Option<AudioCodecConfig>,
        expect_audio_format: bool,
    ) -> Self {
        let resolved_expect_audio = expect_audio_format && initial_audio_cfg.is_none();
        Self {
            epoch,
            game_name: sanitize_game_name(game_name),
            output_root,
            started_local: Local::now(),
            video_cfg,
            audio_cfg: initial_audio_cfg,
            expect_audio_format: resolved_expect_audio,
            rebaser: ManualRecordRebaser::new(),
            startup_video: VecDeque::new(),
            startup_audio: VecDeque::new(),
            open_writer: None,
            last_disk_check: Instant::now(),
        }
    }

    #[inline]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    #[inline]
    pub fn recorded_duration_hns(&self) -> i64 {
        self.rebaser.recorded_duration_hns()
    }

    pub fn update_sequence_header(&mut self, seq_hdr: &[u8]) {
        if self.video_cfg.sequence_header.is_empty() && !seq_hdr.is_empty() {
            self.video_cfg.sequence_header = seq_hdr.to_vec();
        }
    }

    pub fn set_audio_format(&mut self, audio_cfg: Option<AudioCodecConfig>) -> Result<()> {
        if self.open_writer.is_none() {
            if audio_cfg.is_some() {
                self.audio_cfg = audio_cfg;
            }
            self.expect_audio_format = false;
            self.try_open_and_flush_startup()?;
        }
        Ok(())
    }

    pub fn push_video_packet(&mut self, pkt: EncodedPacket) -> Result<bool> {
        if self.video_cfg.sequence_header.is_empty()
            && pkt.is_keyframe
            && let (_, Some(hdr)) = inspect_h264_annex_b(&pkt.data)
        {
            self.video_cfg.sequence_header = hdr;
        }

        let Some(rebased) = self.rebaser.accept_video(&pkt) else {
            return Ok(false);
        };

        if self.open_writer.is_some() {
            self.check_periodic_disk_headroom()?;
            self.write_video_to_open_sink(&rebased)?;
            return Ok(false);
        }

        self.startup_video.push_back(rebased);
        if self.expect_audio_format {
            let waited_too_long = self
                .startup_video
                .back()
                .is_some_and(|last| last.pts_hns >= AUDIO_FORMAT_STARTUP_GRACE_HNS)
                || self.startup_video.len() >= MAX_STARTUP_QUEUE_PACKETS;
            if waited_too_long {
                self.expect_audio_format = false;
            }
        }

        if !self.expect_audio_format && !self.video_cfg.sequence_header.is_empty() {
            self.try_open_and_flush_startup()?;
        }
        Ok(false)
    }

    pub fn push_audio_packet(&mut self, pkt: EncodedPacket) -> Result<()> {
        let Some(rebased) = self.rebaser.accept_audio(&pkt) else {
            return Ok(());
        };

        if let Some(ref open) = self.open_writer {
            if let Some(a_idx) = open.audio_stream_idx {
                let sample = packet_to_mf_sample(&rebased)?;
                unsafe {
                    open.writer
                        .WriteSample(a_idx, &sample)
                        .context("IMFSinkWriter::WriteSample(recording audio) failed")?;
                }
            }
        } else if (self.audio_cfg.is_some() || self.expect_audio_format)
            && self.startup_audio.len() < MAX_STARTUP_QUEUE_PACKETS * 2
        {
            self.startup_audio.push_back(rebased);
        }
        Ok(())
    }

    fn check_periodic_disk_headroom(&mut self) -> Result<()> {
        if self.last_disk_check.elapsed() >= DISK_SPACE_CHECK_INTERVAL {
            self.last_disk_check = Instant::now();
            if let Some(ref open) = self.open_writer {
                check_disk_space_available(&open.game_dir, 32 * 1024 * 1024)?;
            }
        }
        Ok(())
    }

    fn try_open_and_flush_startup(&mut self) -> Result<()> {
        if self.open_writer.is_some()
            || self.expect_audio_format
            || self.startup_video.is_empty()
            || self.video_cfg.sequence_header.is_empty()
        {
            return Ok(());
        }

        let game_dir = self.output_root.join(&self.game_name);
        check_disk_space_available(&game_dir, 64 * 1024 * 1024)?;
        let temp_guard = TempFileGuard::new(allocate_unique_rec_partial_path(&game_dir));

        let open = unsafe {
            let mut attrs_opt: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs_opt, 2)?;
            let attrs = attrs_opt.context("MFCreateAttributes returned null")?;
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;

            let url = HSTRING::from(temp_guard.path().as_os_str());
            let writer: IMFSinkWriter = MFCreateSinkWriterFromURL(&url, None, &attrs)
                .with_context(|| {
                    format!(
                        "MFCreateSinkWriterFromURL failed for {}",
                        temp_guard.path().display()
                    )
                })?;

            let video_mt = create_h264_passthrough_type(&self.video_cfg, &[])?;
            let video_stream_idx = writer
                .AddStream(&video_mt)
                .context("IMFSinkWriter::AddStream(recording H264) failed")?;
            writer
                .SetInputMediaType(video_stream_idx, &video_mt, None)
                .context("IMFSinkWriter::SetInputMediaType(recording H264) failed")?;

            let audio_stream_idx = if let Some(ref a_cfg) = self.audio_cfg {
                let audio_mt = create_aac_passthrough_type(a_cfg)?;
                let idx = writer
                    .AddStream(&audio_mt)
                    .context("IMFSinkWriter::AddStream(recording AAC) failed")?;
                writer
                    .SetInputMediaType(idx, &audio_mt, None)
                    .context("IMFSinkWriter::SetInputMediaType(recording AAC) failed")?;
                Some(idx)
            } else {
                self.startup_audio.clear();
                None
            };

            writer
                .BeginWriting()
                .context("IMFSinkWriter::BeginWriting(recording) failed")?;

            OpenSinkState {
                writer,
                video_stream_idx,
                audio_stream_idx,
                temp_guard,
                game_dir,
            }
        };

        self.open_writer = Some(open);
        self.last_disk_check = Instant::now();

        // Drain interleaved startup packets in PTS order so container interleaving starts cleanly at 0:
        loop {
            let next_v = self.startup_video.front().map(|p| p.pts_hns);
            let next_a = self.startup_audio.front().map(|p| p.pts_hns);
            match (next_v, next_a) {
                (Some(_), None) => {
                    if let Some(vp) = self.startup_video.pop_front() {
                        self.write_video_to_open_sink(&vp)?;
                    }
                }
                (None, Some(_)) => {
                    if let Some(ap) = self.startup_audio.pop_front() {
                        self.write_audio_to_open_sink(&ap)?;
                    }
                }
                (Some(v_pts), Some(a_pts)) => {
                    if v_pts <= a_pts {
                        if let Some(vp) = self.startup_video.pop_front() {
                            self.write_video_to_open_sink(&vp)?;
                        }
                    } else if let Some(ap) = self.startup_audio.pop_front() {
                        self.write_audio_to_open_sink(&ap)?;
                    }
                }
                (None, None) => break,
            }
        }

        Ok(())
    }

    fn write_video_to_open_sink(&self, pkt: &EncodedPacket) -> Result<()> {
        let Some(ref open) = self.open_writer else {
            return Ok(());
        };
        let sample = packet_to_mf_sample(pkt)?;
        unsafe {
            open.writer
                .WriteSample(open.video_stream_idx, &sample)
                .context("IMFSinkWriter::WriteSample(recording video) failed")?;
        }
        Ok(())
    }

    fn write_audio_to_open_sink(&self, pkt: &EncodedPacket) -> Result<()> {
        let Some(ref open) = self.open_writer else {
            return Ok(());
        };
        if let Some(a_idx) = open.audio_stream_idx {
            let sample = packet_to_mf_sample(pkt)?;
            unsafe {
                open.writer
                    .WriteSample(a_idx, &sample)
                    .context("IMFSinkWriter::WriteSample(recording audio) failed")?;
            }
        }
        Ok(())
    }

    /// Finalizes `IMFSinkWriter` and atomically publishes `.partial.mp4` -> `FlashClip_Rec_YYYYMMDD_HHMMSS.mp4`.
    /// Returns `Ok(None)` cleanly (deleting any empty `.partial.mp4` via `TempFileGuard`) if recording was stopped
    /// before the first IDR keyframe arrived.
    pub fn finalize_and_publish(mut self) -> Result<Option<FinalizedRecordingSegment>> {
        // If stopped during the brief startup audio-format wait AFTER an IDR arrived, open video-only and flush it
        // rather than discarding captured post-IDR frames!
        if self.open_writer.is_none()
            && !self.startup_video.is_empty()
            && !self.video_cfg.sequence_header.is_empty()
        {
            self.expect_audio_format = false;
            self.try_open_and_flush_startup()?;
        }

        let Some(open) = self.open_writer.take() else {
            return Ok(None);
        };

        if self.rebaser.written_video_packets() == 0 {
            drop(open.writer);
            drop(open.temp_guard);
            return Ok(None);
        }

        unsafe {
            open.writer
                .Finalize()
                .context("IMFSinkWriter::Finalize(recording) failed")?;
        }
        // Release writer file handle BEFORE probing or renaming via MoveFileExW:
        drop(open.writer);

        let file_bytes = fs::metadata(open.temp_guard.path())
            .with_context(|| {
                format!(
                    "Finalized recording temp file missing: {}",
                    open.temp_guard.path().display()
                )
            })?
            .len();
        if file_bytes == 0 {
            bail!("Finalized manual recording MP4 is empty (0 bytes)");
        }

        let duration_secs = probe_mp4_file(open.temp_guard.path())
            .map(|p| p.duration_secs)
            .unwrap_or_else(|_| self.rebaser.recorded_duration_secs())
            .max(self.rebaser.recorded_duration_secs());

        let stem_base = format!(
            "FlashClip_Rec_{}",
            self.started_local.format("%Y%m%d_%H%M%S")
        );
        let final_path = publish_guarded_partial_with_limit(
            open.temp_guard,
            &open.game_dir,
            &stem_base,
            "",
            None,
            1000,
        )?;

        Ok(Some(FinalizedRecordingSegment {
            path: final_path,
            bytes: file_bytes,
            duration_secs,
            video_packets: self.rebaser.written_video_packets(),
            audio_packets: self.rebaser.written_audio_packets(),
        }))
    }
}

pub enum RecorderWorkerCmd {
    BeginOrRollSegment {
        epoch: u64,
        game_name: String,
        output_root: PathBuf,
        video_cfg: VideoCodecConfig,
        initial_audio_cfg: Option<AudioCodecConfig>,
        expect_audio: bool,
        announce_start: bool,
        play_chime: bool,
    },
    UpdateSequenceHeader {
        epoch: u64,
        sequence_header: Vec<u8>,
    },
    UpdateAudioFormat {
        epoch: u64,
        audio_cfg: Option<AudioCodecConfig>,
    },
    VideoPacket {
        epoch: u64,
        packet: EncodedPacket,
    },
    AudioPacket {
        epoch: u64,
        packet: EncodedPacket,
    },
    /// Finalizes and publishes any open segment from a retired epoch while keeping recording armed for the next epoch.
    FlushRetiredEpoch {
        retired_epoch: u64,
    },
    FinalizeStop {
        play_chime: bool,
        reason: Option<String>,
    },
    Shutdown,
}

enum RecorderControlMsg {
    BeginOrRollSegment {
        session_id: u64,
        epoch: u64,
        game_name: String,
        output_root: PathBuf,
        video_cfg: VideoCodecConfig,
        initial_audio_cfg: Option<AudioCodecConfig>,
        expect_audio: bool,
        announce_start: bool,
        play_chime: bool,
    },
    UpdateSequenceHeader {
        epoch: u64,
        sequence_header: Vec<u8>,
    },
    UpdateAudioFormat {
        epoch: u64,
        audio_cfg: Option<AudioCodecConfig>,
    },
    FlushRetiredEpoch {
        retired_epoch: u64,
    },
    FinalizeStop {
        play_chime: bool,
        reason: Option<String>,
    },
    Shutdown,
}

enum RecorderMediaMsg {
    VideoPacket { epoch: u64, packet: EncodedPacket },
    AudioPacket { epoch: u64, packet: EncodedPacket },
}

/// Background MTA worker streaming already-encoded live H.264/AAC packets directly to disk with flat RAM usage.
///
/// Architecture invariants:
/// 1. High-rate media packets use a strictly bounded (`MEDIA_PACKET_QUEUE_CAP`) non-blocking channel so disk stalls
///    can NEVER block the live capture supervisor or grow RAM unboundedly.
/// 2. Control boundaries (`BeginOrRollSegment`, `UpdateSequenceHeader`, `UpdateAudioFormat`, `FlushRetiredEpoch`,
///    `FinalizeStop`, `Shutdown`) flow over a dedicated lossless control channel stamped with a shared monotonic
///    sequence number (`seq`) so control commands are NEVER evicted by media backpressure while preserving exact
///    FIFO ordering against queued media packets.
/// 3. Each recording session carries a monotonic `session_id`; only involuntary worker errors (e.g. disk full)
///    set `auto_stopped_session_id == current_session_id`, eliminating startup and rapid `Stop -> Start` races.
pub struct ManualRecorderWorker {
    ctrl_tx: Option<Sender<(u64, RecorderControlMsg)>>,
    media_tx: Option<Sender<(u64, RecorderMediaMsg)>>,
    next_seq: AtomicU64,
    current_session_id: AtomicU64,
    auto_stopped_session_id: Arc<AtomicU64>,
    active_flag: Arc<AtomicBool>,
    recorded_hns: Arc<AtomicU64>,
    dropped_media_packets: AtomicU64,
    handle: Option<JoinHandle<()>>,
}

impl ManualRecorderWorker {
    pub fn spawn(ui_tx: Sender<UiEvent>, wake: Option<UiWakeHandle>) -> Self {
        let (ctrl_tx, ctrl_rx) = unbounded::<(u64, RecorderControlMsg)>();
        let (media_tx, media_rx) = bounded::<(u64, RecorderMediaMsg)>(MEDIA_PACKET_QUEUE_CAP);
        let active_flag = Arc::new(AtomicBool::new(false));
        let recorded_hns = Arc::new(AtomicU64::new(0));
        let auto_stopped_session_id = Arc::new(AtomicU64::new(0));

        let active_cl = Arc::clone(&active_flag);
        let rec_hns_cl = Arc::clone(&recorded_hns);
        let auto_stop_cl = Arc::clone(&auto_stopped_session_id);

        let handle = thread::Builder::new()
            .name("flashclip-manual-recorder".to_string())
            .spawn(move || {
                Self::worker_loop(
                    ctrl_rx,
                    media_rx,
                    active_cl,
                    rec_hns_cl,
                    auto_stop_cl,
                    ui_tx,
                    wake,
                );
            })
            .expect("Failed spawning flashclip-manual-recorder thread");

        Self {
            ctrl_tx: Some(ctrl_tx),
            media_tx: Some(media_tx),
            next_seq: AtomicU64::new(1),
            current_session_id: AtomicU64::new(0),
            auto_stopped_session_id,
            active_flag,
            recorded_hns,
            dropped_media_packets: AtomicU64::new(0),
            handle: Some(handle),
        }
    }

    #[inline]
    pub fn is_active(&self) -> bool {
        self.active_flag.load(Ordering::Acquire)
    }

    /// Returns `true` ONLY when the background worker involuntarily aborted the currently armed recording session
    /// (e.g. disk full or unrecoverable I/O error)—never falsely `true` during async startup or rapid `Stop -> Start`.
    #[inline]
    pub fn was_current_session_auto_stopped(&self) -> bool {
        let cur = self.current_session_id.load(Ordering::Acquire);
        cur != 0 && self.auto_stopped_session_id.load(Ordering::Acquire) == cur
    }

    #[inline]
    pub fn dropped_media_packets(&self) -> u64 {
        self.dropped_media_packets.load(Ordering::Acquire)
    }

    #[inline]
    pub fn recorded_secs(&self) -> u32 {
        (self.recorded_hns.load(Ordering::Acquire) / (HNS_PER_SEC as u64)) as u32
    }

    pub fn send(&self, cmd: RecorderWorkerCmd) -> bool {
        let seq = self.next_seq.fetch_add(1, Ordering::AcqRel);
        match cmd {
            RecorderWorkerCmd::VideoPacket { epoch, packet } => {
                let Some(ref mtx) = self.media_tx else {
                    return false;
                };
                if mtx
                    .try_send((seq, RecorderMediaMsg::VideoPacket { epoch, packet }))
                    .is_ok()
                {
                    true
                } else {
                    self.dropped_media_packets.fetch_add(1, Ordering::Relaxed);
                    false
                }
            }
            RecorderWorkerCmd::AudioPacket { epoch, packet } => {
                let Some(ref mtx) = self.media_tx else {
                    return false;
                };
                if mtx
                    .try_send((seq, RecorderMediaMsg::AudioPacket { epoch, packet }))
                    .is_ok()
                {
                    true
                } else {
                    self.dropped_media_packets.fetch_add(1, Ordering::Relaxed);
                    false
                }
            }
            RecorderWorkerCmd::BeginOrRollSegment {
                epoch,
                game_name,
                output_root,
                video_cfg,
                initial_audio_cfg,
                expect_audio,
                announce_start,
                play_chime,
            } => {
                let Some(ref ctx) = self.ctrl_tx else {
                    return false;
                };
                let session_id =
                    if announce_start || self.current_session_id.load(Ordering::Acquire) == 0 {
                        self.current_session_id.fetch_add(1, Ordering::AcqRel) + 1
                    } else {
                        self.current_session_id.load(Ordering::Acquire)
                    };
                ctx.send((
                    seq,
                    RecorderControlMsg::BeginOrRollSegment {
                        session_id,
                        epoch,
                        game_name,
                        output_root,
                        video_cfg,
                        initial_audio_cfg,
                        expect_audio,
                        announce_start,
                        play_chime,
                    },
                ))
                .is_ok()
            }
            RecorderWorkerCmd::UpdateSequenceHeader {
                epoch,
                sequence_header,
            } => {
                let Some(ref ctx) = self.ctrl_tx else {
                    return false;
                };
                ctx.send((
                    seq,
                    RecorderControlMsg::UpdateSequenceHeader {
                        epoch,
                        sequence_header,
                    },
                ))
                .is_ok()
            }
            RecorderWorkerCmd::UpdateAudioFormat { epoch, audio_cfg } => {
                let Some(ref ctx) = self.ctrl_tx else {
                    return false;
                };
                ctx.send((
                    seq,
                    RecorderControlMsg::UpdateAudioFormat { epoch, audio_cfg },
                ))
                .is_ok()
            }
            RecorderWorkerCmd::FlushRetiredEpoch { retired_epoch } => {
                let Some(ref ctx) = self.ctrl_tx else {
                    return false;
                };
                ctx.send((seq, RecorderControlMsg::FlushRetiredEpoch { retired_epoch }))
                    .is_ok()
            }
            RecorderWorkerCmd::FinalizeStop { play_chime, reason } => {
                let Some(ref ctx) = self.ctrl_tx else {
                    return false;
                };
                ctx.send((seq, RecorderControlMsg::FinalizeStop { play_chime, reason }))
                    .is_ok()
            }
            RecorderWorkerCmd::Shutdown => {
                let Some(ref ctx) = self.ctrl_tx else {
                    return false;
                };
                ctx.send((seq, RecorderControlMsg::Shutdown)).is_ok()
            }
        }
    }

    pub fn shutdown_and_join(&mut self) {
        if let Some(ctx) = self.ctrl_tx.take() {
            let seq = self.next_seq.fetch_add(1, Ordering::AcqRel);
            let _ = ctx.send((seq, RecorderControlMsg::Shutdown));
            drop(ctx);
        }
        drop(self.media_tx.take());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }

    fn worker_loop(
        ctrl_rx: Receiver<(u64, RecorderControlMsg)>,
        media_rx: Receiver<(u64, RecorderMediaMsg)>,
        active_flag: Arc<AtomicBool>,
        recorded_hns: Arc<AtomicU64>,
        auto_stopped_session_id: Arc<AtomicU64>,
        ui_tx: Sender<UiEvent>,
        wake: Option<UiWakeHandle>,
    ) {
        let _com = match ComThreadGuard::init(COINIT_MULTITHREADED) {
            Ok(g) => g,
            Err(e) => {
                log::error!("ManualRecorderWorker COM init failed: {e:#}");
                return;
            }
        };
        let _mf = match AppMfGuard::acquire() {
            Ok(g) => g,
            Err(e) => {
                log::error!("ManualRecorderWorker MFStartup failed: {e:#}");
                return;
            }
        };

        let mut current_seg: Option<StreamingMp4Segment> = None;
        let mut active_session_id: u64 = 0;
        let mut cumulative_prior_segments_hns: u64 = 0;
        let mut peeked_media: Option<(u64, RecorderMediaMsg)> = None;

        let notify_ui = |ev: UiEvent| {
            let _ = ui_tx.try_send(ev);
            if let Some(ref w) = wake {
                w.wake();
            }
        };

        let process_media = |msg: RecorderMediaMsg,
                             current_seg: &mut Option<StreamingMp4Segment>,
                             active_session_id: u64,
                             cumulative_prior_segments_hns: &mut u64| {
            let mut write_err = None;
            match msg {
                RecorderMediaMsg::VideoPacket { epoch, packet } => {
                    if let Some(seg) = current_seg.as_mut()
                        && seg.epoch() == epoch
                    {
                        match seg.push_video_packet(packet) {
                            Ok(_) => {
                                let total_hns = cumulative_prior_segments_hns
                                    .saturating_add(seg.recorded_duration_hns().max(0) as u64);
                                recorded_hns.store(total_hns, Ordering::Release);
                            }
                            Err(e) => write_err = Some(e),
                        }
                    }
                }
                RecorderMediaMsg::AudioPacket { epoch, packet } => {
                    if let Some(seg) = current_seg.as_mut()
                        && seg.epoch() == epoch
                        && let Err(e) = seg.push_audio_packet(packet)
                    {
                        write_err = Some(e);
                    }
                }
            }
            if let Some(err) = write_err {
                // Auto-salvage already-written frames cleanly on disk full or mid-stream I/O error!
                let salvaged = current_seg
                    .take()
                    .and_then(|s| s.finalize_and_publish().ok().flatten());
                active_flag.store(false, Ordering::Release);
                recorded_hns.store(0, Ordering::Release);
                *cumulative_prior_segments_hns = 0;
                if active_session_id != 0 {
                    auto_stopped_session_id.store(active_session_id, Ordering::Release);
                }
                if let Some(fin) = salvaged {
                    notify_ui(UiEvent::RecordingStopped {
                        path: Some(fin.path),
                        bytes: fin.bytes,
                        duration_secs: fin.duration_secs,
                        play_chime: false,
                        reason: Some(format!("Auto-saved & stopped ({err})")),
                    });
                } else {
                    notify_ui(UiEvent::RecordingFailed {
                        error: format!("{err:#}"),
                    });
                }
            }
        };

        let drain_media_before_seq =
            |ctrl_seq: u64,
             peeked_media: &mut Option<(u64, RecorderMediaMsg)>,
             current_seg: &mut Option<StreamingMp4Segment>,
             active_session_id: u64,
             cumulative_prior_segments_hns: &mut u64| {
                for _ in 0..=MEDIA_PACKET_QUEUE_CAP {
                    if peeked_media.is_none() {
                        match media_rx.try_recv() {
                            Ok(m) => *peeked_media = Some(m),
                            Err(_) => break,
                        }
                    }
                    if peeked_media
                        .as_ref()
                        .is_some_and(|(mseq, _)| *mseq < ctrl_seq)
                    {
                        let (_, m) = peeked_media.take().unwrap();
                        process_media(
                            m,
                            current_seg,
                            active_session_id,
                            cumulative_prior_segments_hns,
                        );
                    } else {
                        break;
                    }
                }
            };

        loop {
            // Check already-peeked media against any ready control command first so exact `seq` order is preserved:
            let next_ctrl = match ctrl_rx.try_recv() {
                Ok(c) => Some(c),
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    if let Some((_, m)) = peeked_media.take() {
                        process_media(
                            m,
                            &mut current_seg,
                            active_session_id,
                            &mut cumulative_prior_segments_hns,
                        );
                        continue;
                    }
                    // Block cleanly until either control or media arrives:
                    let mut got_ctrl = None;
                    let mut got_media = None;
                    let mut disconnected = false;
                    select! {
                        recv(ctrl_rx) -> res => match res {
                            Ok(c) => got_ctrl = Some(c),
                            Err(_) => disconnected = true,
                        },
                        recv(media_rx) -> res => match res {
                            Ok(m) => got_media = Some(m),
                            Err(_) => {
                                // Media channel closed; fall back to draining remaining control channel:
                                match ctrl_rx.recv() {
                                    Ok(c) => got_ctrl = Some(c),
                                    Err(_) => disconnected = true,
                                }
                            }
                        }
                    }
                    if disconnected {
                        break;
                    }
                    if let Some(m) = got_media {
                        // Re-check if a lower-seq control command arrived concurrently:
                        if let Ok(c) = ctrl_rx.try_recv() {
                            peeked_media = Some(m);
                            Some(c)
                        } else {
                            process_media(
                                m.1,
                                &mut current_seg,
                                active_session_id,
                                &mut cumulative_prior_segments_hns,
                            );
                            continue;
                        }
                    } else {
                        got_ctrl
                    }
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => break,
            };

            let Some((ctrl_seq, ctrl_cmd)) = next_ctrl else {
                continue;
            };

            // Preserve exact FIFO ordering for non-shutdown control commands against queued media packets:
            if !matches!(ctrl_cmd, RecorderControlMsg::Shutdown) {
                drain_media_before_seq(
                    ctrl_seq,
                    &mut peeked_media,
                    &mut current_seg,
                    active_session_id,
                    &mut cumulative_prior_segments_hns,
                );
            }

            match ctrl_cmd {
                RecorderControlMsg::BeginOrRollSegment {
                    session_id,
                    epoch,
                    game_name,
                    output_root,
                    video_cfg,
                    initial_audio_cfg,
                    expect_audio,
                    announce_start,
                    play_chime,
                } => {
                    if let Some(prev) = current_seg.take() {
                        let prev_hns = prev.recorded_duration_hns().max(0) as u64;
                        match prev.finalize_and_publish() {
                            Ok(Some(fin)) => {
                                cumulative_prior_segments_hns =
                                    cumulative_prior_segments_hns.saturating_add(prev_hns);
                                notify_ui(UiEvent::RecordingSegmentSaved {
                                    path: fin.path,
                                    bytes: fin.bytes,
                                    duration_secs: fin.duration_secs,
                                });
                            }
                            Ok(None) => {}
                            Err(e) => {
                                notify_ui(UiEvent::RecordingFailed {
                                    error: format!("{e:#}"),
                                });
                            }
                        }
                    }

                    active_session_id = session_id;
                    if announce_start {
                        cumulative_prior_segments_hns = 0;
                        recorded_hns.store(0, Ordering::Release);
                    }
                    active_flag.store(true, Ordering::Release);
                    current_seg = Some(StreamingMp4Segment::new(
                        epoch,
                        &game_name,
                        output_root,
                        video_cfg,
                        initial_audio_cfg,
                        expect_audio,
                    ));
                    if announce_start {
                        notify_ui(UiEvent::RecordingStarted {
                            game_name,
                            play_chime,
                        });
                    }
                }
                RecorderControlMsg::UpdateSequenceHeader {
                    epoch,
                    sequence_header,
                } => {
                    if let Some(ref mut seg) = current_seg
                        && seg.epoch() == epoch
                    {
                        seg.update_sequence_header(&sequence_header);
                    }
                }
                RecorderControlMsg::UpdateAudioFormat { epoch, audio_cfg } => {
                    let res = if let Some(ref mut seg) = current_seg
                        && seg.epoch() == epoch
                    {
                        seg.set_audio_format(audio_cfg)
                    } else {
                        Ok(())
                    };
                    if let Err(e) = res {
                        let _ = current_seg.take();
                        active_flag.store(false, Ordering::Release);
                        recorded_hns.store(0, Ordering::Release);
                        cumulative_prior_segments_hns = 0;
                        if active_session_id != 0 {
                            auto_stopped_session_id.store(active_session_id, Ordering::Release);
                        }
                        notify_ui(UiEvent::RecordingFailed {
                            error: format!("{e:#}"),
                        });
                    }
                }
                RecorderControlMsg::FlushRetiredEpoch { retired_epoch } => {
                    if current_seg
                        .as_ref()
                        .is_some_and(|seg| seg.epoch() == retired_epoch)
                        && let Some(prev) = current_seg.take()
                    {
                        let prev_hns = prev.recorded_duration_hns().max(0) as u64;
                        match prev.finalize_and_publish() {
                            Ok(Some(fin)) => {
                                cumulative_prior_segments_hns =
                                    cumulative_prior_segments_hns.saturating_add(prev_hns);
                                recorded_hns
                                    .store(cumulative_prior_segments_hns, Ordering::Release);
                                notify_ui(UiEvent::RecordingSegmentSaved {
                                    path: fin.path,
                                    bytes: fin.bytes,
                                    duration_secs: fin.duration_secs,
                                });
                            }
                            Ok(None) => {}
                            Err(e) => {
                                notify_ui(UiEvent::RecordingFailed {
                                    error: format!("{e:#}"),
                                });
                            }
                        }
                    }
                }
                RecorderControlMsg::FinalizeStop { play_chime, reason } => {
                    let had_active = active_flag.swap(false, Ordering::AcqRel);
                    recorded_hns.store(0, Ordering::Release);
                    cumulative_prior_segments_hns = 0;
                    if let Some(seg) = current_seg.take() {
                        match seg.finalize_and_publish() {
                            Ok(Some(fin)) => {
                                notify_ui(UiEvent::RecordingStopped {
                                    path: Some(fin.path),
                                    bytes: fin.bytes,
                                    duration_secs: fin.duration_secs,
                                    play_chime,
                                    reason,
                                });
                            }
                            Ok(None) => {
                                if had_active {
                                    notify_ui(UiEvent::RecordingStopped {
                                        path: None,
                                        bytes: 0,
                                        duration_secs: 0.0,
                                        play_chime: false,
                                        reason: Some(reason.unwrap_or_else(|| {
                                            "Recording stopped before first keyframe".to_string()
                                        })),
                                    });
                                }
                            }
                            Err(e) => {
                                notify_ui(UiEvent::RecordingFailed {
                                    error: format!("{e:#}"),
                                });
                            }
                        }
                    } else if had_active {
                        notify_ui(UiEvent::RecordingStopped {
                            path: None,
                            bytes: 0,
                            duration_secs: 0.0,
                            play_chime: false,
                            reason,
                        });
                    }
                }
                RecorderControlMsg::Shutdown => {
                    active_flag.store(false, Ordering::Release);
                    recorded_hns.store(0, Ordering::Release);
                    if let Some(seg) = current_seg.take() {
                        let _ = seg.finalize_and_publish();
                    }
                    break;
                }
            }
        }

        // Unconditional safety finalize on channel disconnect so an open segment is NEVER left unfinalized!
        active_flag.store(false, Ordering::Release);
        recorded_hns.store(0, Ordering::Release);
        if let Some(seg) = current_seg.take() {
            let _ = seg.finalize_and_publish();
        }
    }
}

impl Drop for ManualRecorderWorker {
    fn drop(&mut self) {
        self.shutdown_and_join();
    }
}
