use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use windows::Win32::Foundation::VARIANT_TRUE;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate, IMFAttributes, IMFDXGIDeviceManager,
    IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform,
    METransformHaveOutput, METransformNeedInput, MFAudioFormat_AAC, MFAudioFormat_PCM,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Audio, MFMediaType_Video, MFSampleExtension_CleanPoint,
    MFSTARTUP_FULL, MFStartup, MFT_CATEGORY_AUDIO_ENCODER, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MF_MT_USER_DATA, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive, eAVEncH264VProfile_Main,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};
use windows_core::{GUID, IUnknown, Interface, PWSTR};

use crate::audio::{TARGET_BITS_PER_SAMPLE, TARGET_CHANNELS, TARGET_SAMPLE_RATE};
use crate::capture::CapturedNv12Frame;
use crate::ring_buffer::{AudioCodecConfig, EncodedPacket, HNS_PER_SEC, VideoCodecConfig};

#[inline]
pub fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

pub fn init_media_foundation() -> Result<()> {
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup failed")?;
    }
    Ok(())
}

pub fn create_dxgi_device_manager(device: &ID3D11Device) -> Result<IMFDXGIDeviceManager> {
    unsafe {
        let mut reset_token: u32 = 0;
        let mut mgr_opt: Option<IMFDXGIDeviceManager> = None;
        MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr_opt)
            .context("MFCreateDXGIDeviceManager failed")?;
        let mgr = mgr_opt.context("MFCreateDXGIDeviceManager returned null")?;
        mgr.ResetDevice(device, reset_token)
            .context("IMFDXGIDeviceManager::ResetDevice failed")?;
        Ok(mgr)
    }
}

fn set_codec_u32(codec_api: &ICodecAPI, guid: &GUID, val: u32) {
    unsafe {
        let mut var = VARIANT::default();
        {
            let inner = &mut *var.Anonymous.Anonymous;
            inner.vt = VT_UI4;
            inner.Anonymous.ulVal = val;
        }
        let _ = codec_api.SetValue(guid, &var);
    }
}

fn set_codec_bool(codec_api: &ICodecAPI, guid: &GUID, val: bool) {
    unsafe {
        let mut var = VARIANT::default();
        {
            let inner = &mut *var.Anonymous.Anonymous;
            inner.vt = VT_BOOL;
            inner.Anonymous.boolVal = if val {
                VARIANT_TRUE
            } else {
                windows::Win32::Foundation::VARIANT_FALSE
            };
        }
        let _ = codec_api.SetValue(guid, &var);
    }
}

fn read_attribute_blob(attrs: &IMFAttributes, key: &GUID) -> Vec<u8> {
    unsafe {
        let Ok(size) = attrs.GetBlobSize(key) else {
            return Vec::new();
        };
        if size == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u8; size as usize];
        if attrs.GetBlob(key, &mut buf, None).is_ok() {
            buf
        } else {
            Vec::new()
        }
    }
}

fn get_activate_friendly_name(activate: &IMFActivate) -> String {
    unsafe {
        let mut pwstr = PWSTR::null();
        let mut len = 0u32;
        if activate
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pwstr, &mut len)
            .is_ok()
            && !pwstr.is_null()
        {
            let slice = std::slice::from_raw_parts(pwstr.0, len as usize);
            let name = String::from_utf16_lossy(slice);
            CoTaskMemFree(Some(pwstr.0.cast()));
            return name;
        }
        "Media Foundation H.264 MFT".to_string()
    }
}

/// Scans an H.264 Annex-B bitstream packet for IDR keyframes (NAL type 5) and extracts SPS/PPS (NAL 7 & 8).
pub fn inspect_h264_annex_b(data: &[u8]) -> (bool, Option<Vec<u8>>) {
    let mut is_idr = false;
    let mut sps_range: Option<(usize, usize)> = None;
    let mut pps_range: Option<(usize, usize)> = None;

    let mut nal_starts: Vec<(usize, usize)> = Vec::new(); // (start_code_idx, nal_header_idx)
    let mut i = 0usize;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                nal_starts.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 4 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                nal_starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    for idx in 0..nal_starts.len() {
        let (sc_start, hdr_idx) = nal_starts[idx];
        if hdr_idx >= data.len() {
            continue;
        }
        let nal_end = if idx + 1 < nal_starts.len() {
            nal_starts[idx + 1].0
        } else {
            data.len()
        };
        let nal_type = data[hdr_idx] & 0x1F;
        match nal_type {
            5 => is_idr = true,
            7 => sps_range = Some((sc_start, nal_end)),
            8 => pps_range = Some((sc_start, nal_end)),
            _ => {}
        }
    }

    let seq_hdr = if let (Some((s0, s1)), Some((p0, p1))) = (sps_range, pps_range) {
        let mut hdr = Vec::with_capacity((s1 - s0) + (p1 - p0));
        hdr.extend_from_slice(&data[s0..s1]);
        hdr.extend_from_slice(&data[p0..p1]);
        Some(hdr)
    } else {
        None
    };

    (is_idr, seq_hdr)
}

/// Real-time Media Foundation H.264 encoder supporting both Asynchronous Hardware MFTs (NVIDIA NVENC)
/// and Synchronous MFT fallback.
pub struct HardwareH264Encoder {
    mft: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    _dxgi_manager: Option<IMFDXGIDeviceManager>,
    is_async: bool,
    uses_d3d_surfaces: bool,
    provides_output_samples: bool,
    output_sample_size: u32,
    in_stream_id: u32,
    out_stream_id: u32,
    need_input_credits: usize,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    frame_duration_hns: i64,
    encoder_name: String,
    is_hardware: bool,
    sequence_header: Vec<u8>,
}

impl HardwareH264Encoder {
    pub fn new(
        d3d_device: Option<&ID3D11Device>,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
    ) -> Result<Self> {
        let dxgi_mgr = d3d_device.and_then(|dev| create_dxgi_device_manager(dev).ok());

        // 1. Prefer GPU hardware H.264 encoder MFT (NVIDIA NVENC / AMD AMF / Intel QSV) with D3D11 surfaces.
        if let Some(ref mgr) = dxgi_mgr
            && let Ok(enc) = Self::try_init_category(
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(mgr.clone()),
                true,
                width,
                height,
                fps,
                bitrate_bps,
            )
        {
            log::info!(
                "Initialized Hardware GPU H.264 MFT (zero-copy D3D11): {}",
                enc.encoder_name
            );
            return Ok(enc);
        }

        // 2. Try Hardware H.264 MFT without D3D manager (CPU NV12 input -> GPU hardware encode).
        if let Ok(enc) = Self::try_init_category(
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            true,
            width,
            height,
            fps,
            bitrate_bps,
        ) {
            log::info!(
                "Initialized Hardware H.264 MFT (system memory input): {}",
                enc.encoder_name
            );
            return Ok(enc);
        }

        // 3. Clean fallback: system Media Foundation H.264 Encoder MFT (sync/async).
        let enc = Self::try_init_category(
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            false,
            width,
            height,
            fps,
            bitrate_bps,
        )
        .context("Failed initializing any Media Foundation H.264 encoder MFT")?;
        log::info!("Initialized Fallback MF H.264 MFT: {}", enc.encoder_name);
        Ok(enc)
    }

    fn try_init_category(
        flags: MFT_ENUM_FLAG,
        dxgi_mgr: Option<IMFDXGIDeviceManager>,
        is_hardware: bool,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
    ) -> Result<Self> {
        unsafe {
            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_NV12,
            };
            let out_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };

            let mut activates_ptr: *mut Option<IMFActivate> = ptr::null_mut();
            let mut count: u32 = 0;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                Some(&in_info),
                Some(&out_info),
                &mut activates_ptr,
                &mut count,
            )
            .context("MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER) failed")?;

            if count == 0 || activates_ptr.is_null() {
                return Err(anyhow!("No matching H.264 MFT encoders found"));
            }

            let activates_slice = std::slice::from_raw_parts(activates_ptr, count as usize);
            let mut last_err = anyhow!("Failed activating any enumerated H.264 MFT");

            let mut chosen: Option<Self> = None;
            for act_opt in activates_slice {
                let Some(activate) = act_opt else { continue };
                if chosen.is_some() {
                    continue;
                }
                let friendly_name = get_activate_friendly_name(activate);
                match Self::configure_single_mft(
                    activate,
                    friendly_name,
                    dxgi_mgr.clone(),
                    is_hardware,
                    width,
                    height,
                    fps,
                    bitrate_bps,
                ) {
                    Ok(enc) => chosen = Some(enc),
                    Err(e) => {
                        last_err = e;
                    }
                }
            }

            // Drop all COM pointers inside the CoTaskMem array before freeing the array block.
            for i in 0..(count as usize) {
                ptr::drop_in_place(activates_ptr.add(i));
            }
            CoTaskMemFree(Some(activates_ptr.cast()));

            chosen.ok_or(last_err)
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn configure_single_mft(
        activate: &IMFActivate,
        encoder_name: String,
        dxgi_mgr: Option<IMFDXGIDeviceManager>,
        is_hardware: bool,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
    ) -> Result<Self> {
        unsafe {
            let mft: IMFTransform = activate
                .ActivateObject()
                .context("IMFActivate::ActivateObject<IMFTransform> failed")?;

            let mut is_async = false;
            if let Ok(attrs) = mft.GetAttributes()
                && attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0
            {
                attrs
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                    .context("Failed unlocking MF_TRANSFORM_ASYNC MFT")?;
                is_async = true;
            }

            let mut uses_d3d_surfaces = false;
            if let Some(ref mgr) = dxgi_mgr {
                let unk: IUnknown = mgr.cast()?;
                if mft
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, unk.as_raw() as usize)
                    .is_ok()
                {
                    uses_d3d_surfaces = true;
                }
            }

            let mut in_ids = [0u32; 1];
            let mut out_ids = [0u32; 1];
            if mft.GetStreamIDs(&mut in_ids, &mut out_ids).is_err() {
                in_ids[0] = 0;
                out_ids[0] = 0;
            }
            let in_stream_id = in_ids[0];
            let out_stream_id = out_ids[0];

            // Configure low-latency 1-second IDR GOPs & CBR bitrate via ICodecAPI before media types.
            if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
                set_codec_bool(&codec_api, &CODECAPI_AVLowLatencyMode, true);
                set_codec_u32(&codec_api, &CODECAPI_AVEncMPVGOPSize, fps.max(15));
                // eAVEncCommonRateControlMode_CBR = 0
                set_codec_u32(&codec_api, &CODECAPI_AVEncCommonRateControlMode, 0);
                set_codec_u32(&codec_api, &CODECAPI_AVEncCommonMeanBitRate, bitrate_bps);
            }

            // 1. Set H.264 Output Media Type first (required by H.264 MFTs).
            let out_mt: IMFMediaType = MFCreateMediaType()?;
            out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            out_mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
            out_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
            out_mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))?;
            out_mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
            out_mt.SetUINT32(
                &MF_MT_INTERLACE_MODE,
                MFVideoInterlace_Progressive.0 as u32,
            )?;
            out_mt.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;

            mft.SetOutputType(out_stream_id, &out_mt, 0)
                .context("IMFTransform::SetOutputType(H264) failed")?;

            // 2. Set NV12 Input Media Type (matching MFT's advertised NV12 input if available).
            let mut input_set = false;
            for idx in 0..32 {
                let Ok(avail_in) = mft.GetInputAvailableType(in_stream_id, idx) else {
                    break;
                };
                if avail_in.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                    let _ = avail_in.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height));
                    let _ = avail_in.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1));
                    let _ = avail_in.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1));
                    let _ = avail_in.SetUINT32(
                        &MF_MT_INTERLACE_MODE,
                        MFVideoInterlace_Progressive.0 as u32,
                    );
                    if mft.SetInputType(in_stream_id, &avail_in, 0).is_ok() {
                        input_set = true;
                        break;
                    }
                }
            }

            if !input_set {
                let in_mt: IMFMediaType = MFCreateMediaType()?;
                in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                in_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                in_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
                in_mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))?;
                in_mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
                in_mt.SetUINT32(
                    &MF_MT_INTERLACE_MODE,
                    MFVideoInterlace_Progressive.0 as u32,
                )?;
                mft.SetInputType(in_stream_id, &in_mt, 0)
                    .context("IMFTransform::SetInputType(NV12) failed")?;
            }

            // Re-apply GOP size & low latency after media type lock-in (some drivers reset defaults during SetOutputType).
            if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
                set_codec_bool(&codec_api, &CODECAPI_AVLowLatencyMode, true);
                set_codec_u32(&codec_api, &CODECAPI_AVEncMPVGOPSize, fps.max(15));
            }

            let out_stream_info = mft
                .GetOutputStreamInfo(out_stream_id)
                .unwrap_or_default();
            let provides_output_samples = is_async
                || (out_stream_info.dwFlags
                    & ((MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32))
                    != 0;
            let output_sample_size = out_stream_info.cbSize.max(256 * 1024);

            let sequence_header = mft
                .GetOutputCurrentType(out_stream_id)
                .ok()
                .and_then(|mt| mt.cast::<IMFAttributes>().ok())
                .map(|attrs| read_attribute_blob(&attrs, &MF_MT_MPEG_SEQUENCE_HEADER))
                .unwrap_or_default();

            let event_gen = if is_async {
                Some(
                    mft.cast::<IMFMediaEventGenerator>()
                        .context("Async MFT missing IMFMediaEventGenerator")?,
                )
            } else {
                None
            };

            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .context("MFT_MESSAGE_NOTIFY_BEGIN_STREAMING failed")?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .context("MFT_MESSAGE_NOTIFY_START_OF_STREAM failed")?;

            let frame_duration_hns = (HNS_PER_SEC / (fps.max(1) as i64)).max(1);

            Ok(Self {
                mft,
                event_gen,
                _dxgi_manager: if uses_d3d_surfaces { dxgi_mgr } else { None },
                is_async,
                uses_d3d_surfaces,
                provides_output_samples,
                output_sample_size,
                in_stream_id,
                out_stream_id,
                need_input_credits: 0,
                width,
                height,
                fps,
                bitrate_bps,
                frame_duration_hns,
                encoder_name,
                is_hardware,
                sequence_header,
            })
        }
    }

    pub fn encoder_name(&self) -> &str {
        &self.encoder_name
    }

    pub fn is_hardware(&self) -> bool {
        self.is_hardware
    }

    pub fn video_codec_config(&self) -> VideoCodecConfig {
        VideoCodecConfig {
            width: self.width,
            height: self.height,
            fps_num: self.fps,
            fps_den: 1,
            bitrate_bps: self.bitrate_bps,
            sequence_header: self.sequence_header.clone(),
        }
    }

    pub fn sequence_header(&self) -> &[u8] {
        &self.sequence_header
    }

    /// Encodes a single NV12 frame at `pts_hns` and drains any ready H.264 packets without blocking.
    pub fn encode_frame(
        &mut self,
        frame: CapturedNv12Frame,
        pts_hns: i64,
    ) -> Result<Vec<EncodedPacket>> {
        let mut packets = Vec::new();

        if self.is_async {
            self.poll_async_events(&mut packets)?;
            if self.need_input_credits == 0 {
                // Async hardware encoder queue temporarily full; skip pushing this frame rather than stalling capture.
                return Ok(packets);
            }
            let sample = self.build_input_sample(frame, pts_hns)?;
            unsafe {
                if self.mft.ProcessInput(self.in_stream_id, &sample, 0).is_ok() {
                    self.need_input_credits -= 1;
                }
            }
            self.poll_async_events(&mut packets)?;
        } else {
            let sample = self.build_input_sample(frame, pts_hns)?;
            unsafe {
                self.mft
                    .ProcessInput(self.in_stream_id, &sample, 0)
                    .context("Sync H.264 MFT ProcessInput failed")?;
            }
            self.drain_sync_outputs(&mut packets)?;
        }

        Ok(packets)
    }

    /// Requests the MFT to flush/drain any remaining in-flight frames (useful during clean shutdown/tests).
    pub fn drain(&mut self) -> Result<Vec<EncodedPacket>> {
        let mut packets = Vec::new();
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        if self.is_async {
            for _ in 0..20 {
                let before = packets.len();
                self.poll_async_events(&mut packets)?;
                if packets.len() == before {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
        } else {
            self.drain_sync_outputs(&mut packets)?;
        }
        Ok(packets)
    }

    fn build_input_sample(&self, frame: CapturedNv12Frame, pts_hns: i64) -> Result<IMFSample> {
        unsafe {
            let sample: IMFSample = MFCreateSample()?;
            let buffer: IMFMediaBuffer = match frame {
                CapturedNv12Frame::GpuTexture(tex) if self.uses_d3d_surfaces => {
                    MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &tex, 0, false)
                        .context("MFCreateDXGISurfaceBuffer failed")?
                }
                CapturedNv12Frame::GpuTexture(_tex) => {
                    // Fallback software encoder when GPU converter produced a texture:
                    // (Normally when uses_d3d_surfaces is false on WARP, cpu buffer or black/readback is used;
                    // allocate an empty NV12 frame only if unreachable without context, or read via DXGI surface lock!)
                    let dxgi_buf =
                        MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &_tex, 0, false)?;
                    dxgi_buf
                }
                CapturedNv12Frame::CpuBuffer(bytes) => {
                    let mem_buf = MFCreateMemoryBuffer(bytes.len() as u32)?;
                    let mut dst_ptr: *mut u8 = ptr::null_mut();
                    mem_buf.Lock(&mut dst_ptr, None, None)?;
                    ptr::copy_nonoverlapping(bytes.as_ptr(), dst_ptr, bytes.len());
                    mem_buf.Unlock()?;
                    mem_buf.SetCurrentLength(bytes.len() as u32)?;
                    mem_buf
                }
            };

            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts_hns)?;
            sample.SetSampleDuration(self.frame_duration_hns)?;
            Ok(sample)
        }
    }

    fn poll_async_events(&mut self, out_packets: &mut Vec<EncodedPacket>) -> Result<()> {
        let Some(event_gen) = self.event_gen.clone() else {
            return Ok(());
        };

        unsafe {
            loop {
                match event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(event) => {
                        let ev_type = event.GetType().unwrap_or(0);
                        if ev_type == METransformNeedInput.0 as u32 {
                            self.need_input_credits += 1;
                        } else if ev_type == METransformHaveOutput.0 as u32 {
                            self.pull_one_output_sample(out_packets)?;
                        }
                    }
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(_) => break,
                }
            }
        }
        Ok(())
    }

    fn drain_sync_outputs(&mut self, out_packets: &mut Vec<EncodedPacket>) -> Result<()> {
        while self.pull_one_output_sample(out_packets)? {}
        Ok(())
    }

    /// Calls `ProcessOutput` once. Returns `Ok(true)` if an output or stream change occurred,
    /// or `Ok(false)` when `MF_E_TRANSFORM_NEED_MORE_INPUT`.
    fn pull_one_output_sample(&mut self, out_packets: &mut Vec<EncodedPacket>) -> Result<bool> {
        unsafe {
            let prealloc_sample = if self.provides_output_samples {
                None
            } else {
                let s = MFCreateSample()?;
                let b = MFCreateMemoryBuffer(self.output_sample_size)?;
                s.AddBuffer(&b)?;
                Some(s)
            };

            let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.out_stream_id,
                pSample: ManuallyDrop::new(prealloc_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let res = self.mft.ProcessOutput(0, &mut out_buf, &mut status);

            let sample_opt = ManuallyDrop::take(&mut out_buf[0].pSample);
            let _events_opt = ManuallyDrop::take(&mut out_buf[0].pEvents);

            match res {
                Ok(()) => {
                    if let Some(sample) = sample_opt
                        && let Some(pkt) = self.extract_h264_packet(&sample)?
                    {
                        out_packets.push(pkt);
                    }
                    Ok(true)
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(false),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.refresh_output_stream_type();
                    // Note: for async MFTs, MF_E_TRANSFORM_STREAM_CHANGE consumes the METransformHaveOutput event.
                    Ok(!self.is_async)
                }
                Err(e) => Err(anyhow!("H.264 ProcessOutput failed: {e}")),
            }
        }
    }

    fn refresh_output_stream_type(&mut self) {
        unsafe {
            if let Ok(new_mt) = self.mft.GetOutputAvailableType(self.out_stream_id, 0) {
                let _ = self.mft.SetOutputType(self.out_stream_id, &new_mt, 0);
            }
            if let Ok(cur_mt) = self.mft.GetOutputCurrentType(self.out_stream_id)
                && let Ok(attrs) = cur_mt.cast::<IMFAttributes>()
            {
                let blob = read_attribute_blob(&attrs, &MF_MT_MPEG_SEQUENCE_HEADER);
                if !blob.is_empty() {
                    self.sequence_header = blob;
                }
            }
        }
    }

    fn extract_h264_packet(&mut self, sample: &IMFSample) -> Result<Option<EncodedPacket>> {
        unsafe {
            let contig = sample.ConvertToContiguousBuffer()?;
            let mut ptr_data: *mut u8 = ptr::null_mut();
            let mut cur_len: u32 = 0;
            contig.Lock(&mut ptr_data, None, Some(&mut cur_len))?;

            if cur_len == 0 || ptr_data.is_null() {
                let _ = contig.Unlock();
                return Ok(None);
            }

            let slice = std::slice::from_raw_parts(ptr_data, cur_len as usize);
            let (annex_b_idr, annex_b_seq_hdr) = inspect_h264_annex_b(slice);
            let data: Arc<[u8]> = Arc::from(slice);
            contig.Unlock()?;

            if let Some(hdr) = annex_b_seq_hdr
                && (self.sequence_header.is_empty() || hdr.len() >= self.sequence_header.len())
            {
                self.sequence_header = hdr;
            } else if self.sequence_header.is_empty() {
                self.refresh_output_stream_type();
            }

            let mf_clean_point = sample
                .GetUINT32(&MFSampleExtension_CleanPoint)
                .unwrap_or(0)
                != 0;
            let is_keyframe = mf_clean_point || annex_b_idr;

            let pts_hns = sample.GetSampleTime().unwrap_or(0);
            let duration_hns = sample
                .GetSampleDuration()
                .unwrap_or(self.frame_duration_hns)
                .max(1);

            Ok(Some(EncodedPacket {
                data,
                pts_hns,
                duration_hns,
                is_keyframe,
            }))
        }
    }
}

/// Real-time Media Foundation AAC audio encoder (48 kHz, 2-channel, 16-bit PCM -> Raw AAC).
pub struct AudioAacEncoder {
    mft: IMFTransform,
    in_stream_id: u32,
    out_stream_id: u32,
    provides_output_samples: bool,
    output_sample_size: u32,
    codec_config: AudioCodecConfig,
    next_pts_hns: i64,
}

impl AudioAacEncoder {
    pub fn new(bitrate_bps: u32) -> Result<Self> {
        unsafe {
            let avg_bytes_per_sec = match bitrate_bps {
                0..=112_000 => 12_000,       // 96 kbps
                112_001..=144_000 => 16_000, // 128 kbps
                144_001..=176_000 => 20_000, // 160 kbps
                _ => 24_000,                 // 192 kbps
            };

            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Audio,
                guidSubtype: MFAudioFormat_PCM,
            };
            let out_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Audio,
                guidSubtype: MFAudioFormat_AAC,
            };

            let mut activates_ptr: *mut Option<IMFActivate> = ptr::null_mut();
            let mut count: u32 = 0;
            MFTEnumEx(
                MFT_CATEGORY_AUDIO_ENCODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&in_info),
                Some(&out_info),
                &mut activates_ptr,
                &mut count,
            )
            .context("MFTEnumEx(MFT_CATEGORY_AUDIO_ENCODER) failed")?;

            if count == 0 || activates_ptr.is_null() {
                return Err(anyhow!("No Media Foundation AAC encoder MFT found"));
            }

            let activates_slice = std::slice::from_raw_parts(activates_ptr, count as usize);
            let mft: IMFTransform = activates_slice[0]
                .as_ref()
                .context("Null IMFActivate for AAC")?
                .ActivateObject()
                .context("Failed activating AAC MFT")?;

            for i in 0..(count as usize) {
                ptr::drop_in_place(activates_ptr.add(i));
            }
            CoTaskMemFree(Some(activates_ptr.cast()));

            let mut in_ids = [0u32; 1];
            let mut out_ids = [0u32; 1];
            if mft.GetStreamIDs(&mut in_ids, &mut out_ids).is_err() {
                in_ids[0] = 0;
                out_ids[0] = 0;
            }
            let in_stream_id = in_ids[0];
            let out_stream_id = out_ids[0];

            let pcm_block_align = (TARGET_CHANNELS * (TARGET_BITS_PER_SAMPLE / 8)) as u32;
            let in_mt: IMFMediaType = MFCreateMediaType()?;
            in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            in_mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            in_mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, TARGET_SAMPLE_RATE)?;
            in_mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, TARGET_CHANNELS as u32)?;
            in_mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, TARGET_BITS_PER_SAMPLE as u32)?;
            in_mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, pcm_block_align)?;
            in_mt.SetUINT32(
                &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                TARGET_SAMPLE_RATE * pcm_block_align,
            )?;

            mft.SetInputType(in_stream_id, &in_mt, 0)
                .context("AAC MFT SetInputType(PCM) failed")?;

            let out_mt: IMFMediaType = MFCreateMediaType()?;
            out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            out_mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            out_mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, TARGET_SAMPLE_RATE)?;
            out_mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, TARGET_CHANNELS as u32)?;
            out_mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, TARGET_BITS_PER_SAMPLE as u32)?;
            out_mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes_per_sec)?;
            out_mt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?; // Raw AAC frames for MP4 container

            mft.SetOutputType(out_stream_id, &out_mt, 0)
                .context("AAC MFT SetOutputType(AAC) failed")?;

            let cur_out = mft
                .GetOutputCurrentType(out_stream_id)
                .context("AAC GetOutputCurrentType failed")?;
            let out_attrs: IMFAttributes = cur_out.cast()?;
            let user_data = read_attribute_blob(&out_attrs, &MF_MT_USER_DATA);
            let block_align = cur_out.GetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT).unwrap_or(1);

            let out_info_flags = mft.GetOutputStreamInfo(out_stream_id).unwrap_or_default();
            let provides_output_samples = (out_info_flags.dwFlags
                & ((MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32))
                != 0;
            let output_sample_size = out_info_flags.cbSize.max(8192);

            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            let codec_config = AudioCodecConfig {
                sample_rate: TARGET_SAMPLE_RATE,
                channels: TARGET_CHANNELS as u32,
                bits_per_sample: TARGET_BITS_PER_SAMPLE as u32,
                avg_bytes_per_sec,
                block_align,
                user_data,
            };

            Ok(Self {
                mft,
                in_stream_id,
                out_stream_id,
                provides_output_samples,
                output_sample_size,
                codec_config,
                next_pts_hns: 0,
            })
        }
    }

    pub fn audio_codec_config(&self) -> AudioCodecConfig {
        self.codec_config.clone()
    }

    /// Feeds interleaved 48 kHz stereo i16 PCM frames and drains ready AAC packets.
    /// `anchor_pts_hns` gently keeps the audio clock aligned with the master capture wall-clock if drifted.
    pub fn encode_pcm(
        &mut self,
        samples_i16: &[i16],
        anchor_pts_hns: i64,
    ) -> Result<Vec<EncodedPacket>> {
        if samples_i16.is_empty() {
            return Ok(Vec::new());
        }

        let frames = samples_i16.len() / (TARGET_CHANNELS as usize);
        if frames == 0 {
            return Ok(Vec::new());
        }

        // Re-anchor if audio clock drifted > 150 ms from master wall-clock (e.g., after pause/resume).
        if (self.next_pts_hns - anchor_pts_hns).abs() > 1_500_000 {
            self.next_pts_hns = anchor_pts_hns;
        }

        let duration_hns = ((frames as i64) * HNS_PER_SEC) / (TARGET_SAMPLE_RATE as i64);
        let sample_pts = self.next_pts_hns;
        self.next_pts_hns += duration_hns.max(1);

        unsafe {
            let byte_len = std::mem::size_of_val(samples_i16);
            let mem_buf = MFCreateMemoryBuffer(byte_len as u32)?;
            let mut dst_ptr: *mut u8 = ptr::null_mut();
            mem_buf.Lock(&mut dst_ptr, None, None)?;
            ptr::copy_nonoverlapping(samples_i16.as_ptr() as *const u8, dst_ptr, byte_len);
            mem_buf.Unlock()?;
            mem_buf.SetCurrentLength(byte_len as u32)?;

            let sample = MFCreateSample()?;
            sample.AddBuffer(&mem_buf)?;
            sample.SetSampleTime(sample_pts)?;
            sample.SetSampleDuration(duration_hns.max(1))?;

            self.mft.ProcessInput(self.in_stream_id, &sample, 0)?;

            let mut packets = Vec::new();
            loop {
                let prealloc = if self.provides_output_samples {
                    None
                } else {
                    let s = MFCreateSample()?;
                    let b = MFCreateMemoryBuffer(self.output_sample_size)?;
                    s.AddBuffer(&b)?;
                    Some(s)
                };

                let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: self.out_stream_id,
                    pSample: ManuallyDrop::new(prealloc),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let res = self.mft.ProcessOutput(0, &mut out_buf, &mut status);

                let out_sample = ManuallyDrop::take(&mut out_buf[0].pSample);
                let _events = ManuallyDrop::take(&mut out_buf[0].pEvents);

                match res {
                    Ok(()) => {
                        if let Some(s) = out_sample {
                            let contig = s.ConvertToContiguousBuffer()?;
                            let mut ptr_data: *mut u8 = ptr::null_mut();
                            let mut cur_len: u32 = 0;
                            contig.Lock(&mut ptr_data, None, Some(&mut cur_len))?;
                            if cur_len > 0 && !ptr_data.is_null() {
                                let slice = std::slice::from_raw_parts(ptr_data, cur_len as usize);
                                let data: Arc<[u8]> = Arc::from(slice);
                                contig.Unlock()?;
                                let pts = s.GetSampleTime().unwrap_or(sample_pts);
                                // 1024 AAC samples @ 48 kHz = 213,333 hns
                                let dur = s.GetSampleDuration().unwrap_or(213_333).max(1);
                                packets.push(EncodedPacket {
                                    data,
                                    pts_hns: pts,
                                    duration_hns: dur,
                                    is_keyframe: true,
                                });
                            } else {
                                let _ = contig.Unlock();
                            }
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) => return Err(anyhow!("AAC ProcessOutput failed: {e}")),
                }
            }

            Ok(packets)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_inspect_h264_annex_b_idr_and_sps_pps_extraction() {
        // Construct Annex-B packet: SPS (NAL 7) + PPS (NAL 8) + IDR slice (NAL 5)
        let mut bitstream = Vec::new();
        let sps = [0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, 0xAC];
        let pps = [0x00, 0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C, 0x80];
        let idr = [0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xA0];
        bitstream.extend_from_slice(&sps);
        bitstream.extend_from_slice(&pps);
        bitstream.extend_from_slice(&idr);

        let (is_idr, seq_hdr) = inspect_h264_annex_b(&bitstream);
        assert!(is_idr);
        let hdr = seq_hdr.expect("SPS+PPS sequence header should be extracted");
        let mut expected_hdr = Vec::new();
        expected_hdr.extend_from_slice(&sps);
        expected_hdr.extend_from_slice(&pps);
        assert_eq!(hdr, expected_hdr);

        // Non-IDR P-frame slice (NAL 1):
        let p_frame = [0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x22, 0x11];
        let (is_p_idr, p_hdr) = inspect_h264_annex_b(&p_frame);
        assert!(!is_p_idr);
        assert!(p_hdr.is_none());
    }
}
