//! One flip chain, one immediate context. All draws and decoded-surface copies
//! run on the window thread. The capture worker only uses the video processor.
use std::{collections::HashMap, mem::{size_of, size_of_val}, ptr, slice};

use anyhow::{ensure, Context, Result};
use egui::{epaint::Primitive, ClippedPrimitive, ImageData, TextureId, TexturesDelta};
use hanggang_core::domain::TileRect;
use windows::{
    core::{s, Interface, PCSTR},
    Win32::{
        Foundation::{HMODULE, HWND, RECT},
        Graphics::{
            Direct3D::{
                Fxc::D3DCompile, ID3DBlob, D3D11_SRV_DIMENSION_TEXTURE2D, D3D_DRIVER_TYPE_HARDWARE,
                D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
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
    float3 bg = float3(8.0/255.0, 8.0/255.0, 10.0/255.0);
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

fn create_device(flags: D3D11_CREATE_DEVICE_FLAG) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), flags, None, D3D11_SDK_VERSION,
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
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    chain: IDXGISwapChain1,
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
        let (device, context) = create_device(flags | D3D11_CREATE_DEVICE_VIDEO_SUPPORT)
            .or_else(|_| create_device(flags))?;
        let hwnd = HWND(hwnd as _);
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width, Height: height, Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT, BufferCount: 2,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        let mut raster = None;
        let mut sampler = None;
        let mut blend = None;
        let chain = unsafe {
            let factory: IDXGIFactory2 = device.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
            let chain = factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)?;
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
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
            chain
        };
        let tile = Program::new(&device, &compile(s!("tileVS"), s!("vs_5_0"))?, s!("tilePS"))?;
        let gui = Gui::new(&device)?;
        Ok(Self {
            device, context, chain, target: None, dimensions: (width, height),
            sampler: sampler.context("sampler")?, raster: raster.context("rasterizer")?,
            blend: blend.context("blend")?, tile, tile_geometry: DynamicBuffer::default(),
            last_geometry: [0.; 4], gui, planes: HashMap::new(),
        })
    }

    pub fn device(&self) -> &ID3D11Device { &self.device }
    pub fn context(&self) -> &ID3D11DeviceContext { &self.context }

    pub fn release_tiles(&mut self) {
        self.planes.clear();
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        if width == 0 || height == 0 || self.dimensions == (width, height) {
            return Ok(());
        }
        unsafe {
            self.context.OMSetRenderTargets(None, None);
            self.target = None;
            self.chain.ResizeBuffers(0, width, height, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
        }
        self.dimensions = (width, height);
        Ok(())
    }

    pub fn draw_video_tiles(&mut self, tiles: &[(TileRect, &ID3D11Texture2D)], scale_factor: f32)
        -> Result<()>
    {
        let ctx = &self.context;
        let (width, height) = self.dimensions;
        self.planes.retain(|key, _| tiles.iter().any(|(_, t)| t.as_raw() as usize == *key));
        unsafe {
            if self.target.is_none() {
                let back: ID3D11Texture2D = self.chain.GetBuffer(0)?;
                self.device.CreateRenderTargetView(&back, None, Some(&mut self.target))?;
            }
            ctx.OMSetRenderTargets(Some(std::slice::from_ref(&self.target)), None);
            ctx.ClearRenderTargetView(
                self.target.as_ref().context("backbuffer")?,
                &[8.0 / 255.0, 8.0 / 255.0, 10.0 / 255.0, 1.0],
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
                let geometry = [vp.Width, vp.Height, 8.0 * scale_factor, 0.0];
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

    pub fn render_egui(&mut self, meshes: &[ClippedPrimitive], delta: TexturesDelta, scale: f32)
        -> Result<()>
    {
        self.gui.paint(&self.device, &self.context, self.dimensions, meshes, delta, scale)?;
        unsafe { self.chain.Present(1, DXGI_PRESENT(0)).ok()? };
        Ok(())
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
