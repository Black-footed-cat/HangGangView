//! H.264 access units travel in Annex B format. The encoder owns its input
//! surfaces until ProcessInput transfers them to the MFT. Decoders copy out
//! before releasing the sample, including the slice of a DXVA texture array.
use std::{collections::VecDeque, mem::ManuallyDrop, ptr, slice, sync::Arc};

use anyhow::{bail, ensure, Context, Result};
use bytes::Bytes;
use hanggang_core::{
    domain::StreamPreset,
    protocol::{VideoFramePacket, MAX_VIDEO_PAYLOAD},
};
use windows::{
    core::{Interface, GUID, VARIANT},
    Win32::{
        Foundation::RECT,
        Graphics::{Direct3D11::*, Dxgi::Common::*},
        Media::MediaFoundation::*,
        System::Com::CoTaskMemFree,
    },
};

/// Balances each Media Foundation startup, including independently retiring workers.
pub struct MediaFoundation;

impl MediaFoundation {
    pub fn start() -> Result<Self> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)? };
        Ok(Self)
    }
}

impl Drop for MediaFoundation {
    fn drop(&mut self) {
        unsafe { let _ = MFShutdown(); }
    }
}

fn manager(device: &ID3D11Device) -> Result<IMFDXGIDeviceManager> {
    let mut token = 0;
    let mut manager = None;
    unsafe {
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager = manager.context("DXGI device manager")?;
        manager.ResetDevice(device, token)?;
        Ok(manager)
    }
}

fn nv12(device: &ID3D11Device, preset: StreamPreset, bind: u32) -> Result<ID3D11Texture2D> {
    let staging = bind == 0;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: preset.width(), Height: preset.height(), ArraySize: 1, MipLevels: 1,
        Format: DXGI_FORMAT_NV12, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: if staging { D3D11_USAGE_STAGING } else { D3D11_USAGE_DEFAULT },
        CPUAccessFlags: if staging { D3D11_CPU_ACCESS_READ.0 as u32 } else { 0 },
        BindFlags: bind, MiscFlags: 0,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    texture.context("NV12 texture")
}

type OutputSurface = (Arc<ID3D11Texture2D>, ID3D11VideoProcessorOutputView);

struct GpuBgraToNv12 {
    input_view: Option<(usize, ID3D11VideoProcessorInputView)>,
    outputs: [Option<OutputSurface>; 2],
    next: usize,
    source: (u32, u32),
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

// Presets are multiples of four. Keep both margins equal and chroma-aligned.
fn aspect_fit((w, h): (u32, u32), dst_w: u32, dst_h: u32) -> RECT {
    let scale = (f64::from(dst_w) / f64::from(w)).min(f64::from(dst_h) / f64::from(h));
    let scaled = |n: u32| ((f64::from(n) * scale / 4.0).round() as u32).max(1) * 4;
    let width = scaled(w);
    let height = scaled(h);
    let left = (dst_w - width) / 2;
    let top = (dst_h - height) / 2;
    RECT {
        left: left as i32, top: top as i32,
        right: (left + width) as i32, bottom: (top + height) as i32,
    }
}

impl GpuBgraToNv12 {
    fn new(device: &ID3D11Device, context: &ID3D11DeviceContext, source: (u32, u32),
           preset: StreamPreset) -> Result<Self> {
        let device: ID3D11VideoDevice = device.cast()?;
        let context: ID3D11VideoContext = context.cast()?;
        let rate = DXGI_RATIONAL { Numerator: preset.fps(), Denominator: 1 };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate, InputWidth: source.0, InputHeight: source.1,
            OutputFrameRate: rate, OutputWidth: preset.width(), OutputHeight: preset.height(),
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        unsafe {
            let enumerator = device.CreateVideoProcessorEnumerator(&desc)?;
            let processor = device.CreateVideoProcessor(&enumerator, 0)?;
            let src = RECT { left: 0, top: 0, right: source.0 as i32, bottom: source.1 as i32 };
            let dst = aspect_fit(source, preset.width(), preset.height());
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0., G: 0., B: 0., A: 1. },
                },
            };
            context.VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
            context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src));
            context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst));
            // Full-range RGB desktop -> BT.709 (matrix bit 2), nominal 16-235 (bits 4-5).
            context.VideoProcessorSetStreamColorSpace(&processor, 0,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 });
            context.VideoProcessorSetOutputColorSpace(&processor,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (1 << 2) | (1 << 4) });
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            Ok(Self {
                source, device, context, enumerator, processor,
                input_view: None, outputs: [None, None], next: 0,
            })
        }
    }

    fn output(&self, device: &ID3D11Device, preset: StreamPreset) -> Result<OutputSurface> {
        let bind = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        let texture = nv12(device, preset, bind.0 as u32)?;
        let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D, ..Default::default()
        };
        let mut view = None;
        unsafe {
            self.device.CreateVideoProcessorOutputView(&texture, &self.enumerator, &desc, Some(&mut view))?;
        }
        Ok((Arc::new(texture), view.context("video processor output view")?))
    }

    fn convert(
        &mut self, device: &ID3D11Device, preset: StreamPreset, input: &ID3D11Texture2D,
        retained: bool,
    ) -> Result<Option<Arc<ID3D11Texture2D>>> {
        let key = input.as_raw() as usize;
        if self.input_view.as_ref().is_none_or(|(cached, _)| *cached != key) {
            let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D, ..Default::default()
            };
            let mut view = None;
            unsafe {
                self.device.CreateVideoProcessorInputView(input, &self.enumerator, &desc, Some(&mut view))?;
            }
            self.input_view = Some((key, view.context("video processor input view")?));
        }
        let fresh;
        let (texture, dst) = if retained {
            // A DXGI MFT can keep its own COM reference after ProcessInput.
            fresh = self.output(device, preset)?;
            &fresh
        } else {
            // Publication and drawing each hold an Arc. Never overwrite either
            // surface if the UI is more than a frame behind.
            let Some(index) = [self.next, self.next ^ 1].into_iter().find(|&i| {
                self.outputs[i].as_ref().is_none_or(|(tex, _)| Arc::strong_count(tex) == 1)
            }) else { return Ok(None) };
            if self.outputs[index].is_none() {
                self.outputs[index] = Some(self.output(device, preset)?);
            }
            self.next = index ^ 1;
            self.outputs[index].as_ref().context("NV12 ring surface")?
        };
        let (_, src) = self.input_view.as_ref().context("video processor input view")?;
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(), pInputSurface: ManuallyDrop::new(Some(src.clone())), ..Default::default()
        };
        unsafe {
            let result = self.context.VideoProcessorBlt(&self.processor, dst, 0, slice::from_ref(&stream));
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result?;
        }
        Ok(Some(texture.clone()))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction { Encode(u32), Decode }

fn enumerate(kind: Direction, hardware: bool) -> Result<Vec<IMFActivate>> {
    let flags = if hardware {
        MFT_ENUM_FLAG_HARDWARE.0
    } else {
        MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_ASYNCMFT.0
    };
    let filter = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
    let (category, input, output) = match kind {
        Direction::Encode(_) => (MFT_CATEGORY_VIDEO_ENCODER, None, Some(ptr::from_ref(&filter))),
        Direction::Decode => (MFT_CATEGORY_VIDEO_DECODER, Some(ptr::from_ref(&filter)), None),
    };
    let mut array = ptr::null_mut();
    let mut count = 0;
    unsafe {
        MFTEnumEx(category, MFT_ENUM_FLAG(flags | MFT_ENUM_FLAG_SORTANDFILTER.0),
                  input, output, &mut array, &mut count)?;
        if array.is_null() {
            return Ok(Vec::new());
        }
        // MFTEnumEx gives us one reference per entry and a CoTaskMem array.
        let items = slice::from_raw_parts_mut(array, count as usize)
            .iter_mut().filter_map(Option::take).collect();
        CoTaskMemFree(Some(array.cast()));
        Ok(items)
    }
}

fn media_type(preset: StreamPreset, format: GUID) -> Result<IMFMediaType> {
    let pair = |a: u32, b: u32| (u64::from(a) << 32) | u64::from(b);
    unsafe {
        let ty = MFCreateMediaType()?;
        ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        ty.SetGUID(&MF_MT_SUBTYPE, &format)?;
        ty.SetUINT64(&MF_MT_FRAME_SIZE, pair(preset.width(), preset.height()))?;
        ty.SetUINT64(&MF_MT_FRAME_RATE, pair(preset.fps(), 1))?;
        ty.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        ty.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        if format == MFVideoFormat_NV12 {
            ty.SetUINT32(&MF_MT_DEFAULT_STRIDE, preset.width())?;
            ty.SetUINT32(&MF_MT_SAMPLE_SIZE, image_bytes(preset))?;
            ty.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
            ty.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        }
        Ok(ty)
    }
}

fn image_bytes(preset: StreamPreset) -> u32 {
    preset.width() * preset.height() * 3 / 2
}

fn property(api: &ICodecAPI, key: &GUID, value: impl Into<VARIANT>) -> bool {
    unsafe { api.SetValue(key, &value.into()).is_ok() }
}

pub fn scaled_bitrate_kbps(preset: StreamPreset, receivers: usize) -> u32 {
    let base = preset.bitrate_kbps();
    match receivers {
        0 | 1 => base,
        2 => (base * 72 / 100).clamp(1_800, 7_500).min(base),
        _ => (base * 55 / 100).clamp(1_800, 5_500).min(base),
    }
}

fn configure_encoder_with_bitrate(
    mft: &IMFTransform, preset: StreamPreset, bitrate_kbps: u32, profile: eAVEncH264VProfile,
) -> Result<()> {
    let bitrate = bitrate_kbps * 1000;
    if let Ok(api) = mft.cast::<ICodecAPI>() {
        property(&api, &CODECAPI_AVLowLatencyMode, true);
        property(&api, &CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR.0 as u32);
        property(&api, &CODECAPI_AVEncCommonMeanBitRate, bitrate);
        property(&api, &CODECAPI_AVEncMPVGOPSize, preset.fps() * 2);
        property(&api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0u32);
    }
    unsafe {
        let output = media_type(preset, MFVideoFormat_H264)?;
        output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile.0 as u32)?;
        mft.SetOutputType(0, &output, 0)?;
        mft.SetInputType(0, &media_type(preset, MFVideoFormat_NV12)?, 0)?;
    }
    Ok(())
}

fn select_output(mft: &IMFTransform, kind: Direction) -> Result<()> {
    let wanted = match kind {
        Direction::Decode => MFVideoFormat_NV12,
        Direction::Encode(_) => MFVideoFormat_H264,
    };
    unsafe {
        for index in 0..64 {
            let ty = mft.GetOutputAvailableType(0, index)?;
            if ty.GetGUID(&MF_MT_SUBTYPE)? == wanted && mft.SetOutputType(0, &ty, 0).is_ok() {
                return Ok(());
            }
        }
    }
    bail!("unsupported H.264 output")
}

fn sample_with(buffer: &IMFMediaBuffer) -> Result<IMFSample> {
    unsafe {
        let sample = MFCreateSample()?;
        sample.AddBuffer(buffer)?;
        Ok(sample)
    }
}

fn compressed(bytes: &[u8]) -> Result<IMFSample> {
    ensure!(!bytes.is_empty() && bytes.len() <= MAX_VIDEO_PAYLOAD, "invalid H.264 sample");
    memory_sample(bytes)
}

fn memory_sample(bytes: &[u8]) -> Result<IMFSample> {
    unsafe {
        let buffer = MFCreateMemoryBuffer(bytes.len() as u32)?;
        let mut dest = ptr::null_mut();
        buffer.Lock(&mut dest, None, None)?;
        ptr::copy_nonoverlapping(bytes.as_ptr(), dest, bytes.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(bytes.len() as u32)?;
        sample_with(&buffer)
    }
}

fn read_buffer<T>(sample: &IMFSample, read: impl FnOnce(&[u8]) -> Result<T>) -> Result<T> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut data = ptr::null_mut();
        let mut size = 0;
        buffer.Lock(&mut data, None, Some(&mut size))?;
        let result = if data.is_null() || size == 0 {
            Err(anyhow::anyhow!("empty media buffer"))
        } else {
            read(slice::from_raw_parts(data, size as usize))
        };
        buffer.Unlock()?;
        result
    }
}

struct Transform {
    mft: IMFTransform,
    activation: IMFActivate,
    manager: Option<IMFDXGIDeviceManager>,
    events: Option<IMFMediaEventGenerator>,
    input_credit: usize,
    output_credit: usize,
    sync_pending: bool,
    output_changed: bool,
    kind: Direction,
    preset: StreamPreset,
}

impl Transform {
    fn open(device: &ID3D11Device, preset: StreamPreset, kind: Direction, cpu: bool) -> Result<Self> {
        let dxgi = manager(device).ok();
        for hardware in [true, false] {
            if hardware && cpu {
                continue;
            }
            for activation in enumerate(kind, hardware).unwrap_or_default() {
                // The Microsoft inbox decoder is a synchronous MFT with optional DXVA.
                let gpu = !cpu && (hardware || kind == Direction::Decode);
                let manager = if gpu { dxgi.as_ref() } else { None };
                let main = eAVEncH264VProfile_Main;
                let attempts = if hardware && matches!(kind, Direction::Encode(_)) {
                    [Some((manager, eAVEncH264VProfile_High)), Some((manager, main))]
                } else if !hardware && manager.is_some() {
                    // Retry the inbox decoder without DXVA.
                    [Some((manager, main)), Some((None, main))]
                } else {
                    [Some((manager, main)), None]
                };
                for (device_manager, profile) in attempts.into_iter().flatten() {
                    match Self::activate(&activation, preset, kind, device_manager, profile) {
                        Ok(transform) => return Ok(transform),
                        Err(error) => {
                            tracing::debug!(%error, hardware, ?profile, "MFT negotiation failed");
                            unsafe { let _ = activation.ShutdownObject(); }
                        }
                    }
                }
            }
        }
        bail!("사용할 수 있는 H.264 코덱이 없습니다")
    }

    fn activate(activation: &IMFActivate, preset: StreamPreset, kind: Direction,
                dxgi: Option<&IMFDXGIDeviceManager>, profile: eAVEncH264VProfile) -> Result<Self> {
        unsafe {
            let mft: IMFTransform = activation.ActivateObject()?;
            let mut events = None;
            if let Ok(attrs) = mft.GetAttributes() {
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) == 1 {
                    attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                    events = Some(mft.cast()?);
                }
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            let manager = dxgi.filter(|mgr| {
                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize).is_ok()
            }).cloned();
            match kind {
                Direction::Encode(kbps) => configure_encoder_with_bitrate(&mft, preset, kbps, profile)?,
                Direction::Decode => {
                    if let Ok(api) = mft.cast::<ICodecAPI>() {
                        property(&api, &CODECAPI_AVLowLatencyMode, true);
                    }
                    mft.SetInputType(0, &media_type(preset, MFVideoFormat_H264)?, 0)?;
                    select_output(&mft, kind)?;
                }
            }
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                mft, activation: activation.clone(), manager, events, input_credit: 0,
                output_credit: 0, sync_pending: false, output_changed: false, kind, preset,
            })
        }
    }

    fn poll_events(&mut self) -> Result<()> {
        let Some(events) = &self.events else { return Ok(()) };
        unsafe {
            loop {
                let event = match events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(event) => event,
                    Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(err) => return Err(err.into()),
                };
                event.GetStatus()?.ok()?;
                let ty = event.GetType()?;
                if ty == METransformNeedInput.0 as u32 {
                    self.input_credit += 1;
                } else if ty == METransformHaveOutput.0 as u32 {
                    self.output_credit += 1;
                } else if ty == MEError.0 as u32 {
                    bail!("asynchronous H.264 transform failed");
                }
            }
        }
        Ok(())
    }

    fn can_input(&self) -> bool {
        self.events.is_none() || self.input_credit > 0
    }

    fn submit(&mut self, sample: &IMFSample, timestamp_us: u64) -> Result<bool> {
        unsafe {
            sample.SetSampleTime(i64::try_from(timestamp_us)?.saturating_mul(10))?;
            sample.SetSampleDuration(10_000_000 / i64::from(self.preset.fps()))?;
            self.input_credit = self.input_credit.saturating_sub(1);
            self.sync_pending = true;
            match self.mft.ProcessInput(0, sample, 0) {
                Ok(()) => Ok(true),
                Err(error) if error.code() == MF_E_NOTACCEPTING => Ok(false),
                Err(error) => Err(error.into()),
            }
        }
    }

    fn output(&mut self) -> Result<Option<IMFSample>> {
        self.poll_events()?;
        let ready = if self.events.is_some() {
            self.output_credit > 0
        } else {
            self.sync_pending
        };
        if !ready {
            return Ok(None);
        }
        self.output_credit = self.output_credit.saturating_sub(1);
        unsafe {
            for _ in 0..4 {
                let info = self.mft.GetOutputStreamInfo(0)?;
                let provides = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32;
                let can_provide = MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32;
                let sample = if info.dwFlags & (provides | can_provide) != 0 {
                    None
                } else {
                    let size = if info.cbSize != 0 { info.cbSize } else { image_bytes(self.preset) };
                    let buffer = MFCreateAlignedMemoryBuffer(size, info.cbAlignment.saturating_sub(1))?;
                    Some(sample_with(&buffer)?)
                };
                let mut data = MFT_OUTPUT_DATA_BUFFER {
                    pSample: ManuallyDrop::new(sample), ..Default::default()
                };
                let mut status = 0;
                let result = self.mft.ProcessOutput(0, slice::from_mut(&mut data), &mut status);
                // windows-rs projects these two COM fields as ManuallyDrop. Take both
                // even on NEED_MORE_INPUT, format renegotiation, and fatal errors.
                let sample = ManuallyDrop::take(&mut data.pSample);
                ManuallyDrop::drop(&mut data.pEvents);
                match result {
                    Ok(()) if data.dwStatus & 0x300 == 0x300 => return Ok(None),
                    Ok(()) => return Ok(sample),
                    Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        self.sync_pending = false;
                        return Ok(None);
                    }
                    Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        select_output(&self.mft, self.kind)?;
                        self.output_changed = true;
                        // The stream change consumed this METransformHaveOutput.
                        if self.events.is_some() {
                            return Ok(None);
                        }
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        }
        bail!("repeated H.264 stream changes")
    }
}

impl Drop for Transform {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.activation.ShutdownObject();
        }
    }
}

/// Split both three- and four-byte Annex B start codes, retaining the prefix.
fn nals(bytes: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    let mut starts = bytes.windows(3).enumerate()
        .filter(|(_, b)| *b == [0, 0, 1])
        .map(|(i, _)| (if i > 0 && bytes[i - 1] == 0 { i - 1 } else { i }, i + 3))
        .peekable();
    std::iter::from_fn(move || {
        let (start, header) = starts.next()?;
        let end = starts.peek().map_or(bytes.len(), |next| next.0);
        Some((bytes.get(header)? & 0x1f, &bytes[start..end]))
    })
}

#[derive(Default)]
struct ParameterSets {
    sps: Vec<u8>,
    pps: Vec<u8>,
}

impl ParameterSets {
    fn from_output(mft: &IMFTransform) -> Self {
        let mut parameters = Self::default();
        unsafe {
            if let Ok(ty) = mft.GetOutputCurrentType(0) {
                if let Ok(size) = ty.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                    let mut header = vec![0; size as usize];
                    if ty.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None).is_ok() {
                        parameters.inspect(&header);
                    }
                }
            }
        }
        parameters
    }

    fn inspect(&mut self, data: &[u8]) -> (bool, bool, bool) {
        // Compare the SPS independently of the Annex B start-code length.
        fn body(unit: &[u8]) -> &[u8] {
            unit.strip_prefix(&[0, 0, 0, 1]).unwrap_or(&unit[3..])
        }

        let (mut idr, mut sps, mut pps) = (false, false, false);
        for (kind, unit) in nals(data) {
            match kind {
                5 => idr = true,
                7 => {
                    if !self.sps.is_empty() && !pps && body(&self.sps) != body(unit) {
                        self.pps.clear();
                    }
                    self.sps = unit.to_vec();
                    sps = true;
                }
                8 => { self.pps = unit.to_vec(); pps = true; }
                _ => {}
            }
        }
        (idr, sps, pps)
    }

    fn packet(&mut self, data: &[u8]) -> (u8, Bytes) {
        let (idr, sps, pps) = self.inspect(data);
        let recovery = idr && !self.sps.is_empty() && !self.pps.is_empty();
        let flags = if recovery {
            VideoFramePacket::KEYFRAME | VideoFramePacket::SPS_PPS
        } else if !idr && sps && pps {
            VideoFramePacket::SPS_PPS
        } else {
            0
        };
        let mut payload = Vec::with_capacity(data.len());
        if recovery && !(sps && pps) {
            // A partial header must still precede the IDR in SPS, PPS order.
            payload.extend_from_slice(&self.sps);
            payload.extend_from_slice(&self.pps);
            for (kind, unit) in nals(data) {
                if !matches!(kind, 7 | 8) {
                    payload.extend_from_slice(unit);
                }
            }
        } else {
            payload.extend_from_slice(data);
        }
        (flags, payload.into())
    }
}

pub fn fallback_preset(preset: StreamPreset) -> Option<StreamPreset> {
    use StreamPreset::*;
    match preset {
        P1440Fps60 => Some(P1080Fps60),
        P1080Fps60 => Some(P720Fps60),
        P1080Fps30 | P720Fps60 => Some(P720Fps30),
        P720Fps30 => None,
    }
}

// Limited-range BT.709, nearest-neighbour scaling and 2x2 chroma averaging.
// Fixed point coefficients keep the software path independent of the GPU driver.
fn bgra_to_nv12(
    src: &[u8], pitch: usize, source: (u32, u32), dst: &mut [u8], width: u32, height: u32,
) {
    let rect = aspect_fit(source, width, height);
    let w = (rect.right - rect.left) as usize;
    let h = (rect.bottom - rect.top) as usize;
    let stride = width as usize;
    let (luma, chroma) = dst.split_at_mut(stride * height as usize);
    luma.fill(16);
    chroma.fill(128);
    let columns: Vec<_> = (0..w).map(|x| (2 * x + 1) * source.0 as usize / (2 * w) * 4).collect();
    for y in (0..h).step_by(2) {
        let row = (rect.top as usize + y) * stride;
        let rows = [y, y + 1].map(|i| (2 * i + 1) * source.1 as usize / (2 * h) * pitch);
        for x in (0..w).step_by(2) {
            let col = rect.left as usize + x;
            let (mut red, mut green, mut blue) = (0, 0, 0);
            for (dy, offset) in rows.into_iter().enumerate() {
                for dx in 0..2 {
                    let i = offset + columns[x + dx];
                    let (b, g, r) = (i32::from(src[i]), i32::from(src[i+1]), i32::from(src[i+2]));
                    red += r;
                    green += g;
                    blue += b;
                    let value = 11966 * r + 40254 * g + 4064 * b;
                    luma[row + dy * stride + col + dx] = (16 + ((value + 32768) >> 16)) as u8;
                }
            }
            let u = -6596 * red - 22188 * green + 28784 * blue;
            let v = 28784 * red - 26145 * green - 2639 * blue;
            let uv = row / 2 + col;
            chroma[uv] = (128 + ((u + 131072) >> 18)) as u8;
            chroma[uv + 1] = (128 + ((v + 131072) >> 18)) as u8;
        }
    }
}

struct CpuBgraToNv12 {
    source: (u32, u32),
    staging: ID3D11Texture2D,
    pixels: Vec<u8>,
    previews: [Option<Arc<ID3D11Texture2D>>; 2],
    preview_unavailable: bool,
}

impl CpuBgraToNv12 {
    fn new(device: &ID3D11Device, source: (u32, u32), preset: StreamPreset) -> Result<Self> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: source.0, Height: source.1, ArraySize: 1, MipLevels: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let mut staging = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging))? };
        Ok(Self {
            source, staging: staging.context("BGRA staging")?,
            pixels: vec![0; image_bytes(preset) as usize],
            previews: [None, None], preview_unavailable: false,
        })
    }

    fn convert(
        &mut self, device: &ID3D11Device, ctx: &ID3D11DeviceContext, src: &ID3D11Texture2D,
        preset: StreamPreset, preview_needed: bool,
    ) -> Result<Option<Arc<ID3D11Texture2D>>> {
        let region = D3D11_BOX {
            left: 0, top: 0, front: 0, right: self.source.0, bottom: self.source.1, back: 1,
        };
        unsafe {
            ctx.CopySubresourceRegion(&self.staging, 0, 0, 0, 0, src, 0, Some(&region));
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let pitch = map.RowPitch as usize;
            let len = (self.source.1 as usize - 1) * pitch + self.source.0 as usize * 4;
            let data = slice::from_raw_parts(map.pData.cast::<u8>(), len);
            bgra_to_nv12(data, pitch, self.source, &mut self.pixels, preset.width(), preset.height());
            ctx.Unmap(&self.staging, 0);
        }
        if !preview_needed || self.preview_unavailable {
            return Ok(None);
        }
        let Some(slot) = self.previews.iter_mut().find(|slot| {
            slot.as_ref().is_none_or(|tex| Arc::strong_count(tex) == 1)
        }) else { return Ok(None) };
        if slot.is_none() {
            match nv12(device, preset, D3D11_BIND_SHADER_RESOURCE.0 as u32) {
                Ok(texture) => *slot = Some(Arc::new(texture)),
                Err(error) if crate::renderer::is_device_lost(&error) => return Err(error),
                Err(error) => {
                    tracing::warn!(%error, "NV12 preview unavailable, continuing software encode");
                    self.preview_unavailable = true;
                    return Ok(None);
                }
            }
        }
        let texture = slot.as_ref().context("software preview texture")?;
        unsafe {
            ctx.UpdateSubresource(texture.as_ref(), 0, None, self.pixels.as_ptr().cast(), preset.width(), 0);
        }
        Ok(Some(texture.clone()))
    }
}

// Preview and encoding share conversion, but only an encoder builds MF samples.
pub struct FrameConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    preset: StreamPreset,
    gpu: Option<GpuBgraToNv12>,
    cpu: Option<CpuBgraToNv12>,
}

impl FrameConverter {
    pub fn new(device: &ID3D11Device, context: &ID3D11DeviceContext, preset: StreamPreset) -> Self {
        Self {
            device: device.clone(), context: context.clone(), preset, gpu: None, cpu: None,
        }
    }

    fn gpu_convert(
        &mut self, bgra: &ID3D11Texture2D, source: (u32, u32), retained: bool,
    ) -> Result<Option<Arc<ID3D11Texture2D>>> {
        if self.gpu.as_ref().is_none_or(|s| s.source != source) {
            self.gpu = Some(GpuBgraToNv12::new(&self.device, &self.context, source, self.preset)?);
        }
        self.gpu.as_mut().context("video processor")?.convert(&self.device, self.preset, bgra, retained)
    }

    fn convert(
        &mut self, bgra: &ID3D11Texture2D, source: (u32, u32), retained: bool, preview_needed: bool,
    ) -> Result<Option<Arc<ID3D11Texture2D>>> {
        if self.cpu.is_none() {
            match self.gpu_convert(bgra, source, retained) {
                Ok(texture) => return Ok(texture),
                Err(error) if crate::renderer::is_device_lost(&error) => return Err(error),
                Err(error) => {
                    tracing::warn!(%error, "switching to software BGRA conversion");
                    self.gpu = None;
                }
            }
        }
        if self.cpu.as_ref().is_none_or(|s| s.source != source) {
            self.cpu = Some(CpuBgraToNv12::new(&self.device, source, self.preset)?);
        }
        self.cpu.as_mut().context("software scaler")?.convert(
            &self.device, &self.context, bgra, self.preset, preview_needed,
        )
    }

    pub fn preview(
        &mut self, bgra: &ID3D11Texture2D, source: (u32, u32),
    ) -> Result<Option<Arc<ID3D11Texture2D>>> {
        // A driver that cannot create NV12 shader resources cannot display
        // this preview. Avoid repeating the CPU readback until the size changes.
        if self.cpu.as_ref().is_some_and(|cpu| cpu.source == source && cpu.preview_unavailable) {
            return Ok(None);
        }
        self.convert(bgra, source, false, true)
    }
}

pub struct VideoEncoder {
    converter: FrameConverter,
    transform: Transform,
    staging: Option<ID3D11Texture2D>,
    parameters: ParameterSets,
    ready: VecDeque<VideoFramePacket>,
    force: bool,
    discard_inter_frames: bool,
    oversize_streak: u8,
    in_flight: usize,
    seq: u32,
    last_preview: Option<Arc<ID3D11Texture2D>>,
    last_bitrate_kbps: u32,
}

impl VideoEncoder {
    pub fn new(
        device: &ID3D11Device, context: &ID3D11DeviceContext, preset: StreamPreset,
        cpu: bool, bitrate_kbps: u32,
    ) -> Result<Self> {
        let transform = Transform::open(device, preset, Direction::Encode(bitrate_kbps), cpu)?;
        let parameters = ParameterSets::from_output(&transform.mft);
        Ok(Self {
            converter: FrameConverter::new(device, context, preset), transform, parameters,
            staging: None, ready: VecDeque::new(), force: true, in_flight: 0, seq: 0,
            discard_inter_frames: true, oversize_streak: 0, last_preview: None,
            last_bitrate_kbps: bitrate_kbps,
        })
    }

    pub fn set_target_bitrate_kbps(&mut self, bitrate_kbps: u32) -> bool {
        if self.last_bitrate_kbps == bitrate_kbps {
            return true;
        }
        let accepted = self.transform.mft.cast::<ICodecAPI>().is_ok_and(|api| {
            property(&api, &CODECAPI_AVEncCommonMeanBitRate, bitrate_kbps * 1000)
        });
        if accepted {
            self.last_bitrate_kbps = bitrate_kbps;
        }
        accepted
    }

    pub fn request_keyframe(&mut self) {
        self.force = true;
    }

    pub fn needs_keyframe(&self) -> bool {
        self.force
    }

    pub fn needs_lower_preset(&self) -> bool {
        self.oversize_streak >= 3
    }

    pub fn take_preview(&mut self) -> Option<Arc<ID3D11Texture2D>> {
        self.last_preview.take()
    }

    fn input(&mut self, texture: &ID3D11Texture2D) -> Result<IMFSample> {
        let preset = self.transform.preset;
        let size = image_bytes(preset);
        unsafe {
            let buffer = if self.transform.manager.is_some() {
                MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)?
            } else {
                if self.staging.is_none() {
                    self.staging = Some(nv12(&self.converter.device, preset, 0)?);
                }
                let staging = self.staging.as_ref().context("NV12 staging")?;
                self.converter.context.CopyResource(staging, texture);
                let buffer = MFCreateMemoryBuffer(size)?;
                let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                self.converter.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
                let mut dst = ptr::null_mut();
                let locked = buffer.Lock(&mut dst, None, None);
                if locked.is_ok() {
                    let width = preset.width() as usize;
                    for row in 0..size as usize / width {
                        let src = map.pData.cast::<u8>().add(row * map.RowPitch as usize);
                        ptr::copy_nonoverlapping(src, dst.add(row * width), width);
                    }
                }
                self.converter.context.Unmap(staging, 0);
                locked?;
                buffer.Unlock()?;
                buffer
            };
            buffer.SetCurrentLength(size)?;
            sample_with(&buffer)
        }
    }

    fn prepare_input(
        &mut self, bgra: &ID3D11Texture2D, source: (u32, u32), preview_needed: bool,
    ) -> Result<Option<IMFSample>> {
        let dxgi = self.transform.manager.is_some();
        let texture = self.converter.convert(bgra, source, dxgi, preview_needed)?;
        let sample = if let Some(cpu) = &self.converter.cpu {
            if dxgi {
                self.transform = Transform::open(
                    &self.converter.device, self.transform.preset, Direction::Encode(self.last_bitrate_kbps), true,
                )?;
                self.parameters = ParameterSets::from_output(&self.transform.mft);
                self.ready.clear();
                self.in_flight = 0;
                self.force = true;
                self.discard_inter_frames = true;
                self.staging = None;
            }
            if !self.transform.can_input() {
                return Ok(None);
            }
            memory_sample(&cpu.pixels)?
        } else if let Some(surface) = &texture {
            self.input(surface)?
        } else {
            return Ok(None);
        };
        if let Some(tex) = texture.filter(|_| preview_needed) {
            self.last_preview = Some(tex);
        }
        Ok(Some(sample))
    }

    pub fn encode(
        &mut self, bgra_tex: &ID3D11Texture2D, src_w: u32, src_h: u32,
        timestamp_us: u64, preview_needed: bool,
    ) -> Result<(bool, Option<VideoFramePacket>)> {
        self.transform.poll_events()?;
        let mut accepted = false;
        if self.transform.can_input() {
            let Some(sample) = self.prepare_input(bgra_tex, (src_w, src_h), preview_needed)? else {
                return Ok((false, self.poll()?));
            };
            if self.force {
                if let Ok(api) = self.transform.mft.cast::<ICodecAPI>() {
                    property(&api, &CODECAPI_AVEncVideoForceKeyFrame, 1u32);
                }
            }
            if self.transform.submit(&sample, timestamp_us)? {
                accepted = true;
                self.in_flight += 1;
            }
        }
        Ok((accepted, self.poll()?))
    }

    pub fn output_pending(&self) -> bool {
        !self.ready.is_empty() || (self.transform.events.is_some() && self.in_flight > 0)
    }

    pub fn poll(&mut self) -> Result<Option<VideoFramePacket>> {
        let preset = self.transform.preset;
        loop {
            let sample = self.transform.output()?;
            if std::mem::take(&mut self.transform.output_changed) {
                self.parameters = ParameterSets::from_output(&self.transform.mft);
                self.force = true;
            }
            let Some(sample) = sample else { break };
            self.in_flight = self.in_flight.saturating_sub(1);
            let time = unsafe { sample.GetSampleTime()? };
            let (flags, payload) = read_buffer(&sample, |bytes| Ok(self.parameters.packet(bytes)))?;
            if payload.len() > MAX_VIDEO_PAYLOAD {
                self.oversize_streak = self.oversize_streak.saturating_add(1);
                if self.needs_lower_preset() {
                    bail!("repeated oversized access unit");
                }
                tracing::warn!(bytes = payload.len(), "dropping oversized H.264 access unit");
                self.discard_inter_frames = true;
                self.request_keyframe();
                return Ok(None);
            }
            if flags & VideoFramePacket::KEYFRAME != 0 {
                self.force = false;
                self.discard_inter_frames = false;
            } else if self.discard_inter_frames {
                // Queued inter-frames can still reference a dropped access unit.
                continue;
            }
            self.oversize_streak = 0;
            self.ready.push_back(VideoFramePacket {
                width: preset.width() as u16, height: preset.height() as u16, flags,
                seq: self.seq, timestamp_us: time.max(0) as u64 / 10, payload,
            });
            self.seq = self.seq.wrapping_add(1);
        }
        Ok(self.ready.pop_front())
    }
}

pub struct DecodedFrame {
    pub texture: Arc<ID3D11Texture2D>,
    pub width: u32,
    pub height: u32,
}

pub struct VideoDecoder {
    context: ID3D11DeviceContext,
    texture: Arc<ID3D11Texture2D>,
    transform: Transform,
    pending: VecDeque<VideoFramePacket>,
    next_seq: Option<u32>,
}

impl VideoDecoder {
    // Allow the full startup burst (200 ms at 60 fps) while the MFT grants input credit.
    pub const INPUT_CAPACITY: usize = 12;

    pub fn new(device: &ID3D11Device, context: &ID3D11DeviceContext, preset: StreamPreset,
               cpu: bool) -> Result<Self> {
        Ok(Self {
            transform: Transform::open(device, preset, Direction::Decode, cpu)?,
            context: context.clone(),
            texture: Arc::new(nv12(device, preset, D3D11_BIND_SHADER_RESOURCE.0 as u32)?),
            pending: VecDeque::new(), next_seq: None,
        })
    }

    pub fn is_hardware(&self) -> bool {
        // Transform::activate retains the manager only if the MFT accepted it.
        self.transform.manager.is_some()
    }

    pub fn has_gap(&self, packet: &VideoFramePacket) -> bool {
        !packet.is_keyframe() && self.next_seq.is_some_and(|seq| seq != packet.seq)
    }

    pub fn decode(&mut self, packet: &VideoFramePacket) -> Result<Option<DecodedFrame>> {
        let preset = self.transform.preset;
        ensure!(u32::from(packet.width) == preset.width() && u32::from(packet.height) == preset.height(),
                "stream size changed");
        let idr = packet.is_keyframe() && nals(&packet.payload).any(|(kind, _)| kind == 5);
        if !idr && self.next_seq.is_none() {
            return Ok(None);
        }
        ensure!(idr || self.next_seq == Some(packet.seq), "missing video frame");
        ensure!(self.pending.len() < Self::INPUT_CAPACITY, "decoder backlog");
        self.next_seq = Some(packet.seq.wrapping_add(1));
        self.pending.push_back(packet.clone());
        self.poll()
    }

    pub fn poll(&mut self) -> Result<Option<DecodedFrame>> {
        let preset = self.transform.preset;
        let mut frame = None;
        loop {
            while let Some(sample) = self.transform.output()? {
                self.copy(&sample)?;
                frame = Some(DecodedFrame {
                    texture: self.texture.clone(), width: preset.width(), height: preset.height(),
                });
            }
            if !self.transform.can_input() {
                break;
            }
            let Some(packet) = self.pending.pop_front() else { break };
            let sample = compressed(&packet.payload)?;
            if !self.transform.submit(&sample, packet.timestamp_us)? {
                // Keep reference frames in order while the MFT drains.
                self.pending.push_front(packet);
                break;
            }
        }
        Ok(frame)
    }

    fn copy(&self, sample: &IMFSample) -> Result<()> {
        let preset = self.transform.preset;
        let (width, height) = (preset.width(), preset.height());
        unsafe {
            let buffer = sample.GetBufferByIndex(0)?;
            if let Ok(dxgi) = buffer.cast::<IMFDXGIBuffer>() {
                let mut raw = ptr::null_mut();
                dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
                ensure!(!raw.is_null(), "missing DXVA texture");
                let src = ID3D11Texture2D::from_raw(raw);
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                src.GetDesc(&mut desc);
                ensure!(desc.Format == DXGI_FORMAT_NV12 && desc.Width >= width && desc.Height >= height,
                        "unexpected DXVA output");
                let region = D3D11_BOX {
                    left: 0, top: 0, front: 0, right: width, bottom: height, back: 1,
                };
                self.context.CopySubresourceRegion(
                    self.texture.as_ref(), 0, 0, 0, 0, &src, dxgi.GetSubresourceIndex()?, Some(&region),
                );
                return Ok(());
            }

            // Some decoders pad 1080-line output to 1088, including in system memory.
            let output = self.transform.mft.GetOutputCurrentType(0)?;
            let stride = output.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(width);
            let rows = output.GetUINT64(&MF_MT_FRAME_SIZE).map_or(height, |size| size as u32);
            ensure!(stride >= width && stride <= 16384 && (height..=4096).contains(&rows),
                    "invalid decoder stride");
            read_buffer(sample, |data| {
                let pitch = stride as usize;
                let y = height as usize * pitch;
                let uv = rows as usize * pitch;
                ensure!(data.len() >= uv + y / 2, "truncated NV12 sample");
                if y == uv {
                    self.context.UpdateSubresource(self.texture.as_ref(), 0, None, data.as_ptr().cast(), stride, 0);
                } else {
                    let packed = [&data[..y], &data[uv..uv + y / 2]].concat();
                    self.context.UpdateSubresource(self.texture.as_ref(), 0, None, packed.as_ptr().cast(), stride, 0);
                }
                Ok(())
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_count_scales_each_preset_with_floor_and_upload_caps() {
        use StreamPreset::*;
        for (preset, base, two, three) in [
            (P720Fps30, 2500, 1800, 1800),
            (P720Fps60, 4500, 3240, 2475),
            (P1080Fps30, 5000, 3600, 2750),
            (P1080Fps60, 8500, 6120, 4675),
            (P1440Fps60, 14000, 7500, 5500),
        ] {
            for (count, expected) in [base, base, two, three, three].into_iter().enumerate() {
                assert_eq!(scaled_bitrate_kbps(preset, count), expected);
            }
        }
    }

    #[test]
    fn software_nv12_uses_video_range_and_interleaved_chroma() {
        for (pixel, y, u, v) in [
            ([0, 0, 0, 255], 16, 128, 128),
            ([255, 255, 255, 255], 235, 128, 128),
            ([0, 0, 255, 255], 63, 102, 240),
            ([255, 0, 0, 255], 32, 240, 118),
        ] {
            let mut dst = [0; 24];
            bgra_to_nv12(&pixel, 4, (1, 1), &mut dst, 4, 4);
            assert_eq!(dst[..16], [y; 16]);
            assert_eq!(dst[16..], [u, v].repeat(4));
        }
    }

    #[test]
    fn fallback_preserves_frame_rate_until_the_last_step() {
        use StreamPreset::*;
        assert_eq!(fallback_preset(P1440Fps60), Some(P1080Fps60));
        assert_eq!(fallback_preset(P1080Fps60), Some(P720Fps60));
        assert_eq!(fallback_preset(P720Fps60), Some(P720Fps30));
        assert_eq!(fallback_preset(P1080Fps30), Some(P720Fps30));
        assert_eq!(fallback_preset(P720Fps30), None);
    }

    #[test]
    fn aspect_fit_centers_on_even_coordinates() {
        for (source, expected) in [
            ((1920, 1080), (0, 0, 1280, 720)),
            ((3440, 1440), (0, 92, 1280, 628)),
            ((1080, 1920), (438, 0, 842, 720)),
        ] {
            let r = aspect_fit(source, 1280, 720);
            assert_eq!((r.left, r.top, r.right, r.bottom), expected);
        }
    }

    #[test]
    fn idr_requires_a_complete_current_pair() {
        let mut cache = ParameterSets::default();
        let idr = [0, 0, 1, 0x65, 44];
        assert_eq!(cache.packet(&idr).0, 0);
        cache.inspect(&[0, 0, 1, 0x67, 22]);
        assert_eq!(cache.packet(&idr).0, 0);
        let (flags, bytes) = cache.packet(&[0, 0, 1, 0x68, 33, 0, 0, 1, 0x65, 44]);
        assert_eq!(flags, VideoFramePacket::KEYFRAME | VideoFramePacket::SPS_PPS);
        assert_eq!(nals(&bytes).map(|(kind, _)| kind).collect::<Vec<_>>(), [7, 8, 5]);
        cache.inspect(&[0, 0, 1, 0x67, 99]);
        assert_eq!(cache.packet(&idr).0, 0);
    }

    #[test]
    fn idr_recovers_parameter_sets_and_preserves_prefixes() {
        let mut cache = ParameterSets::default();
        let headers = [0, 0, 0, 1, 0x67, 22, 0, 0, 1, 0x68, 33];
        let idr = [0, 0, 1, 0x65, 44];
        let (flags, _) = cache.packet(&headers);
        assert_eq!(flags, VideoFramePacket::SPS_PPS);
        let (flags, bytes) = cache.packet(&idr);
        assert_eq!(flags, VideoFramePacket::KEYFRAME | VideoFramePacket::SPS_PPS);
        assert_eq!(&bytes[..], [&headers[..], &idr[..]].concat());
        assert_eq!(cache.packet(&bytes).1, bytes);
        assert_eq!(cache.packet(&[0, 0, 1, 0x41, 55]).0, 0);
    }
}
