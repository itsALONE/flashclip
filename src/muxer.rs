use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaType, IMFSample, IMFSinkWriter, MFAudioFormat_AAC,
    MFCreateAttributes, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateSinkWriterFromURL, MFMediaType_Audio, MFMediaType_Video, MFNominalRange_16_235,
    MFSampleExtension_CleanPoint, MFVideoFormat_H264, MFVideoInterlace_Progressive,
    MFVideoPrimaries_BT709, MFVideoTransFunc_709, MFVideoTransferMatrix_BT709,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_MT_TRANSFER_FUNCTION, MF_MT_USER_DATA, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES,
    MF_MT_YUV_MATRIX, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
};
use windows_core::HSTRING;

use crate::encoder::{inspect_h264_annex_b, pack_u32_pair};
use crate::ring_buffer::{AudioCodecConfig, EncodedPacket, ReplaySnapshot, VideoCodecConfig};

fn create_h264_passthrough_type(cfg: &VideoCodecConfig, fallback_seq_hdr: &[u8]) -> Result<IMFMediaType> {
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
        let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
        let _ = mt.SetUINT32(
            &MF_MT_VIDEO_NOMINAL_RANGE,
            MFNominalRange_16_235.0 as u32,
        );

        let hdr = if !cfg.sequence_header.is_empty() {
            cfg.sequence_header.as_slice()
        } else {
            fallback_seq_hdr
        };
        if !hdr.is_empty() {
            mt.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, hdr)?;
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

/// Progressive oldest-first iterator over a snapshot's video blocks + tail that drops each
/// `Arc<SealedGopSegment>` immediately once exhausted, freeing RAM pins while `IMFSinkWriter` writes!
struct StreamingVideoCursor {
    base_pts_hns: i64,
    end_pts_hns: i64,
    blocks: VecDeque<std::sync::Arc<crate::ring_buffer::SealedGopSegment>>,
    tail: VecDeque<crate::ring_buffer::LeasedPacket>,
    cur_block_pkts: VecDeque<EncodedPacket>,
}

impl StreamingVideoCursor {
    fn new(
        base_pts_hns: i64,
        end_pts_hns: i64,
        blocks: VecDeque<std::sync::Arc<crate::ring_buffer::SealedGopSegment>>,
        tail: Vec<crate::ring_buffer::LeasedPacket>,
    ) -> Self {
        let mut s = Self {
            base_pts_hns,
            end_pts_hns,
            blocks,
            tail: VecDeque::from(tail),
            cur_block_pkts: VecDeque::new(),
        };
        s.refill();
        s
    }

    fn normalize(&self, pkt: &EncodedPacket) -> EncodedPacket {
        let norm_pts = (pkt.pts_hns - self.base_pts_hns).max(0);
        let max_dur = (self.end_pts_hns - pkt.pts_hns).max(1);
        EncodedPacket {
            data: std::sync::Arc::clone(&pkt.data),
            pts_hns: norm_pts,
            duration_hns: pkt.duration_hns.min(max_dur).max(1),
            is_keyframe: pkt.is_keyframe,
        }
    }

    fn refill(&mut self) {
        while self.cur_block_pkts.is_empty() {
            if let Some(block) = self.blocks.pop_front() {
                for lp in &block.packets {
                    if lp.pkt.pts_hns >= self.base_pts_hns && lp.pkt.pts_hns < self.end_pts_hns {
                        self.cur_block_pkts.push_back(self.normalize(&lp.pkt));
                    }
                }
                // `block` drops right here at end of scope, releasing its ChargeLease if already evicted from ring!
            } else if let Some(lp) = self.tail.pop_front() {
                if lp.pkt.pts_hns >= self.base_pts_hns && lp.pkt.pts_hns < self.end_pts_hns {
                    self.cur_block_pkts.push_back(self.normalize(&lp.pkt));
                }
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<&EncodedPacket> {
        self.cur_block_pkts.front()
    }

    fn next(&mut self) -> Option<EncodedPacket> {
        let item = self.cur_block_pkts.pop_front();
        if self.cur_block_pkts.is_empty() {
            self.refill();
        }
        item
    }
}

/// Progressive oldest-first iterator over whole AAC packets strictly inside `[base_pts_hns, end_pts_hns]`.
struct StreamingAudioCursor {
    base_pts_hns: i64,
    end_pts_hns: i64,
    blocks: VecDeque<std::sync::Arc<crate::ring_buffer::SealedAudioBlock>>,
    tail: VecDeque<crate::ring_buffer::LeasedPacket>,
    cur_block_pkts: VecDeque<EncodedPacket>,
}

impl StreamingAudioCursor {
    fn new(
        base_pts_hns: i64,
        end_pts_hns: i64,
        blocks: VecDeque<std::sync::Arc<crate::ring_buffer::SealedAudioBlock>>,
        tail: Vec<crate::ring_buffer::LeasedPacket>,
    ) -> Self {
        let mut s = Self {
            base_pts_hns,
            end_pts_hns,
            blocks,
            tail: VecDeque::from(tail),
            cur_block_pkts: VecDeque::new(),
        };
        s.refill();
        s
    }

    fn try_normalize(&self, pkt: &EncodedPacket) -> Option<EncodedPacket> {
        if pkt.pts_hns >= self.base_pts_hns && pkt.end_pts_hns() <= self.end_pts_hns {
            Some(EncodedPacket {
                data: std::sync::Arc::clone(&pkt.data),
                pts_hns: pkt.pts_hns - self.base_pts_hns,
                duration_hns: pkt.duration_hns.max(1),
                is_keyframe: true,
            })
        } else {
            None
        }
    }

    fn refill(&mut self) {
        while self.cur_block_pkts.is_empty() {
            if let Some(block) = self.blocks.pop_front() {
                for lp in &block.packets {
                    if let Some(norm) = self.try_normalize(&lp.pkt) {
                        self.cur_block_pkts.push_back(norm);
                    }
                }
            } else if let Some(lp) = self.tail.pop_front() {
                if let Some(norm) = self.try_normalize(&lp.pkt) {
                    self.cur_block_pkts.push_back(norm);
                }
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<&EncodedPacket> {
        self.cur_block_pkts.front()
    }

    fn next(&mut self) -> Option<EncodedPacket> {
        let item = self.cur_block_pkts.pop_front();
        if self.cur_block_pkts.is_empty() {
            self.refill();
        }
        item
    }
}

/// Streams a `ReplaySnapshot` by value to `output_path` via `IMFSinkWriter`, progressively dropping
/// sealed RAM blocks oldest-first and honoring cooperative cancellation between `WriteSample` calls.
/// Never pre-deletes an existing final output file (callers pass a unique `*.partial.mp4` path).
pub fn mux_snapshot_streaming_to_mp4(
    snapshot: ReplaySnapshot,
    output_path: &Path,
    cancel_flag: Option<&AtomicBool>,
) -> Result<()> {
    if output_path.exists() {
        bail!(
            "Refusing to overwrite existing destination file during mux: {}",
            output_path.display()
        );
    }

    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed creating clip directory {}", parent.display()))?;
    }

    let ReplaySnapshot {
        video_config,
        audio_config,
        base_pts_hns,
        selection_end_pts_hns,
        video_blocks,
        video_tail,
        audio_blocks,
        audio_tail,
        ..
    } = snapshot;

    let mut v_cursor = StreamingVideoCursor::new(
        base_pts_hns,
        selection_end_pts_hns,
        video_blocks,
        video_tail,
    );

    let first_v = v_cursor
        .peek()
        .ok_or_else(|| anyhow!("Cannot mux empty video snapshot"))?;
    if !first_v.is_keyframe {
        bail!("Refusing to mux snapshot that does not start on an IDR keyframe");
    }

    let fallback_seq_hdr = if video_config.sequence_header.is_empty() {
        inspect_h264_annex_b(&first_v.data).1.unwrap_or_default()
    } else {
        Vec::new()
    };

    let mut a_cursor = if audio_config.is_some() {
        Some(StreamingAudioCursor::new(
            base_pts_hns,
            selection_end_pts_hns,
            audio_blocks,
            audio_tail,
        ))
    } else {
        drop(audio_blocks);
        drop(audio_tail);
        None
    };

    unsafe {
        let mut attrs_opt: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs_opt, 2)?;
        let attrs = attrs_opt.context("MFCreateAttributes returned null")?;
        attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;

        let url = HSTRING::from(output_path.as_os_str());
        let writer: IMFSinkWriter = MFCreateSinkWriterFromURL(&url, None, &attrs)
            .with_context(|| format!("MFCreateSinkWriterFromURL failed for {}", output_path.display()))?;

        let video_mt = create_h264_passthrough_type(&video_config, &fallback_seq_hdr)?;
        let video_stream_idx = writer
            .AddStream(&video_mt)
            .context("IMFSinkWriter::AddStream(H264) failed")?;
        writer
            .SetInputMediaType(video_stream_idx, &video_mt, None)
            .context("IMFSinkWriter::SetInputMediaType(H264 passthrough) failed")?;

        let audio_stream_idx = if let (Some(a_cfg), Some(ac)) = (&audio_config, &a_cursor)
            && ac.peek().is_some()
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
            a_cursor = None;
            None
        };

        writer
            .BeginWriting()
            .context("IMFSinkWriter::BeginWriting failed")?;

        let mut written_video = 0usize;
        loop {
            if cancel_flag.is_some_and(|c| c.load(Ordering::Acquire)) {
                drop(writer);
                let _ = fs::remove_file(output_path);
                bail!("Mux cancelled cooperatively");
            }

            let next_v_pts = v_cursor.peek().map(|p| p.pts_hns);
            let next_a_pts = a_cursor.as_ref().and_then(|c| c.peek().map(|p| p.pts_hns));

            let write_video = match (next_v_pts, next_a_pts) {
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (Some(vp), Some(ap)) => vp <= ap,
                (None, None) => break,
            };

            if write_video {
                if let Some(pkt) = v_cursor.next() {
                    let sample = packet_to_mf_sample(&pkt)?;
                    writer
                        .WriteSample(video_stream_idx, &sample)
                        .context("IMFSinkWriter::WriteSample(video) failed")?;
                    written_video += 1;
                }
            } else if let (Some(a_idx), Some(ac)) = (audio_stream_idx, a_cursor.as_mut())
                && let Some(pkt) = ac.next()
            {
                let sample = packet_to_mf_sample(&pkt)?;
                writer
                    .WriteSample(a_idx, &sample)
                    .context("IMFSinkWriter::WriteSample(audio) failed")?;
            }
        }

        if written_video == 0 {
            drop(writer);
            let _ = fs::remove_file(output_path);
            bail!("Snapshot contained 0 writeable video packets");
        }

        writer
            .Finalize()
            .context("IMFSinkWriter::Finalize failed")?;
    }

    Ok(())
}

/// Convenience wrapper for callers holding `&ReplaySnapshot`.
pub fn mux_snapshot_to_mp4(snapshot: &ReplaySnapshot, output_path: &Path) -> Result<()> {
    mux_snapshot_streaming_to_mp4(snapshot.clone(), output_path, None)
}
