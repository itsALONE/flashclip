pub mod audio;
pub mod capture;
pub mod clipboard;
pub mod config;
pub mod encoder;
pub mod muxer;
pub mod ring_buffer;
pub mod transcoder;
pub mod tray;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use chrono::Local;
use crossbeam_channel::bounded;
use parking_lot::Mutex;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};

use crate::audio::{PcmAudioChunk, WasapiLoopbackWorker};
use crate::capture::{GpuScreenCapturer, create_d3d11_device};
use crate::clipboard::{copy_file_to_clipboard_hdrop, play_confirmation_chime};
use crate::config::{FlashClipConfig, detect_foreground_game_and_pid};
use crate::encoder::{AudioAacEncoder, HardwareH264Encoder, init_media_foundation};
use crate::muxer::mux_snapshot_to_mp4;
use crate::ring_buffer::{HNS_PER_SEC, ReplayRingBuffer, ReplaySnapshot};
use crate::transcoder::{DiscordTranscodePlan, transcode_for_discord};

#[derive(Debug, Clone)]
pub struct SavedClipReport {
    pub game_name: String,
    pub master_path: PathBuf,
    pub master_bytes: u64,
    pub discord_path: Option<PathBuf>,
    pub discord_bytes: Option<u64>,
    pub discord_plan: Option<DiscordTranscodePlan>,
    pub clipboard_path: PathBuf,
    pub duration_secs: f64,
}

#[derive(Debug, Clone, Default)]
pub struct EngineTelemetry {
    pub encoder_name: String,
    pub is_hardware_encoder: bool,
    pub capture_width: u32,
    pub capture_height: u32,
    pub startup_error: Option<String>,
}

/// Real-time background GPU capture + NVENC H.264/AAC encoding engine feeding the RAM ring buffer.
pub struct CaptureEngine {
    ring_buffer: Arc<Mutex<ReplayRingBuffer>>,
    telemetry: Arc<Mutex<EngineTelemetry>>,
    stop_flag: Arc<AtomicBool>,
    paused_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl CaptureEngine {
    pub fn start(cfg: &FlashClipConfig) -> Self {
        let max_ram_bytes = cfg.max_ram_mb * 1024 * 1024;
        let ring_buffer = Arc::new(Mutex::new(ReplayRingBuffer::new(
            cfg.buffer_seconds,
            max_ram_bytes,
        )));
        let telemetry = Arc::new(Mutex::new(EngineTelemetry::default()));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let paused_flag = Arc::new(AtomicBool::new(false));

        let rb_clone = Arc::clone(&ring_buffer);
        let tel_clone = Arc::clone(&telemetry);
        let stop_clone = Arc::clone(&stop_flag);
        let paused_clone = Arc::clone(&paused_flag);
        let cfg_clone = cfg.clone();

        let worker = thread::Builder::new()
            .name("flashclip-gpu-engine".into())
            .spawn(move || unsafe {
                let _ = RoInitialize(RO_INIT_MULTITHREADED);
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

                if let Err(e) = run_capture_pipeline(
                    &cfg_clone,
                    &rb_clone,
                    &tel_clone,
                    &stop_clone,
                    &paused_clone,
                ) {
                    log::error!("Capture pipeline terminated with error: {e:#}");
                    tel_clone.lock().startup_error = Some(format!("{e:#}"));
                }

                CoUninitialize();
                RoUninitialize();
            })
            .expect("Failed spawning GPU capture thread");

        Self {
            ring_buffer,
            telemetry,
            stop_flag,
            paused_flag,
            worker: Some(worker),
        }
    }

    pub fn ring_buffer(&self) -> &Arc<Mutex<ReplayRingBuffer>> {
        &self.ring_buffer
    }

    pub fn telemetry(&self) -> EngineTelemetry {
        self.telemetry.lock().clone()
    }

    pub fn is_paused(&self) -> bool {
        self.paused_flag.load(Ordering::Relaxed)
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused_flag.store(paused, Ordering::Relaxed);
        self.ring_buffer.lock().set_paused(paused);
    }

    pub fn set_buffer_seconds(&self, secs: u32) {
        self.ring_buffer.lock().set_max_duration_secs(secs);
    }

    pub fn snapshot(&self) -> Option<ReplaySnapshot> {
        self.ring_buffer.lock().snapshot()
    }
}

impl Drop for CaptureEngine {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

fn run_capture_pipeline(
    cfg: &FlashClipConfig,
    ring_buffer: &Arc<Mutex<ReplayRingBuffer>>,
    telemetry: &Arc<Mutex<EngineTelemetry>>,
    stop_flag: &AtomicBool,
    paused_flag: &AtomicBool,
) -> Result<()> {
    init_media_foundation()?;

    let (d3d_device, d3d_context) = create_d3d11_device()?;
    let mut capturer =
        GpuScreenCapturer::new(d3d_device.clone(), d3d_context, cfg.fps, cfg.capture_cursor)?;
    let (width, height) = capturer.dimensions();

    let mut video_encoder = HardwareH264Encoder::new(
        Some(&d3d_device),
        width,
        height,
        cfg.fps,
        cfg.video_bitrate_bps,
    )?;

    let mut audio_encoder = AudioAacEncoder::new(cfg.audio_bitrate_bps).ok();

    {
        let mut rb = ring_buffer.lock();
        rb.set_video_config(video_encoder.video_codec_config());
        if let Some(ref a_enc) = audio_encoder {
            rb.set_audio_config(a_enc.audio_codec_config());
        }
    }

    {
        let mut tel = telemetry.lock();
        tel.encoder_name = video_encoder.encoder_name().to_string();
        tel.is_hardware_encoder = video_encoder.is_hardware();
        tel.capture_width = width;
        tel.capture_height = height;
    }

    let (audio_tx, audio_rx) = bounded::<PcmAudioChunk>(256);
    let _audio_worker = WasapiLoopbackWorker::spawn(audio_tx, cfg.exclude_discord_audio);

    let frame_step = Duration::from_nanos(1_000_000_000 / (cfg.fps.max(1) as u64));
    let frame_dur_hns = (HNS_PER_SEC / (cfg.fps.max(1) as i64)).max(1);
    let mut next_tick = Instant::now();
    let mut frame_index: i64 = 0;

    while !stop_flag.load(Ordering::Relaxed) {
        if paused_flag.load(Ordering::Relaxed) {
            // Drain pending audio chunks while paused so stale audio never accumulates.
            while audio_rx.try_recv().is_ok() {}
            thread::sleep(Duration::from_millis(40));
            next_tick = Instant::now();
            continue;
        }

        let current_pts_hns = frame_index * frame_dur_hns;

        // 1. Encode all available WASAPI PCM audio chunks into AAC packets in RAM:
        while let Ok(chunk) = audio_rx.try_recv() {
            if let Some(ref mut a_enc) = audio_encoder
                && let Ok(pkts) = a_enc.encode_pcm(&chunk.samples_i16, current_pts_hns)
                && !pkts.is_empty()
            {
                let mut rb = ring_buffer.lock();
                for pkt in pkts {
                    rb.push_audio_packet(pkt);
                }
            }
        }

        // 2. Capture GPU frame (BGRA -> NV12 on GPU) and encode via Hardware H.264 MFT into RAM:
        if let Ok(Some(nv12_frame)) = capturer.acquire_next_nv12_frame() {
            if let Ok(v_pkts) = video_encoder.encode_frame(nv12_frame, current_pts_hns)
                && !v_pkts.is_empty()
            {
                let seq_hdr = video_encoder.sequence_header();
                let mut rb = ring_buffer.lock();
                if !seq_hdr.is_empty() {
                    rb.update_sequence_header(seq_hdr.to_vec());
                }
                for pkt in v_pkts {
                    rb.push_video_packet(pkt);
                }
            }
            frame_index += 1;
        }

        // Precision 60 FPS pacing without busy-spinning:
        next_tick += frame_step;
        let now = Instant::now();
        if next_tick > now {
            let rem = next_tick - now;
            if rem > Duration::from_millis(2) {
                thread::sleep(rem - Duration::from_millis(1));
            }
            while Instant::now() < next_tick {
                std::hint::spin_loop();
            }
        } else if now - next_tick > Duration::from_millis(100) {
            // Reset cadence if system slept or paused
            next_tick = now;
        }
    }

    Ok(())
}

/// Executes the end-to-end save pipeline for a captured `ReplaySnapshot`:
/// 1. Muxes full-quality master clip to `<output_dir>\<GameName>\clip_YYYYMMDD_HHMMSS.mp4`.
/// 2. Optionally runs fast GPU hardware transcode to `<clip>_discord.mp4` strictly `< 9.5 MB`.
/// 3. Copies the target `.mp4` path directly onto the Windows clipboard as `CF_HDROP` + plays chime.
pub fn save_and_process_snapshot(
    snapshot: &ReplaySnapshot,
    output_root: &Path,
    game_name_override: Option<&str>,
    discord_auto_compress: bool,
    play_sound: bool,
) -> Result<SavedClipReport> {
    init_media_foundation()?;

    let game_name = match game_name_override {
        Some(g) => crate::config::sanitize_game_name(g),
        None => detect_foreground_game_and_pid().0,
    };

    let timestamp = Local::now().format("%Y%m%d_%H%M%S").to_string();
    let game_dir = output_root.join(&game_name);
    let master_path = game_dir.join(format!("clip_{timestamp}.mp4"));

    mux_snapshot_to_mp4(snapshot, &master_path)
        .context("Failed muxing full-quality master MP4")?;
    let master_bytes = std::fs::metadata(&master_path)
        .context("Master MP4 metadata missing")?
        .len();
    if master_bytes == 0 {
        return Err(anyhow!("Master MP4 wrote 0 bytes"));
    }

    let (discord_path, discord_bytes, discord_plan, clipboard_path) = if discord_auto_compress {
        let d_path = game_dir.join(format!("clip_{timestamp}_discord.mp4"));
        let d3d_dev = create_d3d11_device().ok().map(|(dev, _)| dev);
        let plan = transcode_for_discord(
            &master_path,
            &d_path,
            snapshot.duration_secs,
            d3d_dev.as_ref(),
        )
        .context("Discord <9.5 MB hardware transcode pass failed")?;
        let d_bytes = std::fs::metadata(&d_path)
            .context("Discord MP4 metadata missing")?
            .len();
        (Some(d_path.clone()), Some(d_bytes), Some(plan), d_path)
    } else {
        (None, None, None, master_path.clone())
    };

    copy_file_to_clipboard_hdrop(&clipboard_path)
        .context("Failed placing MP4 onto Windows clipboard as CF_HDROP")?;

    if play_sound {
        play_confirmation_chime();
    }

    Ok(SavedClipReport {
        game_name,
        master_path,
        master_bytes,
        discord_path,
        discord_bytes,
        discord_plan,
        clipboard_path,
        duration_secs: snapshot.duration_secs,
    })
}
