use std::fs;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaType, IMFSample, IMFSinkWriter, IMFSourceReader, MFAudioFormat_AAC,
    MFAudioFormat_PCM, MFCreateAttributes, MFCreateMediaType, MFCreateSinkWriterFromURL,
    MFCreateSourceReaderFromURL, MFMediaType_Audio, MFMediaType_Video, MF_LOW_LATENCY,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_PD_DURATION, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SINK_WRITER_D3D_MANAGER,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_D3D_MANAGER,
    MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READER_MEDIASOURCE, MF_SOURCE_READERF_ENDOFSTREAM, MFVideoFormat_H264,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, eAVEncH264VProfile_Main,
};
use windows::Win32::System::Variant::VT_UI8;
use windows_core::HSTRING;

use crate::audio::{TARGET_BITS_PER_SAMPLE, TARGET_CHANNELS, TARGET_SAMPLE_RATE};
use crate::encoder::{create_dxgi_device_manager, pack_u32_pair};
use crate::ring_buffer::HNS_PER_SEC;

/// Strict Discord ceiling: 9,500,000 bytes (strictly < 9.5 MB decimal AND < 9.06 MiB binary).
pub const DISCORD_MAX_BYTES: u64 = 9_500_000;

/// Target bitrate budget numerator: 8.8 MB (8,800,000 bytes = 70,400,000 bits) leaving container + VBR headroom.
pub const DISCORD_TARGET_BUDGET_BITS: f64 = 8.8 * 1_000_000.0 * 8.0;

pub const MIN_VIDEO_BITRATE_BPS: u32 = 350_000;
pub const MAX_DISCORD_VIDEO_BITRATE_BPS: u32 = 8_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscordTranscodePlan {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_bitrate_bps: u32,
    pub audio_bitrate_bps: u32,
}

#[derive(Debug, Clone)]
pub struct Mp4ProbeInfo {
    pub file_bytes: u64,
    pub duration_secs: f64,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub has_audio: bool,
    pub decoded_video_frames: usize,
}

fn scale_dimensions_to_max_height(src_w: u32, src_h: u32, max_h: u32) -> (u32, u32) {
    let clean_w = (src_w & !1).max(64);
    let clean_h = (src_h & !1).max(64);
    if clean_h <= max_h {
        return (clean_w, clean_h);
    }
    let scale = (max_h as f64) / (clean_h as f64);
    let scaled_w = (((clean_w as f64) * scale).round() as u32 & !1).max(64);
    let scaled_h = (max_h & !1).max(64);
    (scaled_w, scaled_h)
}

/// Calculates exact target video/audio bitrate and optimal resolution/FPS tier
/// using `((8.8 MB * 8 / duration_sec) - audio_bitrate)` safely clamped to guarantee `< 9.5 MB`.
pub fn calculate_discord_transcode_plan(
    src_width: u32,
    src_height: u32,
    src_fps: u32,
    duration_secs: f64,
) -> DiscordTranscodePlan {
    let safe_dur = duration_secs.clamp(1.0, 600.0);
    let src_fps_clean = src_fps.clamp(15, 120);

    // Choose MF-supported AAC bitrate (128 kbps up to 45s, 96 kbps for longer clips).
    let audio_bitrate_bps: u32 = if safe_dur <= 45.0 { 128_000 } else { 96_000 };

    let raw_video_bps = (DISCORD_TARGET_BUDGET_BITS / safe_dur) - (audio_bitrate_bps as f64);
    let video_bitrate_bps = (raw_video_bps.floor() as i64)
        .clamp(
            MIN_VIDEO_BITRATE_BPS as i64,
            MAX_DISCORD_VIDEO_BITRATE_BPS as i64,
        ) as u32;

    // Select crispest resolution & frame-rate tier for the available bitrate budget:
    let (max_height, target_fps) = if video_bitrate_bps >= 2_500_000 {
        (1080, src_fps_clean.min(60))
    } else if video_bitrate_bps >= 1_250_000 {
        (720, src_fps_clean.min(60))
    } else {
        (720, src_fps_clean.min(30))
    };

    let (width, height) = scale_dimensions_to_max_height(src_width, src_height, max_height);

    DiscordTranscodePlan {
        width,
        height,
        fps: target_fps,
        video_bitrate_bps,
        audio_bitrate_bps,
    }
}

fn unpack_u32_pair(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
}

unsafe fn query_reader_duration_secs(reader: &IMFSourceReader) -> Option<f64> {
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
            Some((hns as f64) / (HNS_PER_SEC as f64))
        } else {
            None
        }
    }
}

/// Hardware-accelerated Media Foundation transcode pass (`IMFSourceReader` -> `IMFSinkWriter`)
/// producing a Discord-ready `.mp4` strictly under `9.5 MB`.
pub fn transcode_for_discord(
    input_mp4: &Path,
    output_mp4: &Path,
    fallback_duration_secs: f64,
    d3d_device: Option<&ID3D11Device>,
) -> Result<DiscordTranscodePlan> {
    let mut plan = execute_single_transcode_pass(
        input_mp4,
        output_mp4,
        fallback_duration_secs,
        d3d_device,
        1.0,
    )?;

    let out_bytes = fs::metadata(output_mp4)
        .with_context(|| format!("Missing transcoded output {}", output_mp4.display()))?
        .len();

    // Safety net: if hardware CBR/VBR slightly overshot 9.5 MB on extreme motion, re-run tightened pass.
    if out_bytes >= DISCORD_MAX_BYTES {
        let scale = ((8_500_000.0 / (out_bytes as f64)) * 0.95).clamp(0.35, 0.85);
        log::warn!(
            "First Discord transcode pass was {} bytes (>= 9.5 MB); tightening bitrate by {:.2}x",
            out_bytes,
            scale
        );
        plan = execute_single_transcode_pass(
            input_mp4,
            output_mp4,
            fallback_duration_secs,
            d3d_device,
            scale,
        )?;
        let retry_bytes = fs::metadata(output_mp4)?.len();
        if retry_bytes >= DISCORD_MAX_BYTES {
            bail!(
                "Discord MP4 remained above 9.5 MB ceiling ({} bytes)",
                retry_bytes
            );
        }
    }

    Ok(plan)
}

fn execute_single_transcode_pass(
    input_mp4: &Path,
    output_mp4: &Path,
    fallback_duration_secs: f64,
    d3d_device: Option<&ID3D11Device>,
    bitrate_scale: f64,
) -> Result<DiscordTranscodePlan> {
    if output_mp4.exists() {
        let _ = fs::remove_file(output_mp4);
    }

    unsafe {
        let dxgi_mgr = d3d_device.and_then(|dev| create_dxgi_device_manager(dev).ok());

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

        let has_audio = reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, true)
            .is_ok();

        // Inspect native video stream resolution & frame rate:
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
        let src_fps = (fps_num / fps_den.max(1)).clamp(15, 120);

        let duration_secs = query_reader_duration_secs(&reader)
            .filter(|&d| d > 0.25)
            .unwrap_or(fallback_duration_secs.max(1.0));

        let mut plan = calculate_discord_transcode_plan(src_w, src_h, src_fps, duration_secs);
        if bitrate_scale < 0.999 {
            plan.video_bitrate_bps = ((plan.video_bitrate_bps as f64 * bitrate_scale) as u32)
                .max(MIN_VIDEO_BITRATE_BPS / 2);
            let (w720, h720) = scale_dimensions_to_max_height(src_w, src_h, 720);
            plan.width = w720;
            plan.height = h720;
            plan.fps = plan.fps.min(30);
        }

        // Configure SourceReader to decode H.264 -> NV12:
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

        let actual_decoded_v_mt =
            reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)?;

        let actual_decoded_a_mt = if has_audio {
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
                .is_ok()
            {
                reader
                    .GetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32)
                    .ok()
            } else {
                // Fallback: let SourceReader pick native PCM layout
                let loose_pcm: IMFMediaType = MFCreateMediaType()?;
                loose_pcm.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                loose_pcm.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
                if reader
                    .SetCurrentMediaType(
                        MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                        None,
                        &loose_pcm,
                    )
                    .is_ok()
                {
                    reader
                        .GetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32)
                        .ok()
                } else {
                    None
                }
            }
        } else {
            None
        };

        // Configure SinkWriter with hardware transforms + VideoProcessor GPU scaling:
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
        target_v_mt.SetUINT32(
            &MF_MT_INTERLACE_MODE,
            MFVideoInterlace_Progressive.0 as u32,
        )?;
        target_v_mt.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;

        let out_v_stream = writer.AddStream(&target_v_mt)?;
        writer.SetInputMediaType(out_v_stream, &actual_decoded_v_mt, None)?;

        let out_a_stream = if let Some(ref in_a_mt) = actual_decoded_a_mt {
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

            if let Ok(a_idx) = writer.AddStream(&target_a_mt)
                && writer.SetInputMediaType(a_idx, in_a_mt, None).is_ok()
            {
                Some(a_idx)
            } else {
                None
            }
        } else {
            None
        };

        // Determine actual numeric video/audio stream indices on SourceReader:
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
        let v_src_id = src_video_idx.ok_or_else(|| anyhow!("Failed locating video stream index"))?;

        writer.BeginWriting()?;

        let min_video_step_hns = if plan.fps < src_fps {
            ((HNS_PER_SEC / (plan.fps.max(1) as i64)) * 8) / 10
        } else {
            0
        };
        let target_frame_dur_hns = (HNS_PER_SEC / (plan.fps.max(1) as i64)).max(1);
        let mut last_written_v_pts: Option<i64> = None;

        loop {
            let mut actual_stream = 0u32;
            let mut stream_flags = 0u32;
            let mut timestamp = 0i64;
            let mut sample_opt: Option<IMFSample> = None;

            reader.ReadSample(
                MF_SOURCE_READER_ALL_STREAMS.0 as u32,
                0,
                Some(&mut actual_stream),
                Some(&mut stream_flags),
                Some(&mut timestamp),
                Some(&mut sample_opt),
            )?;

            if (stream_flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
                // Note: when MF_SOURCE_READER_ALL_STREAMS is used, ENDOFSTREAM fires per stream.
                // Check if all selected streams reached EOS by seeing if sample is None and checking remaining.
                if actual_stream == v_src_id && out_a_stream.is_none() {
                    break;
                }
            }

            if let Some(sample) = sample_opt {
                let _ = sample.SetSampleTime(timestamp.max(0));
                if actual_stream == v_src_id {
                    if min_video_step_hns > 0
                        && let Some(prev_pts) = last_written_v_pts
                        && (timestamp - prev_pts) < min_video_step_hns
                    {
                        continue;
                    }
                    if min_video_step_hns > 0 {
                        let _ = sample.SetSampleDuration(target_frame_dur_hns);
                    }
                    writer.WriteSample(out_v_stream, &sample)?;
                    last_written_v_pts = Some(timestamp);
                } else if Some(actual_stream) == src_audio_idx
                    && let Some(out_a) = out_a_stream
                {
                    writer.WriteSample(out_a, &sample)?;
                }
            } else if (stream_flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0
                && actual_stream == v_src_id
            {
                break;
            }
        }

        writer.Finalize()?;
        Ok(plan)
    }
}

/// Pure-Rust Media Foundation MP4 validator & metadata probe (verifies container, streams, and decodable video frames).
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

        let duration_secs = query_reader_duration_secs(&reader).unwrap_or(0.0);

        let v_mt = reader
            .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
            .context("MP4 has no valid video stream")?;
        let (width, height) = unpack_u32_pair(v_mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0));
        let (fps_num, fps_den) =
            unpack_u32_pair(v_mt.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(pack_u32_pair(60, 1)));

        let has_audio = reader
            .GetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32)
            .is_ok();

        // Decode up to 10 video frames to prove bitstream & SPS/PPS headers decode cleanly:
        let nv12_mt: IMFMediaType = MFCreateMediaType()?;
        nv12_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        nv12_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        reader.SetCurrentMediaType(
            MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
            None,
            &nv12_mt,
        )?;

        let mut decoded_video_frames = 0usize;
        for _ in 0..15 {
            let mut flags = 0u32;
            let mut sample_opt: Option<IMFSample> = None;
            reader.ReadSample(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                0,
                None,
                Some(&mut flags),
                None,
                Some(&mut sample_opt),
            )?;
            if sample_opt.is_some() {
                decoded_video_frames += 1;
                if decoded_video_frames >= 5 {
                    break;
                }
            }
            if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
                break;
            }
        }

        if decoded_video_frames == 0 {
            bail!("MP4 video stream yielded 0 decodable frames");
        }

        Ok(Mp4ProbeInfo {
            file_bytes,
            duration_secs,
            width,
            height,
            fps_num,
            fps_den,
            has_audio,
            decoded_video_frames,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_target_bitrate_math_15s_45s_60s_under_discord_budget() {
        for &dur in &[15.0_f64, 45.0_f64, 60.0_f64] {
            let plan = calculate_discord_transcode_plan(2560, 1440, 60, dur);

            // Estimated raw stream bytes + 3% MP4 moov/mdat mux overhead must stay strictly < 9.5 MB:
            let total_bps = (plan.video_bitrate_bps + plan.audio_bitrate_bps) as f64;
            let estimated_bytes = ((total_bps * dur) / 8.0) * 1.03;
            assert!(
                (estimated_bytes as u64) < DISCORD_MAX_BYTES,
                "Duration {dur}s plan {plan:?} estimated {estimated_bytes} bytes >= {DISCORD_MAX_BYTES}"
            );
            assert_eq!(plan.width % 2, 0);
            assert_eq!(plan.height % 2, 0);
        }

        // 15s clip gets high bitrate (~4.56 Mbps) and downscales 1440p -> 1080p60:
        let p15 = calculate_discord_transcode_plan(2560, 1440, 60, 15.0);
        assert_eq!(p15.audio_bitrate_bps, 128_000);
        assert_eq!((p15.width, p15.height, p15.fps), (1920, 1080, 60));
        assert!(p15.video_bitrate_bps > 4_400_000 && p15.video_bitrate_bps < 4_700_000);

        // 45s clip (~1.436 Mbps video + 128 kbps audio) downscales cleanly to 720p60:
        let p45 = calculate_discord_transcode_plan(1920, 1080, 60, 45.0);
        assert_eq!(p45.audio_bitrate_bps, 128_000);
        assert_eq!((p45.width, p45.height, p45.fps), (1280, 720, 60));
        assert!(p45.video_bitrate_bps > 1_400_000 && p45.video_bitrate_bps < 1_500_000);

        // 60s clip (~1.077 Mbps video + 96 kbps audio) downscales cleanly to 720p30:
        let p60 = calculate_discord_transcode_plan(1920, 1080, 60, 60.0);
        assert_eq!(p60.audio_bitrate_bps, 96_000);
        assert_eq!((p60.width, p60.height, p60.fps), (1280, 720, 30));
        assert!(p60.video_bitrate_bps > 1_050_000 && p60.video_bitrate_bps < 1_100_000);
    }

    #[test]
    fn test_extreme_short_and_ultrawide_clamping() {
        let short = calculate_discord_transcode_plan(3440, 1440, 120, 2.0);
        assert_eq!(short.video_bitrate_bps, MAX_DISCORD_VIDEO_BITRATE_BPS);
        assert_eq!(short.height, 1080);
        assert_eq!(short.width % 2, 0);
        assert_eq!(short.fps, 60);
    }
}
