//! DirectComposition + D3D11 zero-copy NV12 video renderer.
//! Renders rounded hardware-decoded video tiles onto a composition swapchain
//! in the video window beneath the owned transparent WebView2 overlay.
use std::{
    collections::{hash_map::Entry, HashMap},
    mem::size_of_val,
    ptr, slice,
    sync::{Arc, Weak},
};

use crate::config::VideoFit;
use anyhow::{ensure, Context, Result};
use hanggang_core::domain::TileRect;
use windows::{
    core::{s, Interface, PCSTR},
    Win32::{
        Foundation::{HWND, RECT},
        Graphics::{
            Direct3D::{
                Fxc::D3DCompile, ID3DBlob, D3D11_SRV_DIMENSION_TEXTURE2D, D3D_DRIVER_TYPE,
                D3D_DRIVER_TYPE_HARDWARE, D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            },
            Direct3D10::ID3D10Multithread,
            Direct3D11::*,
            DirectComposition::{
                DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget,
                IDCompositionVisual,
            },
            Dxgi::{Common::*, *},
        },
    },
};

const SHADERS: &str = r#"
struct Vertex { float4 pos: SV_Position; float2 uv: TEXCOORD; };
Texture2D tex : register(t0);
Texture2D chroma : register(t1);
SamplerState linearClamp : register(s0);
cbuffer TileGeometry : register(b0) { float4 tileSizeRadius; float4 uvScaleOffset; };

Vertex tileVS(uint id: SV_VertexID) {
    Vertex v;
    v.uv = float2(id & 1, id >> 1);
    v.pos = float4(v.uv * float2(2,-2) + float2(-1,1), 0, 1);
    return v;
}
float4 tilePS(Vertex v): SV_Target {
    float2 size = tileSizeRadius.xy;
    float radius = min(tileSizeRadius.z, min(size.x, size.y) * 0.5);
    float2 q = (abs(v.uv - 0.5) - 0.5) * size + radius;
    float d = length(max(q, 0)) + min(max(q.x, q.y), 0) - radius;
    float alpha = 1 - smoothstep(-0.5, 0.5, d);
    float2 suv = v.uv * uvScaleOffset.xy + uvScaleOffset.zw;
    float3 rgb = float3(17, 20, 28) / 255.0;
    if (all(suv >= 0) && all(suv <= 1)) {
        float y = (tex.SampleLevel(linearClamp, suv, 0).r * 255 - 16) / 219;
        float2 uv = (chroma.SampleLevel(linearClamp, suv, 0).rg * 255 - 128) / 224;
        rgb = y + float3(1.5748 * uv.y, -0.187324 * uv.x - 0.468124 * uv.y, 1.8556 * uv.x);
    }
    float3 outerBg = float3(14, 16, 21) / 255.0;
    return float4(lerp(outerBg, saturate(rgb), alpha), 1);
}
"#;

fn compile(entry: PCSTR, profile: PCSTR) -> Result<Vec<u8>> {
    let mut blob: Option<ID3DBlob> = None;
    unsafe {
        D3DCompile(
            SHADERS.as_ptr().cast(),
            SHADERS.len(),
            PCSTR::null(),
            None,
            None,
            entry,
            profile,
            0,
            0,
            &mut blob,
            None,
        )?;
        let blob = blob.context("empty shader")?;
        Ok(slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()).to_vec())
    }
}

struct Program {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
}

impl Program {
    fn new(device: &ID3D11Device, vertex: &[u8], pixel: PCSTR) -> Result<Self> {
        let mut vs = None;
        let mut ps = None;
        unsafe {
            device.CreateVertexShader(vertex, None, Some(&mut vs))?;
            device.CreatePixelShader(&compile(pixel, s!("ps_5_0"))?, None, Some(&mut ps))?;
        }
        Ok(Self {
            vs: vs.context("vertex shader")?,
            ps: ps.context("pixel shader")?,
        })
    }

    fn bind(&self, ctx: &ID3D11DeviceContext) {
        unsafe {
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
        }
    }
}

fn create_device(
    driver: D3D_DRIVER_TYPE,
    flags: D3D11_CREATE_DEVICE_FLAG,
) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            None,
            driver,
            windows::Win32::Foundation::HMODULE::default(),
            flags,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
        let device = device.context("D3D11 device")?;
        let lock: ID3D10Multithread = device.cast()?;
        let _ = lock.SetMultithreadProtected(true);
        Ok((device, context.context("immediate context")?))
    }
}

fn view(
    device: &ID3D11Device,
    texture: &ID3D11Texture2D,
    format: DXGI_FORMAT,
) -> Result<ID3D11ShaderResourceView> {
    let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    let mut srv = None;
    unsafe { device.CreateShaderResourceView(texture, Some(&desc), Some(&mut srv))? };
    srv.context("shader resource view")
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Deserialize)]
#[serde(default)]
pub struct TileView {
    pub zoom: f32,
    pub cx: f32,
    pub cy: f32,
}

impl Default for TileView {
    fn default() -> Self {
        Self { zoom: 1.0, cx: 0.5, cy: 0.5 }
    }
}

// Map tile UVs back to a centered source scaled uniformly on both axes.
fn fit_uv_transform(tw: f32, th: f32, sw: u32, sh: u32, fit: VideoFit, view: TileView) -> [f32; 4] {
    let x = tw / sw as f32;
    let y = th / sh as f32;
    let scale = match fit {
        VideoFit::Contain => x.min(y),
        VideoFit::Cover => x.max(y),
    };
    let (u, v) = (x / scale, y / scale);
    let zoom = view.zoom.clamp(1.0, 4.0);
    if zoom <= 1.001 {
        return [u, v, (1.0 - u) * 0.5, (1.0 - v) * 0.5];
    }
    let (u, v) = (u / zoom, v / zoom);
    // An axis with remaining letterboxing stays centered at the requested zoom.
    let origin = |center: f32, span: f32| {
        if span >= 1.0 {
            (1.0 - span) * 0.5
        } else {
            (center - span * 0.5).clamp(0.0, 1.0 - span)
        }
    };
    [u, v, origin(view.cx, u), origin(view.cy, v)]
}

// Top-down, tightly packed BGRA. NV12's interleaved UV plane follows the
// padded luma rows and supplies one chroma pair per 2x2 block.
fn nv12_to_bgra(src: &[u8], pitch: usize, width: usize, height: usize) -> Vec<u8> {
    let (luma, chroma) = src.split_at(pitch * height);
    let mut out = vec![0; width * height * 4];
    for (row, dst) in out.chunks_exact_mut(width * 4).enumerate() {
        let y = &luma[row * pitch..];
        let uv = &chroma[row / 2 * pitch..];
        for (x, pixel) in dst.chunks_exact_mut(4).enumerate() {
            // Limited-range BT.709 as in tilePS, with 14 fractional bits.
            let l = 19077 * (i32::from(y[x]) - 16);
            let u = i32::from(uv[x & !1]) - 128;
            let v = i32::from(uv[x | 1]) - 128;
            let channel = |c: i32| ((l + c + 8192) >> 14).clamp(0, 255) as u8;
            pixel.copy_from_slice(&[
                channel(34610 * u), channel(-3494 * u - 8731 * v), channel(29372 * v), 255,
            ]);
        }
    }
    out
}

struct Planes {
    width: u32,
    height: u32,
    luma: ID3D11ShaderResourceView,
    chroma: ID3D11ShaderResourceView,
}

fn nv12_planes(device: &ID3D11Device, texture: &ID3D11Texture2D) -> Result<Planes> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    Ok(Planes {
        width: desc.Width,
        height: desc.Height,
        luma: view(device, texture, DXGI_FORMAT_R8_UNORM)?,
        chroma: view(device, texture, DXGI_FORMAT_R8G8_UNORM)?,
    })
}

#[derive(Default)]
struct DynamicBuffer {
    buffer: Option<ID3D11Buffer>,
    capacity: usize,
}

impl DynamicBuffer {
    fn upload<T>(
        &mut self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        bind: D3D11_BIND_FLAG,
        data: &[T],
    ) -> Result<()> {
        let bytes = size_of_val(data);
        if bytes > self.capacity || self.buffer.is_none() {
            let capacity = bytes.max(64).next_power_of_two();
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: capacity as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: bind.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut buffer = None;
            unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer))? };
            self.buffer = buffer;
            self.capacity = capacity;
        }
        let buffer = self.buffer.as_ref().context("buffer")?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            ctx.Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
            ptr::copy_nonoverlapping(data.as_ptr().cast::<u8>(), mapped.pData.cast(), bytes);
            ctx.Unmap(buffer, 0);
        }
        Ok(())
    }
}

pub fn is_device_lost(err: &anyhow::Error) -> bool {
    err.downcast_ref::<windows::core::Error>().is_some_and(|error| {
        matches!(error.code(), DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_RESET
            | DXGI_ERROR_DEVICE_HUNG | DXGI_ERROR_DRIVER_INTERNAL_ERROR)
    })
}

struct CachedPlanes {
    texture: Weak<ID3D11Texture2D>,
    views: Option<Planes>,
}

pub struct D3dRenderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    target: Option<ID3D11RenderTargetView>,
    dimensions: (u32, u32),
    raster: ID3D11RasterizerState,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    tile: Program,
    tile_geometry: DynamicBuffer,
    last_geometry: [[f32; 4]; 2],
    planes: HashMap<usize, CachedPlanes>,
    chain: IDXGISwapChain1,
    dcomp: IDCompositionDevice,
    _dcomp_target: IDCompositionTarget,
    _dcomp_visual: IDCompositionVisual,
}

impl D3dRenderer {
    pub fn new(hwnd: isize, width: u32, height: u32) -> Result<Self> {
        let width = width.max(1);
        let height = height.max(1);
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        let (device, context) = create_device(
            D3D_DRIVER_TYPE_HARDWARE,
            flags | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        )
        .or_else(|_| create_device(D3D_DRIVER_TYPE_HARDWARE, flags))?;
        let hwnd = HWND(hwnd as _);
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width,
            Height: height,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
            ..Default::default()
        };
        let (chain, dcomp, dcomp_target, dcomp_visual) = unsafe {
            let dxgi_device: IDXGIDevice = device.cast()?;
            let factory: IDXGIFactory2 = dxgi_device.GetAdapter()?.GetParent()?;
            let chain = factory.CreateSwapChainForComposition(&device, &desc, None)?;
            // This HWND hosts only video. The UI has its own window above it.
            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi_device)?;
            let dcomp_target = dcomp.CreateTargetForHwnd(hwnd, true)?;
            let dcomp_visual = dcomp.CreateVisual()?;
            dcomp_visual.SetContent(&chain)?;
            dcomp_target.SetRoot(&dcomp_visual)?;
            dcomp.Commit()?;
            (chain, dcomp, dcomp_target, dcomp_visual)
        };

        let mut raster = None;
        let mut sampler = None;
        let mut blend = None;
        unsafe {
            device.CreateRasterizerState(
                &D3D11_RASTERIZER_DESC {
                    FillMode: D3D11_FILL_SOLID,
                    CullMode: D3D11_CULL_NONE,
                    ScissorEnable: true.into(),
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                Some(&mut raster),
            )?;
            device.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxAnisotropy: 1,
                    ComparisonFunc: D3D11_COMPARISON_NEVER,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;
            let rt = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            device.CreateBlendState(
                &D3D11_BLEND_DESC {
                    RenderTarget: [rt; 8],
                    ..Default::default()
                },
                Some(&mut blend),
            )?;
        }
        let tile = Program::new(&device, &compile(s!("tileVS"), s!("vs_5_0"))?, s!("tilePS"))?;
        Ok(Self {
            device,
            context,
            target: None,
            dimensions: (width, height),
            raster: raster.context("rasterizer")?,
            sampler: sampler.context("sampler")?,
            blend: blend.context("blend")?,
            tile,
            tile_geometry: DynamicBuffer::default(),
            last_geometry: [[0.0; 4]; 2],
            planes: HashMap::new(),
            chain,
            dcomp,
            _dcomp_target: dcomp_target,
            _dcomp_visual: dcomp_visual,
        })
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    pub fn copy_nv12_to_bgra(&self, texture: &ID3D11Texture2D) -> Result<(u32, u32, Vec<u8>)> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        ensure!(desc.Format == DXGI_FORMAT_NV12 && desc.ArraySize == 1 && desc.MipLevels == 1,
            "expected a single NV12 surface");
        desc.Usage = D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.BindFlags = 0;
        desc.MiscFlags = 0;
        let mut staging = None;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.device.CreateTexture2D(&desc, None, Some(&mut staging))?;
            let staging = staging.context("snapshot staging texture")?;
            self.context.CopyResource(&staging, texture);
            self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            let height = desc.Height as usize;
            let data = slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * (height + height / 2));
            let bgra = nv12_to_bgra(data, pitch, desc.Width as usize, height);
            self.context.Unmap(&staging, 0);
            Ok((desc.Width, desc.Height, bgra))
        }
    }

    pub fn release_tiles(&mut self) {
        self.planes.clear();
    }

    pub fn dimensions(&self) -> (u32, u32) {
        self.dimensions
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        if width == 0 || height == 0 || self.dimensions == (width, height) {
            return Ok(());
        }
        unsafe {
            self.context.OMSetRenderTargets(None, None);
            self.target = None;
            self.chain.ResizeBuffers(
                0,
                width,
                height,
                DXGI_FORMAT_UNKNOWN,
                DXGI_SWAP_CHAIN_FLAG(0),
            )?;
            self.dcomp.Commit()?;
        }
        self.dimensions = (width, height);
        Ok(())
    }

    pub fn render_video_tiles(
        &mut self,
        tiles: &[(TileRect, &Arc<ID3D11Texture2D>, TileView)],
        scale_factor: f32,
        fit: VideoFit,
    ) -> Result<Vec<usize>> {
        let mut rendered = Vec::with_capacity(tiles.len());
        if self.target.is_none() {
            let back: ID3D11Texture2D = unsafe { self.chain.GetBuffer(0)? };
            unsafe { self.device.CreateRenderTargetView(&back, None, Some(&mut self.target))? };
        }
        let ctx = &self.context;
        let (width, height) = self.dimensions;
        // Both ring slots keep their SRVs across alternating draws. A weak
        // owner neither pins a retired surface nor counts as a reader.
        self.planes.retain(|_, cached| cached.texture.strong_count() > 0);
        unsafe {
            ctx.OMSetRenderTargets(Some(std::slice::from_ref(&self.target)), None);
            ctx.ClearRenderTargetView(
                self.target.as_ref().context("backbuffer")?,
                &[14.0 / 255.0, 16.0 / 255.0, 21.0 / 255.0, 1.0],
            );
            ctx.OMSetBlendState(&self.blend, None, u32::MAX);
            ctx.RSSetState(&self.raster);
            ctx.RSSetScissorRects(Some(&[RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            }]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            self.tile.bind(ctx);
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            for (index, &(r, tex, tile_view)) in tiles.iter().enumerate() {
                let key = tex.as_ref().as_raw() as usize;
                let planes = match self.planes.entry(key) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        let planes = match nv12_planes(&self.device, tex) {
                            Ok(views) => Some(views),
                            Err(error) if is_device_lost(&error) => return Err(error),
                            Err(error) => {
                                tracing::warn!(%error, texture = key, "skipping unsupported NV12 tile");
                                None
                            }
                        };
                        entry.insert(CachedPlanes { texture: Arc::downgrade(tex), views: planes })
                    }
                };
                let Some(views) = &planes.views else { continue };
                let vp = tile_viewport(r);
                let geometry = [
                    [vp.Width, vp.Height, 13.0 * scale_factor, 0.0],
                    fit_uv_transform(vp.Width, vp.Height, views.width, views.height, fit, tile_view),
                ];
                if geometry != self.last_geometry {
                    self.tile_geometry.upload(
                        &self.device,
                        ctx,
                        D3D11_BIND_CONSTANT_BUFFER,
                        &geometry,
                    )?;
                    self.last_geometry = geometry;
                }
                ctx.PSSetConstantBuffers(0, Some(std::slice::from_ref(&self.tile_geometry.buffer)));
                ctx.PSSetShaderResources(0, Some(&[Some(views.luma.clone()), Some(views.chroma.clone())]));
                ctx.RSSetViewports(Some(&[vp]));
                ctx.Draw(4, 0);
                rendered.push(index);
            }
            ctx.PSSetShaderResources(0, Some(&[None, None]));
            if let Err(error) = self.chain.Present(1, DXGI_PRESENT(0)).ok() {
                let removed = self.device.GetDeviceRemovedReason();
                let valid = self.dcomp.CheckDeviceState();
                if removed.is_err() || !valid.is_ok_and(|state| state.as_bool()) {
                    return Err(windows::core::Error::from_hresult(DXGI_ERROR_DEVICE_REMOVED))
                        .with_context(|| format!("Present failed: {error}, device: {removed:?}"));
                }
                return Err(error.into());
            }
        }
        Ok(rendered)
    }
}

fn tile_viewport(r: TileRect) -> D3D11_VIEWPORT {
    let left = r.x.round();
    let top = r.y.round();
    let right = (r.x + r.width).round();
    let bottom = (r.y + r.height).round();
    D3D11_VIEWPORT {
        TopLeftX: left,
        TopLeftY: top,
        Width: (right - left).max(1.0),
        Height: (bottom - top).max(1.0),
        MinDepth: 0.0,
        MaxDepth: 1.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centered_contain_and_cover_keep_source_aspect() {
        for (fit, w, h) in [
            (VideoFit::Contain, 600.0, 337.5),
            (VideoFit::Cover, 600.0 * 16.0 / 9.0, 600.0),
        ] {
            let [u, v, x, y] = fit_uv_transform(600.0, 600.0, 1920, 1080, fit, TileView::default());
            assert!((600.0 / u - w).abs() < 0.001);
            assert!((600.0 / v - h).abs() < 0.001);
            assert!((-x * w - (600.0 - w) / 2.0).abs() < 0.001);
            assert!((-y * h - (600.0 - h) / 2.0).abs() < 0.001);
            assert_eq!(fit_uv_transform(600.0, 600.0, 1080, 1920, fit, TileView::default()), [v, u, y, x]);
        }
    }

    #[test]
    fn zoom_preserves_baseline_and_scales_about_video_center() {
        let view = TileView { zoom: 1.0, cx: 0.3, cy: 0.7 };
        for (fit, base) in [
            (VideoFit::Contain, [1.0, 2.0, 0.0, -0.5]),
            (VideoFit::Cover, [0.5, 1.0, 0.25, 0.0]),
        ] {
            assert_eq!(fit_uv_transform(500.0, 500.0, 1000, 500, fit, view), base);
        }
        let transform = |zoom| fit_uv_transform(1000.0, 500.0, 1000, 500,
            VideoFit::Contain, TileView { zoom, ..view });
        assert_eq!(transform(2.0)[..2], [0.5, 0.5]);
        let [u, v, x, y] = transform(2.5);
        assert_eq!([u, v], [0.4, 0.4]);
        assert!((x + u * 0.5 - view.cx).abs() < 1e-6);
        assert!((y + v * 0.5 - view.cy).abs() < 1e-6);
    }

    #[test]
    fn zoom_keeps_requested_scale_on_letterboxed_axes() {
        for (tw, th) in [(100.0, 540.0), (1920.0, 100.0)] {
            let transform = |zoom| fit_uv_transform(tw, th, 1920, 1080, VideoFit::Contain,
                TileView { zoom, cx: 0.0, cy: 1.0 });
            let [base_u, base_v, _, _] = transform(1.0);
            for zoom in [1.25, 2.0, 4.0] {
                let [u, v, x, y] = transform(zoom);
                assert_eq!([u, v], [base_u / zoom, base_v / zoom]);
                if u >= 1.0 {
                    assert_eq!(x, (1.0 - u) * 0.5);
                    assert_eq!(y, 1.0 - v);
                } else {
                    assert_eq!(x, 0.0);
                    assert_eq!(y, (1.0 - v) * 0.5);
                }
            }
        }
    }

    #[test]
    fn zoom_clamps_only_axes_that_can_pan() {
        for center in [0.0, 1.0] {
            for fit in [VideoFit::Contain, VideoFit::Cover] {
                for width in [100.0, 384.0, 960.0, 1500.0, 3000.0] {
                    let view = TileView { zoom: 2.5, cx: center, cy: center };
                    let [u, v, x, y] = fit_uv_transform(width, 540.0, 1920, 1080, fit, view);
                    for (span, offset) in [(u, x), (v, y)] {
                        if span >= 1.0 {
                            assert_eq!(offset, (1.0 - span) * 0.5);
                        } else {
                            assert_eq!(offset, (1.0 - span) * center);
                            assert!(offset >= 0.0 && offset + span <= 1.0);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn snapshot_decodes_padded_nv12_to_top_down_bgra() {
        let src = [
            16, 235, 63, 63, 0, 0,
            235, 16, 63, 63, 0, 0,
            128, 128, 102, 240, 0, 0,
        ];
        let pixels = nv12_to_bgra(&src, 6, 4, 2);
        assert_eq!(pixels.len(), 32);
        assert_eq!(pixels[..8], [0, 0, 0, 255, 255, 255, 255, 255]);
        assert_eq!(pixels[8..12], [0, 1, 255, 255]);
        assert_eq!(pixels[16..24], [255, 255, 255, 255, 0, 0, 0, 255]);
    }

    #[test]
    fn device_loss_survives_error_context() {
        for code in [DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET] {
            let error = anyhow::Error::from(code.ok().unwrap_err()).context("present");
            assert!(is_device_lost(&error));
        }
        assert!(!is_device_lost(&anyhow::anyhow!("unrelated render error")));
    }

    #[test]
    fn opposite_edges_snap_independently_at_fractional_dpi() {
        for scale in [1.0_f32, 1.25, 1.5] {
            let left = tile_viewport(TileRect {
                x: 8.25 * scale,
                y: 44.25 * scale,
                width: 251.25 * scale,
                height: 141.25 * scale,
            });
            let right = tile_viewport(TileRect {
                x: 267.5 * scale,
                y: 44.25 * scale,
                width: 251.25 * scale,
                height: 141.25 * scale,
            });
            assert_eq!(right.TopLeftX - (left.TopLeftX + left.Width), 8.0 * scale);
            assert_eq!(left.TopLeftY + left.Height, (185.5 * scale).round());
        }
    }
}
