use std::{
    mem::size_of,
    path::Path,
    sync::{atomic::{AtomicBool, Ordering}, Arc},
};

use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use windows::{
    core::{factory, IInspectable, Interface, PWSTR},
    Foundation::{EventRegistrationToken, TypedEventHandler},
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    Win32::{
        Foundation::{CloseHandle, BOOL, HWND, LPARAM, RECT},
        Graphics::{
            Direct3D11::*,
            Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED},
            Dxgi::{Common::DXGI_FORMAT_B8G8R8A8_UNORM, IDXGIDevice},
            Gdi::{
                CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject,
                EnumDisplayMonitors, GetDC, GetDIBits, GetMonitorInfoW, ReleaseDC, SelectObject,
                SetBrushOrgEx, SetStretchBltMode, StretchBlt,
                BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HALFTONE, HBITMAP,
                HDC, HMONITOR, MONITORINFO, MONITORINFOEXW, SRCCOPY,
            },
        },
        System::{
            Threading::{
                GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
                PROCESS_QUERY_LIMITED_INFORMATION,
            },
            WinRT::{
                Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
                Graphics::Capture::IGraphicsCaptureItemInterop,
            },
        },
        UI::WindowsAndMessaging::*,
    },
};

#[derive(Clone)]
pub struct CaptureTarget {
    /// HMONITOR for a whole display, HWND for an application window.
    pub hwnd: isize,
    pub is_monitor: bool,
    pub is_minimized: bool,
    pub pid: u32,
    pub title: String,
    pub exe_name: String,
    pub is_game_priority: bool,
}

impl CaptureTarget {
    pub fn minimized_now(&self) -> bool {
        !self.is_monitor && unsafe { IsIconic(HWND(self.hwnd as _)).as_bool() }
    }
}

fn exe_name(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buffer = [0u16; 1024];
        let mut len = buffer.len() as u32;
        let result = QueryFullProcessImageNameW(
            handle, PROCESS_NAME_FORMAT(0), PWSTR(buffer.as_mut_ptr()), &mut len,
        );
        let _ = CloseHandle(handle);
        result.ok()?;
        let path = String::from_utf16_lossy(&buffer[..len as usize]);
        Some(Path::new(&path).file_name()?.to_string_lossy().into_owned())
    }
}

// Picker prefixes are deliberately broader than the names allowed to start capture.
pub fn is_auto_share_game_exe(exe_name: &str) -> bool {
    let name = exe_name.to_ascii_lowercase();
    matches!(
        name.strip_suffix(".exe").unwrap_or(&name),
        "escapefromtarkov" | "escapefromtarkov_be" | "cs2" | "valorant-win64-shipping"
        | "r5apex" | "tslgame" | "eldenring" | "overwatch" | "helldivers2" | "cod"
        | "bf2042" | "bf6" | "arena_breakout_infinite"
    )
}

pub fn monitor_info(monitor: HMONITOR) -> Option<MONITORINFOEXW> {
    let mut info = MONITORINFOEXW {
        monitorInfo: MONITORINFO {
            cbSize: size_of::<MONITORINFOEXW>() as u32,
            ..Default::default()
        },
        ..Default::default()
    };
    // GetMonitorInfoW writes the extended structure when cbSize includes szDevice.
    let ptr = std::ptr::from_mut(&mut info).cast::<MONITORINFO>();
    unsafe { GetMonitorInfoW(monitor, ptr) }.as_bool().then_some(info)
}

fn enumerate_monitors() -> Vec<CaptureTarget> {
    unsafe extern "system" fn visit(
        monitor: HMONITOR, _: HDC, _: *mut RECT, param: LPARAM,
    ) -> BOOL {
        if let Some(info) = monitor_info(monitor) {
            // EnumDisplayMonitors calls synchronously, as does EnumWindows below.
            let targets = &mut *(param.0 as *mut Vec<CaptureTarget>);
            let rect = info.monitorInfo.rcMonitor;
            let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
            if width > 0 && height > 0 {
                let primary = if info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0 {
                    " · 주 화면"
                } else {
                    ""
                };
                let number = targets.len() + 1;
                targets.push(CaptureTarget {
                    hwnd: monitor.0 as isize,
                    is_monitor: true,
                    is_minimized: false,
                    pid: 0,
                    title: format!("모니터 {number}{primary} ({width}×{height})"),
                    exe_name: "전체 모니터".into(),
                    is_game_priority: false,
                });
            }
        }
        BOOL(1)
    }
    let mut targets = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            HDC::default(), None, Some(visit), LPARAM(std::ptr::from_mut(&mut targets) as isize),
        );
    }
    targets
}

pub fn uncloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    let result = unsafe {
        DwmGetWindowAttribute(
            hwnd, DWMWA_CLOAKED, std::ptr::from_mut(&mut cloaked).cast(), size_of::<u32>() as u32,
        )
    };
    result.is_ok() && cloaked == 0
}

pub fn enumerate_windows(exclude_hwnd: isize) -> Vec<CaptureTarget> {
    struct Search {
        exclude: isize,
        targets: Vec<CaptureTarget>,
    }

    unsafe extern "system" fn visit(hwnd: HWND, param: LPARAM) -> BOOL {
        // EnumWindows calls back synchronously on this thread.
        let search = &mut *(param.0 as *mut Search);
        if hwnd.0 as isize == search.exclude
            || !IsWindowVisible(hwnd).as_bool()
            || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0
            || !uncloaked(hwnd)
        {
            return BOOL(1);
        }
        let is_minimized = IsIconic(hwnd).as_bool();
        if is_minimized {
            // Exclusive fullscreen games can have an empty client area after Alt+Tab.
            let mut placement = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            // The windows binding maps a null owner to Err.
            if GetWindow(hwnd, GW_OWNER).is_ok() || GetWindowPlacement(hwnd, &mut placement).is_err() {
                return BOOL(1);
            }
            let normal = placement.rcNormalPosition;
            if normal.right <= normal.left || normal.bottom <= normal.top {
                return BOOL(1);
            }
        } else {
            let mut rect = RECT::default();
            if GetClientRect(hwnd, &mut rect).is_err() || rect.right <= 0 || rect.bottom <= 0 {
                return BOOL(1);
            }
        }
        let mut title = [0u16; 512];
        let len = GetWindowTextW(hwnd, &mut title);
        if len <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&title[..len as usize]).trim().to_owned();
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == GetCurrentProcessId() || title.is_empty() {
            return BOOL(1);
        }
        let exe_name = exe_name(pid).unwrap_or_default();
        let lower = exe_name.to_ascii_lowercase();
        let is_game_priority = [
            "escapefromtarkov", "tarkov", "cs2", "valorant", "r5apex", "pubg", "tslgame",
            "bf", "cod", "eldenring", "overwatch", "fortniteclient", "rainbowsix",
            "helldivers2", "deltaforce", "destiny2", "arena_breakout", "gta5",
        ].iter().any(|name| lower.starts_with(*name));
        search.targets.push(CaptureTarget {
            hwnd: hwnd.0 as isize, is_monitor: false, is_minimized, pid, title, exe_name, is_game_priority,
        });
        BOOL(1)
    }

    let mut search = Search { exclude: exclude_hwnd, targets: Vec::new() };
    unsafe {
        let _ = EnumWindows(Some(visit), LPARAM(&mut search as *mut Search as isize));
    }
    search.targets.sort_by_cached_key(|t| (!t.is_game_priority, t.title.to_lowercase()));
    let mut targets = enumerate_monitors();
    targets.extend(search.targets);
    targets
}

pub fn valid_target(target: &CaptureTarget) -> bool {
    if target.is_monitor {
        return monitor_info(HMONITOR(target.hwnd as _)).is_some();
    }
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(HWND(target.hwnd as _), Some(&mut pid)) };
    pid != 0 && pid == target.pid
}

struct WindowDc(HWND, HDC);

impl Drop for WindowDc {
    fn drop(&mut self) {
        unsafe {
            ReleaseDC(self.0, self.1);
        }
    }
}

struct ThumbnailDc {
    dc: HDC,
    bitmap: HBITMAP,
}

impl Drop for ThumbnailDc {
    fn drop(&mut self) {
        unsafe {
            // Also release a still-selected bitmap if restoring the old object failed.
            let _ = DeleteDC(self.dc);
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap);
            }
        }
    }
}

pub fn capture_monitor_thumbnail(handle: isize) -> Option<String> {
    let rect = monitor_info(HMONITOR(handle as _))?.monitorInfo.rcMonitor;
    capture_thumbnail(HWND::default(), rect)
}

pub fn capture_window_thumbnail(hwnd_raw: isize) -> Option<String> {
    let hwnd = HWND(hwnd_raw as _);
    if unsafe { IsIconic(hwnd).as_bool() } {
        return None;
    }
    let mut rect = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rect).ok()? };
    capture_thumbnail(hwnd, rect)
}

/// Scale in GDI so even an 8K display needs only a thumbnail-sized readback.
fn capture_thumbnail(hwnd: HWND, rect: RECT) -> Option<String> {
    const TW: usize = 240;
    const TH: usize = 135;
    let sw = rect.right.checked_sub(rect.left)?;
    let sh = rect.bottom.checked_sub(rect.top)?;
    if sw < 16 || sh < 16 {
        return None;
    }
    // 240 * 3 is DWORD-aligned. Read 24-bit top-down BGR and swap channels in place.
    let mut rgb = vec![0u8; TW * TH * 3];
    unsafe {
        let src_dc = GetDC(hwnd);
        if src_dc.is_invalid() {
            return None;
        }
        let _source = WindowDc(hwnd, src_dc);
        let mem_dc = CreateCompatibleDC(src_dc);
        if mem_dc.is_invalid() {
            return None;
        }
        let bmp = CreateCompatibleBitmap(src_dc, TW as i32, TH as i32);
        let _thumbnail = ThumbnailDc { dc: mem_dc, bitmap: bmp };
        if bmp.is_invalid()
            || SetStretchBltMode(mem_dc, HALFTONE) == 0
            || !SetBrushOrgEx(mem_dc, 0, 0, None).as_bool()
        {
            return None;
        }
        let old_obj = SelectObject(mem_dc, bmp);
        if old_obj.is_invalid() {
            return None;
        }
        let copied = StretchBlt(
            mem_dc, 0, 0, TW as i32, TH as i32, src_dc, rect.left, rect.top, sw, sh, SRCCOPY,
        );
        // GetDIBits requires an unselected bitmap, even when using the same DC.
        if SelectObject(mem_dc, old_obj).is_invalid() || !copied.as_bool() {
            return None;
        }
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: TW as i32,
                biHeight: -(TH as i32),
                biPlanes: 1,
                biBitCount: 24,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let rows = GetDIBits(
            mem_dc, bmp, 0, TH as u32, Some(rgb.as_mut_ptr().cast()), &mut info, DIB_RGB_COLORS,
        );
        if rows != TH as i32 {
            return None;
        }
    }
    for pixel in rgb.as_chunks_mut::<3>().0 {
        pixel.swap(0, 2);
    }
    let mut out = Vec::with_capacity(16 * 1024);
    let mut enc = png::Encoder::new(&mut out, TW as u32, TH as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    let mut writer = enc.write_header().ok()?;
    writer.write_image_data(&rgb).ok()?;
    writer.finish().ok()?;
    let mut url = String::with_capacity(22 + out.len().div_ceil(3) * 4);
    url.push_str("data:image/png;base64,");
    STANDARD.encode_string(out, &mut url);
    Some(url)
}

pub struct CapturedFrame {
    pub texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
}

const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

pub enum AcquireOutcome {
    Frame(CapturedFrame),
    Empty,
    Resized,
    Closed,
}

fn usable_size(size: SizeInt32) -> bool {
    size.Width >= 32 && size.Height >= 32
}

pub struct WgcCapturer {
    item: GraphicsCaptureItem,
    closed: Arc<AtomicBool>,
    closed_token: EventRegistrationToken,
    hwnd: HWND,
    is_monitor: bool,
    session: Option<GraphicsCaptureSession>,
    pool: Option<Direct3D11CaptureFramePool>,
    winrt: IDirect3DDevice,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    size: SizeInt32,
    copy: Option<ID3D11Texture2D>,
}

impl WgcCapturer {
    pub fn new(
        device: &ID3D11Device, context: &ID3D11DeviceContext, handle: isize, is_monitor: bool,
    ) -> Result<Self> {
        let dxgi: IDXGIDevice = device.cast()?;
        let winrt: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = unsafe {
            if is_monitor {
                interop.CreateForMonitor(HMONITOR(handle as _))?
            } else {
                interop.CreateForWindow(HWND(handle as _))?
            }
        };
        let size = if is_monitor {
            let size = item.Size()?;
            ensure!(size.Width > 0 && size.Height > 0, "공유 대상의 크기를 확인하세요");
            size
        } else {
            SizeInt32::default()
        };
        let closed = Arc::new(AtomicBool::new(false));
        let flag = closed.clone();
        let handler = TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
            flag.store(true, Ordering::Release);
            Ok(())
        });
        let closed_token = item.Closed(&handler)?;
        Ok(Self {
            hwnd: HWND(handle as _), is_monitor, session: None, pool: None,
            winrt, device: device.clone(), context: context.clone(),
            size, copy: None, item, closed, closed_token,
        })
    }

    fn activate(&mut self, size: SizeInt32) -> Result<()> {
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&self.winrt, FORMAT, 2, size)?;
        let session = pool.CreateCaptureSession(&self.item)?;
        let _ = session.SetIsCursorCaptureEnabled(true);
        let _ = session.SetIsBorderRequired(false);
        if let Err(error) = session.StartCapture() {
            let _ = session.Close();
            let _ = pool.Close();
            return Err(error.into());
        }
        self.session = Some(session);
        self.pool = Some(pool);
        self.size = size;
        Ok(())
    }

    fn deactivate(&mut self) {
        if let Some(session) = self.session.take() {
            let _ = session.Close();
        }
        if let Some(pool) = self.pool.take() {
            let _ = pool.Close();
        }
        self.copy = None;
    }

    pub fn pending(&self) -> bool {
        self.pool.is_none()
    }

    fn capturable_size(&self) -> Result<Option<SizeInt32>> {
        if self.is_monitor {
            return Ok(Some(self.size));
        }
        if unsafe { IsIconic(self.hwnd).as_bool() } {
            return Ok(None);
        }
        let size = self.item.Size()?;
        Ok(usable_size(size).then_some(size))
    }

    pub fn acquire(&mut self) -> Result<AcquireOutcome> {
        if self.closed.load(Ordering::Acquire) {
            return Ok(AcquireOutcome::Closed);
        }
        let Some(size) = self.capturable_size()? else {
            // Discard queued surfaces so restoration starts with a fresh frame.
            self.deactivate();
            return Ok(AcquireOutcome::Empty);
        };
        if self.pending() {
            if let Err(error) = self.activate(size) {
                // The game may minimize between measuring and starting the session.
                if self.capturable_size()?.is_none() {
                    return Ok(AcquireOutcome::Empty);
                }
                return Err(error);
            }
        }
        let pool = self.pool.as_ref().context("WGC frame pool")?;
        // A null WinRT object (empty queue) is projected as Err(S_OK).
        let mut frame = match pool.TryGetNextFrame() {
            Ok(frame) => frame,
            Err(err) if err.code().is_ok() => return Ok(AcquireOutcome::Empty),
            Err(err) => return Err(err.into()),
        };
        // The source may run at 144 Hz while we send 30 fps. Prefer the
        // newer of the two pool surfaces, without copying the stale one.
        match pool.TryGetNextFrame() {
            Ok(latest) => {
                frame.Close()?;
                frame = latest;
            }
            Err(err) if !err.code().is_ok() => return Err(err.into()),
            Err(_) => {}
        }
        let size = frame.ContentSize()?;
        if !usable_size(size) {
            frame.Close()?;
            return Ok(AcquireOutcome::Empty);
        }
        if size != self.size {
            frame.Close()?;
            drop(frame);
            self.copy = None;
            pool.Recreate(&self.winrt, FORMAT, 2, size)?;
            self.size = size;
            return Ok(AcquireOutcome::Resized);
        }
        let (width, height) = (size.Width as u32, size.Height as u32);
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        unsafe {
            let source: ID3D11Texture2D = access.GetInterface()?;
            // Pool surfaces become invalid on Close. Keep a single owned processor input.
            if self.copy.is_none() {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width, Height: height, MipLevels: 1, ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                        Count: 1, Quality: 0,
                    },
                    // A shader-resource-only allocation is not a valid processor input.
                    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                    ..Default::default()
                };
                self.device.CreateTexture2D(&desc, None, Some(&mut self.copy))?;
            }
            let texture = self.copy.as_ref().context("WGC texture")?.clone();
            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            source.GetDesc(&mut src_desc);
            let region = D3D11_BOX {
                left: 0, top: 0, front: 0,
                right: width.min(src_desc.Width), bottom: height.min(src_desc.Height), back: 1,
            };
            self.context.CopySubresourceRegion(&texture, 0, 0, 0, 0, &source, 0, Some(&region));
            frame.Close()?;
            Ok(AcquireOutcome::Frame(CapturedFrame {
                texture, width: region.right, height: region.bottom,
            }))
        }
    }
}

impl Drop for WgcCapturer {
    fn drop(&mut self) {
        let _ = self.item.RemoveClosed(self.closed_token);
        self.deactivate();
    }
}

#[cfg(test)]
mod tests {
    use super::{is_auto_share_game_exe, usable_size, SizeInt32};

    #[test]
    fn tiny_window_frames_never_resize_the_pool() {
        let usable = |width, height| usable_size(SizeInt32 { Width: width, Height: height });
        assert!(!usable(0, 0));
        assert!(!usable(160, 28));
        assert!(!usable(31, 1080));
        assert!(usable(32, 32));
        assert!(usable(2560, 1440));
    }

    #[test]
    fn auto_share_matches_exact_game_stems_only() {
        assert!(!is_auto_share_game_exe("Code.exe"));
        assert!(!is_auto_share_game_exe("CODLauncher.exe"));
        assert!(!is_auto_share_game_exe("cs2.exe.exe"));
        assert!(is_auto_share_game_exe("EscapeFromTarkov.exe"));
        assert!(is_auto_share_game_exe("CoD.EXE"));
    }
}
