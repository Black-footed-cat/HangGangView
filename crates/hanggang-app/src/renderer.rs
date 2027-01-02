//! One flip chain, one immediate context. All draws and decoded-surface copies
//! run on the window thread. The capture worker only uses the video processor.
use std::{collections::HashMap, mem::{size_of, size_of_val}, ptr, slice};

use anyhow::{ensure, Context, Result};
use egui::{epaint::Primitive, ClippedPrimitive, ImageData, TextureId, TexturesDelta};
use hanggang_core::domain::TileRect;
#[cfg(test)]
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
use windows::{
    core::{s, Interface, PCSTR},
    Win32::{
        Foundation::{HMODULE, HWND, RECT},
        Graphics::{
            Direct3D::{
                Fxc::D3DCompile, ID3DBlob, D3D11_SRV_DIMENSION_TEXTURE2D, D3D_DRIVER_TYPE,
                D3D_DRIVER_TYPE_HARDWARE, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
                D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            },
            Direct3D10::ID3D10Multithread,
            Direct3D11::*,
            Dxgi::{Common::*, *},
        },
    },
};

const SHADERS: &str = r#"
struct Vertex { float4 pos: SV_Position; float2 uv: TEXCOORD; float4 color: COLOR; };
Texture2D tex : register(t0);
Texture2D chroma : register(t1);
SamplerState linearClamp : register(s0);
cbuffer TileGeometry : register(b0) { float4 tileSizeRadius; };

Vertex tileVS(uint id: SV_VertexID) {
    Vertex v;
    v.uv = float2(id & 1, id >> 1);
    v.pos = float4(v.uv * float2(2,-2) + float2(-1,1), 0, 1);
    v.color = 1;
    return v;
}
float4 tilePS(Vertex v): SV_Target {
    float y = (tex.Sample(linearClamp, v.uv).r * 255 - 16) / 219;
    float2 uv = (chroma.Sample(linearClamp, v.uv).rg * 255 - 128) / 224;
    float3 rgb = y + float3(1.5748 * uv.y, -0.187324 * uv.x - 0.468124 * uv.y, 1.8556 * uv.x);
    float2 size = tileSizeRadius.xy;
    float radius = min(tileSizeRadius.z, min(size.x, size.y) * 0.5);
    float2 q = (abs(v.uv - 0.5) - 0.5) * size + radius;
    float d = length(max(q, 0)) + min(max(q.x, q.y), 0) - radius;
    float3 bg = float3(7.0/255.0, 8.0/255.0, 10.0/255.0);
    return float4(lerp(bg, saturate(rgb), 1 - smoothstep(-0.5, 0.5, d)), 1);
}
Vertex guiVS(float2 xy: POSITION, float2 uv: TEXCOORD, float4 color: COLOR) {
    Vertex v;
    v.pos = float4(xy, 0, 1);
    v.uv = uv;
    v.color = color;
    return v;
}
float4 guiPS(Vertex v): SV_Target {
    return v.color * tex.Sample(linearClamp, v.uv);
}
"#;

fn compile(entry: PCSTR, profile: PCSTR) -> Result<Vec<u8>> {
    let mut blob: Option<ID3DBlob> = None;
    unsafe {
        D3DCompile(
            SHADERS.as_ptr().cast(), SHADERS.len(), PCSTR::null(), None, None,
            entry, profile, 0, 0, &mut blob, None,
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
        Ok(Self { vs: vs.context("vertex shader")?, ps: ps.context("pixel shader")? })
    }

    fn bind(&self, ctx: &ID3D11DeviceContext) {
        unsafe {
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
        }
    }
}

fn create_device(driver: D3D_DRIVER_TYPE, flags: D3D11_CREATE_DEVICE_FLAG)
    -> Result<(ID3D11Device, ID3D11DeviceContext)>
{
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            None, driver, HMODULE::default(), flags, None, D3D11_SDK_VERSION,
            Some(&mut device), None, Some(&mut context),
        )?;
        let device = device.context("D3D11 device")?;
        let lock: ID3D10Multithread = device.cast()?;
        let _ = lock.SetMultithreadProtected(true);
        Ok((device, context.context("immediate context")?))
    }
}

fn view(device: &ID3D11Device, texture: &ID3D11Texture2D, format: DXGI_FORMAT)
    -> Result<ID3D11ShaderResourceView>
{
    let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 },
        },
    };
    let mut srv = None;
    unsafe { device.CreateShaderResourceView(texture, Some(&desc), Some(&mut srv))? };
    srv.context("texture view")
}

fn viewport(x: f32, y: f32, w: f32, h: f32) -> D3D11_VIEWPORT {
    D3D11_VIEWPORT {
        TopLeftX: x, TopLeftY: y, Width: w, Height: h, MinDepth: 0.0, MaxDepth: 1.0,
    }
}

type Planes = [Option<ID3D11ShaderResourceView>; 2];

fn tile_viewport(r: TileRect) -> D3D11_VIEWPORT {
    let x0 = r.x.round();
    let y0 = r.y.round();
    let x1 = (r.x + r.width).round();
    let y1 = (r.y + r.height).round();
    viewport(x0, y0, (x1 - x0).max(1.0), (y1 - y0).max(1.0))
}

fn nv12_planes(device: &ID3D11Device, texture: &ID3D11Texture2D) -> Result<Planes> {
    Ok([
        Some(view(device, texture, DXGI_FORMAT_R8_UNORM)?),
        Some(view(device, texture, DXGI_FORMAT_R8G8_UNORM)?),
    ])
}

pub struct D3dRenderer {
    pipeline: Pipeline,
    chain: IDXGISwapChain1,
}

struct Pipeline {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    target: Option<ID3D11RenderTargetView>,
    dimensions: (u32, u32),
    raster: ID3D11RasterizerState,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    tile: Program,
    tile_geometry: DynamicBuffer,
    last_geometry: [f32; 4],
    // Retain failed textures too, so a new texture cannot reuse a cached pointer.
    planes: HashMap<usize, Result<Planes, ID3D11Texture2D>>,
    gui: Gui,
}

impl D3dRenderer {
    pub fn new(hwnd: isize, width: u32, height: u32) -> Result<Self> {
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        let (device, context) = create_device(
            D3D_DRIVER_TYPE_HARDWARE, flags | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        ).or_else(|_| create_device(D3D_DRIVER_TYPE_HARDWARE, flags))?;
        let hwnd = HWND(hwnd as _);
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width, Height: height, Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT, BufferCount: 2,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        let chain = unsafe {
            let factory: IDXGIFactory2 = device.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
            let chain = factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)?;
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            chain
        };
        let pipeline = Pipeline::new(device, context, (width, height))?;
        Ok(Self { pipeline, chain })
    }

    pub fn device(&self) -> &ID3D11Device { &self.pipeline.device }
    pub fn context(&self) -> &ID3D11DeviceContext { &self.pipeline.context }

    pub fn release_tiles(&mut self) {
        self.pipeline.planes.clear();
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        if width == 0 || height == 0 || self.pipeline.dimensions == (width, height) {
            return Ok(());
        }
        unsafe {
            self.pipeline.context.OMSetRenderTargets(None, None);
            self.pipeline.target = None;
            self.chain.ResizeBuffers(0, width, height, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
        }
        self.pipeline.dimensions = (width, height);
        Ok(())
    }

    pub fn draw_video_tiles(&mut self, tiles: &[(TileRect, &ID3D11Texture2D)], scale_factor: f32)
        -> Result<()>
    {
        if self.pipeline.target.is_none() {
            let back: ID3D11Texture2D = unsafe { self.chain.GetBuffer(0)? };
            self.pipeline.set_target(&back)?;
        }
        self.pipeline.draw_video_tiles(tiles, scale_factor)
    }

    pub fn render_egui(&mut self, meshes: &[ClippedPrimitive], delta: TexturesDelta, scale: f32)
        -> Result<()>
    {
        self.pipeline.render_egui(meshes, delta, scale)?;
        unsafe { self.chain.Present(1, DXGI_PRESENT(0)).ok()? };
        Ok(())
    }
}

impl Pipeline {
    fn new(device: ID3D11Device, context: ID3D11DeviceContext, dimensions: (u32, u32)) -> Result<Self> {
        let mut raster = None;
        let mut sampler = None;
        let mut blend = None;
        unsafe {
            device.CreateRasterizerState(&D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID, CullMode: D3D11_CULL_NONE,
                ScissorEnable: true.into(), DepthClipEnable: true.into(),
                ..Default::default()
            }, Some(&mut raster))?;
            device.CreateSamplerState(&D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP, AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP, MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_NEVER, MaxLOD: f32::MAX,
                ..Default::default()
            }, Some(&mut sampler))?;
            let rt = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE, DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                SrcBlendAlpha: D3D11_BLEND_ONE, DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD, BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            device.CreateBlendState(&D3D11_BLEND_DESC {
                RenderTarget: [rt; 8], ..Default::default()
            }, Some(&mut blend))?;
        }
        let tile = Program::new(&device, &compile(s!("tileVS"), s!("vs_5_0"))?, s!("tilePS"))?;
        let gui = Gui::new(&device)?;
        Ok(Self {
            device, context, target: None, dimensions,
            sampler: sampler.context("sampler")?, raster: raster.context("rasterizer")?,
            blend: blend.context("blend")?, tile, tile_geometry: DynamicBuffer::default(),
            last_geometry: [0.; 4], gui, planes: HashMap::new(),
        })
    }

    fn set_target(&mut self, texture: &ID3D11Texture2D) -> Result<()> {
        unsafe { self.device.CreateRenderTargetView(texture, None, Some(&mut self.target))? };
        Ok(())
    }

    fn draw_video_tiles(&mut self, tiles: &[(TileRect, &ID3D11Texture2D)], scale_factor: f32)
        -> Result<()>
    {
        let ctx = &self.context;
        let (width, height) = self.dimensions;
        self.planes.retain(|key, _| tiles.iter().any(|(_, t)| t.as_raw() as usize == *key));
        unsafe {
            ctx.OMSetRenderTargets(Some(std::slice::from_ref(&self.target)), None);
            ctx.ClearRenderTargetView(
                self.target.as_ref().context("backbuffer")?,
                &[7.0 / 255.0, 8.0 / 255.0, 10.0 / 255.0, 1.0],
            );
            ctx.OMSetBlendState(&self.blend, None, u32::MAX);
            ctx.RSSetState(&self.raster);
            ctx.RSSetScissorRects(Some(&[RECT {
                left: 0, top: 0, right: width as i32, bottom: height as i32,
            }]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            self.tile.bind(ctx);
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            for &(r, tex) in tiles {
                let key = tex.as_raw() as usize;
                let planes = self.planes.entry(key).or_insert_with(|| {
                    nv12_planes(&self.device, tex).map_err(|error| {
                        tracing::warn!(%error, texture = key, "skipping unsupported NV12 tile");
                        tex.clone()
                    })
                });
                let Ok(views) = planes else { continue };
                let vp = tile_viewport(r);
                // Equal-sized tiles and steady-state frames share one 16-byte upload.
                let geometry = [vp.Width, vp.Height, 12.0 * scale_factor, 0.0];
                if geometry != self.last_geometry {
                    self.tile_geometry.upload(&self.device, ctx, D3D11_BIND_CONSTANT_BUFFER, &geometry)?;
                    self.last_geometry = geometry;
                }
                ctx.PSSetConstantBuffers(0, Some(std::slice::from_ref(&self.tile_geometry.buffer)));
                ctx.PSSetShaderResources(0, Some(views));
                ctx.RSSetViewports(Some(&[vp]));
                ctx.Draw(4, 0);
            }
            ctx.PSSetShaderResources(0, Some(&[None, None]));
            ctx.RSSetViewports(Some(&[viewport(0., 0., width as f32, height as f32)]));
        }
        Ok(())
    }

    fn render_egui(&mut self, meshes: &[ClippedPrimitive], delta: TexturesDelta, scale: f32)
        -> Result<()>
    {
        self.gui.paint(&self.device, &self.context, self.dimensions, meshes, delta, scale)
    }
}

#[derive(Default)]
struct DynamicBuffer {
    buffer: Option<ID3D11Buffer>,
    capacity: u32,
}

impl DynamicBuffer {
    // Only called with tightly packed Vertex, u32 or f32 slices (plain data).
    fn upload<T: Copy>(&mut self, device: &ID3D11Device, ctx: &ID3D11DeviceContext,
                       bind: D3D11_BIND_FLAG, data: &[T]) -> Result<()> {
        let bytes = u32::try_from(size_of_val(data))?;
        unsafe {
            if bytes > self.capacity {
                let size = bytes.checked_next_power_of_two().context("mesh too large")?;
                let mut next = None;
                device.CreateBuffer(&D3D11_BUFFER_DESC {
                    ByteWidth: size, BindFlags: bind.0 as u32, Usage: D3D11_USAGE_DYNAMIC,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                }, None, Some(&mut next))?;
                self.buffer = next;
                self.capacity = size;
            }
            let buffer = self.buffer.as_ref().context("empty mesh")?;
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut map))?;
            ptr::copy_nonoverlapping(data.as_ptr().cast::<u8>(), map.pData.cast(), bytes as usize);
            ctx.Unmap(buffer, 0);
        }
        Ok(())
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Vertex {
    pos: [f32; 2],
    uv: [f32; 2],
    color: [u8; 4],
}

struct Gui {
    program: Program,
    layout: ID3D11InputLayout,
    textures: HashMap<TextureId, (ID3D11Texture2D, ID3D11ShaderResourceView)>,
    vertices: Vec<Vertex>,
    indices: Vec<u32>,
    vb: DynamicBuffer,
    ib: DynamicBuffer,
}

impl Gui {
    fn new(device: &ID3D11Device) -> Result<Self> {
        let code = compile(s!("guiVS"), s!("vs_5_0"))?;
        let element = |name, format, offset| D3D11_INPUT_ELEMENT_DESC {
            SemanticName: name, Format: format, AlignedByteOffset: offset,
            InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA, ..Default::default()
        };
        let elements = [
            element(s!("POSITION"), DXGI_FORMAT_R32G32_FLOAT, 0),
            element(s!("TEXCOORD"), DXGI_FORMAT_R32G32_FLOAT, 8),
            element(s!("COLOR"), DXGI_FORMAT_R8G8B8A8_UNORM, 16),
        ];
        let mut layout = None;
        unsafe { device.CreateInputLayout(&elements, &code, Some(&mut layout))? };
        Ok(Self {
            program: Program::new(device, &code, s!("guiPS"))?,
            layout: layout.context("input layout")?, textures: HashMap::new(),
            vertices: Vec::new(), indices: Vec::new(),
            vb: DynamicBuffer::default(), ib: DynamicBuffer::default(),
        })
    }

    fn update(&mut self, device: &ID3D11Device, ctx: &ID3D11DeviceContext,
              id: TextureId, image: ImageData, pos: Option<[usize; 2]>) -> Result<()> {
        let [width, height] = image.size().map(|n| n as u32);
        let pixels: Vec<[u8; 4]> = match image {
            ImageData::Color(c) => c.pixels.iter().map(|p| p.to_array()).collect(),
            ImageData::Font(f) => f.srgba_pixels(None).map(|p| p.to_array()).collect(),
        };
        ensure!(pixels.len() == width as usize * height as usize, "invalid texture");
        let format = DXGI_FORMAT_R8G8B8A8_UNORM;
        let [x, y] = if let Some(pos) = pos {
            pos.map(|n| n as u32)
        } else {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width, Height: height, ArraySize: 1, MipLevels: 1, Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32, ..Default::default()
            };
            let mut texture = None;
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
            let texture = texture.context("font texture")?;
            let srv = view(device, &texture, format)?;
            self.textures.insert(id, (texture, srv));
            [0, 0]
        };
        let (texture, _) = self.textures.get(&id).context("unknown egui texture")?;
        let region = D3D11_BOX {
            left: x, top: y, front: 0, right: x + width, bottom: y + height, back: 1,
        };
        unsafe {
            ctx.UpdateSubresource(texture, 0, Some(&region), pixels.as_ptr().cast(), width * 4, 0);
        }
        Ok(())
    }

    fn paint(&mut self, device: &ID3D11Device, ctx: &ID3D11DeviceContext, size: (u32, u32),
             meshes: &[ClippedPrimitive], delta: TexturesDelta, scale: f32) -> Result<()> {
        for (id, change) in delta.set {
            self.update(device, ctx, id, change.image, change.pos)?;
        }
        self.vertices.clear();
        self.indices.clear();
        let (w, h) = (size.0 as f32, size.1 as f32);
        for mesh in meshes {
            if let Primitive::Mesh(m) = &mesh.primitive {
                self.vertices.extend(m.vertices.iter().map(|v| Vertex {
                    pos: [v.pos.x * (2. * scale / w) - 1., 1. - v.pos.y * (2. * scale / h)],
                    uv: [v.uv.x, v.uv.y], color: v.color.to_array(),
                }));
                self.indices.extend_from_slice(&m.indices);
            }
        }
        if !self.indices.is_empty() {
            self.vb.upload(device, ctx, D3D11_BIND_VERTEX_BUFFER, &self.vertices)?;
            self.ib.upload(device, ctx, D3D11_BIND_INDEX_BUFFER, &self.indices)?;
            self.program.bind(ctx);
            let stride = size_of::<Vertex>() as u32;
            let mut first = 0;
            let mut base = 0;
            unsafe {
                ctx.IASetInputLayout(&self.layout);
                ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                ctx.IASetVertexBuffers(0, 1, Some(&self.vb.buffer), Some(&stride), Some(&0));
                ctx.IASetIndexBuffer(self.ib.buffer.as_ref(), DXGI_FORMAT_R32_UINT, 0);
                for mesh in meshes {
                    let Primitive::Mesh(m) = &mesh.primitive else { continue };
                    let r = mesh.clip_rect;
                    let scissor = RECT {
                        left: (r.left() * scale).round().clamp(0., w) as i32,
                        right: (r.right() * scale).round().clamp(0., w) as i32,
                        top: (r.top() * scale).round().clamp(0., h) as i32,
                        bottom: (r.bottom() * scale).round().clamp(0., h) as i32,
                    };
                    if scissor.right > scissor.left && scissor.bottom > scissor.top {
                        if let Some((_, srv)) = self.textures.get(&m.texture_id) {
                            ctx.RSSetScissorRects(Some(&[scissor]));
                            ctx.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
                            ctx.DrawIndexed(m.indices.len() as u32, first, base);
                        }
                    }
                    first += m.indices.len() as u32;
                    base += m.vertices.len() as i32;
                }
                ctx.PSSetShaderResources(0, Some(&[None]));
            }
        }
        for id in delta.free {
            self.textures.remove(&id);
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) struct OffscreenRenderer {
    pipeline: Pipeline,
    color: ID3D11Texture2D,
    staging: ID3D11Texture2D,
}

#[cfg(test)]
impl OffscreenRenderer {
    pub(crate) fn new(width: u32, height: u32) -> Result<Self> {
        let (device, context) = create_device(D3D_DRIVER_TYPE_WARP, D3D11_CREATE_DEVICE_BGRA_SUPPORT)
            .context("creating D3D11 WARP device")?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width, Height: height, ArraySize: 1, MipLevels: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32, ..Default::default()
        };
        let readback = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING, BindFlags: 0, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..desc
        };
        let mut color = None;
        let mut staging = None;
        unsafe {
            device.CreateTexture2D(&desc, None, Some(&mut color))?;
            device.CreateTexture2D(&readback, None, Some(&mut staging))?;
        }
        let color = color.context("offscreen texture")?;
        let mut pipeline = Pipeline::new(device, context, (width, height))?;
        pipeline.set_target(&color)?;
        Ok(Self { pipeline, color, staging: staging.context("readback texture")? })
    }

    pub(crate) fn dimensions(&self) -> (u32, u32) {
        self.pipeline.dimensions
    }

    pub(crate) fn make_demo_nv12(&self, width: u32, height: u32, variant: u8)
        -> Result<ID3D11Texture2D>
    {
        ensure!(width > 0 && height > 0 && width.is_multiple_of(2) && height.is_multiple_of(2),
                "NV12 requires positive even dimensions");
        let stride = width as usize;
        let size = stride * height as usize;
        let mut pixels = vec![0u8; size + size / 2];
        let (luma, chroma) = pixels.split_at_mut(size);
        // Limited-range BT.709. Each interleaved UV pair covers a 2x2 luma block.
        for row in (0..height as usize).step_by(2) {
            for col in (0..stride).step_by(2) {
                let (mut cb, mut cr) = (0., 0.);
                for dy in 0..2 {
                    for dx in 0..2 {
                        let x = (col + dx) as f32 / width as f32;
                        let y = (row + dy) as f32 / height as f32;
                        let [r, g, b] = demo_rgb(x, y, variant);
                        let value = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                        luma[(row + dy) * stride + col + dx] = (16. + value * (219. / 255.)).round() as u8;
                        cb += (b - value) / 1.8556;
                        cr += (r - value) / 1.5748;
                    }
                }
                let offset = (row / 2) * stride + col;
                let encode = |v: f32| (128. + v * (224. / (4. * 255.))).round() as u8;
                chroma[offset] = encode(cb);
                chroma[offset + 1] = encode(cr);
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width, Height: height, ArraySize: 1, MipLevels: 1, Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(), SysMemPitch: width, SysMemSlicePitch: 0,
        };
        let mut texture = None;
        unsafe { self.pipeline.device.CreateTexture2D(&desc, Some(&data), Some(&mut texture)) }
            .context("creating WARP NV12 shader resource")?;
        texture.context("demo NV12 texture")
    }

    pub(crate) fn render_rgba(&mut self, tiles: &[(TileRect, &ID3D11Texture2D)],
                             meshes: &[ClippedPrimitive], delta: TexturesDelta, scale: f32)
        -> Result<Vec<u8>>
    {
        self.pipeline.draw_video_tiles(tiles, scale)?;
        // The desktop skips unsupported frames. A snapshot must include every requested tile.
        ensure!(self.pipeline.planes.values().all(|views| views.is_ok()), "WARP failed to bind NV12 planes");
        self.pipeline.render_egui(meshes, delta, scale)?;

        let (width, height) = self.dimensions();
        let stride = width as usize * 4;
        let mut rgba = vec![0u8; stride * height as usize];
        let ctx = &self.pipeline.context;
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            ctx.CopyResource(&self.staging, &self.color);
            ctx.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            // RowPitch includes driver padding. Copy only the visible BGRA pixels.
            for (y, row) in rgba.chunks_exact_mut(stride).enumerate() {
                let src = map.pData.cast::<u8>().add(y * map.RowPitch as usize);
                ptr::copy_nonoverlapping(src, row.as_mut_ptr(), stride);
            }
            ctx.Unmap(&self.staging, 0);
        }
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
            pixel[3] = 255;
        }
        Ok(rgba)
    }
}

// Deterministic source frames, before encoding. All scaling, masking and HUD
// compositing are left to the regular video and GUI shaders.
#[cfg(test)]
fn demo_rgb(x: f32, y: f32, variant: u8) -> [f32; 3] {
    let dx = x - 0.5;
    let dy = y - 0.5;
    let vignette = 1. - 1.25 * (dx * dx + dy * dy);
    let glow = |u: f32, v: f32| 1. / (1. + u * u + v * v);
    let rgb = match variant {
        0 => {
            // Customs: mist behind a corrugated warehouse, twin stacks and a pipe bridge.
            let mist = 64. * glow((x - 0.64) * 3., (y - 0.53) * 4.);
            let stack = ((x - 0.62).abs() < 0.012 && y > 0.13)
                || ((x - 0.68).abs() < 0.009 && y > 0.21);
            let bridge = x > 0.4 && ((0.46..0.49).contains(&y)
                || (y > 0.49 && (x * 8.).fract() < 0.06));
            if y > 0.69 {
                let road = mist * 0.55 + 15. * glow((x - 0.56) * 8., (y - 0.75) * 5.);
                [15. + road, 19. + road, 17. + road]
            } else if x < 0.44 && y > 0.24 + (x - 0.2).abs() * 0.65 {
                let rib = (x * 90.).fract() * 6.;
                if (0.42..0.47).contains(&y) && (x * 26.).fract() < 0.8 {
                    [85., 81., 56.]
                } else {
                    [25. + rib, 31. + rib, 26. + rib]
                }
            } else if stack || bridge || (x > 0.77 && y > 0.37) {
                [29., 35., 33.]
            } else {
                [49. + mist, 62. + mist, 66. + mist * 0.55]
            }
        }
        1 => {
            // Streets: stepped apartment blocks, amber windows and wet asphalt.
            let block = (x * 9.).floor();
            let roof = 0.54 - dx.abs() * 0.86 + 0.055 * (block * 4.).sin();
            let lamp = glow((x - 0.53) * 14., (y - 0.63) * 7.);
            if y > 0.68 {
                let reflection = 88. * glow((x - 0.53) * 24., (y - 0.68) * 5.);
                [24. + reflection, 32. + reflection * 0.54, 44. + reflection * 0.2]
            } else if y > roof {
                let u = x * 36.;
                let v = (y - roof) * 14.;
                let lit = (u.floor() * 31. + v.floor() * 13.).sin() > 0.65;
                if lit && (0.25..0.7).contains(&u.fract()) && (0.3..0.81).contains(&v.fract()) {
                    [205., 143., 74.]
                } else {
                    [22. + 164. * lamp, 29. + 83. * lamp, 44. + 24. * lamp]
                }
            } else {
                [46. + 169. * y, 68. + 76. * y, 108. + 28. * y]
            }
        }
        _ => {
            // Labs: a steel corridor with recessed lights and repeating door frames.
            let depth = (dx.abs() * 1.4).max(dy.abs()).max(0.08);
            let panel = (1. / depth).fract();
            let light = glow(dx * 6., dy * 4.);
            let steel = if depth <= 0.08 {
                18. + 66. * light
            } else if dy < 0. && dx.abs() < depth * 0.34 && panel < 0.26 {
                205.
            } else if panel < 0.09 || (dy / depth - 0.4).abs() < 0.05 {
                14.
            } else {
                24. + 24. * panel + 54. * light
            };
            [steel * 0.71, steel * 0.91, steel * 1.09]
        }
    };
    rgb.map(|c| c * vignette)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opposite_edges_snap_independently_at_fractional_dpi() {
        for scale in [1.0, 1.25, 1.5] {
            let left = tile_viewport(TileRect {
                x: 8.25 * scale, y: 44.25 * scale, width: 251.25 * scale, height: 141.25 * scale,
            });
            let right = tile_viewport(TileRect {
                x: 267.5 * scale, y: 44.25 * scale, width: 251.25 * scale, height: 141.25 * scale,
            });
            assert_eq!(right.TopLeftX - (left.TopLeftX + left.Width), 8.0 * scale);
            assert_eq!(left.TopLeftY + left.Height, (185.5 * scale).round());
        }
    }
}
