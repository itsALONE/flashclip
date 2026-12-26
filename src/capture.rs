use std::ptr;

use anyhow::{Context, Result, anyhow};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::{IDirect3DDevice, IDirect3DSurface};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND, POINT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};
use windows::Win32::Graphics::Gdi::{
    HMONITOR, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use windows_core::Interface;

const NV12_POOL_LEN: usize = 4;

/// Output of a GPU screen capture tick: either a GPU-resident NV12 D3D11 texture
/// (zero CPU readback) or a CPU NV12 plane buffer fallback if D3D11 VideoProcessor is unavailable.
pub enum CapturedNv12Frame {
    GpuTexture(ID3D11Texture2D),
    CpuBuffer(Vec<u8>),
}

struct GpuNv12Converter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    staging_bgra: ID3D11Texture2D,
    input_view: ID3D11VideoProcessorInputView,
    nv12_pool: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    pool_idx: usize,
    in_width: u32,
    in_height: u32,
}

impl GpuNv12Converter {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        in_width: u32,
        in_height: u32,
        out_width: u32,
        out_height: u32,
        fps: u32,
    ) -> Result<Self> {
        unsafe {
            let video_device: ID3D11VideoDevice = device
                .cast()
                .context("D3D11 device does not expose ID3D11VideoDevice")?;
            let video_context: ID3D11VideoContext = context
                .cast()
                .context("D3D11 context does not expose ID3D11VideoContext")?;

            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: fps,
                    Denominator: 1,
                },
                InputWidth: in_width,
                InputHeight: in_height,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: fps,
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

            let mut nv12_pool = Vec::with_capacity(NV12_POOL_LEN);
            for _ in 0..NV12_POOL_LEN {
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
                    .context("Failed creating NV12 output pool texture")?;
                let nv12_tex = nv12_tex_opt.context("Null NV12 texture")?;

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
                nv12_pool.push((nv12_tex, out_view));
            }

            Ok(Self {
                video_device,
                video_context,
                enumerator,
                processor,
                staging_bgra,
                input_view,
                nv12_pool,
                pool_idx: 0,
                in_width,
                in_height,
            })
        }
    }

    fn convert(
        &mut self,
        context: &ID3D11DeviceContext,
        src_bgra: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D> {
        let _ = (&self.video_device, &self.enumerator);
        unsafe {
            context.CopySubresourceRegion(&self.staging_bgra, 0, 0, 0, 0, src_bgra, 0, None);

            let (nv12_tex, out_view) = &self.nv12_pool[self.pool_idx];
            self.pool_idx = (self.pool_idx + 1) % self.nv12_pool.len();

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
}

/// Creates a multithread-protected hardware D3D11 device suitable for WGC + Media Foundation NVENC.
pub fn create_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    unsafe {
        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device_opt: Option<ID3D11Device> = None;
        let mut context_opt: Option<ID3D11DeviceContext> = None;
        let mut actual_fl = D3D_FEATURE_LEVEL::default();

        let video_flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        let attempt = D3D11CreateDevice(
            None::<&IDXGIAdapter>,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE(ptr::null_mut()),
            video_flags,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device_opt),
            Some(&mut actual_fl),
            Some(&mut context_opt),
        );

        if attempt.is_err() {
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE(ptr::null_mut()),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                Some(&mut actual_fl),
                Some(&mut context_opt),
            )
            .or_else(|_| {
                D3D11CreateDevice(
                    None::<&IDXGIAdapter>,
                    D3D_DRIVER_TYPE_WARP,
                    HMODULE(ptr::null_mut()),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device_opt),
                    Some(&mut actual_fl),
                    Some(&mut context_opt),
                )
            })
            .context("D3D11CreateDevice failed for both HARDWARE and WARP")?;
        }

        let device = device_opt.context("D3D11CreateDevice returned null device")?;
        let context = context_opt.context("D3D11CreateDevice returned null context")?;

        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }

        Ok((device, context))
    }
}

fn select_active_monitor() -> HMONITOR {
    unsafe {
        let fg: HWND = GetForegroundWindow();
        if !fg.0.is_null() {
            let mon = MonitorFromWindow(fg, MONITOR_DEFAULTTOPRIMARY);
            if !mon.0.is_null() {
                return mon;
            }
        }
        MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
    }
}

fn create_capture_item_for_monitor(hmonitor: HMONITOR) -> Result<GraphicsCaptureItem> {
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

/// Real-time 60 FPS GPU screen capturer powered by `Windows.Graphics.Capture` + `Direct3D 11`.
pub struct GpuScreenCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    _item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    out_width: u32,
    out_height: u32,
    fps: u32,
    gpu_converter: Option<GpuNv12Converter>,
    cpu_staging_tex: Option<ID3D11Texture2D>,
    last_nv12_gpu: Option<ID3D11Texture2D>,
    last_nv12_cpu: Option<Vec<u8>>,
}

impl GpuScreenCapturer {
    pub fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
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

            let monitor = select_active_monitor();
            if monitor.0.is_null() {
                return Err(anyhow!("No active display monitor found"));
            }

            let item = create_capture_item_for_monitor(monitor)?;
            let raw_size = item.Size().context("GraphicsCaptureItem::Size failed")?;
            if raw_size.Width <= 0 || raw_size.Height <= 0 {
                return Err(anyhow!(
                    "Invalid capture dimensions: {}x{}",
                    raw_size.Width,
                    raw_size.Height
                ));
            }

            // H.264 NV12 requires even dimensions.
            let out_width = ((raw_size.Width as u32) & !1).max(64);
            let out_height = ((raw_size.Height as u32) & !1).max(64);

            let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                raw_size,
            )
            .context("Direct3D11CaptureFramePool::CreateFreeThreaded failed")?;

            let session = frame_pool
                .CreateCaptureSession(&item)
                .context("CreateCaptureSession failed")?;

            // Disable yellow capture border where supported on Windows 11 without elevation.
            let _ = session.SetIsBorderRequired(false);
            let _ = session.SetIsCursorCaptureEnabled(capture_cursor);

            let gpu_converter = GpuNv12Converter::new(
                &device,
                &context,
                raw_size.Width as u32,
                raw_size.Height as u32,
                out_width,
                out_height,
                fps,
            )
            .ok();

            session
                .StartCapture()
                .context("GraphicsCaptureSession::StartCapture failed")?;

            Ok(Self {
                device,
                context,
                winrt_device,
                _item: item,
                frame_pool,
                session,
                pool_size: raw_size,
                out_width,
                out_height,
                fps,
                gpu_converter,
                cpu_staging_tex: None,
                last_nv12_gpu: None,
                last_nv12_cpu: None,
            })
        }
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.out_width, self.out_height)
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    /// Polls `Direct3D11CaptureFramePool` for the freshest composed DWM frame, converts BGRA -> NV12
    /// on the GPU (or reuses the last converted NV12 surface when the desktop is static).
    pub fn acquire_next_nv12_frame(&mut self) -> Result<Option<CapturedNv12Frame>> {
        let mut latest_frame = None;
        // Drain up to 4 queued frames so we always encode the lowest-latency frame.
        for _ in 0..4 {
            match self.frame_pool.TryGetNextFrame() {
                Ok(frame) => {
                    if let Some(prev) = latest_frame.replace(frame) {
                        let _ = prev.Close();
                    }
                }
                Err(_) => break,
            }
        }

        if let Some(frame) = latest_frame {
            let content_size = frame.ContentSize().unwrap_or(self.pool_size);
            if content_size.Width > 0
                && content_size.Height > 0
                && (content_size.Width != self.pool_size.Width
                    || content_size.Height != self.pool_size.Height)
            {
                self.pool_size = content_size;
                let _ = self.frame_pool.Recreate(
                    &self.winrt_device,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    2,
                    content_size,
                );
                self.gpu_converter = GpuNv12Converter::new(
                    &self.device,
                    &self.context,
                    content_size.Width as u32,
                    content_size.Height as u32,
                    self.out_width,
                    self.out_height,
                    self.fps,
                )
                .ok();
                self.cpu_staging_tex = None;
            }

            let surface = frame.Surface().context("CaptureFrame::Surface failed")?;
            let src_tex = extract_d3d11_texture(&surface)?;

            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { src_tex.GetDesc(&mut src_desc) };

            // Ensure converter input matches actual surface texture dimensions.
            if let Some(conv) = &self.gpu_converter
                && (conv.in_width != src_desc.Width || conv.in_height != src_desc.Height)
            {
                self.gpu_converter = GpuNv12Converter::new(
                    &self.device,
                    &self.context,
                    src_desc.Width,
                    src_desc.Height,
                    self.out_width,
                    self.out_height,
                    self.fps,
                )
                .ok();
            }

            let converted_gpu = if let Some(conv) = &mut self.gpu_converter {
                conv.convert(&self.context, &src_tex).ok()
            } else {
                None
            };

            let _ = frame.Close();

            if let Some(nv12_tex) = converted_gpu {
                self.last_nv12_gpu = Some(nv12_tex.clone());
                return Ok(Some(CapturedNv12Frame::GpuTexture(nv12_tex)));
            }

            // CPU staging fallback if D3D11 VideoProcessor was unavailable on a software adapter.
            let nv12_bytes = self.convert_bgra_to_nv12_cpu_fallback(&src_tex, &src_desc)?;
            self.last_nv12_cpu = Some(nv12_bytes.clone());
            return Ok(Some(CapturedNv12Frame::CpuBuffer(nv12_bytes)));
        }

        // Static screen (no dirty DWM frame): reuse last NV12 frame to maintain smooth 60 FPS CFR.
        if let Some(tex) = &self.last_nv12_gpu {
            return Ok(Some(CapturedNv12Frame::GpuTexture(tex.clone())));
        }
        if let Some(buf) = &self.last_nv12_cpu {
            return Ok(Some(CapturedNv12Frame::CpuBuffer(buf.clone())));
        }

        Ok(None)
    }

    fn convert_bgra_to_nv12_cpu_fallback(
        &mut self,
        src_tex: &ID3D11Texture2D,
        src_desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<Vec<u8>> {
        unsafe {
            let need_recreate = self.cpu_staging_tex.as_ref().is_none_or(|tex| {
                let mut d = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut d);
                d.Width != src_desc.Width || d.Height != src_desc.Height
            });

            if need_recreate {
                let staging_desc = D3D11_TEXTURE2D_DESC {
                    Width: src_desc.Width,
                    Height: src_desc.Height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut tex_opt = None;
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut tex_opt))
                    .context("Failed creating CPU staging texture")?;
                self.cpu_staging_tex = tex_opt;
            }

            let staging = self.cpu_staging_tex.as_ref().unwrap();
            self.context.CopyResource(staging, src_tex);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context("Failed mapping staging texture")?;

            let w = self.out_width as usize;
            let h = self.out_height as usize;
            let copy_w = w.min(src_desc.Width as usize);
            let copy_h = h.min(src_desc.Height as usize);
            let pitch = mapped.RowPitch as usize;
            let src_slice = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * copy_h);

            let y_size = w * h;
            let mut nv12 = vec![0u8; y_size + y_size / 2];
            let (y_plane, uv_plane) = nv12.split_at_mut(y_size);
            uv_plane.fill(128);

            for y in 0..copy_h {
                let row = &src_slice[y * pitch..y * pitch + copy_w * 4];
                let y_out = &mut y_plane[y * w..y * w + copy_w];
                for x in 0..copy_w {
                    let b = row[x * 4] as i32;
                    let g = row[x * 4 + 1] as i32;
                    let r = row[x * 4 + 2] as i32;
                    y_out[x] = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(16, 235) as u8;
                }
            }

            for y in (0..copy_h).step_by(2) {
                let row = &src_slice[y * pitch..y * pitch + copy_w * 4];
                let uv_out = &mut uv_plane[(y / 2) * w..(y / 2) * w + copy_w];
                for x in (0..copy_w).step_by(2) {
                    let b = row[x * 4] as i32;
                    let g = row[x * 4 + 1] as i32;
                    let r = row[x * 4 + 2] as i32;
                    uv_out[x] =
                        (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
                    uv_out[x + 1] =
                        (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
                }
            }

            self.context.Unmap(staging, 0);
            Ok(nv12)
        }
    }
}

impl Drop for GpuScreenCapturer {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}
