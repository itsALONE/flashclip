use std::fs;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaBuffer, IMFMediaType, IMFSample, IMFSinkWriter, IMFSourceReader,
    MF_LOW_LATENCY, MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MF_PD_DURATION, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MF_SINK_WRITER_D3D_MANAGER, MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_ANY_STREAM,
    MF_SOURCE_READER_D3D_MANAGER, MF_SOURCE_READER_FIRST_AUDIO_STREAM,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READER_MEDIASOURCE,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR, MFAudioFormat_AAC, MFAudioFormat_PCM,
    MFCreateAttributes, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateSinkWriterFromURL, MFCreateSourceReaderFromURL, MFMediaType_Audio, MFMediaType_Video,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive, eAVEncH264VProfile_Main,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Variant::{VT_I8, VT_UI8};
use windows_core::{GUID, HSTRING};

use crate::audio::{TARGET_BITS_PER_SAMPLE, TARGET_CHANNELS, TARGET_SAMPLE_RATE};
use crate::encoder::{create_dxgi_device_manager, pack_u32_pair};
use crate::ring_buffer::HNS_PER_SEC;
use crate::timeline::hns_to_frames;

/// Strict Discord sharing ceiling: `0 < file_bytes < 9,500,000` (exact `9,500,000` is rejected).
pub const DISCORD_MAX_BYTES: u64 = 9_500_000;
/// Bit budget numerator (`8.8 MB * 8 = 70,400,000` bits), reserving `700,000` bytes for mux + VBR overshoot.
pub const DISCORD_TARGET_BUDGET_BITS: u128 = 70_400_000;
/// Default gaming preset maximum Quick Discord cut duration (`60 s`).
pub const MAX_QUICK_GAMING_SECONDS: u32 = 60;
/// Minimum acceptable initial gaming video bitrate (`1.0 Mb/s`) before planner reports `NeedsTrim`.
pub const MIN_GAMING_VIDEO_BITRATE_BPS: u32 = 1_000_000;
/// Absolute retry video floor (`500 kb/s`) allowed only on a single post-overshoot retry of a `<= 60 s` cut.
pub const MIN_RETRY_VIDEO_BITRATE_BPS: u32 = 500_000;
pub const MAX_DISCORD_VIDEO_BITRATE_BPS: u32 = 8_000_000;

#[inline]
pub fn is_valid_discord_file_size(bytes: u64) -> bool {
    bytes > 0 && bytes < DISCORD_MAX_BYTES
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscordTranscodePlan {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_bitrate_bps: u32,
    pub audio_bitrate_bps: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscodePlanDecision {
    Ready(DiscordTranscodePlan),
    NeedsTrim { max_seconds: u32 },
}

#[derive(Debug, Clone)]
pub struct Mp4ProbeInfo {
    pub bt709_limited: bool,
    pub file_bytes: u64,
    pub duration_secs: f64,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub has_audio: bool,
    pub decoded_video_frames: usize,
    pub decoded_audio_packets: usize,
    pub monotonic_timestamps: bool,
}

fn fit_within_box(src_w: u32, src_h: u32, box_long: u32, box_short: u32) -> (u32, u32) {
    let clean_w = (src_w & !1).max(64);
    let clean_h = (src_h & !1).max(64);
    let (bw, bh) = if clean_h > clean_w {
        (box_short as f64, box_long as f64)
    } else {
        (box_long as f64, box_short as f64)
    };
    let scale = (1.0_f64)
        .min(bw / (clean_w as f64))
        .min(bh / (clean_h as f64));
    if scale >= 0.999_999 {
        return (clean_w, clean_h);
    }
    let out_w = ((((clean_w as f64) * scale).round() as u32) & !1).max(64);
    let out_h = ((((clean_h as f64) * scale).round() as u32) & !1).max(64);
    (out_w, out_h)
}

/// Evaluates whether `cut_hns` can be encoded within `< 9,500,000` bytes at gaming-grade quality (`<= 60 s` and `>= 1 Mb/s`).
/// Never clamps an infeasible long-clip bitrate upward!
pub fn plan_discord_transcode(
    src_width: u32,
    src_height: u32,
    src_fps_num: u32,
    src_fps_den: u32,
    cut_hns: i64,
    has_audio: bool,
) -> Result<TranscodePlanDecision> {
    if src_width < 64 || src_height < 64 || cut_hns <= 0 {
        bail!(
            "Invalid source media parameters for Discord planner ({}x{}, cut_hns={})",
            src_width,
            src_height,
            cut_hns
        );
    }

    let max_gaming_hns = (MAX_QUICK_GAMING_SECONDS as i64) * HNS_PER_SEC;
    // Allow 1 frame (~35 ms) tolerance around 60.0s so a 60.00s capture doesn't fail on rounding:
    if cut_hns > max_gaming_hns + 350_000 {
        return Ok(TranscodePlanDecision::NeedsTrim {
            max_seconds: MAX_QUICK_GAMING_SECONDS,
        });
    }

    let clamped_cut_hns = (cut_hns as u128).max(1_000_000); // floor 0.1s denominator for bit-rate division
    let audio_bitrate_bps: u32 = if !has_audio {
        0
    } else if cut_hns <= 45 * HNS_PER_SEC {
        128_000
    } else {
        96_000
    };

    let total_avail_bps = (DISCORD_TARGET_BUDGET_BITS * (HNS_PER_SEC as u128)) / clamped_cut_hns;
    let Some(raw_video_bps_u128) = total_avail_bps.checked_sub(audio_bitrate_bps as u128) else {
        return Ok(TranscodePlanDecision::NeedsTrim {
            max_seconds: MAX_QUICK_GAMING_SECONDS,
        });
    };

    if raw_video_bps_u128 < (MIN_GAMING_VIDEO_BITRATE_BPS as u128) {
        let min_total =
            (MIN_GAMING_VIDEO_BITRATE_BPS as u128) + (if has_audio { 96_000 } else { 0 });
        let max_secs =
            ((DISCORD_TARGET_BUDGET_BITS / min_total) as u32).clamp(5, MAX_QUICK_GAMING_SECONDS);
        return Ok(TranscodePlanDecision::NeedsTrim {
            max_seconds: max_secs,
        });
    }

    let video_bitrate_bps = raw_video_bps_u128.min(MAX_DISCORD_VIDEO_BITRATE_BPS as u128) as u32;

    let src_fps = ((src_fps_num as f64) / (src_fps_den.max(1) as f64)).round() as u32;
    let src_fps_clean = src_fps.clamp(15, 120);

    // Phase 1 tiers: 1080p60 at >= 3.0 Mb/s, 720p60 at >= 2.0 Mb/s, 720p30 otherwise (fitting within source size/FPS).
    let (box_w, box_h, tier_fps) = if video_bitrate_bps >= 3_000_000 {
        (1920, 1080, 60)
    } else if video_bitrate_bps >= 2_000_000 {
        (1280, 720, 60)
    } else {
        (1280, 720, 30)
    };

    let (width, height) = fit_within_box(src_width, src_height, box_w, box_h);
    let fps = src_fps_clean.min(tier_fps);

    Ok(TranscodePlanDecision::Ready(DiscordTranscodePlan {
        width,
        height,
        fps,
        video_bitrate_bps,
        audio_bitrate_bps,
    }))
}

/// Compatibility helper for `<= 60 s` clips returning `Result<DiscordTranscodePlan>`.
pub fn calculate_discord_transcode_plan(
    src_width: u32,
    src_height: u32,
    src_fps: u32,
    duration_secs: f64,
) -> Result<DiscordTranscodePlan> {
    let cut_hns = ((duration_secs.max(0.1)) * (HNS_PER_SEC as f64)).round() as i64;
    match plan_discord_transcode(src_width, src_height, src_fps, 1, cut_hns, true)? {
        TranscodePlanDecision::Ready(p) => Ok(p),
        TranscodePlanDecision::NeedsTrim { max_seconds } => {
            bail!(
                "Selection ({duration_secs:.1}s) exceeds Discord quality budget; trim to <= {max_seconds}s"
            )
        }
    }
}

/// Computes the single post-overshoot retry video bitrate:
/// `floor(old_video_bps * min(0.90, 8,400,000 / measured_bytes))`, returning `None` if below `MIN_RETRY_VIDEO_BITRATE_BPS`.
pub fn compute_overshoot_retry_video_bps(old_video_bps: u32, measured_bytes: u64) -> Option<u32> {
    if measured_bytes == 0 {
        return None;
    }
    let factor = (0.90_f64).min(8_400_000.0 / (measured_bytes as f64));
    let next_bps = ((old_video_bps as f64) * factor).floor() as u32;
    if next_bps < MIN_RETRY_VIDEO_BITRATE_BPS {
        None
    } else {
        Some(next_bps)
    }
}

fn unpack_u32_pair(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
}

unsafe fn query_reader_duration_hns(reader: &IMFSourceReader) -> Option<i64> {
    unsafe {
        let prop = reader
            .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
            .ok()?;
        let vt = (*prop.Anonymous.Anonymous).vt;
        let hns = if vt == VT_UI8 {
            (*prop.Anonymous.Anonymous).Anonymous.uhVal
        } else {
            0
        };
        if hns > 0 {
            Some(hns.min(i64::MAX as u64) as i64)
        } else {
            None
        }
    }
}

/// Transcodes an input MP4 (optionally trimming to `[trim_start_hns, trim_end_hns)` during decode)
/// into a verified `< 9,500,000` byte Discord MP4 with cooperative cancellation and dual-EOS stream integrity.
pub fn transcode_for_discord_range(
    input_mp4: &Path,
    output_mp4: &Path,
    trim_range_hns: Option<(i64, i64)>,
    fallback_duration_secs: f64,
    d3d_device: Option<&ID3D11Device>,
    cancel_flag: Option<&AtomicBool>,
) -> Result<DiscordTranscodePlan> {
    let mut plan = match execute_single_transcode_pass(
        input_mp4,
        output_mp4,
        trim_range_hns,
        fallback_duration_secs,
        d3d_device,
        None,
        cancel_flag,
    )? {
        TranscodePlanDecision::Ready(p) => p,
        TranscodePlanDecision::NeedsTrim { max_seconds } => {
            bail!(
                "Clip is too long for a crisp <9.5 MB Discord share; trim to <= {max_seconds} seconds"
            );
        }
    };

    let out_bytes = fs::metadata(output_mp4)
        .with_context(|| format!("Missing transcoded output {}", output_mp4.display()))?
        .len();

    if !is_valid_discord_file_size(out_bytes) {
        let _ = fs::remove_file(output_mp4);
        if out_bytes == 0 {
            bail!("Transcoded Discord MP4 was 0 bytes");
        }
        let Some(retry_vbps) = compute_overshoot_retry_video_bps(plan.video_bitrate_bps, out_bytes)
        else {
            bail!(
                "Discord transcode overshot ({out_bytes} bytes) and cannot tighten further without losing readability; choose a shorter cut"
            );
        };

        log::warn!(
            "First Discord transcode pass was {out_bytes} bytes (>= 9,500,000); retrying at {retry_vbps} bps (720p30)"
        );

        let mut override_plan = plan;
        override_plan.video_bitrate_bps = retry_vbps;
        let (w720, h720) = fit_within_box(plan.width, plan.height, 1280, 720);
        override_plan.width = w720;
        override_plan.height = h720;
        override_plan.fps = plan.fps.min(30);

        plan = match execute_single_transcode_pass(
            input_mp4,
            output_mp4,
            trim_range_hns,
            fallback_duration_secs,
            d3d_device,
            Some(override_plan),
            cancel_flag,
        )? {
            TranscodePlanDecision::Ready(p) => p,
            TranscodePlanDecision::NeedsTrim { max_seconds } => {
                bail!("NeedsTrim (<= {max_seconds}s)");
            }
        };

        let retry_bytes = fs::metadata(output_mp4)?.len();
        if !is_valid_discord_file_size(retry_bytes) {
            let _ = fs::remove_file(output_mp4);
            bail!(
                "Discord MP4 remained outside strict <9,500,000 byte limit ({retry_bytes} bytes); choose a shorter cut"
            );
        }
    }

    Ok(plan)
}

pub fn transcode_for_discord(
    input_mp4: &Path,
    output_mp4: &Path,
    fallback_duration_secs: f64,
    d3d_device: Option<&ID3D11Device>,
) -> Result<DiscordTranscodePlan> {
    transcode_for_discord_range(
        input_mp4,
        output_mp4,
        None,
        fallback_duration_secs,
        d3d_device,
        None,
    )
}

fn slice_pcm_sample_to_range(
    sample: &IMFSample,
    sample_start_hns: i64,
    trim_start_hns: i64,
    trim_end_hns: i64,
    sample_rate: u32,
    channels: u32,
) -> Result<Option<(IMFSample, i64, bool)>> {
    unsafe {
        let contig: IMFMediaBuffer = sample.ConvertToContiguousBuffer()?;
        let mut ptr_data: *mut u8 = ptr::null_mut();
        let mut cur_len = 0u32;
        contig.Lock(&mut ptr_data, None, Some(&mut cur_len))?;

        let bytes_per_frame = (channels.max(1) as usize) * 2; // 16-bit PCM
        let total_frames = (cur_len as usize) / bytes_per_frame;
        if total_frames == 0 || ptr_data.is_null() {
            let _ = contig.Unlock();
            return Ok(None);
        }

        let total_dur_hns = ((total_frames as i64) * HNS_PER_SEC) / (sample_rate.max(1) as i64);
        let sample_end_hns = sample_start_hns + total_dur_hns;

        if sample_end_hns <= trim_start_hns || sample_start_hns >= trim_end_hns {
            let _ = contig.Unlock();
            return Ok(None);
        }
        let reached_trim_end = sample_end_hns >= trim_end_hns;

        let skip_frames = if sample_start_hns < trim_start_hns {
            let delta = (trim_start_hns - sample_start_hns) as u64;
            (((delta as u128) * (sample_rate as u128)) / (HNS_PER_SEC as u128)) as usize
        } else {
            0
        };

        let keep_end_frames = if sample_end_hns > trim_end_hns {
            let delta = (trim_end_hns - sample_start_hns).max(0) as u64;
            ((((delta as u128) * (sample_rate as u128)) / (HNS_PER_SEC as u128)) as usize)
                .min(total_frames)
        } else {
            total_frames
        };

        if keep_end_frames <= skip_frames {
            let _ = contig.Unlock();
            return Ok(None);
        }

        let out_frames = keep_end_frames - skip_frames;
        let out_bytes = out_frames * bytes_per_frame;
        let src_offset = skip_frames * bytes_per_frame;
        let raw_slice = std::slice::from_raw_parts(ptr_data.add(src_offset), out_bytes);

        let new_buf = MFCreateMemoryBuffer(out_bytes as u32)?;
        let mut dst_ptr: *mut u8 = ptr::null_mut();
        new_buf.Lock(&mut dst_ptr, None, None)?;
        ptr::copy_nonoverlapping(raw_slice.as_ptr(), dst_ptr, out_bytes);
        new_buf.Unlock()?;
        new_buf.SetCurrentLength(out_bytes as u32)?;
        contig.Unlock()?;

        let adj_start_hns =
            sample_start_hns + (((skip_frames as i64) * HNS_PER_SEC) / (sample_rate.max(1) as i64));
        let rebased_pts = (adj_start_hns - trim_start_hns).max(0);
        let new_dur_hns =
            (((out_frames as i64) * HNS_PER_SEC) / (sample_rate.max(1) as i64)).max(1);

        let new_sample = MFCreateSample()?;
        new_sample.AddBuffer(&new_buf)?;
        new_sample.SetSampleTime(rebased_pts)?;
        new_sample.SetSampleDuration(new_dur_hns)?;

        Ok(Some((new_sample, rebased_pts, reached_trim_end)))
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_single_transcode_pass(
    input_mp4: &Path,
    output_mp4: &Path,
    trim_range_hns: Option<(i64, i64)>,
    fallback_duration_secs: f64,
    d3d_device: Option<&ID3D11Device>,
    override_plan: Option<DiscordTranscodePlan>,
    cancel_flag: Option<&AtomicBool>,
) -> Result<TranscodePlanDecision> {
    if !input_mp4.exists() {
        bail!("Source MP4 clip does not exist: {}", input_mp4.display());
    }
    if output_mp4.exists() {
        bail!(
            "Refusing to overwrite existing destination file during transcode: {}",
            output_mp4.display()
        );
    }

    unsafe {
        let dxgi_mgr = d3d_device.and_then(|dev| create_dxgi_device_manager(dev).ok());

        let backend = if dxgi_mgr.is_some() {
            "DXGI"
        } else {
            "system memory"
        };
        let mut reader_attrs_opt: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut reader_attrs_opt, 3)?;
        let reader_attrs = reader_attrs_opt.context("Null reader IMFAttributes")?;
        reader_attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        if let Some(ref mgr) = dxgi_mgr {
            let _ = reader_attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, mgr);
        }

        let in_url = HSTRING::from(input_mp4.as_os_str());
        let reader: IMFSourceReader = MFCreateSourceReaderFromURL(&in_url, &reader_attrs)
            .with_context(|| {
                format!(
                    "MFCreateSourceReaderFromURL failed for {}",
                    input_mp4.display()
                )
            })?;

        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)
            .context("Source MP4 has no video stream")?;

        let source_has_audio = reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, true)
            .is_ok();

        let native_v_mt = reader
            .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
            .context("Failed reading native video media type")?;
        let (src_w, src_h) = unpack_u32_pair(
            native_v_mt
                .GetUINT64(&MF_MT_FRAME_SIZE)
                .unwrap_or(pack_u32_pair(1920, 1080)),
        );
        let (fps_num, fps_den) = unpack_u32_pair(
            native_v_mt
                .GetUINT64(&MF_MT_FRAME_RATE)
                .unwrap_or(pack_u32_pair(60, 1)),
        );
        let half_src_frame_hns =
            ((HNS_PER_SEC * (fps_den.max(1) as i64)) / (fps_num.max(1) as i64 * 2)).max(1);

        let container_dur_hns = query_reader_duration_hns(&reader).unwrap_or_else(|| {
            ((fallback_duration_secs.max(0.5)) * (HNS_PER_SEC as f64)).round() as i64
        });

        let (trim_start_hns, trim_end_hns) = match trim_range_hns {
            Some((s, e)) if e > s => (s.max(0), e),
            _ => (0, container_dur_hns),
        };
        let cut_hns = (trim_end_hns - trim_start_hns).max(1);

        let plan = match override_plan {
            Some(p) => p,
            None => match plan_discord_transcode(
                src_w,
                src_h,
                fps_num,
                fps_den,
                cut_hns,
                source_has_audio,
            )? {
                TranscodePlanDecision::Ready(p) => p,
                TranscodePlanDecision::NeedsTrim { max_seconds } => {
                    return Ok(TranscodePlanDecision::NeedsTrim { max_seconds });
                }
            },
        };

        // Decode H.264 -> NV12:
        let decode_v_mt: IMFMediaType = MFCreateMediaType()?;
        decode_v_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        decode_v_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        reader
            .SetCurrentMediaType(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                None,
                &decode_v_mt,
            )
            .context("Failed configuring SourceReader NV12 video decode")?;
        let actual_decoded_v_mt = reader
            .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
            .context("Reading negotiated NV12 type failed")?;

        // Decode AAC -> 16-bit PCM (fail explicitly if source had audio and decode setup fails!):
        let actual_decoded_a_mt = if source_has_audio {
            let decode_a_mt: IMFMediaType = MFCreateMediaType()?;
            decode_a_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            decode_a_mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            decode_a_mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, TARGET_SAMPLE_RATE)?;
            decode_a_mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, TARGET_CHANNELS as u32)?;
            decode_a_mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, TARGET_BITS_PER_SAMPLE as u32)?;
            let align = (TARGET_CHANNELS * (TARGET_BITS_PER_SAMPLE / 8)) as u32;
            decode_a_mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, align)?;
            decode_a_mt.SetUINT32(
                &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                TARGET_SAMPLE_RATE * align,
            )?;

            if reader
                .SetCurrentMediaType(
                    MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                    None,
                    &decode_a_mt,
                )
                .is_err()
            {
                let loose_pcm: IMFMediaType = MFCreateMediaType()?;
                loose_pcm.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                loose_pcm.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
                loose_pcm.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                reader
                    .SetCurrentMediaType(
                        MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                        None,
                        &loose_pcm,
                    )
                    .context(
                        "Failed configuring SourceReader PCM audio decode for audio-bearing MP4",
                    )?;
            }
            Some(
                reader
                    .GetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32)
                    .context("Failed reading decoded PCM audio media type")?,
            )
        } else {
            None
        };

        // Seek slightly ahead (`-50 ms`) of `trim_start_hns` when trimming deep into a long master clip (> 2.5s offset):
        // guarantees landing on the prior H.264 IDR keyframe AND primes at least two AAC MDCT overlap-add blocks before `trim_start_hns`.
        if trim_start_hns > 25 * (HNS_PER_SEC / 10) {
            let seek_target_hns = (trim_start_hns - 500_000).max(0);
            let mut pos_var = PROPVARIANT::default();
            (*pos_var.Anonymous.Anonymous).vt = VT_I8;
            (*pos_var.Anonymous.Anonymous).Anonymous.hVal = seek_target_hns;
            reader
                .SetCurrentPosition(&GUID::zeroed(), &pos_var)
                .context("Seeking to trim preroll failed")?;
        }

        let mut writer_attrs_opt: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut writer_attrs_opt, 4)?;
        let writer_attrs = writer_attrs_opt.context("Null writer IMFAttributes")?;
        writer_attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        writer_attrs.SetUINT32(&MF_LOW_LATENCY, 1)?;
        if let Some(ref mgr) = dxgi_mgr {
            let _ = writer_attrs.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, mgr);
        }

        let out_url = HSTRING::from(output_mp4.as_os_str());
        let writer: IMFSinkWriter = MFCreateSinkWriterFromURL(&out_url, None, &writer_attrs)
            .with_context(|| {
                format!(
                    "MFCreateSinkWriterFromURL failed for {}",
                    output_mp4.display()
                )
            })?;

        let target_v_mt: IMFMediaType = MFCreateMediaType()?;
        target_v_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        target_v_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        target_v_mt.SetUINT32(&MF_MT_AVG_BITRATE, plan.video_bitrate_bps)?;
        target_v_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(plan.width, plan.height))?;
        target_v_mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(plan.fps, 1))?;
        target_v_mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
        target_v_mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        target_v_mt.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;
        crate::color::tag_bt709(&target_v_mt)?;

        let out_v_stream = writer
            .AddStream(&target_v_mt)
            .with_context(|| format!("SinkWriter::AddStream video failed ({backend})"))?;
        crate::color::tag_bt709(&actual_decoded_v_mt)?;
        writer
            .SetInputMediaType(out_v_stream, &actual_decoded_v_mt, None)
            .with_context(|| format!("SinkWriter::SetInputMediaType video failed ({backend})"))?;

        let (out_a_stream, decoded_sr, decoded_ch) = if let Some(ref in_a_mt) = actual_decoded_a_mt
        {
            let sr = in_a_mt
                .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                .unwrap_or(TARGET_SAMPLE_RATE);
            let ch = in_a_mt
                .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                .unwrap_or(TARGET_CHANNELS as u32)
                .min(2);

            let target_a_mt: IMFMediaType = MFCreateMediaType()?;
            target_a_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            target_a_mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            target_a_mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sr)?;
            target_a_mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, ch)?;
            target_a_mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            target_a_mt.SetUINT32(
                &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                plan.audio_bitrate_bps / 8,
            )?;
            target_a_mt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;

            // Never silently drop expected audio!
            let a_idx = writer
                .AddStream(&target_a_mt)
                .context("Failed adding AAC audio stream to Discord SinkWriter")?;
            writer
                .SetInputMediaType(a_idx, in_a_mt, None)
                .context("Failed setting PCM input type on Discord SinkWriter audio stream")?;
            (Some(a_idx), sr, ch)
        } else {
            (None, TARGET_SAMPLE_RATE, TARGET_CHANNELS as u32)
        };

        let mut src_video_idx: Option<u32> = None;
        let mut src_audio_idx: Option<u32> = None;
        for idx in 0..8u32 {
            if let Ok(mt) = reader.GetCurrentMediaType(idx)
                && let Ok(major) = mt.GetGUID(&MF_MT_MAJOR_TYPE)
            {
                if major == MFMediaType_Video && src_video_idx.is_none() {
                    src_video_idx = Some(idx);
                } else if major == MFMediaType_Audio && src_audio_idx.is_none() {
                    src_audio_idx = Some(idx);
                }
            }
        }
        let v_src_id =
            src_video_idx.ok_or_else(|| anyhow!("Failed locating video stream index"))?;

        writer
            .BeginWriting()
            .with_context(|| format!("SinkWriter::BeginWriting failed ({backend})"))?;

        let target_frame_dur_hns = (HNS_PER_SEC / (plan.fps.max(1) as i64)).max(1);
        let needs_fps_decimation = (plan.fps as u64 * fps_den.max(1) as u64) < (fps_num as u64);
        let mut next_rational_v_slot: u64 = 0;
        let mut last_written_v_pts: Option<i64> = None;
        let mut last_written_a_pts: Option<i64> = None;

        let mut video_done = false;
        let mut audio_done = out_a_stream.is_none() || src_audio_idx.is_none();

        while !(video_done && audio_done) {
            if cancel_flag.is_some_and(|c| c.load(Ordering::Acquire)) {
                drop(writer);
                let _ = fs::remove_file(output_mp4);
                bail!("Discord transcode cancelled cooperatively");
            }

            let mut actual_stream = 0u32;
            let mut stream_flags = 0u32;
            let mut timestamp = 0i64;
            let mut sample_opt: Option<IMFSample> = None;

            // Keep both stream selections stable for the entire lifetime of `IMFSourceReader`:
            // deselecting a stream mid-read (`SetStreamSelection(..., false)`) while its decoder MFT
            // still has async work queued can transition the reader into `MF_E_SHUTDOWN` (`0xC00D3E85`)
            // before the remaining stream finishes draining.
            let requested_stream = if video_done {
                src_audio_idx.unwrap_or(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32)
            } else if audio_done {
                v_src_id
            } else {
                MF_SOURCE_READER_ANY_STREAM.0 as u32
            };
            reader
                .ReadSample(
                    requested_stream,
                    0,
                    Some(&mut actual_stream),
                    Some(&mut stream_flags),
                    Some(&mut timestamp),
                    Some(&mut sample_opt),
                )
                .with_context(|| {
                    format!(
                        "SourceReader::ReadSample failed ({backend}, requested_stream={requested_stream}, video_done={video_done}, audio_done={audio_done})"
                    )
                })?;
            if stream_flags & (MF_SOURCE_READERF_ERROR.0 as u32) != 0 {
                bail!("SourceReader reported a fatal error on stream {actual_stream} ({backend})");
            }

            let is_eos = (stream_flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0;

            if let Some(sample) = sample_opt {
                if actual_stream == v_src_id && !video_done {
                    // Allow 250 µs (`2,500` hns) container timescale rounding tolerance so an exact boundary frame is never skipped:
                    if timestamp + 2_500 >= trim_start_hns {
                        if trim_range_hns.is_some() && timestamp >= trim_end_hns - 2_500 {
                            video_done = true;
                        } else {
                            let rebased_pts = (timestamp - trim_start_hns).max(0);

                            if needs_fps_decimation {
                                let due_pts = ((next_rational_v_slot as u128 * HNS_PER_SEC as u128)
                                    / (plan.fps as u128))
                                    as i64;
                                if rebased_pts + half_src_frame_hns >= due_pts {
                                    let slot_now = (((rebased_pts + half_src_frame_hns) as u128
                                        * (plan.fps as u128))
                                        / (HNS_PER_SEC as u128))
                                        as u64;
                                    let chosen_slot = slot_now.max(next_rational_v_slot);
                                    let raw_pts = ((chosen_slot as u128 * HNS_PER_SEC as u128)
                                        / (plan.fps as u128))
                                        as i64;
                                    let scheduled_pts = last_written_v_pts
                                        .map_or(raw_pts, |prev| raw_pts.max(prev + 1));
                                    next_rational_v_slot = chosen_slot + 1;
                                    last_written_v_pts = Some(scheduled_pts);

                                    sample.SetSampleTime(scheduled_pts)?;
                                    sample.SetSampleDuration(target_frame_dur_hns)?;
                                    writer.WriteSample(out_v_stream, &sample).with_context(
                                        || {
                                            format!(
                                                "SinkWriter::WriteSample video failed at {timestamp} hns ({backend})"
                                            )
                                        },
                                    )?;
                                }
                            } else {
                                let scheduled_pts = last_written_v_pts
                                    .map_or(rebased_pts, |prev| rebased_pts.max(prev + 1));
                                last_written_v_pts = Some(scheduled_pts);
                                sample.SetSampleTime(scheduled_pts)?;
                                if trim_range_hns.is_some() {
                                    let rem = (trim_end_hns - timestamp).max(1);
                                    let dur = sample
                                        .GetSampleDuration()
                                        .unwrap_or(target_frame_dur_hns)
                                        .max(1)
                                        .min(rem);
                                    sample.SetSampleDuration(dur)?;
                                }
                                writer.WriteSample(out_v_stream, &sample).with_context(|| {
                                    format!(
                                        "SinkWriter::WriteSample video failed at {timestamp} hns ({backend})"
                                    )
                                })?;
                            }
                        }
                    }
                } else if Some(actual_stream) == src_audio_idx
                    && !audio_done
                    && let Some(out_a) = out_a_stream
                {
                    if trim_range_hns.is_some() {
                        if timestamp >= trim_end_hns {
                            audio_done = true;
                        } else {
                            let clipped = slice_pcm_sample_to_range(
                                &sample,
                                timestamp,
                                trim_start_hns,
                                trim_end_hns,
                                decoded_sr,
                                decoded_ch,
                            )
                            .context("Trimming decoded PCM failed")?;
                            if let Some((clipped_sample, rebased_a_pts, reached_trim_end)) = clipped
                            {
                                let scheduled_a_pts = last_written_a_pts
                                    .map_or(rebased_a_pts, |prev| rebased_a_pts.max(prev));
                                last_written_a_pts = Some(scheduled_a_pts);
                                clipped_sample.SetSampleTime(scheduled_a_pts)?;
                                writer.WriteSample(out_a, &clipped_sample).with_context(|| {
                                    format!(
                                        "SinkWriter::WriteSample audio failed at {timestamp} hns ({backend})"
                                    )
                                })?;
                                if reached_trim_end {
                                    audio_done = true;
                                }
                            }
                        }
                    } else {
                        let raw_a_pts = timestamp.max(0);
                        let scheduled_a_pts =
                            last_written_a_pts.map_or(raw_a_pts, |prev| raw_a_pts.max(prev));
                        last_written_a_pts = Some(scheduled_a_pts);
                        sample.SetSampleTime(scheduled_a_pts)?;
                        writer.WriteSample(out_a, &sample).with_context(|| {
                            format!(
                                "SinkWriter::WriteSample audio failed at {timestamp} hns ({backend})"
                            )
                        })?;
                    }
                }
            }

            if is_eos {
                if actual_stream == v_src_id || requested_stream == v_src_id {
                    video_done = true;
                }
                if Some(actual_stream) == src_audio_idx
                    || Some(requested_stream) == src_audio_idx
                    || requested_stream == MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32
                {
                    audio_done = true;
                }
            }
        }

        let _ = hns_to_frames(0); // link check
        writer
            .Finalize()
            .with_context(|| format!("SinkWriter::Finalize failed ({backend})"))?;
        Ok(TranscodePlanDecision::Ready(plan))
    }
}

/// Thorough Media Foundation MP4 validator:
/// - Verifies `file_bytes > 0`, readable container, resolution, rational FPS, and monotonic PTS.
/// - Decodes initial video frames AND seeks near the tail (when `duration > 2.0 s`) to certify the tail decodes cleanly.
/// - Decodes PCM audio packets when an audio track is present to verify non-empty audio playback.
pub fn probe_mp4_file(path: &Path) -> Result<Mp4ProbeInfo> {
    let meta = fs::metadata(path)
        .with_context(|| format!("MP4 file does not exist: {}", path.display()))?;
    let file_bytes = meta.len();
    if file_bytes == 0 {
        bail!("MP4 file is 0 bytes: {}", path.display());
    }

    unsafe {
        let url = HSTRING::from(path.as_os_str());
        let reader: IMFSourceReader = MFCreateSourceReaderFromURL(&url, None)
            .with_context(|| format!("IMFSourceReader could not open {}", path.display()))?;

        let duration_hns = query_reader_duration_hns(&reader).unwrap_or(0);
        let duration_secs = (duration_hns as f64) / (HNS_PER_SEC as f64);

        let v_mt = reader
            .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
            .context("MP4 has no valid video stream")?;
        let (width, height) = unpack_u32_pair(v_mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0));
        let (fps_num, fps_den) = unpack_u32_pair(
            v_mt.GetUINT64(&MF_MT_FRAME_RATE)
                .unwrap_or(pack_u32_pair(60, 1)),
        );

        let has_audio = reader
            .GetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32)
            .is_ok();

        let nv12_mt: IMFMediaType = MFCreateMediaType()?;
        nv12_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        nv12_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        reader.SetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, None, &nv12_mt)?;

        let mut decoded_video_frames = 0usize;
        let mut prev_v_pts: Option<i64> = None;
        let mut monotonic_timestamps = true;

        // 1. Decode head frames:
        for _ in 0..20 {
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample_opt: Option<IMFSample> = None;
            reader.ReadSample(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                0,
                None,
                Some(&mut flags),
                Some(&mut ts),
                Some(&mut sample_opt),
            )?;
            if sample_opt.is_some() {
                if let Some(prev) = prev_v_pts
                    && ts < prev
                {
                    monotonic_timestamps = false;
                }
                prev_v_pts = Some(ts);
                decoded_video_frames += 1;
                if decoded_video_frames >= 8 {
                    break;
                }
            }
            if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
                break;
            }
        }

        if decoded_video_frames == 0 {
            bail!("MP4 video stream yielded 0 decodable head frames");
        }

        // 2. Decode audio packets if audio stream exists:
        let mut decoded_audio_packets = 0usize;
        if has_audio {
            let pcm_mt: IMFMediaType = MFCreateMediaType()?;
            pcm_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            pcm_mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            if reader
                .SetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, None, &pcm_mt)
                .is_ok()
            {
                for _ in 0..15 {
                    let mut flags = 0u32;
                    let mut sample_opt: Option<IMFSample> = None;
                    reader.ReadSample(
                        MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                        0,
                        None,
                        Some(&mut flags),
                        None,
                        Some(&mut sample_opt),
                    )?;
                    if sample_opt.is_some() {
                        decoded_audio_packets += 1;
                        if decoded_audio_packets >= 3 {
                            break;
                        }
                    }
                    if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
                        break;
                    }
                }
            }
        }

        // 3. Seek near tail (last 0.75s) on clips > 2.5s to verify tail GOPs & moov index are decodable:
        if duration_hns > 25_000_000 {
            let tail_seek = (duration_hns - 7_500_000).max(0);
            let mut pos_var = PROPVARIANT::default();
            (*pos_var.Anonymous.Anonymous).vt = VT_I8;
            (*pos_var.Anonymous.Anonymous).Anonymous.hVal = tail_seek;
            if reader.SetCurrentPosition(&GUID::zeroed(), &pos_var).is_ok() {
                let mut tail_frames = 0usize;
                let mut tail_prev_pts: Option<i64> = None;
                for _ in 0..30 {
                    let mut flags = 0u32;
                    let mut ts = 0i64;
                    let mut sample_opt: Option<IMFSample> = None;
                    reader.ReadSample(
                        MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                        0,
                        None,
                        Some(&mut flags),
                        Some(&mut ts),
                        Some(&mut sample_opt),
                    )?;
                    if sample_opt.is_some() {
                        if let Some(prev) = tail_prev_pts
                            && ts < prev
                        {
                            monotonic_timestamps = false;
                        }
                        tail_prev_pts = Some(ts);
                        tail_frames += 1;
                        decoded_video_frames += 1;
                        if tail_frames >= 4 {
                            break;
                        }
                    }
                    if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
                        break;
                    }
                }
                if tail_frames == 0 {
                    bail!("MP4 tail seek yielded 0 decodable video frames");
                }
            }
        }

        if !monotonic_timestamps {
            bail!("MP4 probe detected non-monotonic presentation timestamps");
        }

        Ok(Mp4ProbeInfo {
            bt709_limited: crate::color::has_bt709_tags(&v_mt),
            file_bytes,
            duration_secs,
            width,
            height,
            fps_num,
            fps_den,
            has_audio,
            decoded_video_frames,
            decoded_audio_packets,
            monotonic_timestamps,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_target_bitrate_math_20s_30s_45s_60s_and_infeasible_cuts() {
        for &dur in &[15.0_f64, 20.0, 30.0, 45.0, 60.0] {
            let plan = calculate_discord_transcode_plan(2560, 1440, 60, dur).unwrap();
            let total_bps = (plan.video_bitrate_bps + plan.audio_bitrate_bps) as f64;
            let estimated_bytes = ((total_bps * dur) / 8.0) * 1.03;
            assert!(
                (estimated_bytes as u64) < DISCORD_MAX_BYTES,
                "Duration {dur}s plan {plan:?} estimated {estimated_bytes} >= {DISCORD_MAX_BYTES}"
            );
            assert_eq!(plan.width % 2, 0);
            assert_eq!(plan.height % 2, 0);
        }

        // 20s default Quick Discord cut -> 3.392 Mb/s video -> 1080p60:
        let p20 = calculate_discord_transcode_plan(2560, 1440, 60, 20.0).unwrap();
        assert_eq!(p20.video_bitrate_bps, 3_392_000);
        assert_eq!(p20.audio_bitrate_bps, 128_000);
        assert_eq!((p20.width, p20.height, p20.fps), (1920, 1080, 60));

        // 30s cut -> 2.218 Mb/s video (>= 2 Mb/s) -> 720p60:
        let p30 = calculate_discord_transcode_plan(2560, 1440, 60, 30.0).unwrap();
        assert_eq!(p30.video_bitrate_bps, 2_218_666);
        assert_eq!((p30.width, p30.height, p30.fps), (1280, 720, 60));

        // 45s cut -> 1.436 Mb/s video (< 2 Mb/s) -> 720p30 (updated Phase 1 tier!):
        let p45 = calculate_discord_transcode_plan(1920, 1080, 60, 45.0).unwrap();
        assert_eq!(p45.audio_bitrate_bps, 128_000);
        assert_eq!((p45.width, p45.height, p45.fps), (1280, 720, 30));
        assert_eq!(p45.video_bitrate_bps, 1_436_444);

        // 60s cut -> 1.077 Mb/s video + 96 kb/s audio -> 720p30:
        let p60 = calculate_discord_transcode_plan(1920, 1080, 60, 60.0).unwrap();
        assert_eq!(p60.audio_bitrate_bps, 96_000);
        assert_eq!((p60.width, p60.height, p60.fps), (1280, 720, 30));
        assert_eq!(p60.video_bitrate_bps, 1_077_333);

        // Infeasible 180s and 300s cuts must return NeedsTrim(60) instead of clamping bitrate upward!
        assert_eq!(
            plan_discord_transcode(2560, 1440, 60, 1, 180 * HNS_PER_SEC, true).unwrap(),
            TranscodePlanDecision::NeedsTrim { max_seconds: 60 }
        );
        assert_eq!(
            plan_discord_transcode(2560, 1440, 60, 1, 300 * HNS_PER_SEC, true).unwrap(),
            TranscodePlanDecision::NeedsTrim { max_seconds: 60 }
        );
    }

    #[test]
    fn test_strict_file_size_boundary_checks() {
        assert!(!is_valid_discord_file_size(0));
        assert!(is_valid_discord_file_size(9_499_999));
        assert!(!is_valid_discord_file_size(9_500_000));
        assert!(!is_valid_discord_file_size(9_500_001));
    }
}
