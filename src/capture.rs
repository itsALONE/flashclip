use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::color::{HdrProfile, ToneMapper, pool_format};
use anyhow::{Context, Result, anyhow, bail};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::{IDirect3DDevice, IDirect3DSurface};
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, LUID, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows_core::{HRESULT, IInspectable, Interface};

use crate::config::OutputPreset;
use crate::display::{DisplayCandidate, compute_output_dimensions};

pub const NV12_SLOT_COUNT: usize = 6;

/// Thread-safe, epoch-tagged lease table preventing `VideoProcessorBlt` from ever overwriting
/// an NV12 texture slot while an asynchronous hardware MFT (`IMFTrackedSample`) or static-frame cache still holds a lease.
#[derive(Debug)]
pub struct SlotLeaseTable {
    active_epoch: AtomicU64,
    leases: [AtomicU32; NV12_SLOT_COUNT],
    cursor: AtomicU32,
}

impl SlotLeaseTable {
    pub fn new(epoch: u64) -> Arc<Self> {
        Arc::new(Self {
            active_epoch: AtomicU64::new(epoch),
            leases: std::array::from_fn(|_| AtomicU32::new(0)),
            cursor: AtomicU32::new(0),
        })
    }

    pub fn active_epoch(&self) -> u64 {
        self.active_epoch.load(Ordering::Acquire)
    }

    pub fn invalidate_epoch(&self, next_epoch: u64) {
        self.active_epoch.store(next_epoch, Ordering::Release);
    }

    pub fn slot_lease_count(&self, slot_idx: usize) -> u32 {
        self.leases[slot_idx].load(Ordering::Acquire)
    }

    /// Finds an unleased slot (`leases[idx] == 0`) for a fresh `VideoProcessorBlt` write and acquires 1 lease.
    pub fn try_acquire_writable_slot(self: &Arc<Self>, epoch: u64) -> Option<Nv12SlotLease> {
        if self.active_epoch() != epoch {
            return None;
        }
        let start = (self.cursor.fetch_add(1, Ordering::Relaxed) as usize) % NV12_SLOT_COUNT;
        for offset in 0..NV12_SLOT_COUNT {
            let idx = (start + offset) % NV12_SLOT_COUNT;
            if self.leases[idx]
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return Some(Nv12SlotLease {
                    table: Arc::clone(self),
                    epoch,
                    slot_idx: idx,
                });
            }
        }
        None
    }

    /// Adds a concurrent read lease onto an already-populated slot (used for zero-blit static-screen duplicate submissions).
    pub fn try_clone_read_lease(
        self: &Arc<Self>,
        existing: &Nv12SlotLease,
    ) -> Option<Nv12SlotLease> {
        if self.active_epoch() != existing.epoch {
            return None;
        }
        let idx = existing.slot_idx;
        let mut cur = self.leases[idx].load(Ordering::Acquire);
        loop {
            if cur == 0 {
                return None;
            }
            let next = cur.checked_add(1)?;
            match self.leases[idx].compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Some(Nv12SlotLease {
                        table: Arc::clone(self),
                        epoch: existing.epoch,
                        slot_idx: idx,
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }

    fn release_raw(&self, slot_idx: usize) {
        if slot_idx < NV12_SLOT_COUNT {
            let prev = self.leases[slot_idx].fetch_sub(1, Ordering::AcqRel);
            debug_assert!(prev >= 1, "NV12 slot lease underflow");
        }
    }
}

/// Explicitly drops any cached static-screen read lease BEFORE scanning `SlotLeaseTable` for a writable slot,
/// ensuring the cached slot's refcount drops to `0` and is immediately reusable when all other slots are in flight inside NVENC.
pub fn acquire_writable_slot_releasing_cache(
    table: &Arc<SlotLeaseTable>,
    cached_static_slot: &mut Option<(Nv12SlotLease, i64)>,
    epoch: u64,
) -> Option<Nv12SlotLease> {
    *cached_static_slot = None;
    table.try_acquire_writable_slot(epoch)
}

/// RAII lease token for a single NV12 texture slot; releasing the last token makes the slot eligible for `VideoProcessorBlt` again.
#[derive(Debug)]
pub struct Nv12SlotLease {
    table: Arc<SlotLeaseTable>,
    epoch: u64,
    slot_idx: usize,
}

impl Nv12SlotLease {
    pub fn slot_idx(&self) -> usize {
        self.slot_idx
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}

impl Drop for Nv12SlotLease {
    fn drop(&mut self) {
        self.table.release_raw(self.slot_idx);
    }
}

/// Frame payload handed to `HardwareH264Encoder`, carrying its GPU `Nv12SlotLease` so the MFT's
/// `IMFTrackedSample` keeps the slot locked until NVENC finishes reading the texture.
#[derive(Debug)]
pub enum CapturedNv12Frame {
    GpuLeased {
        texture: ID3D11Texture2D,
        lease: Nv12SlotLease,
    },
    CpuBuffer(Vec<u8>),
}

#[derive(Debug)]
pub enum AcquireFrameOutcome {
    /// Fresh DWM frame converted on GPU (or reused from read-leased static cache).
    Frame {
        frame: CapturedNv12Frame,
        qpc_hns: i64,
        is_duplicate: bool,
    },
    /// No initial frame has arrived yet from WGC during session warm-up.
    WarmingEmpty,
    /// All NV12 texture slots are currently leased by in-flight encoder inputs; tick skipped safely before conversion.
    DroppedNoFreeSlot,
    /// WGC source resized in a way that changed output encoder dimensions; caller must advance epoch & recreate encoder.
    OutputDimensionsChanged {
        new_src_w: u32,
        new_src_h: u32,
        new_out_w: u32,
        new_out_h: u32,
    },
    /// `GraphicsCaptureItem::Closed` fired (monitor unplugged, mode switch, or permission revoked).
    ItemClosed,
    /// Fatal D3D11 device removal/reset requiring full pipeline retirement and backoff recovery.
    DeviceLost { hr: HRESULT, reason_hr: HRESULT },
}

/// RAII guard guaranteeing `Direct3D11CaptureFrame::Close()` on every code path, including early resize/error returns.
struct WgcFrameGuard(Option<Direct3D11CaptureFrame>);

impl WgcFrameGuard {
    fn new(f: Direct3D11CaptureFrame) -> Self {
        Self(Some(f))
    }

    fn get(&self) -> &Direct3D11CaptureFrame {
        self.0.as_ref().expect("WgcFrameGuard already closed")
    }

    fn close_now(&mut self) {
        if let Some(f) = self.0.take() {
            let _ = f.Close();
        }
    }
}

impl Drop for WgcFrameGuard {
    fn drop(&mut self) {
        self.close_now();
    }
}

pub struct AdapterD3dContext {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub adapter_luid: LUID,
    pub adapter_name: String,
}

fn find_dxgi_adapter_for_monitor(
    target_hmonitor: HMONITOR,
    fallback_luid: LUID,
) -> Result<(IDXGIAdapter1, LUID, String)> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().context("CreateDXGIFactory1 failed")?;

        let mut first_hw_adapter: Option<(IDXGIAdapter1, LUID, String)> = None;
        let mut luid_match: Option<(IDXGIAdapter1, LUID, String)> = None;

        let mut adapter_idx = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
            adapter_idx += 1;
            let Ok(desc) = adapter.GetDesc1() else {
                continue;
            };
            let end = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            let name = String::from_utf16_lossy(&desc.Description[..end])
                .trim()
                .to_string();

            // DXGI_ADAPTER_FLAG_SOFTWARE == 2
            let is_software = (desc.Flags & 2) != 0;
            if !is_software && first_hw_adapter.is_none() {
                first_hw_adapter = Some((adapter.clone(), desc.AdapterLuid, name.clone()));
            }
            if (fallback_luid.LowPart != 0 || fallback_luid.HighPart != 0)
                && desc.AdapterLuid == fallback_luid
                && luid_match.is_none()
            {
                luid_match = Some((adapter.clone(), desc.AdapterLuid, name.clone()));
            }

            if !target_hmonitor.0.is_null() {
                let mut out_idx = 0u32;
                while let Ok(output) = adapter.EnumOutputs(out_idx) {
                    out_idx += 1;
                    if let Ok(out_desc) = output.GetDesc()
                        && out_desc.Monitor == target_hmonitor
                    {
                        return Ok((adapter, desc.AdapterLuid, name));
                    }
                }
            }
        }

        if let Some(m) = luid_match {
            return Ok(m);
        }
        if let Some(hw) = first_hw_adapter {
            return Ok(hw);
        }

        bail!("No hardware DXGI adapter found on system")
    }
}

/// Creates a multithread-protected hardware D3D11 device bound to the exact DXGI adapter driving `target_hmonitor`.
/// Never silently degrades into software WARP during normal GPU capture.
pub fn create_d3d11_device_for_display(
    target_hmonitor: HMONITOR,
    fallback_luid: LUID,
) -> Result<AdapterD3dContext> {
    unsafe {
        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;

        let mut device_opt: Option<ID3D11Device> = None;
        let mut context_opt: Option<ID3D11DeviceContext> = None;
        let mut actual_fl = D3D_FEATURE_LEVEL::default();

        let (adapter_luid, adapter_name) = if let Ok((adapter1, luid, name)) =
            find_dxgi_adapter_for_monitor(target_hmonitor, fallback_luid)
        {
            let base_adapter: IDXGIAdapter = adapter1.cast()?;
            D3D11CreateDevice(
                &base_adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE(ptr::null_mut()),
                flags,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                Some(&mut actual_fl),
                Some(&mut context_opt),
            )
            .or_else(|_| {
                D3D11CreateDevice(
                    &base_adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE(ptr::null_mut()),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device_opt),
                    Some(&mut actual_fl),
                    Some(&mut context_opt),
                )
            })
            .with_context(|| format!("D3D11CreateDevice failed on adapter '{name}'"))?;
            (luid, name)
        } else {
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE(ptr::null_mut()),
                flags,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                Some(&mut actual_fl),
                Some(&mut context_opt),
            )
            .context("Hardware D3D11CreateDevice failed")?;
            (LUID::default(), "Default Hardware Adapter".to_string())
        };

        let device = device_opt.context("D3D11CreateDevice returned null device")?;
        let context = context_opt.context("D3D11CreateDevice returned null context")?;

        // Enable and verify D3D11 multithread protection required for WGC FreeThreaded + async MF sharing.
        let mt: ID3D11Multithread = context
            .cast()
            .or_else(|_| device.cast())
            .context("D3D11 device/context missing ID3D11Multithread")?;
        let _ = mt.SetMultithreadProtected(true);
        if !mt.GetMultithreadProtected().as_bool() {
            bail!("ID3D11Multithread::GetMultithreadProtected returned false after enabling");
        }

        Ok(AdapterD3dContext {
            device,
            context,
            adapter_luid,
            adapter_name,
        })
    }
}

/// Convenience helper for standalone export/transcode worker D3D11 hardware acceleration.
pub fn create_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let ctx = create_d3d11_device_for_display(HMONITOR(ptr::null_mut()), LUID::default())?;
    Ok((ctx.device, ctx.context))
}

struct GpuNv12Converter {
    _video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    _enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    mapper: Option<ToneMapper>,
    staging_bgra: ID3D11Texture2D,
    input_view: ID3D11VideoProcessorInputView,
    nv12_slots: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    in_width: u32,
    in_height: u32,
}

impl GpuNv12Converter {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        source: (u32, u32),
        profile: Option<HdrProfile>,
        out_width: u32,
        out_height: u32,
        fps: u32,
    ) -> Result<Self> {
        unsafe {
            let (in_width, in_height) = source;
            let video_device: ID3D11VideoDevice = device
                .cast()
                .context("D3D11 device does not expose ID3D11VideoDevice")?;
            let video_context: ID3D11VideoContext = context
                .cast()
                .context("D3D11 context does not expose ID3D11VideoContext")?;

            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: fps.max(1),
                    Denominator: 1,
                },
                InputWidth: in_width,
                InputHeight: in_height,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: fps.max(1),
                    Denominator: 1,
                },
                OutputWidth: out_width,
                OutputHeight: out_height,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };

            let enumerator = video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .context("CreateVideoProcessorEnumerator failed")?;
            let processor = video_device
                .CreateVideoProcessor(&enumerator, 0)
                .context("CreateVideoProcessor failed")?;

            // Explicit source, destination, and output target rectangles for single-pass scaling + color conversion:
            let src_rect = RECT {
                left: 0,
                top: 0,
                right: (in_width & !1) as i32,
                bottom: (in_height & !1) as i32,
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: out_width as i32,
                bottom: out_height as i32,
            };
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));

            // Explicit SDR RGB Full (0..255) -> Studio Limited BT.709 (16..235) NV12 color space:
            if let Ok(vc1) = video_context.cast::<ID3D11VideoContext1>() {
                vc1.VideoProcessorSetStreamColorSpace1(
                    &processor,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                vc1.VideoProcessorSetOutputColorSpace1(
                    &processor,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                );
            } else {
                // Bitfield fallback: Usage=0, RGB_Range=0 (Full), YCbCr_Matrix=1 (BT.709), Nominal_Range=1 (16..235)
                let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
                let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (1 << 2) | (1 << 4),
                };
                video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
                video_context.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
            }

            let bgra_desc = D3D11_TEXTURE2D_DESC {
                Width: in_width,
                Height: in_height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut staging_bgra_opt = None;
            device
                .CreateTexture2D(&bgra_desc, None, Some(&mut staging_bgra_opt))
                .context("Failed creating BGRA video processor input texture")?;
            let staging_bgra = staging_bgra_opt.context("Null BGRA texture")?;

            let mut vpiv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            vpiv_desc.Anonymous.Texture2D.MipSlice = 0;
            vpiv_desc.Anonymous.Texture2D.ArraySlice = 0;

            let mut input_view_opt = None;
            video_device
                .CreateVideoProcessorInputView(
                    &staging_bgra,
                    &enumerator,
                    &vpiv_desc,
                    Some(&mut input_view_opt),
                )
                .context("CreateVideoProcessorInputView failed")?;
            let input_view = input_view_opt.context("Null VideoProcessorInputView")?;

            let mut nv12_slots = Vec::with_capacity(NV12_SLOT_COUNT);
            for _ in 0..NV12_SLOT_COUNT {
                let nv12_desc = D3D11_TEXTURE2D_DESC {
                    Width: out_width,
                    Height: out_height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut nv12_tex_opt = None;
                device
                    .CreateTexture2D(&nv12_desc, None, Some(&mut nv12_tex_opt))
                    .context("Failed creating NV12 slot texture")?;
                let nv12_tex = nv12_tex_opt.context("Null NV12 slot texture")?;

                let mut vpov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                };
                vpov_desc.Anonymous.Texture2D.MipSlice = 0;

                let mut out_view_opt = None;
                video_device
                    .CreateVideoProcessorOutputView(
                        &nv12_tex,
                        &enumerator,
                        &vpov_desc,
                        Some(&mut out_view_opt),
                    )
                    .context("CreateVideoProcessorOutputView failed")?;
                let out_view = out_view_opt.context("Null VideoProcessorOutputView")?;
                nv12_slots.push((nv12_tex, out_view));
            }

            Ok(Self {
                _video_device: video_device,
                video_context,
                _enumerator: enumerator,
                processor,
                mapper: profile
                    .map(|p| ToneMapper::new(device, &staging_bgra, p))
                    .transpose()
                    .context("HDR unsupported: Direct2D tone mapping unavailable")?,
                staging_bgra,
                input_view,
                nv12_slots,
                in_width,
                in_height,
            })
        }
    }

    fn blit_into_leased_slot(
        &self,
        context: &ID3D11DeviceContext,
        source: &ID3D11Texture2D,
        slot_idx: usize,
    ) -> Result<ID3D11Texture2D> {
        unsafe {
            if let Some(mapper) = &self.mapper {
                mapper
                    .draw(context, source)
                    .context("HDR unsupported: Direct2D tone mapping failed")?;
            } else {
                context.CopySubresourceRegion(&self.staging_bgra, 0, 0, 0, 0, source, 0, None);
            }

            let (nv12_tex, out_view) = &self.nv12_slots[slot_idx];

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                ..Default::default()
            };
            stream.pInputSurface = std::mem::ManuallyDrop::new(Some(self.input_view.clone()));
            let mut streams = [stream];

            let res = self
                .video_context
                .VideoProcessorBlt(&self.processor, out_view, 0, &streams);

            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
            res.context("ID3D11VideoContext::VideoProcessorBlt failed")?;

            Ok(nv12_tex.clone())
        }
    }

    fn texture_for_slot(&self, slot_idx: usize) -> ID3D11Texture2D {
        self.nv12_slots[slot_idx].0.clone()
    }
}

fn create_capture_item_for_monitor(hmonitor: HMONITOR) -> Result<GraphicsCaptureItem> {
    if hmonitor.0.is_null() {
        bail!("Cannot create GraphicsCaptureItem for null HMONITOR");
    }
    unsafe {
        let interop: IGraphicsCaptureItemInterop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .context("Failed obtaining IGraphicsCaptureItemInterop factory")?;
        interop
            .CreateForMonitor::<GraphicsCaptureItem>(hmonitor)
            .context("IGraphicsCaptureItemInterop::CreateForMonitor failed")
    }
}

fn extract_d3d11_texture(surface: &IDirect3DSurface) -> Result<ID3D11Texture2D> {
    unsafe {
        let access: IDirect3DDxgiInterfaceAccess = surface
            .cast()
            .context("IDirect3DSurface missing IDirect3DDxgiInterfaceAccess")?;
        access
            .GetInterface::<ID3D11Texture2D>()
            .context("IDirect3DDxgiInterfaceAccess::GetInterface<ID3D11Texture2D> failed")
    }
}

fn is_device_lost_hr(hr: HRESULT) -> bool {
    hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET || hr == DXGI_ERROR_DEVICE_HUNG
}

/// Real-time GPU screen capturer bound to an explicitly resolved `DisplayCandidate` with leased NV12 slots.
pub struct GpuScreenCapturer {
    epoch: u64,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    adapter: Option<windows::Win32::Graphics::Dxgi::IDXGIAdapter3>,
    winrt_device: IDirect3DDevice,
    item: GraphicsCaptureItem,
    closed_token: Option<i64>,
    item_closed: Arc<AtomicBool>,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    output_preset: OutputPreset,
    src_width: u32,
    src_height: u32,
    out_width: u32,
    out_height: u32,
    fps: u32,
    lease_table: Arc<SlotLeaseTable>,
    gpu_converter: GpuNv12Converter,
    profile: Option<HdrProfile>,
    /// Read-leased handle to the most recently converted NV12 slot so static scenes reuse it with zero blit and zero overwrite risk.
    cached_static_slot: Option<(Nv12SlotLease, i64)>,
}

impl GpuScreenCapturer {
    pub fn new(
        epoch: u64,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        display: &DisplayCandidate,
        output_preset: OutputPreset,
        fps: u32,
        capture_cursor: bool,
    ) -> Result<Self> {
        unsafe {
            let dxgi_device: IDXGIDevice = device
                .cast()
                .context("Failed casting ID3D11Device to IDXGIDevice")?;
            let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
                .context("CreateDirect3D11DeviceFromDXGIDevice failed")?;
            let winrt_device: IDirect3DDevice = inspectable
                .cast()
                .context("Failed casting WinRT D3D device to IDirect3DDevice")?;

            let item = create_capture_item_for_monitor(display.hmonitor())?;
            let raw_size = item.Size().context("GraphicsCaptureItem::Size failed")?;
            if raw_size.Width < 64 || raw_size.Height < 64 {
                bail!(
                    "Invalid capture monitor dimensions: {}x{}",
                    raw_size.Width,
                    raw_size.Height
                );
            }

            let src_width = raw_size.Width as u32;
            let src_height = raw_size.Height as u32;
            let (out_width, out_height) =
                compute_output_dimensions(src_width, src_height, output_preset)?;

            let profile = if display.hdr_active {
                Some(display.hdr_profile.context(
                    "HDR unsupported: cannot verify DXGI peak or SDR white. Disable HDR and retry.",
                )?)
            } else {
                None
            };
            let gpu_converter = GpuNv12Converter::new(
                &device,
                &context,
                (src_width, src_height),
                profile,
                out_width,
                out_height,
                fps,
            )
            .context("Hardware D3D11 VideoProcessor NV12 initialization failed")?;

            let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &winrt_device,
                pool_format(profile.is_some()),
                2,
                raw_size,
            )
            .context(if profile.is_some() {
                "HDR unsupported: WGC FP16 pool creation failed"
            } else {
                "Direct3D11CaptureFramePool::CreateFreeThreaded failed"
            })?;

            let session = frame_pool
                .CreateCaptureSession(&item)
                .inspect_err(|_| {
                    let _ = frame_pool.Close();
                })
                .context("CreateCaptureSession failed")?;

            let _ = session.SetIsBorderRequired(false);
            let _ = session.SetIsCursorCaptureEnabled(capture_cursor);

            let item_closed = Arc::new(AtomicBool::new(false));
            let closed_flag = Arc::clone(&item_closed);
            let closed_token = item
                .Closed(
                    &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                        closed_flag.store(true, Ordering::Release);
                        Ok(())
                    }),
                )
                .ok();

            let lease_table = SlotLeaseTable::new(epoch);

            let capturer = Self {
                epoch,
                device,
                context,
                adapter: dxgi_device.GetAdapter().and_then(|a| a.cast()).ok(),
                winrt_device,
                item,
                closed_token,
                item_closed,
                frame_pool,
                session,
                pool_size: raw_size,
                output_preset,
                src_width,
                src_height,
                out_width,
                out_height,
                fps,
                lease_table,
                gpu_converter,
                profile,
                cached_static_slot: None,
            };
            capturer
                .session
                .StartCapture()
                .context("GraphicsCaptureSession::StartCapture failed")?;
            Ok(capturer)
        }
    }

    pub fn gpu_usage(&self) -> Option<[u64; 2]> {
        self.adapter
            .as_ref()
            .and_then(crate::diagnostics::gpu_usage)
    }
    pub fn source_dimensions(&self) -> (u32, u32) {
        (self.src_width, self.src_height)
    }

    pub fn output_dimensions(&self) -> (u32, u32) {
        (self.out_width, self.out_height)
    }

    pub fn hdr_mapped(&self) -> bool {
        self.profile.is_some()
    }

    /// Switch an active HDR pool to the ordinary SDR path after a runtime tone-map
    /// failure. Recreate drops the old pool and converter before the new graph is
    /// published, so no frame can retain the retired FP16 resources.
    fn fallback_to_sdr(&mut self) -> Result<()> {
        if self.profile.is_none() {
            return Ok(());
        }
        self.cached_static_slot = None;
        self.frame_pool
            .Recreate(
                &self.winrt_device,
                pool_format(false),
                2,
                self.pool_size,
            )
            .context("SDR fallback frame-pool recreation failed")?;
        self.gpu_converter = GpuNv12Converter::new(
            &self.device,
            &self.context,
            (self.src_width, self.src_height),
            None,
            self.out_width,
            self.out_height,
            self.fps,
        )?;
        self.profile = None;
        Ok(())
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn lease_table(&self) -> &Arc<SlotLeaseTable> {
        &self.lease_table
    }

    /// Drains the bounded WGC frame queue to the freshest frame, enforces resize safety (closing any frame
    /// BEFORE `Recreate`), checks NV12 slot leases BEFORE running GPU conversion, and returns an `AcquireFrameOutcome`.
    pub fn poll_frame(&mut self, now_qpc_hns: i64) -> Result<AcquireFrameOutcome> {
        if self.item_closed.load(Ordering::Acquire) {
            return Ok(AcquireFrameOutcome::ItemClosed);
        }

        let mut latest_guard: Option<WgcFrameGuard> = None;
        for _ in 0..4 {
            match self.frame_pool.TryGetNextFrame() {
                Ok(frame) => {
                    // Close superseded frame immediately so WGC's 2-buffer pool never stalls!
                    if let Some(mut prev) = latest_guard.replace(WgcFrameGuard::new(frame)) {
                        prev.close_now();
                    }
                }
                Err(e) => {
                    let hr = e.code();
                    // `windows_core::imp::from_abi` returns `HRESULT(0)` (`Error::empty()`) when `TryGetNextFrame` succeeds with a null pointer (empty queue).
                    if hr == HRESULT(0) {
                        break;
                    }
                    if is_device_lost_hr(hr) {
                        let reason: HRESULT =
                            unsafe { self.device.GetDeviceRemovedReason() }.into();
                        return Ok(AcquireFrameOutcome::DeviceLost {
                            hr,
                            reason_hr: reason,
                        });
                    }
                    return Err(anyhow!("TryGetNextFrame failed with HRESULT {hr:?}: {e}"));
                }
            }
        }

        if let Some(mut frame_guard) = latest_guard {
            let content_size = frame_guard.get().ContentSize().unwrap_or(self.pool_size);

            // Handle dynamic resize cleanly: NEVER process mismatched texture and ALWAYS close frame before `Recreate`!
            if content_size.Width != self.pool_size.Width
                || content_size.Height != self.pool_size.Height
            {
                frame_guard.close_now();
                self.cached_static_slot = None;

                if content_size.Width < 64 || content_size.Height < 64 {
                    // Transient minimized/zero-dimension state: wait out cleanly.
                    return Ok(AcquireFrameOutcome::WarmingEmpty);
                }

                let new_src_w = content_size.Width as u32;
                let new_src_h = content_size.Height as u32;
                let (new_out_w, new_out_h) =
                    compute_output_dimensions(new_src_w, new_src_h, self.output_preset)?;

                if new_out_w != self.out_width || new_out_h != self.out_height {
                    return Ok(AcquireFrameOutcome::OutputDimensionsChanged {
                        new_src_w,
                        new_src_h,
                        new_out_w,
                        new_out_h,
                    });
                }

                self.frame_pool
                    .Recreate(
                        &self.winrt_device,
                        pool_format(self.profile.is_some()),
                        2,
                        content_size,
                    )
                    .context("Direct3D11CaptureFramePool::Recreate failed after resize")?;

                self.pool_size = content_size;
                self.src_width = new_src_w;
                self.src_height = new_src_h;
                self.gpu_converter = GpuNv12Converter::new(
                    &self.device,
                    &self.context,
                    (new_src_w, new_src_h),
                    self.profile,
                    self.out_width,
                    self.out_height,
                    self.fps,
                )?;
                return Ok(AcquireFrameOutcome::WarmingEmpty);
            }

            let frame_qpc_hns = frame_guard
                .get()
                .SystemRelativeTime()
                .map(|ts| ts.duration)
                .unwrap_or(now_qpc_hns);

            let surface = frame_guard
                .get()
                .Surface()
                .context("CaptureFrame::Surface failed")?;
            let src_tex = extract_d3d11_texture(&surface)?;

            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { src_tex.GetDesc(&mut src_desc) };
            let expected = if self.profile.is_some() {
                DXGI_FORMAT_R16G16B16A16_FLOAT
            } else {
                DXGI_FORMAT_B8G8R8A8_UNORM
            };
            if src_desc.Format != expected || src_desc.SampleDesc.Count != 1 {
                bail!("Unsupported WGC surface for current display color mode");
            }
            if src_desc.Width != self.gpu_converter.in_width
                || src_desc.Height != self.gpu_converter.in_height
            {
                self.cached_static_slot = None;
                self.gpu_converter = GpuNv12Converter::new(
                    &self.device,
                    &self.context,
                    (src_desc.Width, src_desc.Height),
                    self.profile,
                    self.out_width,
                    self.out_height,
                    self.fps,
                )?;
            }

            // Drop our static-cache read lease BEFORE searching for a writable slot so its refcount drops to 0
            // immediately and it can be recycled when the other 5 slots are busy inside NVENC!
            let Some(write_lease) = acquire_writable_slot_releasing_cache(
                &self.lease_table,
                &mut self.cached_static_slot,
                self.epoch,
            ) else {
                frame_guard.close_now();
                return Ok(AcquireFrameOutcome::DroppedNoFreeSlot);
            };

            let slot_idx = write_lease.slot_idx();
            let blit_res =
                self.gpu_converter
                    .blit_into_leased_slot(&self.context, &src_tex, slot_idx);
            frame_guard.close_now();

            match blit_res {
                Ok(nv12_tex) => {
                    // Retain a concurrent read lease for static-desktop frame repetition, and hand `write_lease` to the encoder!
                    if let Some(cache_lease) = self.lease_table.try_clone_read_lease(&write_lease) {
                        self.cached_static_slot = Some((cache_lease, frame_qpc_hns));
                    }
                    return Ok(AcquireFrameOutcome::Frame {
                        frame: CapturedNv12Frame::GpuLeased {
                            texture: nv12_tex,
                            lease: write_lease,
                        },
                        qpc_hns: frame_qpc_hns,
                        is_duplicate: false,
                    });
                }
                Err(e) if self.profile.is_some() && format!("{e:#}").contains("HDR unsupported") => {
                    self.fallback_to_sdr()?;
                    return Ok(AcquireFrameOutcome::WarmingEmpty);
                }
                Err(e) => {
                    let reason_res = unsafe { self.device.GetDeviceRemovedReason() };
                    if reason_res.is_err() {
                        let reason_hr: HRESULT = reason_res.into();
                        return Ok(AcquireFrameOutcome::DeviceLost {
                            hr: reason_hr,
                            reason_hr,
                        });
                    }
                    return Err(e);
                }
            }
        }

        // Empty WGC queue (static scene): submit an additional read lease on the cached NV12 slot with ZERO GPU blit!
        if let Some((ref cached_lease, _orig_qpc)) = self.cached_static_slot {
            if let Some(dup_lease) = self.lease_table.try_clone_read_lease(cached_lease) {
                let tex = self.gpu_converter.texture_for_slot(dup_lease.slot_idx());
                return Ok(AcquireFrameOutcome::Frame {
                    frame: CapturedNv12Frame::GpuLeased {
                        texture: tex,
                        lease: dup_lease,
                    },
                    qpc_hns: now_qpc_hns,
                    is_duplicate: true,
                });
            } else {
                return Ok(AcquireFrameOutcome::DroppedNoFreeSlot);
            }
        }

        Ok(AcquireFrameOutcome::WarmingEmpty)
    }
}

impl Drop for GpuScreenCapturer {
    fn drop(&mut self) {
        // Explicit teardown order: invalidate slot epoch -> drop cached lease -> revoke Item::Closed token -> close session -> close pool -> flush context.
        self.lease_table
            .invalidate_epoch(self.epoch.wrapping_add(1));
        self.cached_static_slot = None;
        if let Some(tok) = self.closed_token.take() {
            let _ = self.item.RemoveClosed(tok);
        }
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
        unsafe {
            if self.device.GetDeviceRemovedReason().is_ok() {
                self.context.ClearState();
                self.context.Flush();
            }
        }
    }
}
