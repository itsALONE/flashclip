use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use parking_lot::Mutex;
use windows::Win32::Foundation::{LUID, VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Multithread, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFAsyncCallback, IMFAsyncCallback_Impl, IMFAsyncResult, IMFAttributes, IMFDXGIDeviceManager,
    IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFShutdown, IMFTrackedSample,
    IMFTransform, METransformHaveOutput, METransformNeedInput, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_MPEG2_LEVEL, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MF_MT_USER_DATA, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
    MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateAttributes, MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateTrackedSample, MFMediaType_Audio, MFMediaType_Video, MFSTARTUP_FULL,
    MFSampleExtension_CleanPoint, MFStartup, MFT_CATEGORY_AUDIO_ENCODER,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnum2, MFTEnumEx,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive, eAVEncH264VLevel3_1,
    eAVEncH264VLevel3_2, eAVEncH264VLevel4, eAVEncH264VLevel4_1, eAVEncH264VLevel4_2,
    eAVEncH264VLevel5, eAVEncH264VLevel5_1, eAVEncH264VLevel5_2, eAVEncH264VProfile_High,
    eAVEncH264VProfile_Main,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};
use windows_core::{GUID, IUnknown, Interface, PWSTR, Ref, implement};

use crate::audio::{TARGET_BITS_PER_SAMPLE, TARGET_CHANNELS, TARGET_SAMPLE_RATE};
use crate::capture::{CapturedNv12Frame, Nv12SlotLease};
use crate::ring_buffer::{AudioCodecConfig, EncodedPacket, HNS_PER_SEC, VideoCodecConfig};

#[inline]
pub fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

#[inline]
fn pack_luid(luid: LUID) -> u64 {
    ((luid.HighPart as u32 as u64) << 32) | (luid.LowPart as u64)
}

pub fn init_media_foundation() -> Result<()> {
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup failed")?;
    }
    Ok(())
}

/// Enables and verifies `ID3D11Multithread::SetMultithreadProtected(TRUE)` on `device`
/// before sharing it with Media Foundation (`IMFDXGIDeviceManager`, `IMFSourceReader`, `IMFSinkWriter`, or MFTs).
pub fn ensure_d3d11_multithread_protected(device: &ID3D11Device) -> Result<()> {
    unsafe {
        let mt: ID3D11Multithread = match device.cast() {
            Ok(m) => m,
            Err(_) => {
                let ctx = device
                    .GetImmediateContext()
                    .context("ID3D11Device::GetImmediateContext failed")?;
                ctx.cast()
                    .context("D3D11 device/context missing ID3D11Multithread")?
            }
        };
        let _ = mt.SetMultithreadProtected(true);
        if !mt.GetMultithreadProtected().as_bool() {
            bail!("ID3D11Multithread::GetMultithreadProtected returned false after enabling");
        }
        Ok(())
    }
}

pub fn create_dxgi_device_manager(device: &ID3D11Device) -> Result<IMFDXGIDeviceManager> {
    ensure_d3d11_multithread_protected(device)?;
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

/// RAII scope guard freeing `CoTaskMem` `IMFActivate` arrays even on early errors/panics.
struct ActivateArrayGuard {
    ptr: *mut Option<IMFActivate>,
    count: usize,
}

impl ActivateArrayGuard {
    fn as_slice(&self) -> &[Option<IMFActivate>] {
        if self.ptr.is_null() || self.count == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(self.ptr, self.count) }
        }
    }
}

impl Drop for ActivateArrayGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                for i in 0..self.count {
                    ptr::drop_in_place(self.ptr.add(i));
                }
                CoTaskMemFree(Some(self.ptr.cast()));
            }
            self.ptr = ptr::null_mut();
            self.count = 0;
        }
    }
}

/// `IMFAsyncCallback` invoked by Media Foundation when an `IMFTrackedSample`'s internal refcount
/// drops to zero inside the asynchronous NVENC MFT, releasing the `Nv12SlotLease` immediately!
#[implement(IMFAsyncCallback)]
struct TrackedSlotReleaseCallback {
    lease: Mutex<Option<Nv12SlotLease>>,
}

impl IMFAsyncCallback_Impl for TrackedSlotReleaseCallback_Impl {
    fn GetParameters(&self, _pdwflags: *mut u32, _pdwqueue: *mut u32) -> windows_core::Result<()> {
        // Return E_NOTIMPL per MSDN IMFAsyncCallback::GetParameters contract to use default behavior.
        Err(windows::Win32::Foundation::E_NOTIMPL.into())
    }

    fn Invoke(&self, _pasyncresult: Ref<IMFAsyncResult>) -> windows_core::Result<()> {
        // Drop the GPU slot lease immediately upon sample retirement!
        let _released = self.lease.lock().take();
        Ok(())
    }
}

fn set_codec_u32(codec_api: &ICodecAPI, guid: &GUID, val: u32) -> bool {
    unsafe {
        let mut var = VARIANT::default();
        {
            let inner = &mut *var.Anonymous.Anonymous;
            inner.vt = VT_UI4;
            inner.Anonymous.ulVal = val;
        }
        codec_api.SetValue(guid, &var).is_ok()
    }
}

fn set_codec_bool(codec_api: &ICodecAPI, guid: &GUID, val: bool) -> bool {
    unsafe {
        let mut var = VARIANT::default();
        {
            let inner = &mut *var.Anonymous.Anonymous;
            inner.vt = VT_BOOL;
            inner.Anonymous.boolVal = if val { VARIANT_TRUE } else { VARIANT_FALSE };
        }
        codec_api.SetValue(guid, &var).is_ok()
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

/// Computes the H.264 Annex A `MF_MT_MPEG2_LEVEL` value required for `(width, height, fps, bitrate_bps)`
/// (e.g. `Level 4.2` for `1080p60`, `Level 5.1` for `2K60` / `4K30` / `1080p120`, `Level 5.2` for `4K60` / `2K120`).
/// Returns `None` when macroblock throughput exceeds Level 5.2 (e.g. `4K @ 120 FPS` = `3,888,000` MB/s) so the
/// hardware MFT can negotiate Level 6.0+ automatically if supported by the GPU generation.
pub fn select_h264_level_for_stream(
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
) -> Option<u32> {
    let mb_w = width.max(16).div_ceil(16) as u64;
    let mb_h = height.max(16).div_ceil(16) as u64;
    let mbs_per_frame = mb_w * mb_h;
    let mbs_per_sec = mbs_per_frame * (fps.max(1) as u64);

    if mbs_per_frame <= 3_600 && mbs_per_sec <= 108_000 && bitrate_bps <= 14_000_000 {
        Some(eAVEncH264VLevel3_1.0 as u32)
    } else if mbs_per_frame <= 5_120 && mbs_per_sec <= 216_000 && bitrate_bps <= 20_000_000 {
        Some(eAVEncH264VLevel3_2.0 as u32)
    } else if mbs_per_frame <= 8_192 && mbs_per_sec <= 245_760 && bitrate_bps <= 20_000_000 {
        Some(eAVEncH264VLevel4.0 as u32)
    } else if mbs_per_frame <= 8_192 && mbs_per_sec <= 245_760 && bitrate_bps <= 50_000_000 {
        Some(eAVEncH264VLevel4_1.0 as u32)
    } else if mbs_per_frame <= 8_704 && mbs_per_sec <= 522_240 && bitrate_bps <= 50_000_000 {
        Some(eAVEncH264VLevel4_2.0 as u32)
    } else if mbs_per_frame <= 22_080 && mbs_per_sec <= 589_824 && bitrate_bps <= 135_000_000 {
        Some(eAVEncH264VLevel5.0 as u32)
    } else if mbs_per_frame <= 36_864 && mbs_per_sec <= 983_040 && bitrate_bps <= 240_000_000 {
        Some(eAVEncH264VLevel5_1.0 as u32)
    } else if mbs_per_frame <= 36_864 && mbs_per_sec <= 2_073_600 && bitrate_bps <= 240_000_000 {
        Some(eAVEncH264VLevel5_2.0 as u32)
    } else {
        None
    }
}

/// Minimum CPU fallback buffer size for synchronous H.264 MFTs that do not allocate their own output samples.
#[inline]
pub fn recommended_h264_output_buffer_bytes(width: u32, height: u32) -> u32 {
    let pixels = (width as usize).saturating_mul(height as usize);
    ((pixels * 3) / 4).clamp(256 * 1024, 4 * 1024 * 1024) as u32
}

/// Scans an H.264 Annex-B bitstream packet for IDR keyframes (NAL type 5) and extracts SPS/PPS (NAL 7 & 8).
pub fn inspect_h264_annex_b(data: &[u8]) -> (bool, Option<Vec<u8>>) {
    let mut is_idr = false;
    let mut sps_range: Option<(usize, usize)> = None;
    let mut pps_range: Option<(usize, usize)> = None;

    let mut nal_starts: Vec<(usize, usize)> = Vec::new();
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
        if nal_end <= hdr_idx {
            continue;
        }
        // Reject forbidden_zero_bit == 1 (corrupted NAL header)
        if (data[hdr_idx] & 0x80) != 0 {
            continue;
        }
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

/// Real-time adapter-matched Media Foundation H.264 encoder with `IMFTrackedSample` GPU slot leasing,
/// zero B-frame ordering enforcement, adjacent PTS duration resolution, and 1.5s IDR watchdog.
pub struct HardwareH264Encoder {
    mft: IMFTransform,
    codec_api: Option<ICodecAPI>,
    event_gen: Option<IMFMediaEventGenerator>,
    _dxgi_manager: Option<IMFDXGIDeviceManager>,
    is_async: bool,
    uses_d3d_surfaces: bool,
    provides_output_samples: bool,
    output_sample_size: u32,
    in_stream_id: u32,
    out_stream_id: u32,
    need_input_credits: usize,
    submitted: u64,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    frame_duration_hns: i64,
    encoder_name: String,
    is_hardware: bool,
    sequence_header: Vec<u8>,
    seq_header_changed: bool,
    pending_packet: Option<EncodedPacket>,
    last_output_pts_hns: Option<i64>,
    last_idr_instant: Option<Instant>,
    forced_keyframe_requests: AtomicU64,
    shut_down: bool,
}

impl HardwareH264Encoder {
    pub fn new_for_adapter(
        d3d_device: Option<&ID3D11Device>,
        adapter_luid: LUID,
        allow_software_fallback: bool,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
    ) -> Result<Self> {
        let dxgi_mgr = d3d_device.and_then(|dev| create_dxgi_device_manager(dev).ok());

        // 1. Prefer GPU hardware H.264 MFT on the EXACT capture adapter LUID via MFTEnum2 + bound DXGI manager!
        if let Some(ref mgr) = dxgi_mgr {
            if let Ok(enc) = Self::try_init_category(
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(adapter_luid),
                Some(mgr.clone()),
                true,
                width,
                height,
                fps,
                bitrate_bps,
            ) {
                log::info!(
                    "Initialized Adapter-Matched Hardware GPU H.264 MFT: {}",
                    enc.encoder_name
                );
                return Ok(enc);
            }

            // Retry hardware enumeration without LUID filter if driver did not register MFT_ENUM_ADAPTER_LUID:
            if let Ok(enc) = Self::try_init_category(
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                Some(mgr.clone()),
                true,
                width,
                height,
                fps,
                bitrate_bps,
            ) {
                log::info!("Initialized Hardware GPU H.264 MFT: {}", enc.encoder_name);
                return Ok(enc);
            }
        }

        if !allow_software_fallback && d3d_device.is_some() {
            bail!(
                "No compatible GPU hardware H.264 MFT accepted D3D11 NV12 surfaces on the capture adapter"
            );
        }

        let enc = Self::try_init_category(
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            None,
            false,
            width,
            height,
            fps,
            bitrate_bps,
        )
        .context("Failed initializing fallback Media Foundation H.264 encoder MFT")?;
        Ok(enc)
    }

    pub fn new(
        d3d_device: Option<&ID3D11Device>,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
    ) -> Result<Self> {
        Self::new_for_adapter(
            d3d_device,
            LUID::default(),
            true,
            width,
            height,
            fps,
            bitrate_bps,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn try_init_category(
        flags: MFT_ENUM_FLAG,
        adapter_luid: Option<LUID>,
        dxgi_mgr: Option<IMFDXGIDeviceManager>,
        require_d3d_binding: bool,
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

            if let Some(luid) = adapter_luid
                && (luid.LowPart != 0 || luid.HighPart != 0)
            {
                let mut enum_attrs_opt: Option<IMFAttributes> = None;
                if MFCreateAttributes(&mut enum_attrs_opt, 1).is_ok()
                    && let Some(enum_attrs) = enum_attrs_opt
                    && enum_attrs
                        .SetUINT64(&MFT_ENUM_ADAPTER_LUID, pack_luid(luid))
                        .is_ok()
                {
                    let _ = MFTEnum2(
                        MFT_CATEGORY_VIDEO_ENCODER,
                        flags,
                        Some(&in_info),
                        Some(&out_info),
                        Some(&enum_attrs),
                        &mut activates_ptr,
                        &mut count,
                    );
                }
            }

            if count == 0 || activates_ptr.is_null() {
                if adapter_luid.is_some_and(|l| l.LowPart != 0 || l.HighPart != 0) {
                    return Err(anyhow!("No adapter-LUID matched H.264 MFT enumerated"));
                }
                MFTEnumEx(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    flags,
                    Some(&in_info),
                    Some(&out_info),
                    &mut activates_ptr,
                    &mut count,
                )
                .context("MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER) failed")?;
            }

            let guard = ActivateArrayGuard {
                ptr: activates_ptr,
                count: count as usize,
            };
            if guard.as_slice().is_empty() {
                return Err(anyhow!("No matching H.264 MFT encoders found"));
            }

            let mut last_err = anyhow!("Failed activating any enumerated H.264 MFT");
            for act_opt in guard.as_slice() {
                let Some(activate) = act_opt else { continue };
                let friendly_name = get_activate_friendly_name(activate);
                match Self::configure_single_mft(
                    activate,
                    friendly_name,
                    dxgi_mgr.clone(),
                    require_d3d_binding,
                    width,
                    height,
                    fps,
                    bitrate_bps,
                ) {
                    Ok(enc) => return Ok(enc),
                    Err(e) => last_err = e,
                }
            }

            Err(last_err)
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn configure_single_mft(
        activate: &IMFActivate,
        encoder_name: String,
        dxgi_mgr: Option<IMFDXGIDeviceManager>,
        require_d3d_binding: bool,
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

            if require_d3d_binding && !uses_d3d_surfaces {
                bail!("Hardware MFT '{encoder_name}' rejected MFT_MESSAGE_SET_D3D_MANAGER");
            }

            let mut in_ids = [0u32; 1];
            let mut out_ids = [0u32; 1];
            if mft.GetStreamIDs(&mut in_ids, &mut out_ids).is_err() {
                in_ids[0] = 0;
                out_ids[0] = 0;
            }
            let in_stream_id = in_ids[0];
            let out_stream_id = out_ids[0];

            let codec_api = mft.cast::<ICodecAPI>().ok();
            if let Some(ref api) = codec_api {
                set_codec_bool(api, &CODECAPI_AVLowLatencyMode, true);
                set_codec_u32(api, &CODECAPI_AVEncMPVGOPSize, fps.max(15));
                set_codec_u32(api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
                set_codec_u32(api, &CODECAPI_AVEncCommonRateControlMode, 0);
                set_codec_u32(api, &CODECAPI_AVEncCommonMeanBitRate, bitrate_bps);
            }

            let required_level = select_h264_level_for_stream(width, height, fps, bitrate_bps);
            let prefer_high_profile =
                width >= 2560 || height >= 1440 || fps > 60 || bitrate_bps > 25_000_000;
            let profiles = if prefer_high_profile {
                [
                    eAVEncH264VProfile_High.0 as u32,
                    eAVEncH264VProfile_Main.0 as u32,
                ]
            } else {
                [
                    eAVEncH264VProfile_Main.0 as u32,
                    eAVEncH264VProfile_High.0 as u32,
                ]
            };

            // Try explicit required H.264 level first (e.g. Level 5.1 / 5.2 for 2K/4K @ 60fps & 1080p/2K @ 120fps),
            // then fall back to omitting `MF_MT_MPEG2_LEVEL` so vendor MFTs can auto-negotiate (including Level 6.x):
            let level_candidates: [Option<u32>; 2] = [required_level, None];
            let mut output_negotiated = false;
            let mut last_out_err = None;

            'negotiate: for &level_opt in &level_candidates {
                for &profile in &profiles {
                    let out_mt: IMFMediaType = MFCreateMediaType()?;
                    out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    out_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
                    out_mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
                    out_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
                    out_mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))?;
                    out_mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
                    out_mt
                        .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                    out_mt.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
                    if let Some(lvl) = level_opt {
                        out_mt.SetUINT32(&MF_MT_MPEG2_LEVEL, lvl)?;
                    }
                    crate::color::tag_bt709(&out_mt)?;

                    match mft.SetOutputType(out_stream_id, &out_mt, 0) {
                        Ok(()) => {
                            output_negotiated = true;
                            break 'negotiate;
                        }
                        Err(e) => {
                            last_out_err = Some(e);
                        }
                    }
                }
            }

            if !output_negotiated {
                let err = last_out_err
                    .map(|e| anyhow!(e))
                    .unwrap_or_else(|| anyhow!("No accepted H.264 output media type"));
                return Err(err).with_context(|| {
                    format!(
                        "IMFTransform::SetOutputType(H264 {width}x{height} @ {fps}fps, {} kbps) failed",
                        bitrate_bps / 1000
                    )
                });
            }

            let mut input_set = false;
            for idx in 0..32 {
                let Ok(avail_in) = mft.GetInputAvailableType(in_stream_id, idx) else {
                    break;
                };
                if avail_in.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                    let _ = avail_in.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height));
                    let _ = avail_in.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1));
                    let _ = avail_in.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1));
                    let _ = avail_in
                        .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
                    crate::color::tag_bt709(&avail_in)?;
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
                in_mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                crate::color::tag_bt709(&in_mt)?;
                mft.SetInputType(in_stream_id, &in_mt, 0)
                    .context("IMFTransform::SetInputType(NV12) failed")?;
            }

            if let Some(ref api) = codec_api {
                set_codec_bool(api, &CODECAPI_AVLowLatencyMode, true);
                set_codec_u32(api, &CODECAPI_AVEncMPVGOPSize, fps.max(15));
                set_codec_u32(api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
            }

            // Respect actual GetOutputStreamInfo flags rather than assuming async always provides samples!
            let out_stream_info = mft.GetOutputStreamInfo(out_stream_id).unwrap_or_default();
            let provides_output_samples = (out_stream_info.dwFlags
                & ((MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32))
                != 0;
            let output_sample_size = out_stream_info
                .cbSize
                .max(recommended_h264_output_buffer_bytes(width, height));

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
            let is_hardware = require_d3d_binding && uses_d3d_surfaces;

            Ok(Self {
                mft,
                codec_api,
                event_gen,
                _dxgi_manager: if uses_d3d_surfaces { dxgi_mgr } else { None },
                is_async,
                uses_d3d_surfaces,
                provides_output_samples,
                output_sample_size,
                in_stream_id,
                out_stream_id,
                need_input_credits: 0,
                submitted: 0,
                width,
                height,
                fps,
                bitrate_bps,
                frame_duration_hns,
                encoder_name,
                is_hardware,
                sequence_header,
                seq_header_changed: false,
                pending_packet: None,
                last_output_pts_hns: None,
                last_idr_instant: None,
                forced_keyframe_requests: AtomicU64::new(0),
                shut_down: false,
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

    pub fn take_sequence_header_changed(&mut self) -> Option<Vec<u8>> {
        if self.seq_header_changed {
            self.seq_header_changed = false;
            Some(self.sequence_header.clone())
        } else {
            None
        }
    }

    /// Requests an immediate IDR keyframe on the next input submission (used on epoch start, focus resume, or >1.5s IDR watchdog).
    pub fn request_keyframe(&self) {
        self.forced_keyframe_requests
            .fetch_add(1, Ordering::Relaxed);
        if let Some(ref api) = self.codec_api {
            set_codec_u32(api, &CODECAPI_AVEncVideoForceKeyFrame, 1);
        }
    }

    pub fn forced_keyframe_request_count(&self) -> u64 {
        self.forced_keyframe_requests.load(Ordering::Relaxed)
    }

    /// Drains ready output packets and updates async `METransformNeedInput` credits BEFORE `GpuScreenCapturer`
    /// converts a frame, so missing input credit skips GPU conversion cleanly!
    pub fn poll_ready_packets(&mut self) -> Result<Vec<EncodedPacket>> {
        let mut ready = Vec::new();
        if self.is_async {
            self.poll_async_events(&mut ready)?;
        }
        Ok(ready)
    }

    pub fn submitted(&self) -> u64 {
        self.submitted
    }

    pub fn has_input_credit(&mut self) -> bool {
        if !self.is_async {
            return true;
        }
        self.need_input_credits > 0
    }

    /// Submits an NV12 frame (wrapping GPU slots in `MFCreateTrackedSample` so the slot lease lives
    /// until NVENC finishes reading it) and harvests any immediately available H.264 packets.
    pub fn encode_frame(
        &mut self,
        frame: CapturedNv12Frame,
        pts_hns: i64,
    ) -> Result<Vec<EncodedPacket>> {
        let mut packets = Vec::new();

        // Watchdog: if > 1.5s elapsed since last IDR keyframe, request one proactively!
        if self
            .last_idr_instant
            .is_some_and(|t| t.elapsed() >= Duration::from_millis(1500))
        {
            self.request_keyframe();
        }

        if self.is_async {
            self.poll_async_events(&mut packets)?;
            if self.need_input_credits == 0 {
                // Drop `frame` immediately (releasing its Nv12SlotLease cleanly).
                return Ok(packets);
            }
            let sample = self.build_input_sample(frame, pts_hns)?;
            unsafe {
                self.mft
                    .ProcessInput(self.in_stream_id, &sample, 0)
                    .context("Async H.264 MFT ProcessInput failed")?;
            }
            self.submitted += 1;
            self.need_input_credits -= 1;
            self.poll_async_events(&mut packets)?;
        } else {
            let sample = self.build_input_sample(frame, pts_hns)?;
            unsafe {
                self.mft
                    .ProcessInput(self.in_stream_id, &sample, 0)
                    .context("Sync H.264 MFT ProcessInput failed")?;
            }
            self.submitted += 1;
            self.drain_sync_outputs(&mut packets)?;
        }

        Ok(packets)
    }

    /// Flushes the one-frame duration-resolver tail packet with nominal frame duration so snapshots include the very latest frame.
    pub fn flush_pending_tail(&mut self) -> Option<EncodedPacket> {
        self.pending_packet.take()
    }

    /// Graceful bounded drain at session stop.
    pub fn drain(&mut self) -> Result<Vec<EncodedPacket>> {
        let mut packets = Vec::new();
        unsafe {
            let _ = self
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, self.in_stream_id as usize);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        if self.is_async {
            for _ in 0..15 {
                let before = packets.len();
                self.poll_async_events(&mut packets)?;
                if packets.len() == before {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        } else {
            self.drain_sync_outputs(&mut packets)?;
        }
        if let Some(tail) = self.pending_packet.take() {
            packets.push(tail);
        }
        Ok(packets)
    }

    /// Discards any in-flight MFT queue immediately when retiring an epoch and shuts down async MFT threads.
    pub fn flush_and_shutdown(&mut self) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        self.need_input_credits = 0;
        self.pending_packet = None;
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(shutdown) = self.mft.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
        }
    }

    fn build_input_sample(&self, frame: CapturedNv12Frame, pts_hns: i64) -> Result<IMFSample> {
        unsafe {
            match frame {
                CapturedNv12Frame::GpuLeased { texture, lease } => {
                    if !self.uses_d3d_surfaces {
                        bail!(
                            "Cannot feed GPU DXGI texture to MFT without bound IMFDXGIDeviceManager"
                        );
                    }
                    let buffer: IMFMediaBuffer =
                        MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &texture, 0, false)
                            .context("MFCreateDXGISurfaceBuffer failed")?;

                    let tracked: IMFTrackedSample =
                        MFCreateTrackedSample().context("MFCreateTrackedSample failed")?;
                    let sample: IMFSample = tracked
                        .cast()
                        .context("IMFTrackedSample cast to IMFSample failed")?;

                    sample.AddBuffer(&buffer)?;
                    sample.SetSampleTime(pts_hns)?;
                    sample.SetSampleDuration(self.frame_duration_hns)?;

                    // Arm tracked callback LAST so any earlier error simply drops `lease` normally.
                    let cb: IMFAsyncCallback = TrackedSlotReleaseCallback {
                        lease: Mutex::new(Some(lease)),
                    }
                    .into();
                    tracked
                        .SetAllocator(&cb, None)
                        .context("IMFTrackedSample::SetAllocator failed")?;

                    Ok(sample)
                }
                CapturedNv12Frame::CpuBuffer(bytes) => {
                    let sample: IMFSample = MFCreateSample()?;
                    let mem_buf = MFCreateMemoryBuffer(bytes.len() as u32)?;
                    let mut dst_ptr: *mut u8 = ptr::null_mut();
                    mem_buf.Lock(&mut dst_ptr, None, None)?;
                    ptr::copy_nonoverlapping(bytes.as_ptr(), dst_ptr, bytes.len());
                    mem_buf.Unlock()?;
                    mem_buf.SetCurrentLength(bytes.len() as u32)?;
                    sample.AddBuffer(&mem_buf)?;
                    sample.SetSampleTime(pts_hns)?;
                    sample.SetSampleDuration(self.frame_duration_hns)?;
                    Ok(sample)
                }
            }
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
                        if let Ok(status) = event.GetStatus()
                            && status.is_err()
                        {
                            return Err(anyhow!(
                                "Async H.264 MFT emitted error event status: {status:?}"
                            ));
                        }
                        let ev_type = event.GetType().unwrap_or(0);
                        if ev_type == METransformNeedInput.0 as u32 {
                            self.need_input_credits += 1;
                        } else if ev_type == METransformHaveOutput.0 as u32 {
                            self.pull_one_output_sample(out_packets)?;
                        }
                    }
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(e) => return Err(anyhow!("Async H.264 MFT GetEvent failed: {e}")),
                }
            }
        }
        Ok(())
    }

    fn drain_sync_outputs(&mut self, out_packets: &mut Vec<EncodedPacket>) -> Result<()> {
        while self.pull_one_output_sample(out_packets)? {}
        Ok(())
    }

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
                        && let Some(raw_pkt) = self.extract_h264_packet(&sample)?
                    {
                        // Resolve previous frame's exact duration from adjacent PTS difference:
                        if let Some(mut prev) = self.pending_packet.take() {
                            let resolved_dur =
                                (raw_pkt.pts_hns - prev.pts_hns).clamp(1, HNS_PER_SEC);
                            prev.duration_hns = resolved_dur;
                            out_packets.push(prev);
                        }
                        self.pending_packet = Some(raw_pkt);
                    }
                    Ok(true)
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(false),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.refresh_output_stream_type();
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
                if !blob.is_empty() && blob != self.sequence_header {
                    self.sequence_header = blob;
                    self.seq_header_changed = true;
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

            // Compare SPS/PPS headers by content (accepting legitimate shorter replacement headers!).
            if let Some(hdr) = annex_b_seq_hdr {
                if hdr != self.sequence_header {
                    self.sequence_header = hdr;
                    self.seq_header_changed = true;
                }
            } else if self.sequence_header.is_empty() {
                self.refresh_output_stream_type();
            }

            let pts_hns = sample.GetSampleTime().unwrap_or(0);
            if let Some(prev_pts) = self.last_output_pts_hns
                && pts_hns < prev_pts
            {
                bail!(
                    "Unsupported B-frame PTS reordering detected ({pts_hns} < {prev_pts}); zero B-picture contract violated"
                );
            }
            self.last_output_pts_hns = Some(pts_hns);

            let mf_clean = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            // Require real Annex-B IDR (or MF CleanPoint if stream has valid sequence header already):
            let is_keyframe = annex_b_idr || (mf_clean && !self.sequence_header.is_empty());
            if is_keyframe {
                self.last_idr_instant = Some(Instant::now());
            }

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

impl Drop for HardwareH264Encoder {
    fn drop(&mut self) {
        self.flush_and_shutdown();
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
    last_out_pts_hns: Option<i64>,
    injected_runtime_error: Option<String>,
}

impl AudioAacEncoder {
    pub fn new(bitrate_bps: u32) -> Result<Self> {
        unsafe {
            let avg_bytes_per_sec = match bitrate_bps {
                0..=112_000 => 12_000,
                112_001..=144_000 => 16_000,
                144_001..=176_000 => 20_000,
                _ => 24_000,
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

            // Scope guard guarantees CoTaskMemFree runs even if ActivateObject returns Err!
            let guard = ActivateArrayGuard {
                ptr: activates_ptr,
                count: count as usize,
            };
            let activate = guard
                .as_slice()
                .first()
                .and_then(|o| o.as_ref())
                .context("No Media Foundation AAC encoder MFT found")?;

            let mft: IMFTransform = activate
                .ActivateObject()
                .context("Failed activating AAC MFT")?;
            drop(guard);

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
            out_mt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;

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
                & ((MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32))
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
                last_out_pts_hns: None,
                injected_runtime_error: None,
            })
        }
    }

    pub fn audio_codec_config(&self) -> AudioCodecConfig {
        self.codec_config.clone()
    }

    /// Injects a deterministic runtime encoding failure on the next `encode_grid_pcm` call (for fault-recovery testing).
    pub fn inject_next_encode_error(&mut self, msg: impl Into<String>) {
        self.injected_runtime_error = Some(msg.into());
    }

    /// Feeds monotonic 48 kHz stereo `i16` PCM from `AudioSampleGrid` without backward PTS jumps.
    pub fn encode_grid_pcm(
        &mut self,
        samples_i16: &[i16],
        start_pts_hns: i64,
        duration_hns: i64,
    ) -> Result<Vec<EncodedPacket>> {
        if let Some(injected) = self.injected_runtime_error.take() {
            return Err(anyhow!("{injected}"));
        }
        if samples_i16.len() < 2 {
            return Ok(Vec::new());
        }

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
            sample.SetSampleTime(start_pts_hns.max(0))?;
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

                                // 1024 frames @ 48 kHz = 213,333 hns; clamp negative encoder-delay PTS to monotonic >= 0.
                                let raw_pts = s.GetSampleTime().unwrap_or(start_pts_hns);
                                let dur = s.GetSampleDuration().unwrap_or(213_333).max(1);
                                let monotonic_pts = match self.last_out_pts_hns {
                                    Some(prev_end) => raw_pts.max(prev_end),
                                    None => raw_pts.max(0),
                                };
                                self.last_out_pts_hns = Some(monotonic_pts + dur);

                                packets.push(EncodedPacket {
                                    data,
                                    pts_hns: monotonic_pts,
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

        let p_frame = [0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x22, 0x11];
        let (is_p_idr, p_hdr) = inspect_h264_annex_b(&p_frame);
        assert!(!is_p_idr);
        assert!(p_hdr.is_none());
    }
}
