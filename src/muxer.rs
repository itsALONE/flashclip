use std::fs;
use std::path::Path;
use std::ptr;

use anyhow::{Context, Result, anyhow};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaType, IMFSample, IMFSinkWriter, MFAudioFormat_AAC,
    MFCreateAttributes, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateSinkWriterFromURL, MFMediaType_Audio, MFMediaType_Video, MFSampleExtension_CleanPoint,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_MT_USER_DATA, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MFVideoFormat_H264,
    MFVideoInterlace_Progressive,
};
use windows_core::HSTRING;

use crate::encoder::pack_u32_pair;
use crate::ring_buffer::{AudioCodecConfig, EncodedPacket, ReplaySnapshot, VideoCodecConfig};

fn create_h264_passthrough_type(cfg: &VideoCodecConfig) -> Result<IMFMediaType> {
    unsafe {
        let mt: IMFMediaType = MFCreateMediaType()?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        mt.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate_bps)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(cfg.width, cfg.height))?;
        mt.SetUINT64(
            &MF_MT_FRAME_RATE,
            pack_u32_pair(cfg.fps_num.max(1), cfg.fps_den.max(1)),
        )?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
        mt.SetUINT32(
            &MF_MT_INTERLACE_MODE,
            MFVideoInterlace_Progressive.0 as u32,
        )?;
        if !cfg.sequence_header.is_empty() {
            mt.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &cfg.sequence_header)?;
        }
        Ok(mt)
    }
}

fn create_aac_passthrough_type(cfg: &AudioCodecConfig) -> Result<IMFMediaType> {
    unsafe {
        let mt: IMFMediaType = MFCreateMediaType()?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
        mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, cfg.sample_rate)?;
        mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, cfg.channels)?;
        mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, cfg.bits_per_sample)?;
        mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, cfg.avg_bytes_per_sec)?;
        mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, cfg.block_align.max(1))?;
        mt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
        if !cfg.user_data.is_empty() {
            mt.SetBlob(&MF_MT_USER_DATA, &cfg.user_data)?;
        }
        Ok(mt)
    }
}

fn packet_to_mf_sample(pkt: &EncodedPacket) -> Result<IMFSample> {
    unsafe {
        let len = pkt.data.len() as u32;
        let buf = MFCreateMemoryBuffer(len)?;
        let mut dst: *mut u8 = ptr::null_mut();
        buf.Lock(&mut dst, None, None)?;
        ptr::copy_nonoverlapping(pkt.data.as_ptr(), dst, pkt.data.len());
        buf.Unlock()?;
        buf.SetCurrentLength(len)?;

        let sample = MFCreateSample()?;
        sample.AddBuffer(&buf)?;
        sample.SetSampleTime(pkt.pts_hns)?;
        sample.SetSampleDuration(pkt.duration_hns.max(1))?;
        if pkt.is_keyframe {
            sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
        }
        Ok(sample)
    }
}

/// Muxes an in-memory GOP-aligned `ReplaySnapshot` directly to an `.mp4` container
/// using `IMFSinkWriter` in zero-transcode stream-copy mode.
pub fn mux_snapshot_to_mp4(snapshot: &ReplaySnapshot, output_path: &Path) -> Result<()> {
    if snapshot.video_packets.is_empty() {
        return Err(anyhow!("Cannot mux empty video snapshot"));
    }

    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed creating clip directory {}", parent.display()))?;
    }

    // Remove existing target file if overwriting.
    if output_path.exists() {
        let _ = fs::remove_file(output_path);
    }

    unsafe {
        let mut attrs_opt: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs_opt, 2)?;
        let attrs = attrs_opt.context("MFCreateAttributes returned null")?;
        attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;

        let url = HSTRING::from(output_path.as_os_str());
        let writer: IMFSinkWriter = MFCreateSinkWriterFromURL(&url, None, &attrs)
            .with_context(|| format!("MFCreateSinkWriterFromURL failed for {}", output_path.display()))?;

        let video_mt = create_h264_passthrough_type(&snapshot.video_config)?;
        let video_stream_idx = writer
            .AddStream(&video_mt)
            .context("IMFSinkWriter::AddStream(H264) failed")?;
        writer
            .SetInputMediaType(video_stream_idx, &video_mt, None)
            .context("IMFSinkWriter::SetInputMediaType(H264 passthrough) failed")?;

        let audio_stream_idx = if let Some(ref a_cfg) = snapshot.audio_config
            && !snapshot.audio_packets.is_empty()
        {
            let audio_mt = create_aac_passthrough_type(a_cfg)?;
            let idx = writer
                .AddStream(&audio_mt)
                .context("IMFSinkWriter::AddStream(AAC) failed")?;
            writer
                .SetInputMediaType(idx, &audio_mt, None)
                .context("IMFSinkWriter::SetInputMediaType(AAC passthrough) failed")?;
            Some(idx)
        } else {
            None
        };

        writer
            .BeginWriting()
            .context("IMFSinkWriter::BeginWriting failed")?;

        // Interleave pre-encoded H.264 & AAC packets by presentation timestamp for optimal MP4 seeking.
        let mut v_i = 0usize;
        let mut a_i = 0usize;
        let v_len = snapshot.video_packets.len();
        let a_len = if audio_stream_idx.is_some() {
            snapshot.audio_packets.len()
        } else {
            0
        };

        while v_i < v_len || a_i < a_len {
            let write_video = match (v_i < v_len, a_i < a_len) {
                (true, false) => true,
                (false, true) => false,
                (true, true) => {
                    snapshot.video_packets[v_i].pts_hns <= snapshot.audio_packets[a_i].pts_hns
                }
                (false, false) => break,
            };

            if write_video {
                let sample = packet_to_mf_sample(&snapshot.video_packets[v_i])?;
                writer
                    .WriteSample(video_stream_idx, &sample)
                    .context("IMFSinkWriter::WriteSample(video) failed")?;
                v_i += 1;
            } else if let Some(a_idx) = audio_stream_idx {
                let sample = packet_to_mf_sample(&snapshot.audio_packets[a_i])?;
                writer
                    .WriteSample(a_idx, &sample)
                    .context("IMFSinkWriter::WriteSample(audio) failed")?;
                a_i += 1;
            }
        }

        writer
            .Finalize()
            .context("IMFSinkWriter::Finalize failed")?;
    }

    Ok(())
}
