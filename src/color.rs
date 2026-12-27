//! Windows Advanced Color capture. Only the HDR path allocates Direct2D resources.
use anyhow::{Context, Result, ensure};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Graphics::{
    Direct2D::{Common::*, *},
    Direct3D11::*,
    Dxgi::{Common::*, IDXGISurface},
};
use windows::Win32::Media::MediaFoundation::*;
use windows_core::Interface;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HdrProfile {
    pub peak_nits: u32,
    /// DISPLAYCONFIG_SDR_WHITE_LEVEL units, 1000 means 80 nits.
    pub white_level: u32,
}

impl HdrProfile {
    pub fn new(peak: f32, white_level: u32) -> Option<Self> {
        ((80.0..=10000.).contains(&peak) && (1000..=125000).contains(&white_level)).then_some(
            Self {
                peak_nits: peak.round() as u32,
                white_level,
            },
        )
    }
    fn white_nits(self) -> f32 {
        self.white_level as f32 * 0.08
    }
}

pub fn pool_format(hdr: bool) -> DirectXPixelFormat {
    if hdr {
        DirectXPixelFormat::R16G16B16A16Float
    } else {
        DirectXPixelFormat::B8G8R8A8UIntNormalized
    }
}

pub(crate) fn tag_bt709(mt: &IMFMediaType) -> Result<()> {
    unsafe {
        mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
    }
    Ok(())
}

pub(crate) fn has_bt709_tags(mt: &IMFMediaType) -> bool {
    unsafe {
        mt.GetUINT32(&MF_MT_YUV_MATRIX).ok() == Some(MFVideoTransferMatrix_BT709.0 as u32)
            && mt.GetUINT32(&MF_MT_VIDEO_PRIMARIES).ok() == Some(MFVideoPrimaries_BT709.0 as u32)
            && mt.GetUINT32(&MF_MT_TRANSFER_FUNCTION).ok() == Some(MFVideoTransFunc_709.0 as u32)
            && mt.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).ok() == Some(MFNominalRange_16_235.0 as u32)
    }
}

/// One persistent graph per converter. Copy into our own FP16 input so the graph
/// never retains a borrowed WGC surface after the frame is closed.
pub(crate) struct ToneMapper {
    dc: ID2D1DeviceContext,
    input: ID3D11Texture2D,
    bitmap: ID2D1Bitmap1,
    tone: ID2D1Effect,
    output: ID2D1Image,
}

impl ToneMapper {
    pub fn new(
        device: &ID3D11Device,
        target: &ID3D11Texture2D,
        profile: HdrProfile,
    ) -> Result<Self> {
        unsafe {
            let target_surface: IDXGISurface = target.cast()?;
            let dc = D2D1CreateDeviceContext(&target_surface, None)?;
            dc.SetDpi(96., 96.);
            dc.SetUnitMode(D2D1_UNIT_MODE_PIXELS);
            ensure!(
                dc.IsBufferPrecisionSupported(D2D1_BUFFER_PRECISION_16BPC_FLOAT)
                    .as_bool(),
                "FP16 precision unavailable"
            );
            let mut controls = dc.GetRenderingControls();
            controls.bufferPrecision = D2D1_BUFFER_PRECISION_16BPC_FLOAT;
            dc.SetRenderingControls(&controls);
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            target.GetDesc(&mut desc);
            desc.Format = DXGI_FORMAT_R16G16B16A16_FLOAT;
            desc.BindFlags = D3D11_BIND_SHADER_RESOURCE.0 as u32;
            let mut input = None;
            device.CreateTexture2D(&desc, None, Some(&mut input))?;
            let input = input.context("Null FP16 texture")?;
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: desc.Format,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: 96.,
                dpiY: 96.,
                ..Default::default()
            };
            let bitmap =
                dc.CreateBitmapFromDxgiSurface(&input.cast::<IDXGISurface>()?, Some(&props))?;
            let tone = dc.CreateEffect(&CLSID_D2D1HdrToneMap)?;
            // WGC supplies no per-frame MaxCLL. Use the active output's peak,
            // mapping into the user's desktop SDR-white luminance.
            let white = profile.white_nits();
            let peak = (profile.peak_nits as f32).max(white);
            tone.SetValue(
                D2D1_HDRTONEMAP_PROP_INPUT_MAX_LUMINANCE.0 as u32,
                D2D1_PROPERTY_TYPE_FLOAT,
                &peak.to_ne_bytes(),
            )?;
            tone.SetValue(
                D2D1_HDRTONEMAP_PROP_OUTPUT_MAX_LUMINANCE.0 as u32,
                D2D1_PROPERTY_TYPE_FLOAT,
                &white.to_ne_bytes(),
            )?;
            tone.SetValue(
                D2D1_HDRTONEMAP_PROP_DISPLAY_MODE.0 as u32,
                D2D1_PROPERTY_TYPE_ENUM,
                &D2D1_HDRTONEMAP_DISPLAY_MODE_SDR.0.to_ne_bytes(),
            )?;
            let adjust = dc.CreateEffect(&CLSID_D2D1WhiteLevelAdjustment)?;
            adjust.SetInput(0, &tone.GetOutput()?, true);
            adjust.SetValue(
                D2D1_WHITELEVELADJUSTMENT_PROP_INPUT_WHITE_LEVEL.0 as u32,
                D2D1_PROPERTY_TYPE_FLOAT,
                &80f32.to_ne_bytes(),
            )?;
            adjust.SetValue(
                D2D1_WHITELEVELADJUSTMENT_PROP_OUTPUT_WHITE_LEVEL.0 as u32,
                D2D1_PROPERTY_TYPE_FLOAT,
                &white.to_ne_bytes(),
            )?;
            let convert = dc.CreateEffect(&CLSID_D2D1ColorManagement)?;
            convert.SetInput(0, &adjust.GetOutput()?, true);
            for (property, space) in [
                (
                    D2D1_COLORMANAGEMENT_PROP_SOURCE_COLOR_CONTEXT,
                    D2D1_COLOR_SPACE_SCRGB,
                ),
                (
                    D2D1_COLORMANAGEMENT_PROP_DESTINATION_COLOR_CONTEXT,
                    D2D1_COLOR_SPACE_SRGB,
                ),
            ] {
                let color = dc.CreateColorContext(space, None)?;
                // SetValue copies the interface pointer and takes its own COM reference.
                convert.SetValue(
                    property.0 as u32,
                    D2D1_PROPERTY_TYPE_COLOR_CONTEXT,
                    &(color.as_raw() as usize).to_ne_bytes(),
                )?;
            }
            Ok(Self {
                dc,
                input,
                bitmap,
                tone,
                output: convert.GetOutput()?,
            })
        }
    }

    pub fn draw(&self, ctx: &ID3D11DeviceContext, source: &ID3D11Texture2D) -> Result<()> {
        unsafe {
            ctx.CopySubresourceRegion(&self.input, 0, 0, 0, 0, source, 0, None);
            self.tone.SetInput(0, &self.bitmap, true);
            self.dc.BeginDraw();
            self.dc.DrawImage(
                &self.output,
                None,
                None,
                D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                D2D1_COMPOSITE_MODE_SOURCE_COPY,
            );
            self.dc.EndDraw(None, None)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validate_luminance_before_creating_effects() {
        assert_eq!(HdrProfile::new(999.9, 2500).unwrap().white_nits(), 200.);
        assert!(HdrProfile::new(f32::NAN, 1000).is_none());
        assert!(HdrProfile::new(0., 1000).is_none());
        assert!(HdrProfile::new(1000., 0).is_none());
    }
    #[test]
    fn pool_tracks_active_color_mode() {
        assert_eq!(
            pool_format(false),
            DirectXPixelFormat::B8G8R8A8UIntNormalized
        );
        assert_eq!(pool_format(true), DirectXPixelFormat::R16G16B16A16Float);
    }
    #[test]
    #[ignore = "Requires a Windows desktop and a hardware Direct3D device"]
    fn gpu_scrgb_ramp() -> Result<()> {
        let _com = crate::runtime::ComThreadGuard::init(
            windows::Win32::System::Com::COINIT_MULTITHREADED,
        )?;
        let (device, ctx) = crate::capture::create_d3d11_device()?;
        // Binary16 0, 0.125, 0.5, 1, 2, 4, 8, 12 and a warm RGB patch.
        let mut pixels = [0, 0x3000, 0x3800, 0x3c00, 0x4000, 0x4400, 0x4800, 0x4a00, 0]
            .map(|x: u16| [x, x, x, 0x3c00]);
        pixels[8] = [0x3c00, 0x3800, 0x3400, 0x3c00];
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC {
                Width: 9,
                Height: 1,
                ArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let data = D3D11_SUBRESOURCE_DATA {
                pSysMem: pixels.as_ptr().cast(),
                SysMemPitch: 72,
                ..Default::default()
            };
            let mut source = None;
            device.CreateTexture2D(&desc, Some(&data), Some(&mut source))?;
            desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
            desc.BindFlags |= D3D11_BIND_RENDER_TARGET.0 as u32;
            let mut target = None;
            device.CreateTexture2D(&desc, None, Some(&mut target))?;
            let target = target.unwrap();
            let graph = ToneMapper::new(&device, &target, HdrProfile::new(1000., 2500).unwrap())?;
            graph.draw(&ctx, &source.unwrap())?;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            desc.BindFlags = 0;
            let mut staging = None;
            device.CreateTexture2D(&desc, None, Some(&mut staging))?;
            let staging = staging.unwrap();
            ctx.CopyResource(&staging, &target);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let row = mapped.pData.cast::<[[u8; 4]; 9]>().read_unaligned();
            ctx.Unmap(&staging, 0);
            println!("Tone-mapped BGRA patches {row:?}");
            assert!(row[0][0] <= 2 && row[7][0] >= 230);
            assert!(row[..8].windows(2).all(|w| w[0][0] < w[1][0]));
            assert!(
                row[..8]
                    .iter()
                    .all(|p| p[0].abs_diff(p[1]) <= 2 && p[1].abs_diff(p[2]) <= 2)
            );
            assert!(row[8][2] > row[8][1] && row[8][1] > row[8][0]);
        }
        Ok(())
    }

    #[test]
    fn media_tags_are_limited_range_bt709() -> Result<()> {
        let _mf = crate::runtime::AppMfGuard::acquire()?;
        let mt = unsafe { MFCreateMediaType()? };
        assert!(!has_bt709_tags(&mt));
        tag_bt709(&mt)?;
        assert!(has_bt709_tags(&mt));
        Ok(())
    }
}
